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
    copy_with_member(w, shop, attempt, signer, msg_id, None).await;
}

/// [`copy_with_msg_id`], the copy's proof carrying the extra member `member` when given: a
/// distinct proof of the same payment.
async fn copy_with_member(
    w: &World,
    shop: &Paykit,
    attempt: paykit_lib::AttemptId,
    signer: &pubky_dispatch_client::testing::TestSigner,
    msg_id: &str,
    member: Option<&str>,
) {
    let Some(paykit_sdk::rail::RailOutcome::Paid(mut paid)) =
        paykit_sdk::rail::Rail::payment(&*w.rail, attempt)
            .await
            .unwrap()
    else {
        panic!("not paid")
    };
    if let Some(member) = member {
        paid.proof.insert(member.into(), serde_json::json!("1"));
    }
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
    over_quota(&w, 40);
    shop.receive(None).await.unwrap();
    w.rail.state_payer(&attempt, w.alice_id());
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

#[tokio::test]
async fn test_waiting_proofs_settlement_not_named_yet_waits_then_opens() {
    // The method can't say now which settlement the proof names: the proof is kept with no
    // record yet, the feed passes it, and the next receive after the method answers opens
    // its record.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.rail.settlement_not_now(true);
    paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    shop.receive(None).await.unwrap();
    assert!(shop.payee_activity().await.unwrap().is_empty());
    assert!(shop.notices().await.unwrap().is_empty());
    assert_eq!(unnamed(&shop).await, 1);
    w.rail.settlement_not_now(false);
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1);
    assert_eq!(sales[0].payer, w.alice_id());
}

#[tokio::test]
async fn test_waiting_proofs_settlement_never_named_is_given_up_at_its_window() {
    // A method that never says: the proof is given up 30 days after its acceptance, the
    // host told, and opens no record.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.rail.settlement_not_now(true);
    paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    w.clock.advance_ms(paykit_sdk::KEPT_MESSAGE_MS);
    shop.app_mut().receive(None).await.unwrap();
    shop.receive(None).await.unwrap();
    let notices = shop.notices().await.unwrap();
    assert!(
        notices
            .iter()
            .any(|n| n.kind == NoticeKind::MessageGivenUp && n.counterparty == Some(w.alice_id())),
        "{notices:?}"
    );
    assert_eq!(unnamed(&shop).await, 0);
    w.rail.settlement_not_now(false);
    shop.receive(None).await.unwrap();
    assert!(shop.payee_activity().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_waiting_proofs_requested_proof_not_credited_while_settlement_not_named() {
    // A requested proof whose method can't say now credits nothing and asks the user
    // nothing; once the method answers, the credit goes through.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", pubky_dispatch_client::clock::Clock::now_ms(&*w.clock)),
    )
    .await;
    wallet.receive(None).await.unwrap();
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    w.rail.settlement_not_now(true);
    shop.receive(None).await.unwrap();
    let record = shop.payee_activity().await.unwrap()[0].record;
    assert_eq!(shop.confirm_payment(&record).await.unwrap(), None);
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        PayeeStatus::ProofReceived
    );
    w.rail.settlement_not_now(false);
    assert!(shop.confirm_payment(&record).await.unwrap().is_some());
}

/// The proofs `shop` keeps with no record yet, while the method can't say which settlement
/// they name: the replies kept before their record (`pr/<sender>/<record>/<msg_id>`) whose
/// record key is all zeros.
async fn unnamed(shop: &Paykit) -> usize {
    crate::stored::kept(shop, "pr/")
        .await
        .iter()
        .filter(|key| {
            let key = String::from_utf8_lossy(key);
            key.split('/')
                .nth(2)
                .is_some_and(|record| record.trim_end_matches('=').bytes().all(|b| b == b'A'))
        })
        .count()
}

/// Alice sends bob's shop a proof of a made-up payment numbered `n`.
fn made_up_proof(w: &World, shop: &Paykit, n: usize) {
    made_up_proof_of(
        w,
        shop,
        serde_json::json!({ "rail": "fake", "tx": format!("made-up-{n}") }),
    );
}

/// Alice sends bob's shop a proof whose `proof` object is `proof`.
fn made_up_proof_of(w: &World, shop: &Paykit, proof: serde_json::Value) {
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
        proof: proof.as_object().cloned().unwrap(),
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
}

#[tokio::test]
async fn test_waiting_proofs_settlement_named_none_later_goes_without_a_notice() {
    // Kept while the method can't say, a proof the method later says names no settlement
    // is kept no more: its copy goes, with no notice and no record.
    let w = World::new();
    let _wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.rail.settlement_not_now(true);
    made_up_proof_of(&w, &shop, serde_json::json!({ "rail": "fake" }));
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 1);
    w.rail.settlement_not_now(false);
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 0);
    assert!(shop.notices().await.unwrap().is_empty());
    assert!(shop.payee_activity().await.unwrap().is_empty());
    assert!(shop.waiting_proofs().await.unwrap().is_empty());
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
    copy_of_amount(w, shop, attempt, signer, on, "0.0015").await;
}

/// [`copy_on_endpoint`], the copy stating `amount`.
async fn copy_of_amount(
    w: &World,
    shop: &Paykit,
    attempt: paykit_lib::AttemptId,
    signer: &pubky_dispatch_client::testing::TestSigner,
    on: &str,
    amount: &str,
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
        amount: Some(btc(amount)),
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

/// Alice's proof and carol's copy on another endpoint: two records of one settlement. The
/// user picks carol, then the method states alice paid. Returns alice's and carol's records.
async fn carol_picked_alice_stated(w: &World, shop: &mut Paykit) -> ([u8; 32], [u8; 32]) {
    let mut wallet = w.wallet("wallet").await;
    let attempt = paid(w, &mut wallet, shop).await;
    copy_on_endpoint(w, shop, attempt, &w.carol, "btc-onchain").await;
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    let alice = waiting.iter().find(|p| p.sender == w.alice_id()).unwrap();
    let carol = waiting.iter().find(|p| p.sender == w.carol_id()).unwrap();
    let (alice, carol) = (alice.record, carol.clone());
    shop.pick_payer(
        &carol.record,
        &carol.sender,
        &carol.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    w.rail.state_payer(&attempt, w.alice_id());
    (alice, carol.record)
}

/// The step that opens alice's record, by `path`: a receive, a verify or a confirm.
async fn open_by(shop: &mut Paykit, path: &str, record: &[u8; 32]) {
    match path {
        "receive" => {
            let _ = shop.receive(None).await;
        }
        "verify" => {
            let _ = shop.verify_payment(record).await;
        }
        _ => {
            let _ = shop.confirm_payment(record).await;
        }
    }
}

#[tokio::test]
async fn test_waiting_proofs_failed_settlement_lookup_leaves_no_pick_standing() {
    // As above, with the method failing, once, at each of the settlement lookups the opening
    // makes in turn: when alice's record opens, carol's pick ends with it, the host told
    // once, and carol's proof is paid by another, whether or not the opening credited;
    // otherwise the opening waits, and carol's pick has ended, the host told once, if the
    // method's statement was read before the failure, or stands if not. Either way, the next
    // pass finishes the same.
    for path in ["receive", "verify", "confirm"] {
        let lookups = {
            let w = World::new();
            w.rail.state_no_payer(true);
            let _carol = w
                .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
                .await;
            let mut shop = w.shop().await;
            let (alice, _) = carol_picked_alice_stated(&w, &mut shop).await;
            let before = w.rail.settlement_lookups();
            open_by(&mut shop, path, &alice).await;
            w.rail.settlement_lookups() - before
        };
        assert!(lookups > 0, "{path}");
        for failing in 0..lookups {
            let w = World::new();
            w.rail.state_no_payer(true);
            let _carol = w
                .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
                .await;
            let mut shop = w.shop().await;
            let (alice, carol) = carol_picked_alice_stated(&w, &mut shop).await;
            w.rail.fail_settlement_lookup(failing);
            open_by(&mut shop, path, &alice).await;
            let ended = |notices: &[paykit_sdk::Notice]| {
                notices
                    .iter()
                    .filter(|n| n.kind == NoticeKind::PayerPickEnded)
                    .count()
            };
            let at = format!("{path} {failing}/{lookups}");
            let sales = shop.payee_activity().await.unwrap();
            let opened = sales.iter().find(|s| s.record == alice);
            let picks = crate::stored::kept(&shop, "wp/").await.len();
            let notices = shop.notices().await.unwrap();
            let waiting = shop.waiting_proofs().await.unwrap();
            let at = format!("{at}: {notices:?} {waiting:?}");
            if let Some(sale) = opened {
                assert_eq!(picks, 0, "{at}");
                assert_eq!(ended(&notices), 1, "{at}");
                // Opened for alice, credited or not, the settlement stands for her: carol's
                // proof is paid by another, offered for no pick.
                for one in waiting.iter().filter(|o| o.sender == w.carol_id()) {
                    assert_eq!(one.wait, ProofWait::PaidByOther, "{at}: {:?}", sale.status);
                }
            } else {
                assert_eq!(picks + ended(&notices), 1, "{at}");
            }
            assert!(sales.iter().all(|s| s.record != carol), "{at}");
            open_by(&mut shop, path, &alice).await;
            assert!(
                shop.confirm_payment(&alice).await.unwrap().is_some(),
                "{at}"
            );
            assert!(crate::stored::kept(&shop, "wp/").await.is_empty(), "{at}");
            assert_eq!(ended(&shop.notices().await.unwrap()), 1, "{at}");
            let sales = shop.payee_activity().await.unwrap();
            assert_eq!(sales.len(), 1, "{at}: {sales:?}");
            assert_eq!(sales[0].payer, w.alice_id(), "{at}");
        }
    }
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
async fn test_waiting_proofs_picked_proof_goes_in_the_bounds_order() {
    // The user picks alice's proof; later proofs of hers the method doesn't confirm come in
    // one receive before the pass that opens the record. The picked proof is a reply like
    // any other for the bounds, and her earliest (Paykit spec 8.1, "Replies before their
    // record"). With 63 later, 64 in all, nothing goes, and the pass opens her record with
    // the picked proof. With 64 later, exactly the picked proof goes, counted in her drop
    // mark, and its pick ends with the host's notice in the same commit; nothing opens.
    for later in [
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER - 1,
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER,
    ] {
        let w = World::new();
        w.rail.state_no_payer(true);
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (_, alice) = picked_alice(&w, &mut wallet, &mut shop).await;
        for n in 0..later {
            unconfirmed_proof(&w, &shop, &w.alice, &format!("later-{n}"));
        }
        shop.receive(None).await.unwrap();
        let sales = shop.payee_activity().await.unwrap();
        let waiting = shop.waiting_proofs().await.unwrap();
        let hers = waiting.iter().filter(|p| p.sender == w.alice_id()).count();
        let ended = shop.notices().await.unwrap().iter().any(|n| {
            n.kind == NoticeKind::PayerPickEnded
                && matches!(n.settlement,
                    Some(SettlementSubject::PickEnded { record, .. }) if record == alice.record)
        });
        let marks = crate::common::mark_senders(&shop, "pd/").await;
        if later < paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
            assert!(
                sales
                    .iter()
                    .any(|s| s.record == alice.record && s.payer == w.alice_id()),
                "{later}: {sales:?}"
            );
            assert_eq!(hers, later, "{later}");
            assert!(marks.is_empty(), "{later}");
            assert!(!ended, "{later}");
        } else {
            assert!(sales.is_empty(), "{later}: {sales:?}");
            // All 64 later proofs stay: exactly the picked one went.
            assert_eq!(hers, later, "{later}");
            assert!(waiting.iter().all(|p| p.msg_id != alice.msg_id), "{later}");
            assert!(
                crate::stored::kept(&shop, "wp/").await.is_empty(),
                "{later}"
            );
            assert!(ended, "{later}");
            assert_eq!(marks, vec![w.alice_id()], "{later}");
        }
    }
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
async fn test_waiting_proofs_method_stated_proof_opens_at_the_senders_bound() {
    // The method states that alice paid after her proof arrived, then 63 later proofs of
    // hers it doesn't confirm come in one receive: with hers, 64, within her bound, so the
    // pass after the read opens her record and no drop mark is written. Until that pass, her
    // proof counts in the bounds as any reply: one more of hers, or a full pool in which she
    // holds the most, would take her earliest reply, this proof, and ask her to
    // send again (Paykit spec 8.1, "Replies before their record").
    for later in [paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER - 1] {
        let w = World::new();
        w.rail.state_no_payer(true);
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let attempt = paid(&w, &mut wallet, &mut shop).await;
        shop.receive(None).await.unwrap();
        let waiting = shop.waiting_proofs().await.unwrap();
        assert!(
            matches!(waiting[0].wait, ProofWait::PayerToPick { .. }),
            "{later}: {waiting:?}"
        );
        let record = waiting[0].record;
        w.rail.state_payer(&attempt, w.alice_id());
        for n in 0..later {
            unconfirmed_proof(&w, &shop, &w.alice, &format!("later-{n}"));
        }
        shop.receive(None).await.unwrap();
        let sales = shop.payee_activity().await.unwrap();
        assert!(
            sales
                .iter()
                .any(|s| s.record == record && s.payer == w.alice_id()),
            "{later}: {sales:?}"
        );
        assert_eq!(waiting_from(&mut shop, w.alice_id()).await, later);
        assert!(
            crate::stored::kept(&shop, "pd/").await.is_empty(),
            "{later}"
        );
    }
}

#[tokio::test]
async fn test_waiting_proofs_pick_the_method_no_longer_confirms_counts_in_the_bounds() {
    // The user picks alice, then the method stops confirming her payment: her picked proof
    // can't open the record, and counts in the bounds as her earliest reply. With 63 later
    // proofs of hers nothing goes and the pick stays; with 64 later, exactly the picked proof
    // goes, counted in her drop mark, and its pick ends with it (Paykit spec 8.1).
    for later in [
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER - 1,
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER,
    ] {
        let w = World::new();
        w.rail.state_no_payer(true);
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (attempt, alice) = picked_alice(&w, &mut wallet, &mut shop).await;
        no_longer_confirmed(&w, attempt);
        for n in 0..later {
            unconfirmed_proof(&w, &shop, &w.alice, &format!("later-{n}"));
        }
        shop.receive(None).await.unwrap();
        assert!(shop.payee_activity().await.unwrap().is_empty(), "{later}");
        let waiting = shop.waiting_proofs().await.unwrap();
        let hers = waiting.iter().filter(|p| p.sender == w.alice_id()).count();
        let kept_picked = waiting.iter().any(|p| p.msg_id == alice.msg_id);
        let marks = crate::common::mark_senders(&shop, "pd/").await;
        let picks = crate::stored::kept(&shop, "wp/").await.len();
        if later < paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
            assert_eq!(hers, later + 1, "{later}");
            assert!(kept_picked, "{later}");
            assert!(marks.is_empty(), "{later}");
            assert_eq!(picks, 1, "{later}");
        } else {
            assert_eq!(hers, later, "{later}");
            assert!(!kept_picked, "{later}: {waiting:?}");
            assert_eq!(marks, vec![w.alice_id()], "{later}");
            assert_eq!(picks, 0, "{later}");
        }
    }
}

#[tokio::test]
async fn test_waiting_proofs_pool_back_within_its_bounds_once_an_opening_is_dropped() {
    // Alice's picked proof is outside the bounds while the batch that opens her record with
    // it is kept, and 64 more of hers wait. The method then stops confirming her payment and
    // the batch is refused for good: her proof counts again, 65 of hers, and the receive that
    // finds so brings her back to 64.
    let w = World::new();
    let mut shop = w.shop().await;
    let alice = opening_dropped_beside_64(&w, &mut shop).await;
    // The receive that follows finds the batch dropped: alice's proof counts again, and the
    // same receive brings her back to 64, her earliest dropped and counted in her mark.
    shop.receive(None).await.unwrap();
    assert!(crate::stored::kept(&shop, "ob/").await.is_empty());
    back_to_64(&w, &mut shop, &alice).await;
}

/// Alice's picked proof is outside the bounds while the batch that opens her record with it
/// is kept, and 64 more of hers wait at `shop`. The method then stops confirming her payment
/// and the batch is refused for good. Returns her picked proof.
async fn opening_dropped_beside_64(w: &World, shop: &mut Paykit) -> paykit_sdk::WaitingProof {
    let mut other = w
        .join(&w.bob, "other", AppScopes::new().request().build().unwrap())
        .await;
    let attempt = opening_kept_beside_64(w, shop).await;
    drain_ops_faults(w, &mut other).await;
    no_longer_confirmed(w, attempt.0);
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
            current: serde_json::Value::Null,
        });
    shop.flush().await.unwrap();
    attempt.1
}

/// [`opening_dropped_beside_64`] before the method stops confirming: alice's batch is kept,
/// 65 of hers wait, and faults for the quota are still queued at bob's Dispatch.
async fn opening_kept_beside_64(w: &World, shop: &mut Paykit) -> WaitingProofOf {
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let (attempt, alice) = picked_alice(w, &mut wallet, shop).await;
    over_quota(w, 1);
    assert!(shop.confirm_payment(&alice.record).await.is_err());
    for n in 0..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
        unconfirmed_proof(w, shop, &w.alice, &format!("later-{n}"));
    }
    over_quota(w, 20);
    shop.receive(None).await.unwrap();
    assert_eq!(
        waiting_from(shop, w.alice_id()).await,
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER + 1
    );
    (attempt, alice)
}

/// Alice holds 64 waiting proofs at `shop` again, her earliest dropped and counted in her
/// mark, and no record opened with her proofs.
async fn back_to_64(w: &World, shop: &mut Paykit, alice: &paykit_sdk::WaitingProof) {
    assert_eq!(
        waiting_from(shop, w.alice_id()).await,
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER
    );
    assert!(crate::common::mark_senders(shop, "pd/")
        .await
        .contains(&w.alice_id()));
    assert!(shop
        .payee_activity()
        .await
        .unwrap()
        .iter()
        .all(|a| a.payer != w.alice_id() && a.record != alice.record));
}

#[tokio::test]
async fn test_waiting_proofs_pool_trim_past_the_mark_bound_tells_the_loss() {
    // 128 drop marks are held, each with a latest time before alice's. The pool comes back
    // within its bounds as admission brings it: alice's mark takes the place of the one with
    // the earliest latest time, and that sender's window is told to the host as lost.
    let w = World::new();
    let mut shop = w.shop().await;
    let held = crate::common::seed_marks(
        &mut shop,
        "pd/",
        paykit_sdk::MAX_DROPPED_MARKS,
        pubky_dispatch_client::clock::Clock::now_ms(&*w.clock) - 1_000,
    )
    .await;
    let alice = opening_dropped_beside_64(&w, &mut shop).await;
    shop.receive(None).await.unwrap();
    back_to_64(&w, &mut shop, &alice).await;
    let senders = crate::common::mark_senders(&shop, "pd/").await;
    assert_eq!(senders.len(), paykit_sdk::MAX_DROPPED_MARKS);
    assert!(!senders.contains(&held[0]));
    let lost = shop
        .notices()
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.kind == NoticeKind::DroppedMessagesLost && n.counterparty == Some(held[0]))
        .count();
    assert_eq!(lost, 1);
}

#[tokio::test]
async fn test_waiting_proofs_pool_trimmed_after_a_restart_between_marker_and_trim() {
    // The marker of alice's dropped batch goes by a read of the waiting proofs, then the app
    // is restarted before any receive: the pool over its bounds is still brought back within
    // them, from what the store holds.
    let w = World::new();
    let base = crate::common::store();
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            AppScopes::new().request().build().unwrap(),
            paykit_sdk::PaykitConfig::default(),
            std::sync::Arc::clone(&base),
        )
        .await;
    let alice = opening_dropped_beside_64(&w, &mut shop).await;
    shop.waiting_proofs().await.unwrap();
    assert!(crate::stored::kept(&shop, "ob/").await.is_empty());
    let id = shop.app_id();
    drop(shop);
    let mut shop = w
        .load_on_clock(&w.bob, base, id, std::sync::Arc::clone(&w.clock))
        .await;
    shop.receive(None).await.unwrap();
    back_to_64(&w, &mut shop, &alice).await;
}

#[tokio::test]
async fn test_waiting_proofs_pool_over_its_bounds_after_a_restore_comes_back() {
    // Alice's batch is kept with 65 of her proofs waiting, one outside the bounds. A backup
    // taken then, the method no longer confirming her payment, is restored where no batch
    // is kept: the restored pool stands over the bounds, and its first receive brings alice
    // back to 64.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut other = w
        .join(&w.bob, "other", AppScopes::new().request().build().unwrap())
        .await;
    let (attempt, alice) = opening_kept_beside_64(&w, &mut shop).await;
    no_longer_confirmed(&w, attempt);
    drain_ops_faults(&w, &mut other).await;
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let mut restored = Paykit::restore(
        w.env(&w.bob, crate::common::store()),
        paykit_sdk::PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    back_to_64(&w, &mut restored, &alice).await;
}

/// The method stops confirming the payment of `attempt`: the proof it holds for it is
/// another one now.
fn no_longer_confirmed(w: &World, attempt: paykit_lib::AttemptId) {
    w.rail.confirm_payment(
        &attempt,
        &endpoint("btc-lightning-bolt12"),
        btc("0.0015"),
        serde_json::json!({ "rail": "fake", "tx": "other" })
            .as_object()
            .cloned()
            .unwrap(),
    );
}

/// Let `other`, another app of bob's, take the `/ops` faults still queued at his Dispatch:
/// it sends a request, kept while they last, and sends it again until it applies.
async fn drain_ops_faults(w: &World, other: &mut Paykit) {
    let before = w.bob.dispatch().applied().len();
    let _ = other
        .send_request(
            w.carol_id(),
            crate::common::draft("1", pubky_dispatch_client::clock::Clock::now_ms(&*w.clock)),
        )
        .await;
    for _ in 0..40 {
        if w.bob.dispatch().applied().len() > before {
            return;
        }
        let _ = other.flush().await;
    }
    panic!("the faults are still queued");
}

/// Alice's proof and carol's copy on another endpoint: two records of one settlement. The
/// method states that alice paid. Returns the attempt, alice's record and carol's.
async fn alice_stated_beside_carol(
    w: &World,
    wallet: &mut Paykit,
    shop: &mut Paykit,
) -> (paykit_lib::AttemptId, [u8; 32], paykit_sdk::WaitingProof) {
    let attempt = paid(w, wallet, shop).await;
    copy_on_endpoint(w, shop, attempt, &w.carol, "btc-onchain").await;
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    let alice = waiting.iter().find(|p| p.sender == w.alice_id()).unwrap();
    let carol = waiting.iter().find(|p| p.sender == w.carol_id()).unwrap();
    let (alice, carol) = (alice.record, carol.clone());
    w.rail.state_payer(&attempt, w.alice_id());
    (attempt, alice, carol)
}

#[tokio::test]
async fn test_waiting_proofs_settlement_credited_to_another_sender_stays_paid_by_other() {
    // Alice's record opens, by a receive, `verify_payment` or `confirm_payment`, and is
    // credited. Carol's copy on another endpoint shows that another sender paid, for good:
    // later receives raise no pick notice, the pick of carol is refused, and her record is
    // never credited, even once the method states that she paid.
    for path in ["receive", "verify", "confirm"] {
        let w = World::new();
        w.rail.state_no_payer(true);
        let mut wallet = w.wallet("wallet").await;
        let _carol = w
            .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
            .await;
        let mut shop = w.shop().await;
        let (attempt, alice, carol) = alice_stated_beside_carol(&w, &mut wallet, &mut shop).await;
        match path {
            "receive" => {
                shop.receive(None).await.unwrap();
                assert!(
                    shop.confirm_payment(&alice).await.unwrap().is_some(),
                    "{path}"
                );
            }
            "verify" => {
                assert!(
                    shop.verify_payment(&alice).await.unwrap().is_some(),
                    "{path}"
                );
                assert!(
                    shop.confirm_payment(&alice).await.unwrap().is_some(),
                    "{path}"
                );
            }
            _ => {
                assert!(
                    shop.confirm_payment(&alice).await.unwrap().is_some(),
                    "{path}"
                );
            }
        }
        for _ in 0..2 {
            shop.receive(None).await.unwrap();
        }
        let waiting = shop.waiting_proofs().await.unwrap();
        assert_eq!(waiting.len(), 1, "{path}: {waiting:?}");
        assert_eq!(waiting[0].wait, ProofWait::PaidByOther, "{path}");
        let notices = shop.notices().await.unwrap();
        assert!(
            notices.iter().all(|n| n.kind != NoticeKind::PayerToPick),
            "{path}: {notices:?}"
        );
        let refused = shop
            .pick_payer(
                &carol.record,
                &carol.sender,
                &carol.msg_id,
                UserConfirmed::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(refused.refusal(), Some(&Refusal::Rejected), "{path}");
        // Whatever the method says of carol now, the settlement stays alice's.
        w.rail.state_payer(&attempt, w.carol_id());
        shop.receive(None).await.unwrap();
        let waiting = shop.waiting_proofs().await.unwrap();
        assert_eq!(
            waiting.iter().map(|p| p.wait.clone()).collect::<Vec<_>>(),
            vec![ProofWait::PaidByOther],
            "{path}: {:?}",
            shop.payee_activity().await.unwrap()
        );
        assert_eq!(
            shop.confirm_payment(&carol.record).await.unwrap(),
            None,
            "{path}"
        );
        let sales = shop.payee_activity().await.unwrap();
        assert_eq!(sales.len(), 1, "{path}: {sales:?}");
        assert_eq!(sales[0].payer, w.alice_id(), "{path}");
    }
}

#[tokio::test]
async fn test_waiting_proofs_settlement_credited_to_a_request_offers_no_pick() {
    // Alice pays a request and the shop credits it. Carol then sends a copy of the proof
    // without the request: its settlement is credited already, to a record no proof without
    // a request opened, so it shows that another sender paid, with no pick notice, and the
    // pick of carol is refused.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", pubky_dispatch_client::clock::Clock::now_ms(&*w.clock)),
    )
    .await;
    wallet.receive(None).await.unwrap();
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let PayOutcome::Paid { attempt_id, .. } = outcome else {
        panic!("{outcome:?}")
    };
    shop.receive(None).await.unwrap();
    let record = shop.payee_activity().await.unwrap()[0].record;
    assert!(shop.confirm_payment(&record).await.unwrap().is_some());
    copied_by_carol(&w, &shop, attempt_id).await;
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(waiting[0].wait, ProofWait::PaidByOther);
    let notices = shop.notices().await.unwrap();
    assert!(
        notices.iter().all(|n| n.kind != NoticeKind::PayerToPick),
        "{notices:?}"
    );
    let carol = waiting[0].clone();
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
}

#[tokio::test]
async fn test_waiting_proofs_settlement_credited_to_the_same_sender_opens_her_other_record() {
    // Alice's record is credited; she then sends a copy of her proof naming another
    // endpoint. No other sender paid, so the copy is judged as any proof: the method states
    // she paid, its record opens, and its credit is refused as credited elsewhere, the host
    // told, as for any second proof of a settlement.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    let first = shop.payee_activity().await.unwrap()[0].record;
    assert!(shop.confirm_payment(&first).await.unwrap().is_some());
    copy_on_endpoint(&w, &shop, attempt, &w.alice, "btc-onchain").await;
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    let copy = sales.iter().find(|s| s.record != first).unwrap().record;
    assert_eq!(shop.confirm_payment(&copy).await.unwrap(), None);
    let notices = shop.notices().await.unwrap();
    assert!(
        notices
            .iter()
            .any(|n| n.kind == NoticeKind::SettlementCreditedElsewhere),
        "{notices:?}"
    );
}

#[tokio::test]
async fn test_waiting_proofs_pick_goes_with_its_proof_while_another_waits() {
    // The user picks alice; her payment then shows unconfirmed, and carol's copy of the proof
    // waits for the same record. Alice's proof is given up at its 30 days while carol's,
    // later, still waits: the pick names alice's proof alone, so it goes with it.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let (attempt, _) = picked_alice(&w, &mut wallet, &mut shop).await;
    w.clock.advance_ms(20 * 24 * HOUR_MS);
    copied_by_carol(&w, &shop, attempt).await;
    no_longer_confirmed(&w, attempt);
    shop.receive(None).await.unwrap();
    assert_eq!(crate::stored::kept(&shop, "wp/").await.len(), 1);
    w.clock.advance_ms(11 * 24 * HOUR_MS);
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(
        waiting.iter().map(|p| p.sender).collect::<Vec<_>>(),
        vec![w.carol_id()],
        "{waiting:?}"
    );
    assert!(crate::stored::kept(&shop, "wp/").await.is_empty());
}

#[tokio::test]
async fn test_waiting_proofs_proof_past_its_window_is_heard_until_given_up() {
    // Alice's proof waits while she is shown blocked, and the method states that she paid,
    // so carol's copy on another endpoint shows that another sender paid. Once alice's proof
    // is past its 30 days it opens nothing, but what the method states of the payment is
    // still heard while it is kept: the pass of the receive that finds it so asks no pick
    // for carol's copy, and the same receive gives alice's proof up. With it gone, carol's
    // copy waits for a pick, and the next receive tells the host (Paykit spec 8.1, 8.4).
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = contacts_shop(&w).await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    shop.block(&w.alice_id()).await.unwrap();
    shop.receive(None).await.unwrap();
    w.rail.state_payer(&attempt, w.alice_id());
    w.clock.advance_ms(20 * 24 * HOUR_MS);
    copy_on_endpoint(&w, &shop, attempt, &w.carol, "btc-onchain").await;
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    let carol = waiting
        .iter()
        .find(|p| p.sender == w.carol_id())
        .unwrap()
        .clone();
    assert_eq!(carol.wait, ProofWait::PaidByOther, "{waiting:?}");
    let asked = |notices: &[paykit_sdk::Notice]| {
        notices.iter().any(|n| {
            n.settlement
                == Some(SettlementSubject::PickNeeded {
                    record: carol.record,
                })
        })
    };
    assert!(!asked(&shop.notices().await.unwrap()));
    w.clock.advance_ms(11 * 24 * HOUR_MS);
    shop.receive(None).await.unwrap();
    assert!(!asked(&shop.notices().await.unwrap()));
    let waiting = shop.waiting_proofs().await.unwrap();
    assert!(
        waiting.iter().all(|p| p.sender != w.alice_id()),
        "{waiting:?}"
    );
    shop.receive(None).await.unwrap();
    assert!(asked(&shop.notices().await.unwrap()));
    assert!(shop.payee_activity().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_waiting_proofs_credit_opens_nothing_once_the_window_ends_meanwhile() {
    // The user picks alice and confirms her payment 31 days on, with no receive between: the
    // credit judges her proof on the service time it last verified, then reads the
    // settlement's bucket, which verifies the later time. Her proof's window has ended, so
    // the credit opens nothing.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, alice) = picked_alice(&w, &mut wallet, &mut shop).await;
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    assert_eq!(shop.confirm_payment(&alice.record).await.unwrap(), None);
    assert!(shop.payee_activity().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_waiting_proofs_confirm_stops_on_a_record_opened_for_another_sender() {
    // Alice's proof and carol's copy name one endpoint, so one record. The shop's user picks
    // alice; on bob's other app the user picks carol, and that app opens the record for her.
    // The shop, not having read since, confirms alice's payment: its write meets the record
    // open for carol. It stops, naming carol, and credits no one (Paykit spec 8.4).
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let mut other = w
        .join(&w.bob, "other", AppScopes::new().request().build().unwrap())
        .await;
    let (attempt, alice) = picked_alice(&w, &mut wallet, &mut shop).await;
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
        &[other.app_id()],
        "paykit.payment_proof",
        Vec::new(),
        body,
    );
    other.receive(None).await.unwrap();
    let carol = other
        .waiting_proofs()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.sender == w.carol_id())
        .unwrap();
    assert_eq!(carol.record, alice.record);
    other
        .pick_payer(
            &carol.record,
            &carol.sender,
            &carol.msg_id,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    other.receive(None).await.unwrap();
    assert_eq!(other.payee_activity().await.unwrap()[0].payer, w.carol_id());
    let refused = shop.confirm_payment(&alice.record).await.unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::OpenedForOther {
            payer: w.carol_id()
        }),
        "{refused:?}"
    );
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].payer, w.carol_id());
    assert_eq!(sales[0].status, PayeeStatus::ProofReceived);
}

/// `signer` sends bob's app `to` a copy of the proof of `attempt`, made to `shop`, naming
/// endpoint `on`. Returns its `msg_id`.
async fn copy_to(
    w: &World,
    shop: &Paykit,
    attempt: paykit_lib::AttemptId,
    signer: &pubky_dispatch_client::testing::TestSigner,
    on: &str,
    to: [u8; 16],
) -> String {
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
        &[to],
        "paykit.payment_proof",
        Vec::new(),
        body,
    )
}

#[tokio::test]
async fn test_waiting_proofs_record_another_own_app_opened_shows_who_paid() {
    // Bob's other app opens alice's record on its user's pick. The shop holds carol's copy
    // naming another endpoint, and alice's proof goes into her record: from the shared record
    // the shop shows that another sender paid, raises no pick notice, and refuses a pick of
    // carol.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let mut other = w
        .join(&w.bob, "other", AppScopes::new().request().build().unwrap())
        .await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    copy_to(
        &w,
        &shop,
        attempt,
        &w.alice,
        "btc-lightning-bolt12",
        other.app_id(),
    )
    .await;
    other.receive(None).await.unwrap();
    let alice = other.waiting_proofs().await.unwrap().remove(0);
    other
        .pick_payer(
            &alice.record,
            &alice.sender,
            &alice.msg_id,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    other.receive(None).await.unwrap();
    assert_eq!(other.payee_activity().await.unwrap().len(), 1);
    copy_to(&w, &shop, attempt, &w.carol, "btc-onchain", shop.app_id()).await;
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(waiting[0].sender, w.carol_id());
    assert_eq!(waiting[0].wait, ProofWait::PaidByOther);
    let carol = waiting[0].clone();
    assert!(shop.notices().await.unwrap().iter().all(|n| n.settlement
        != Some(SettlementSubject::PickNeeded {
            record: carol.record
        })));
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
}

#[tokio::test]
async fn test_waiting_proofs_credit_by_another_own_app_stands_for_good() {
    // The shop opens alice's record on its user's pick; bob's other app credits it. Carol's
    // copy naming another endpoint then shows that another sender paid, for good: even once
    // the method states that carol paid, her record never opens.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let mut other = w
        .join(&w.bob, "other", AppScopes::new().request().build().unwrap())
        .await;
    let (attempt, alice) = picked_alice(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    assert_eq!(shop.payee_activity().await.unwrap().len(), 1);
    other.receive(None).await.unwrap();
    assert!(other
        .confirm_payment(&alice.record)
        .await
        .unwrap()
        .is_some());
    copy_to(&w, &shop, attempt, &w.carol, "btc-onchain", shop.app_id()).await;
    shop.receive(None).await.unwrap();
    w.rail.state_payer(&attempt, w.carol_id());
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(
        waiting.iter().map(|p| p.wait.clone()).collect::<Vec<_>>(),
        vec![ProofWait::PaidByOther]
    );
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].payer, w.alice_id());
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

#[tokio::test]
async fn test_waiting_proofs_pass_stays_due_while_a_settlement_is_in_doubt() {
    // Alice is picked, and one receive runs while the method can't say which settlement her
    // proof names. The pass stays due: once the method answers, her record opens with the
    // picked proof, if the bounds keep it. Later replies of hers admitted in that receive
    // count with it in the spec's order, her picked proof her earliest (Paykit spec 8.1,
    // "Replies before their record"; 8.4): with 63 later nothing goes and the record opens;
    // with 64 later exactly the picked proof goes, counted in her drop mark, its pick ended.
    for later in [
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER - 1,
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER,
    ] {
        let w = World::new();
        w.rail.state_no_payer(true);
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (_, alice) = picked_alice(&w, &mut wallet, &mut shop).await;
        w.rail.settlement_not_now(true);
        shop.receive(None).await.unwrap();
        assert!(shop.payee_activity().await.unwrap().is_empty());
        w.rail.settlement_not_now(false);
        for n in 0..later {
            made_up_proof(&w, &shop, n);
        }
        shop.receive(None).await.unwrap();
        let sales = shop.payee_activity().await.unwrap();
        let marks = crate::common::mark_senders(&shop, "pd/").await;
        if later < paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
            assert!(
                sales
                    .iter()
                    .any(|s| s.record == alice.record && s.payer == w.alice_id()),
                "{later}: {sales:?}"
            );
            assert!(marks.is_empty(), "{later}");
        } else {
            assert!(sales.is_empty(), "{later}: {sales:?}");
            assert!(shop
                .waiting_proofs()
                .await
                .unwrap()
                .iter()
                .all(|p| p.msg_id != alice.msg_id));
            assert!(
                crate::stored::kept(&shop, "wp/").await.is_empty(),
                "{later}"
            );
            assert_eq!(marks, vec![w.alice_id()], "{later}");
        }
    }
}

#[tokio::test]
async fn test_waiting_proofs_answers_forgotten_when_a_receive_is_dropped() {
    // A receive dropped while the method checks a proof it judges keeps none of the method's
    // answers: asked afterwards, the method is read anew.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    paid(&w, &mut wallet, &mut shop).await;
    w.rail.pause_verify(true);
    let before = w.rail.proof_checks().len();
    {
        let mut receive = Box::pin(shop.receive(None));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        while w.rail.proof_checks().len() == before {
            if let std::task::Poll::Ready(ended) =
                std::future::Future::poll(receive.as_mut(), &mut cx)
            {
                panic!("the receive ended before it checked the proof: {ended:?}");
            }
            tokio::task::yield_now().await;
        }
    }
    w.rail.pause_verify(false);
    w.rail.settlement_not_now(true);
    let waiting = shop.waiting_proofs().await.unwrap();
    assert!(waiting.is_empty(), "{waiting:?}");
    w.rail.settlement_not_now(false);
    shop.receive(None).await.unwrap();
    assert_eq!(shop.waiting_proofs().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_waiting_proofs_unnamed_proof_judged_whatever_a_lookup_answers() {
    // Kept while the method can't say, alice's proof is one the method doesn't confirm.
    // Whichever settlement lookup fails as the shop places it, the proof opens no record
    // (Paykit spec 8.1, "Replies before their record"; 8.4).
    for after in 0..8 {
        let w = World::new();
        let _wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        w.rail.settlement_not_now(true);
        made_up_proof(&w, &shop, 0);
        shop.receive(None).await.unwrap();
        assert_eq!(unnamed(&shop).await, 1, "{after}");
        w.rail.settlement_not_now(false);
        w.rail.fail_settlement_lookup(after);
        for _ in 0..2 {
            shop.receive(None).await.unwrap();
        }
        assert!(shop.payee_activity().await.unwrap().is_empty(), "{after}");
    }
}

#[tokio::test]
async fn test_waiting_proofs_credit_read_with_a_proof_comes_first() {
    // Bob's other app opens alice's record on its user's pick and credits it. Carol's copy
    // naming another endpoint reaches the shop in the same read as that credit, and the
    // method states that carol paid: the judgement reads the credit first, so carol's proof
    // is paid by another and her record never opens (Paykit spec 8.4, "Who paid").
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let mut other = w
        .join(&w.bob, "other", AppScopes::new().request().build().unwrap())
        .await;
    let attempt = paid(&w, &mut wallet, &mut other).await;
    other.receive(None).await.unwrap();
    let alice = other.waiting_proofs().await.unwrap().remove(0);
    other
        .pick_payer(
            &alice.record,
            &alice.sender,
            &alice.msg_id,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    other.receive(None).await.unwrap();
    assert!(other
        .confirm_payment(&alice.record)
        .await
        .unwrap()
        .is_some());
    copy_to(&w, &other, attempt, &w.carol, "btc-onchain", shop.app_id()).await;
    w.rail.state_payer(&attempt, w.carol_id());
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].payer, w.alice_id());
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(
        waiting.iter().map(|p| p.wait.clone()).collect::<Vec<_>>(),
        vec![ProofWait::PaidByOther]
    );
}

#[tokio::test]
async fn test_waiting_proofs_unnamed_proof_counted_beside_a_kept_opening() {
    // Alice's opening batch is kept for the quota, so her proof is outside the bounds. With
    // 63 more of her proofs kept and one kept with no record yet while the method can't say,
    // she holds 64 in the bounds: nothing is dropped (Paykit spec 8.1, "Replies before their
    // record"; 8.4, "Opened once verified").
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, alice) = picked_alice(&w, &mut wallet, &mut shop).await;
    over_quota(&w, 1);
    assert!(shop.confirm_payment(&alice.record).await.is_err());
    for n in 0..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER - 1 {
        made_up_proof(&w, &shop, n);
    }
    over_quota(&w, 40);
    shop.receive(None).await.unwrap();
    assert_eq!(
        crate::stored::kept(&shop, "pr/").await.len(),
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER
    );
    w.rail.settlement_not_now(true);
    made_up_proof(&w, &shop, paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER);
    over_quota(&w, 40);
    shop.receive(None).await.unwrap();
    assert!(crate::stored::kept(&shop, "ob/").await.len() == 1);
    assert_eq!(unnamed(&shop).await, 1);
    assert!(crate::stored::kept(&shop, "pd/").await.is_empty());
    assert!(shop.payee_activity().await.unwrap().is_empty());
}

/// A transport whose requests to bob's Dispatch are answered, once armed, as an erased
/// account answers; every other request goes through the world's router.
struct ErasedBob {
    inner: std::sync::Arc<pubky_dispatch_client::testing::Router>,
    erased: std::sync::atomic::AtomicBool,
}

impl pubky_dispatch_client::transport::Transport for ErasedBob {
    fn send(
        &self,
        request: pubky_dispatch_client::transport::Request,
    ) -> pubky_dispatch_client::transport::BoxFuture<
        '_,
        Result<
            pubky_dispatch_client::transport::Response,
            pubky_dispatch_client::error::TransportError,
        >,
    > {
        if request.origin == crate::common::BOB_ORIGIN
            && self.erased.load(std::sync::atomic::Ordering::SeqCst)
        {
            return Box::pin(async {
                Ok(pubky_dispatch_client::transport::Response {
                    status: 404,
                    headers: Vec::new(),
                    body: br#"{"error":{"code":"not_found","message":"no such account"}}"#.to_vec(),
                })
            });
        }
        self.inner.send(request)
    }
}

/// A state in which a receive holds its own writes or meets a stop.
#[derive(Clone, Copy, Debug)]
enum Stop {
    RecoveryRequired,
    FloorWriteKept,
    CertificateExpired,
    AppRemoved,
    AccountGone,
}

/// How a receive answered, as the stop states compare it.
fn shape(read: &Result<paykit_sdk::ReceiveSummary, paykit_sdk::PaykitError>) -> String {
    match read {
        Ok(summary) => format!(
            "ok stopped={} gone={} refused={}",
            summary.report.stopped,
            summary.account_gone,
            summary.certificate_refused.is_some()
        ),
        Err(error) => format!(
            "err {:?} {:?}",
            error.code(),
            error.refusal().map(std::mem::discriminant)
        ),
    }
}

/// Bob's shop, alice's proof waiting there for a pick, enters `stop`; the user then picks
/// alice when `picked`, so the proof may open its record. Returns how each receive from then
/// on answered.
async fn receives_in(stop: Stop, picked: bool) -> Vec<String> {
    use pubky_dispatch_client::testing::Fault;
    use pubky_dispatch_core::http::ErrorCode;
    let w = World::new();
    w.rail.state_no_payer(true);
    let transport = std::sync::Arc::new(ErasedBob {
        inner: std::sync::Arc::clone(&w.router),
        erased: std::sync::atomic::AtomicBool::new(false),
    });
    // Paying as well, the shop keeps a block floor (Paykit wire 5.6).
    let scopes = AppScopes::new()
        .pay()
        .request()
        .manage_contacts()
        .build()
        .unwrap();
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w
        .join_through(
            &w.bob,
            "shop",
            scopes.clone(),
            paykit_sdk::PaykitConfig::default(),
            crate::common::store(),
            std::sync::Arc::clone(&transport)
                as std::sync::Arc<dyn pubky_dispatch_client::transport::Transport>,
        )
        .await;
    paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    let alice = shop.waiting_proofs().await.unwrap().remove(0);
    assert!(matches!(alice.wait, ProofWait::PayerToPick { .. }));
    let id = shop.app_id();
    let mut reads = 1;
    let mut renewal = None;
    match stop {
        Stop::RecoveryRequired => {
            let generation = shop.app().own_identity().generation();
            w.bob.dispatch().fail_next(Fault::Error {
                path: "/feed".into(),
                code: ErrorCode::RecoveryRequired,
                current: serde_json::json!({
                    "generation": generation,
                    "reason": "behind",
                    "permanent": false,
                }),
            });
            let _ = shop.receive(None).await;
            assert!(shop.app().recovery_required().is_some());
        }
        Stop::FloorWriteKept => {
            shop.app_mut().deny(&w.carol_id()).await.unwrap();
            unconfirmed_proof(&w, &shop, &w.carol, "blocked");
            shop.receive(None).await.unwrap();
            w.bob.dispatch().fail_next(Fault::LoseAnswer {
                path: "/ops".into(),
            });
            let kept = shop.unblock(&w.carol_id()).await.unwrap_err();
            assert!(kept.kept_batch().is_some(), "{kept}");
        }
        Stop::CertificateExpired => {
            // The Dispatch answers the next write that the certificate expired; its renewal
            // is in the feed.
            let old = shop.app().cert().clone();
            let renewed = crate::certificate::renew_for(&w, &w.bob, "shop", id, &scopes, 1_000);
            crate::certificate::list_for(&w.bob, id, &old, &renewed);
            renewal = Some(renewed.hash());
            w.bob.dispatch().fail_next(Fault::Error {
                path: "/ops".into(),
                code: ErrorCode::CertExpired,
                current: serde_json::Value::Null,
            });
        }
        Stop::AppRemoved => {
            let removed_at = pubky_dispatch_client::clock::Clock::now_ms(&*w.clock);
            w.bob
                .next_doc(|body| {
                    body.apps.retain(|a| a.app_id != id);
                    body.removed.push(pubky_dispatch_core::records::RemovedApp {
                        app_id: id,
                        distrust_from: removed_at,
                    });
                })
                .unwrap();
        }
        Stop::AccountGone => {
            transport
                .erased
                .store(true, std::sync::atomic::Ordering::SeqCst);
            w.homeserver
                .remove(w.bob_id(), pubky_dispatch_core::records::IDENTITY_PATH);
            reads = 5;
        }
    }
    if picked {
        shop.pick_payer(
            &alice.record,
            &alice.sender,
            &alice.msg_id,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    }
    let mut answers = Vec::new();
    for _ in 0..reads {
        answers.push(shape(&shop.receive(None).await));
        if matches!(stop, Stop::AccountGone) {
            w.clock.advance_ms(6 * HOUR_MS);
        }
    }
    // The read ran: it took the renewal.
    if let Some(renewal) = renewal {
        assert_eq!(shop.app().cert().hash(), renewal);
    }
    answers
}

#[tokio::test]
async fn test_waiting_proofs_picked_proof_leaves_every_stop_to_the_read() {
    // In each state where a receive holds its own writes or meets a stop, a proof that may
    // open its record changes nothing of how the receive answers: no proof opens before the
    // read, so the read runs and answers as it does with no proof to open.
    for stop in [
        Stop::RecoveryRequired,
        Stop::FloorWriteKept,
        Stop::CertificateExpired,
        Stop::AppRemoved,
        Stop::AccountGone,
    ] {
        let with_pick = receives_in(stop, true).await;
        let without = receives_in(stop, false).await;
        assert_eq!(with_pick, without, "{stop:?}");
    }
}

#[tokio::test]
async fn test_waiting_proofs_picked_proof_opens_only_after_a_read() {
    // The user picks alice's proof. A receive whose read fails opens nothing: a proof opens
    // only in the pass after a read, under the lists that read leaves. The next receive
    // opens it (Paykit spec 8.4, "Opened once verified").
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, alice) = picked_alice(&w, &mut wallet, &mut shop).await;
    assert!(shop.payee_activity().await.unwrap().is_empty());
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/feed".into(),
            after: 0,
        });
    assert!(shop.receive(None).await.is_err());
    assert!(shop.payee_activity().await.unwrap().is_empty());
    assert_eq!(crate::stored::kept(&shop, "wp/").await.len(), 1);
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].record, alice.record);
}

/// Alice's proof at the shop and carol's copy at bob's other app, one record. The shop's
/// user picks alice; the other app's user picks carol, and that app opens the record for
/// her, crediting it when `credited`. Returns alice's proof at the shop.
async fn opened_for_carol_elsewhere(
    w: &World,
    shop: &mut Paykit,
    credited: bool,
) -> paykit_sdk::WaitingProof {
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut other = w
        .join(&w.bob, "other", AppScopes::new().request().build().unwrap())
        .await;
    let (attempt, alice) = picked_alice(w, &mut wallet, shop).await;
    copy_to(
        w,
        shop,
        attempt,
        &w.carol,
        "btc-lightning-bolt12",
        other.app_id(),
    )
    .await;
    other.receive(None).await.unwrap();
    let carol = other
        .waiting_proofs()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.sender == w.carol_id())
        .unwrap();
    assert_eq!(carol.record, alice.record);
    other
        .pick_payer(
            &carol.record,
            &carol.sender,
            &carol.msg_id,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    other.receive(None).await.unwrap();
    if credited {
        assert!(other
            .confirm_payment(&carol.record)
            .await
            .unwrap()
            .is_some());
    }
    assert_eq!(other.payee_activity().await.unwrap()[0].payer, w.carol_id());
    alice
}

#[tokio::test]
async fn test_waiting_proofs_confirm_stops_on_a_record_credited_for_another_sender() {
    // The shop, not having read since, confirms alice's payment while the record is open and
    // credited for carol: it stops at once, naming carol, and returns no credit of hers.
    let w = World::new();
    let mut shop = w.shop().await;
    let alice = opened_for_carol_elsewhere(&w, &mut shop, true).await;
    let refused = shop.confirm_payment(&alice.record).await.unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::OpenedForOther {
            payer: w.carol_id()
        }),
        "{refused:?}"
    );
}

#[tokio::test]
async fn test_waiting_proofs_confirm_checks_nothing_of_a_record_opened_for_another_sender() {
    // As above, the record open but not credited: the confirmation checks alice's proof to
    // open the record, as the pass judging it and as the credit's check, and nothing of
    // carol's record once it finds it.
    let w = World::new();
    let mut shop = w.shop().await;
    let alice = opened_for_carol_elsewhere(&w, &mut shop, false).await;
    let before = w.rail.proof_checks().len();
    let refused = shop.confirm_payment(&alice.record).await.unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::OpenedForOther {
            payer: w.carol_id()
        }),
        "{refused:?}"
    );
    assert_eq!(w.rail.proof_checks().len(), before + 2);
}

#[tokio::test]
async fn test_waiting_proofs_kept_opening_keeps_its_pick_over_a_credit_elsewhere() {
    // The shop holds alice's proof and carol's copy on another endpoint, and its user picks
    // carol; the batch that opens carol's record is kept. Bob's other app then opens and
    // credits alice's record. The kept batch decides first: the pick stays, and the host is
    // told of no ended pick while the batch may still land.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let mut other = w
        .join(&w.bob, "other", AppScopes::new().request().build().unwrap())
        .await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    copy_on_endpoint(&w, &shop, attempt, &w.carol, "btc-onchain").await;
    copy_to(
        &w,
        &shop,
        attempt,
        &w.alice,
        "btc-lightning-bolt12",
        other.app_id(),
    )
    .await;
    shop.receive(None).await.unwrap();
    let carol = shop
        .waiting_proofs()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.sender == w.carol_id())
        .unwrap();
    shop.pick_payer(
        &carol.record,
        &carol.sender,
        &carol.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    over_quota(&w, 1);
    assert!(shop.confirm_payment(&carol.record).await.is_err());
    assert_eq!(crate::stored::kept(&shop, "ob/").await.len(), 1);
    other.receive(None).await.unwrap();
    let alice = other.waiting_proofs().await.unwrap().remove(0);
    other
        .pick_payer(
            &alice.record,
            &alice.sender,
            &alice.msg_id,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    other.receive(None).await.unwrap();
    assert!(other
        .confirm_payment(&alice.record)
        .await
        .unwrap()
        .is_some());
    over_quota(&w, 20);
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    let carol_now = waiting.iter().find(|p| p.sender == w.carol_id()).unwrap();
    assert_eq!(carol_now.wait, ProofWait::OpeningPending, "{waiting:?}");
    assert_eq!(crate::stored::kept(&shop, "wp/").await.len(), 1);
    assert!(shop
        .notices()
        .await
        .unwrap()
        .iter()
        .all(|n| n.kind != NoticeKind::PayerPickEnded));
}

#[tokio::test]
async fn test_waiting_proofs_unmarked_credit_stands_for_good() {
    // Alice's record opens with a credit the user confirmed without a mark. Carol's copy on
    // another endpoint shows that another sender paid, for good: even once the method states
    // that carol paid, her record never opens.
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
    let alice = shop
        .waiting_proofs()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.sender == w.alice_id())
        .unwrap();
    shop.pick_payer(
        &alice.record,
        &alice.sender,
        &alice.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::TooLarge,
            current: serde_json::Value::Null,
        });
    let details =
        paykit_sdk::ReceiptDetails::new().with_unmarked_credit_confirmed(UserConfirmed::new());
    assert!(shop
        .confirm_payment_with(&alice.record, details)
        .await
        .unwrap()
        .is_some());
    w.rail.state_payer(&attempt, w.carol_id());
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(
        waiting.iter().map(|p| p.wait.clone()).collect::<Vec<_>>(),
        vec![ProofWait::PaidByOther]
    );
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].payer, w.alice_id());
}

/// Bob's contacts shop with its copy of the lists marked behind them (`lf`), as a receive
/// that stopped early or a deny list gap leaves it, and alice's proof sent to it, the method
/// naming no payer.
async fn proof_over_a_copy_behind(w: &World) -> Paykit {
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(w).await;
    shop.app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: b"lf".to_vec(),
                value: serde_json::to_vec(&serde_json::json!({ "v": 4, "d": true })).unwrap(),
            }],
        )
        .await
        .unwrap();
    paid(w, &mut wallet, &mut shop).await;
    shop
}

#[tokio::test]
async fn test_waiting_proofs_copy_behind_the_lists_read_once_before_judging() {
    // The lists read once, the copy is no longer behind, and alice's proof waits for a pick.
    let w = World::new();
    let mut shop = proof_over_a_copy_behind(&w).await;
    shop.receive(None).await.unwrap();
    assert!(crate::stored::kept(&shop, "lf").await.is_empty());
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert!(
        matches!(waiting[0].wait, ProofWait::PayerToPick { .. }),
        "{waiting:?}"
    );
}

#[tokio::test]
async fn test_waiting_proofs_copy_behind_unreadable_lists_holds_the_proof() {
    // The receive's read of the lists fails: the copy stays behind, no second read is made
    // in it, and alice's proof is held, kept and never opened, until a read succeeds.
    let w = World::new();
    let mut shop = proof_over_a_copy_behind(&w).await;
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/allow".into(),
            code: pubky_dispatch_core::http::ErrorCode::Unavailable,
            current: serde_json::Value::Null,
        });
    let _ = shop.receive(None).await;
    assert_eq!(crate::stored::kept(&shop, "lf").await.len(), 1);
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(waiting[0].wait, ProofWait::SenderHeld, "{waiting:?}");
    assert!(shop.payee_activity().await.unwrap().is_empty());
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    shop.receive(None).await.unwrap();
    assert!(matches!(
        shop.waiting_proofs().await.unwrap()[0].wait,
        ProofWait::PayerToPick { .. }
    ));
}

#[tokio::test]
async fn test_waiting_proofs_no_pass_under_a_recovery_notice() {
    // A recovery notice that stays is kept. Each later receive returns the client's report
    // before its upkeep, so no pass over the waiting proofs runs under the notice: the
    // method is asked nothing, though it would now state alice paid, and nothing opens,
    // even once the user picks alice.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    let alice = shop.waiting_proofs().await.unwrap().remove(0);
    let generation = shop.app().own_identity().generation();
    // The Dispatch answers each read with the notice.
    let notice = || {
        w.bob
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/feed".into(),
                code: pubky_dispatch_core::http::ErrorCode::RecoveryRequired,
                current: serde_json::json!({
                    "generation": generation,
                    "reason": "behind",
                    "permanent": true,
                }),
            })
    };
    notice();
    let _ = shop.receive(None).await;
    assert!(shop.app().recovery_required().is_some());
    w.rail.state_no_payer(false);
    let checks = w.rail.proof_checks().len();
    notice();
    let _ = shop.receive(None).await;
    assert!(shop.app().recovery_required().is_some());
    assert_eq!(w.rail.proof_checks().len(), checks);
    assert!(shop.payee_activity().await.unwrap().is_empty());
    shop.pick_payer(
        &alice.record,
        &alice.sender,
        &alice.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    notice();
    let _ = shop.receive(None).await;
    assert!(shop.app().recovery_required().is_some());
    assert!(shop.payee_activity().await.unwrap().is_empty());
}

/// Bob's contacts shop with alice's proof waiting, the method naming no payer, picked by
/// the user when `picked`; then another own app of bob's blocks alice, its host reads the
/// lists through the client, which owes the shop the change, and the shop's next receive
/// stops before the client tells it (its `/allow` read can't be reached).
async fn proof_then_a_stopped_receive(w: &World, picked: bool) -> Paykit {
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(w).await;
    if picked {
        picked_alice(w, &mut wallet, &mut shop).await;
    } else {
        paid(w, &mut wallet, &mut shop).await;
        shop.receive(None).await.unwrap();
    }
    let mut blocker = w
        .join(
            &w.bob,
            "blocker",
            AppScopes::new()
                .request()
                .manage_contacts()
                .build()
                .unwrap(),
        )
        .await;
    blocker.block(&w.alice_id()).await.unwrap();
    shop.app_mut().allow_list().await.unwrap();
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/allow".into(),
            after: 0,
        });
    let stopped = shop.receive(None).await;
    assert!(stopped.as_ref().map_or(true, |r| r.report.stopped));
    shop
}

#[tokio::test]
async fn test_waiting_proofs_picked_proof_held_after_a_read_that_stops() {
    // Alice's proof is picked, and another own app blocks her before the shop's next receive.
    // No proof opens before the read: the read that then stops marks the copy of the lists
    // behind, so the pass after it holds her proof, and no record opens for a sender the
    // client already shows blocked (Paykit spec 8.4, "Opened once verified").
    let w = World::new();
    let mut shop = proof_then_a_stopped_receive(&w, true).await;
    assert!(shop.payee_activity().await.unwrap().is_empty());
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(waiting[0].wait, ProofWait::SenderHeld, "{waiting:?}");
}

#[tokio::test]
async fn test_waiting_proofs_proof_held_after_a_read_that_stops() {
    // Alice's proof, not picked, waits. The client already
    // shows her blocked, and the read that would tell the shop stops: the stopped read
    // leaves the copy marked behind itself, so her proof is held, not dropped, and a pick
    // made now opens nothing. The next receive reads the lists once, and she stays held, as
    // blocked (Paykit spec 8.4, "Opened once verified"; Paykit wire 4.1). No test writes
    // the mark: the receive that stopped does.
    let w = World::new();
    let mut shop = proof_then_a_stopped_receive(&w, false).await;
    assert!(shop.payee_activity().await.unwrap().is_empty());
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(waiting[0].wait, ProofWait::SenderHeld, "{waiting:?}");
    let alice = waiting[0].clone();
    let _ = shop
        .pick_payer(
            &alice.record,
            &alice.sender,
            &alice.msg_id,
            UserConfirmed::new(),
        )
        .await;
    let confirmed = shop.confirm_payment(&alice.record).await;
    assert!(!matches!(confirmed, Ok(Some(_))), "{confirmed:?}");
    assert!(shop.payee_activity().await.unwrap().is_empty());
    shop.receive(None).await.unwrap();
    assert!(crate::stored::kept(&shop, "lf").await.is_empty());
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(waiting[0].wait, ProofWait::SenderHeld, "{waiting:?}");
    assert!(shop.payee_activity().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_waiting_proofs_picked_proof_waits_for_an_unfinished_listing_that_tells_a_block() {
    // The user picks alice. Another own app then blocks her, and the host reads the lists
    // through the client, which owes the shop the change. The shop's next read finishes no
    // listing (a `missed` item leaves one owed), so the client tells it nothing and the read
    // doesn't stop. No proof opens before the read, and the pass after it opens none on a
    // copy of the lists the client hasn't told: alice's proof stays kept, and once the
    // listing finishes she shows blocked, her proof held and no record opened (Paykit spec
    // 8.4, "Opened once verified").
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(&w).await;
    picked_alice(&w, &mut wallet, &mut shop).await;
    let earlier = w.bob.dispatch().tip_seq();
    let now = pubky_dispatch_client::clock::Clock::now_ms(&*w.clock);
    w.bob.dispatch().push_missed(1, now - 1_000, now);
    let mut blocker = w
        .join(
            &w.bob,
            "blocker",
            AppScopes::new()
                .request()
                .manage_contacts()
                .build()
                .unwrap(),
        )
        .await;
    blocker.block(&w.alice_id()).await.unwrap();
    shop.app_mut().allow_list().await.unwrap();
    crate::common::delay_listing_pages(&w.bob, earlier);
    let unfinished = shop.receive(None).await.unwrap();
    assert!(!unfinished.report.stopped);
    assert!(shop.app().listing_owed().await.unwrap());
    assert_eq!(crate::stored::kept(&shop, "pr/").await.len(), 1);
    crate::common::finish_listing(&mut shop).await;
    shop.receive(None).await.unwrap();
    assert!(shop.payee_activity().await.unwrap().is_empty());
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(waiting[0].wait, ProofWait::SenderHeld, "{waiting:?}");
}

/// Bob's shop with alice's proof picked, whose opening write in the pass after the next
/// read meets the fault `fault` gives for the shop at the Dispatch.
async fn opening_write_meets(
    w: &World,
    fault: impl FnOnce(&Paykit) -> pubky_dispatch_client::testing::Fault,
) -> Paykit {
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    picked_alice(w, &mut wallet, &mut shop).await;
    w.bob.dispatch().fail_next(fault(&shop));
    shop
}

#[tokio::test]
async fn test_waiting_proofs_recovery_answer_at_the_read_opens_nothing() {
    // The Dispatch would answer alice's picked proof's opening write `409
    // recovery_required`, and the read too, before any recovery notice is installed. The read
    // runs first and installs the notice, and no proof opens under it: alice's proof stays
    // kept, neither dropped nor marked (Dispatch spec 12.4).
    let w = World::new();
    let recovery = |path: &str, shop: &Paykit| pubky_dispatch_client::testing::Fault::Error {
        path: path.into(),
        code: pubky_dispatch_core::http::ErrorCode::RecoveryRequired,
        current: serde_json::json!({
            "generation": shop.app().own_identity().generation(),
            "reason": "behind",
            "permanent": false,
        }),
    };
    let mut shop = opening_write_meets(&w, |shop| recovery("/ops", shop)).await;
    w.bob.dispatch().fail_next(recovery("/feed", &shop));
    assert!(shop.app().recovery_required().is_none());
    // The receive answers as its read does: stopped at the notice, not with the opening's
    // error.
    let read = shop.receive(None).await.unwrap();
    assert!(read.report.stopped);
    assert!(shop.app().recovery_required().is_some());
    assert_eq!(crate::stored::kept(&shop, "pr/").await.len(), 1);
    assert!(crate::stored::kept(&shop, "pd/").await.is_empty());
}

#[tokio::test]
async fn test_waiting_proofs_unreachable_dispatch_at_an_opening_leaves_the_read_to_run() {
    // The opening write of alice's picked proof, in the pass after the read, doesn't reach
    // the Dispatch: the read ran, the receive answers the Dispatch's failure, and her proof
    // is neither dropped nor marked; the next receive opens her record.
    let w = World::new();
    let mut shop =
        opening_write_meets(&w, |_| pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/ops".into(),
            after: 0,
        })
        .await;
    assert!(shop.receive(None).await.is_err());
    assert!(crate::stored::kept(&shop, "pd/").await.is_empty());
    shop.receive(None).await.unwrap();
    assert_eq!(shop.payee_activity().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_waiting_proofs_unavailable_dispatch_at_an_opening_leaves_the_read_to_run() {
    // The opening write of alice's picked proof, in the pass after the read, is answered
    // `503`: the read ran, the receive answers the Dispatch's failure, and her proof is
    // neither dropped nor marked; the next receive opens her record.
    let w = World::new();
    let mut shop = opening_write_meets(&w, |_| pubky_dispatch_client::testing::Fault::Error {
        path: "/ops".into(),
        code: pubky_dispatch_core::http::ErrorCode::Unavailable,
        current: serde_json::Value::Null,
    })
    .await;
    assert!(shop.receive(None).await.is_err());
    assert!(crate::stored::kept(&shop, "pd/").await.is_empty());
    shop.receive(None).await.unwrap();
    assert_eq!(shop.payee_activity().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_waiting_proofs_confirm_keeps_its_first_payer_over_a_conflict() {
    // Alice's proof and carol's copy name one endpoint, so one record. The user picks carol,
    // and the method states alice for one answer. The confirmation opens the record for
    // alice; its write meets a `409` while the record is still absent. Asked again, the
    // method no longer states alice, and carol's pick would select her: the confirmation
    // credits no one rather than switch to carol (Paykit spec 8.4, "Who paid").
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
    let carol = shop
        .waiting_proofs()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.sender == w.carol_id())
        .unwrap();
    shop.pick_payer(
        &carol.record,
        &carol.sender,
        &carol.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    w.rail.state_payer_once(&attempt, w.alice_id());
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::Conflict,
            current: serde_json::Value::Null,
        });
    let _ = shop.confirm_payment(&carol.record).await;
    assert!(shop
        .payee_activity()
        .await
        .unwrap()
        .iter()
        .all(|record| record.payer != w.carol_id()));
}

#[tokio::test]
async fn test_waiting_proofs_lists_told_holds_an_opening() {
    // Another own app blocks alice after the shop picked her, and the client tells the shop
    // the deny change (`lt`), which no read has taken yet. Alice's proof opens nothing on the
    // copy of the lists the change overtook: the lists are read first, and she is held.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(&w).await;
    let (_, alice) = picked_alice(&w, &mut wallet, &mut shop).await;
    shop.app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: b"lt".to_vec(),
                value: serde_json::to_vec(&serde_json::json!({ "v": 4, "d": 1u64 })).unwrap(),
            }],
        )
        .await
        .unwrap();
    let mut blocker = w
        .join(
            &w.bob,
            "blocker",
            AppScopes::new()
                .request()
                .manage_contacts()
                .build()
                .unwrap(),
        )
        .await;
    blocker.block(&w.alice_id()).await.unwrap();
    assert_eq!(
        shop.confirm_payment(&alice.record).await.ok().flatten(),
        None
    );
    assert!(shop.payee_activity().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_waiting_proofs_credit_read_between_the_passes_ends_the_pick() {
    // Carol's copy of alice's payment waits for a pick on another endpoint than alice's
    // proof, judged by the shop's last pass. Another own app credits alice; the read that
    // brings that credit forgets any standing kept before it, so the pass after it judges
    // carol's proof on the credit: paid by another, its pick notice gone, never opened
    // (Paykit spec 8.4, "Who paid").
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let mut other = w
        .join(&w.bob, "other", AppScopes::new().request().build().unwrap())
        .await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    copy_on_endpoint(&w, &shop, attempt, &w.carol, "btc-onchain").await;
    shop.receive(None).await.unwrap();
    let carol_record = shop
        .waiting_proofs()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.sender == w.carol_id())
        .unwrap()
        .record;
    let asked = |notices: &[paykit_sdk::Notice]| {
        notices.iter().any(|n| {
            n.settlement
                == Some(SettlementSubject::PickNeeded {
                    record: carol_record,
                })
        })
    };
    assert!(asked(&shop.notices().await.unwrap()));
    other.receive(None).await.unwrap();
    let alice = other
        .waiting_proofs()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.sender == w.alice_id())
        .unwrap();
    other
        .pick_payer(
            &alice.record,
            &alice.sender,
            &alice.msg_id,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    other.confirm_payment(&alice.record).await.unwrap();
    shop.receive(None).await.unwrap();
    assert!(!asked(&shop.notices().await.unwrap()));
    let carol = shop
        .waiting_proofs()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.sender == w.carol_id())
        .unwrap();
    assert_eq!(carol.wait, ProofWait::PaidByOther);
    assert!(shop
        .payee_activity()
        .await
        .unwrap()
        .iter()
        .all(|record| record.payer != w.carol_id()));
}

#[tokio::test]
async fn test_waiting_proofs_receipt_that_does_not_verify_credits_no_one() {
    use paykit_lib::bodies::PaymentReceipt;
    use paykit_lib::collections::Collection;
    use paykit_lib::derive::natural_key;
    use paykit_lib::periods::{AnchoredRule, PeriodRef, Recurrence, Unit};
    use paykit_lib::records::{ActivityRecord, ActivitySide, StoredMessage};
    use pubky_dispatch_client::app::{Collection as DispatchCollection, RecordTarget};
    use pubky_dispatch_client::testing::START_MS;

    // Alice pays a Billing Period; the shop's record of it then holds a proof and a receipt
    // that agree with each other on a Billing Period end the signed request doesn't have:
    // the receipt binds but doesn't verify (Paykit spec 6, "Verified receipts"). Carol sends
    // a copy of the same payment's proof: that record credits no one, so her proof waits for
    // a pick like any, not paid by another.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let recurrence = Recurrence::new(
        AnchoredRule::new(START_MS, 1, Unit::Month).unwrap(),
        START_MS,
        None,
    )
    .unwrap();
    let period = PeriodRef::from(recurrence.periods(1).unwrap()[0]);
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", START_MS).with_recurrence(recurrence),
    )
    .await;
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&request).await.unwrap();
    let outcome = wallet
        .pay_period(&request, &period, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let PayOutcome::Paid { attempt_id, .. } = outcome else {
        panic!("{outcome:?}")
    };
    shop.receive(None).await.unwrap();
    let natural =
        natural_key::period_record(&w.bob_id(), &request.request_hash, period.start_secs());
    let target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PayeeActivity.name(),
            Collection::PayeeActivity.fixed_policy(),
        ),
        &natural,
    );
    let key = shop.app().record_key(&target).unwrap();
    let bytes = shop
        .app()
        .shared_record(&key)
        .await
        .unwrap()
        .unwrap()
        .content
        .value()
        .unwrap()
        .to_vec();
    let mut activity = ActivityRecord::read(&bytes, &w.bob_id(), ActivitySide::Payee).unwrap();
    let paykit_lib::Body::PaymentProof(mut proof_body) =
        activity.proof.as_ref().unwrap().body().clone()
    else {
        panic!("expected a proof");
    };
    let bad_period = PeriodRef {
        starts_at: period.starts_at,
        ends_at: period.ends_at + 1_000,
    };
    proof_body.billing_period = Some(bad_period);
    let proof_refs = vec![request.request_hash];
    let bad_proof = StoredMessage::new(
        w.alice_id(),
        wallet.app().cert().signed(),
        w.sign_as(
            &w.alice,
            "wallet",
            &w.bob,
            "paykit.payment_proof",
            proof_refs.clone(),
            proof_body.to_body(proof_refs.len()).unwrap(),
        ),
        Some(pubky_dispatch_client::clock::Clock::now_ms(&*w.clock)),
        &w.bob_id(),
    )
    .unwrap();
    let refs = vec![bad_proof.hash(), request.request_hash];
    let receipt = PaymentReceipt {
        attempt_id: proof_body.attempt_id,
        billing_period: Some(bad_period),
        metadata: None,
        payment_reference: None,
    };
    activity.proof = Some(bad_proof);
    activity.receipt = Some(
        StoredMessage::new(
            w.bob_id(),
            shop.app().cert().signed(),
            w.sign_as(
                &w.bob,
                "shop",
                &w.alice,
                "paykit.payment_receipt",
                refs.clone(),
                receipt.to_body(refs.len()).unwrap(),
            ),
            None,
            &w.alice_id(),
        )
        .unwrap(),
    );
    shop.app_mut()
        .put_record(&target, &activity.to_json().unwrap(), Vec::new())
        .await
        .unwrap();
    // Carol's copy names the endpoint and amount alice paid, with no request.
    let Some(paykit_sdk::rail::RailOutcome::Paid(payment)) =
        paykit_sdk::rail::Rail::payment(&*w.rail, attempt_id)
            .await
            .unwrap()
    else {
        panic!("not paid")
    };
    let copy = paykit_lib::bodies::PaymentProof {
        attempt_id,
        billing_period: None,
        payment_endpoint_identifier: endpoint("btc-lightning-bolt11"),
        payment_app_id: shop.app_id(),
        list_version: None,
        amount: Some(btc("1")),
        allowance_id: None,
        label: None,
        payment_reference: None,
        proof: payment.proof,
    };
    w.inject(
        &w.carol,
        "wallet",
        &w.bob,
        &[shop.app_id()],
        "paykit.payment_proof",
        Vec::new(),
        copy.to_body(0).unwrap(),
    );
    shop.receive(None).await.unwrap();
    let carol = shop
        .waiting_proofs()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.sender == w.carol_id())
        .unwrap();
    assert!(
        matches!(carol.wait, ProofWait::PayerToPick { .. }),
        "{:?}",
        carol.wait
    );
}

#[tokio::test]
async fn test_waiting_proofs_restored_pool_opens_a_confirmed_proof_before_the_trim() {
    // Alice's batch is kept with 65 of her proofs waiting, her picked one outside the bounds
    // while the batch stands. A backup taken then is restored where no batch is kept, and
    // the method now states that she paid: her earliest proof can open, so the restore's
    // first receive opens her record with it before the pool is brought back within its
    // bounds, and nothing of hers that could open is dropped (Paykit spec 8.1, "Replies
    // before their record"; 8.4, "Opened once verified").
    let w = World::new();
    let mut shop = w.shop().await;
    let mut other = w
        .join(&w.bob, "other", AppScopes::new().request().build().unwrap())
        .await;
    let (attempt, alice) = opening_kept_beside_64(&w, &mut shop).await;
    drain_ops_faults(&w, &mut other).await;
    let backup = shop.backup().await.unwrap();
    drop(shop);
    w.rail.state_payer(&attempt, w.alice_id());
    let mut restored = Paykit::restore(
        w.env(&w.bob, crate::common::store()),
        paykit_sdk::PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    opened_before_the_trim(&w, &mut restored, &alice).await;
}

/// Alice's record opened with her earliest proof, the 64 later ones still waiting and no
/// drop mark of hers: nothing that could open was dropped for room.
async fn opened_before_the_trim(w: &World, shop: &mut Paykit, alice: &paykit_sdk::WaitingProof) {
    let sales = shop.payee_activity().await.unwrap();
    assert!(
        sales
            .iter()
            .any(|a| a.record == alice.record && a.payer == w.alice_id()),
        "{sales:?}"
    );
    assert_eq!(
        waiting_from(shop, w.alice_id()).await,
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER
    );
    assert!(!crate::common::mark_senders(shop, "pd/")
        .await
        .contains(&w.alice_id()));
}

#[tokio::test]
async fn test_waiting_proofs_dropped_opening_batch_opens_its_proof_before_the_trim() {
    // Alice's picked proof is outside the bounds while the batch that opens her record with
    // it is kept, and 64 more of hers wait. The method still confirms her payment. The
    // receive's read sends the batch again and the service refuses it for good: her proof
    // counts again, and as it can still open, the same receive opens her record with it
    // before the pool is brought back within its bounds (Paykit spec 8.1, "Kept batch").
    let w = World::new();
    let mut shop = w.shop().await;
    let mut other = w
        .join(&w.bob, "other", AppScopes::new().request().build().unwrap())
        .await;
    let (_, alice) = opening_kept_beside_64(&w, &mut shop).await;
    drain_ops_faults(&w, &mut other).await;
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
            current: serde_json::Value::Null,
        });
    shop.receive(None).await.unwrap();
    assert!(crate::stored::kept(&shop, "ob/").await.is_empty());
    opened_before_the_trim(&w, &mut shop, &alice).await;
    assert!(crate::stored::kept(&shop, "wp/").await.is_empty());
}

#[tokio::test]
async fn test_waiting_proofs_picked_proof_trimmed_while_the_payer_side_waits_ends_its_pick() {
    // Alice's picked proof counts again once her batch is refused and the method no longer
    // confirms her payment, 65 of hers, in a receive where the shop's renewed certificate
    // leaves its payer side waiting for its keys, so no pass over the waiting proofs runs
    // after the read. The trim brings her back to 64 with her earliest, the picked proof, and
    // the pick goes with it (Paykit spec 8.1, "Replies before their record"; 8.4).
    let w = World::new();
    let mut shop = w.shop().await;
    let alice = opening_dropped_beside_64(&w, &mut shop).await;
    assert_eq!(crate::stored::kept(&shop, "wp/").await.len(), 1);
    let old = shop.app().cert().clone();
    let scopes = AppScopes::new().pay().request().build().unwrap();
    let renewed = crate::certificate::renew_for(&w, &w.bob, "shop", shop.app_id(), &scopes, 1_000);
    crate::certificate::list_for(&w.bob, shop.app_id(), &old, &renewed);
    shop.receive(None).await.unwrap();
    assert_eq!(
        crate::stored::kept(&shop, "pr/").await.len(),
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER
    );
    assert!(crate::common::mark_senders(&shop, "pd/")
        .await
        .contains(&w.alice_id()));
    assert!(crate::stored::kept(&shop, "wp/").await.is_empty());
    assert!(shop
        .app()
        .shared_record(&alice.record)
        .await
        .unwrap()
        .is_none());
}

/// Alice's record is credited; then, with the method naming no payer, her copy of the proof
/// and carol's on another endpoint arrive in one receive, carol's first when `carol_first`.
/// Returns the shop and the record both copies wait for.
async fn alice_and_carol_on_a_second_endpoint(w: &World, carol_first: bool) -> (Paykit, [u8; 32]) {
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let attempt = paid(w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    let first = shop.payee_activity().await.unwrap()[0].record;
    assert!(shop.confirm_payment(&first).await.unwrap().is_some());
    w.rail.state_no_payer(true);
    let order = if carol_first {
        [&w.carol, &w.alice]
    } else {
        [&w.alice, &w.carol]
    };
    for signer in order {
        copy_on_endpoint(w, &shop, attempt, signer, "btc-onchain").await;
    }
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    let of = |sender: [u8; 32]| {
        waiting
            .iter()
            .find(|p| p.sender == sender)
            .unwrap_or_else(|| panic!("{waiting:?}"))
            .clone()
    };
    let (alice, carol) = (of(w.alice_id()), of(w.carol_id()));
    assert_eq!(alice.record, carol.record);
    assert!(
        matches!(alice.wait, ProofWait::PayerToPick { .. }),
        "{waiting:?}"
    );
    assert_eq!(carol.wait, ProofWait::PaidByOther, "{waiting:?}");
    (shop, alice.record)
}

/// The notices telling the host that `record` waits for a pick.
async fn pick_notices(shop: &mut Paykit, record: [u8; 32]) -> usize {
    shop.notices()
        .await
        .unwrap()
        .iter()
        .filter(|n| {
            n.kind == NoticeKind::PayerToPick
                && n.settlement == Some(SettlementSubject::PickNeeded { record })
        })
        .count()
}

#[tokio::test]
async fn test_waiting_proofs_pick_notice_stands_while_any_proof_of_the_record_asks() {
    // Alice's copy may still be picked and carol's is paid by another, both for one record:
    // the record's notice is decided once both are judged, so it stands whichever arrived
    // first, and an empty receive leaves it (Paykit spec 8.4, "Who paid").
    for carol_first in [false, true] {
        let w = World::new();
        let (mut shop, record) = alice_and_carol_on_a_second_endpoint(&w, carol_first).await;
        assert_eq!(pick_notices(&mut shop, record).await, 1, "{carol_first}");
        shop.receive(None).await.unwrap();
        assert_eq!(pick_notices(&mut shop, record).await, 1, "{carol_first}");
    }
}

#[tokio::test]
async fn test_waiting_proofs_retained_credit_without_its_record_stays_paid_by_other() {
    for on in ["btc-onchain", "btc-lightning-bolt12"] {
        Box::pin(retained_credit_without_its_record(on)).await;
    }
}

/// Bob's shop credited alice's payment without a request and retained the receipt, was
/// then restored in place from a backup taken before the payment, and a provider loss left
/// her record absent from bob's Dispatch: only the retained receipt holds the credit (Paykit
/// spec 6, "Verified receipts").
struct RetainedOnly {
    shop: Paykit,
    /// Alice's record, the one the retained receipt names.
    record: [u8; 32],
    attempt: paykit_lib::AttemptId,
    /// Bob's Dispatch after the loss.
    next: std::sync::Arc<pubky_dispatch_client::testing::ScriptedDispatch>,
    carol_wallet: Paykit,
    _wallet: Paykit,
}

/// [`RetainedOnly`], the method stating no payer. Alice's credit is marked unless the user
/// confirmed it without a mark (`marked` false), as in [`request_credit`].
async fn retained_only(w: &World, marked: bool) -> RetainedOnly {
    use pubky_dispatch_client::testing::ScriptedDispatch;
    use pubky_dispatch_core::records::Inbox;
    use std::sync::Arc;

    let mut wallet = w.wallet("wallet").await;
    let carol_wallet = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let shop_store = crate::common::store();
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            AppScopes::new().request().build().unwrap(),
            Default::default(),
            Arc::clone(&shop_store),
        )
        .await;
    let before_payment = shop.backup().await.unwrap();
    let attempt = paid(w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    let first = shop.payee_activity().await.unwrap()[0].record;
    let mut details = paykit_sdk::ReceiptDetails::new();
    if !marked {
        w.bob
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::TooLarge,
                current: serde_json::Value::Null,
            });
        details = details.with_unmarked_credit_confirmed(UserConfirmed::new());
    }
    assert!(shop
        .confirm_payment_with(&first, details)
        .await
        .unwrap()
        .is_some());
    assert_eq!(shop.retained_payee_receipts().await.unwrap().len(), 1);
    w.rail.state_no_payer(true);
    drop(shop);
    let mut shop = Paykit::restore(
        w.env(&w.bob, shop_store),
        Default::default(),
        &before_payment,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_eq!(shop.retained_payee_receipts().await.unwrap().len(), 1);

    let next_origin = "https://next-bob-retained.dispatch.test";
    let next = ScriptedDispatch::recovering(
        w.bob.identity().key(),
        [0x6c; 32],
        Arc::clone(&w.clock),
        2,
        1,
    )
    .unwrap();
    let doc = w
        .bob
        .sign_next(|body| {
            body.generation = 2;
            body.inbox = Inbox::new(next_origin, next.service_key());
            body.recovery_from = Some(1);
        })
        .unwrap();
    next.deliver_identity(&doc).unwrap();
    w.router.remove(crate::common::BOB_ORIGIN);
    w.router.add_dispatch(next_origin, &next);
    let _ = crate::provider_loss::follow_loss(&mut shop).await;
    assert!(shop.app().shared_record(&first).await.unwrap().is_none());
    RetainedOnly {
        shop,
        record: first,
        attempt,
        next,
        carol_wallet,
        _wallet: wallet,
    }
}

impl RetainedOnly {
    /// Carol sends the shop a copy of alice's proof on the endpoint `on`, on bob's Dispatch
    /// after the loss.
    async fn carol_copy_on(&self, w: &World, on: &str) {
        let Some(paykit_sdk::rail::RailOutcome::Paid(paid)) =
            paykit_sdk::rail::Rail::payment(&*w.rail, self.attempt)
                .await
                .unwrap()
        else {
            panic!("not paid")
        };
        let body = paykit_lib::bodies::PaymentProof {
            attempt_id: self.attempt,
            billing_period: None,
            payment_endpoint_identifier: endpoint(on),
            payment_app_id: self.shop.app_id(),
            list_version: None,
            amount: Some(btc("0.0015")),
            allowance_id: None,
            label: None,
            payment_reference: None,
            proof: paid.proof,
        }
        .to_body(0)
        .unwrap();
        let signed = w.sign_as(
            &w.carol,
            "wallet",
            &w.bob,
            "paykit.payment_proof",
            Vec::new(),
            body,
        );
        self.next
            .send_plaintext(
                w.carol_id(),
                self.carol_wallet.app().cert(),
                &signed,
                &[self.shop.app_id()],
            )
            .unwrap();
    }
}

/// [`test_waiting_proofs_retained_credit_without_its_record_stays_paid_by_other`], carol's
/// copy naming the endpoint `on`: another endpoint, or alice's own, whose record the
/// retained receipt names.
async fn retained_credit_without_its_record(on: &str) {
    // The shop credits alice's payment and retains the receipt. It is then restored in place
    // from a backup taken before the payment, and a provider loss leaves her record absent
    // from bob's Dispatch: only the retained receipt holds the credit. Carol's copy of the
    // proof arrives, on another endpoint or on alice's own, whose record key is the one the
    // receipt names. The retained receipt credits the settlement to alice, another sender
    // whatever the key: carol's copy is paid by another, no pick is asked, and the pick of
    // her is refused (Paykit spec 6, "Verified receipts"; 8.4, "Who paid").
    let w = World::new();
    let mut only = retained_only(&w, true).await;
    only.carol_copy_on(&w, on).await;
    let (shop, first) = (&mut only.shop, only.record);
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting.len(), 1, "{on}: {waiting:?}");
    assert_eq!(waiting[0].wait, ProofWait::PaidByOther, "{on}: {waiting:?}");
    assert_eq!(waiting[0].record == first, on == "btc-lightning-bolt12");
    let notices = shop.notices().await.unwrap();
    assert!(
        notices.iter().all(|n| n.kind != NoticeKind::PayerToPick),
        "{on}: {notices:?}"
    );
    let carol = waiting[0].clone();
    let refused = shop
        .pick_payer(
            &carol.record,
            &carol.sender,
            &carol.msg_id,
            UserConfirmed::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Rejected), "{on}");
    assert!(shop.payee_activity().await.unwrap().is_empty(), "{on}");
}

#[tokio::test]
async fn test_waiting_proofs_retained_credit_unnamed_holds_a_copy_on_another_endpoint() {
    // Only the retained receipt holds the credit of alice's payment without a request
    // ([`retained_only`]), which the user confirmed without a mark, and the method can't say
    // now which settlement her proof names on her endpoint. Carol's copy arrives on another
    // endpoint, which the method states she paid, and opens its record. Its credit waits
    // for the user, as possibly credited already, and once alice's endpoint answers again
    // it is refused: the settlement keeps its one receipt (Paykit spec 6, "Verified
    // receipts"; 7.3; 8.1 step 4).
    let w = World::new();
    let mut only = retained_only(&w, false).await;
    w.rail.settlement_not_now_on("btc-lightning-bolt12", true);
    w.rail.state_payer(&only.attempt, w.carol_id());
    only.carol_copy_on(&w, "btc-onchain").await;
    let shop = &mut only.shop;
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].payer, w.carol_id());
    let carol = sales[0].record;
    let credited = shop.confirm_payment(&carol).await;
    assert!(
        matches!(&credited, Err(e) if e.refusal() == Some(&Refusal::MaybeCredited)),
        "{credited:?}"
    );
    w.rail.settlement_not_now_on("btc-lightning-bolt12", false);
    shop.receive(None).await.unwrap();
    let credited = shop.confirm_payment(&carol).await;
    assert!(matches!(credited, Ok(None)), "{credited:?}");
    assert!(credited_elsewhere_told(shop, &carol).await);
    let retained = shop.retained_payee_receipts().await.unwrap();
    assert_eq!(retained.len(), 1, "{retained:?}");
    assert_eq!(retained[0].record, only.record);
}

#[tokio::test]
async fn test_waiting_proofs_overruled_pick_ends_before_a_refused_confirmation() {
    // The user picks carol; the method then states alice paid, and the host confirms the
    // record. The batch that opens it for alice is refused for good, so nothing opens. The
    // pick of carol ended before the batch was sent, the host told: no later call credits
    // carol on it (Paykit spec 8.4, "Who paid").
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
    shop.pick_payer(
        &carol.record,
        &carol.sender,
        &carol.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    w.rail.state_payer(&attempt, w.alice_id());
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
            current: serde_json::Value::Null,
        });
    let confirmed = shop.confirm_payment(&carol.record).await;
    assert!(!matches!(confirmed, Ok(Some(_))), "{confirmed:?}");
    assert!(shop.payee_activity().await.unwrap().is_empty());
    assert!(crate::stored::kept(&shop, "wp/").await.is_empty());
    let notices = shop.notices().await.unwrap();
    assert!(
        notices.iter().any(|n| n.kind == NoticeKind::PayerPickEnded
            && matches!(n.settlement,
                Some(SettlementSubject::PickEnded { record, .. }) if record == carol.record)),
        "{notices:?}"
    );
    // The method no longer says who paid: carol's proof isn't taken as picked, the pick
    // isn't back, and the user picks again.
    w.rail.forget_payer(&attempt);
    shop.receive(None).await.unwrap();
    assert!(shop.payee_activity().await.unwrap().is_empty());
    assert!(crate::stored::kept(&shop, "wp/").await.is_empty());
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting.len(), 2, "{waiting:?}");
    assert!(
        waiting
            .iter()
            .all(|p| matches!(p.wait, ProofWait::PayerToPick { .. })),
        "{waiting:?}"
    );
    shop.pick_payer(
        &carol.record,
        &carol.sender,
        &carol.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    assert_eq!(crate::stored::kept(&shop, "wp/").await.len(), 1);
}

/// Alice's proof and carol's copy on another endpoint, the method stating no one: the user
/// picks carol. Returns the attempt, alice's waiting proof and carol's.
async fn carol_picked_beside_alice(
    w: &World,
    wallet: &mut Paykit,
    shop: &mut Paykit,
) -> (
    paykit_lib::AttemptId,
    paykit_sdk::WaitingProof,
    paykit_sdk::WaitingProof,
) {
    w.rail.state_no_payer(true);
    let attempt = paid(w, wallet, shop).await;
    copy_on_endpoint(w, shop, attempt, &w.carol, "btc-onchain").await;
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    let of = |sender: [u8; 32]| {
        waiting
            .iter()
            .find(|p| p.sender == sender)
            .unwrap_or_else(|| panic!("{waiting:?}"))
            .clone()
    };
    let (alice, carol) = (of(w.alice_id()), of(w.carol_id()));
    assert_ne!(alice.record, carol.record);
    shop.pick_payer(
        &carol.record,
        &carol.sender,
        &carol.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    (attempt, alice, carol)
}

#[tokio::test]
async fn test_waiting_proofs_overruled_record_confirmed_ends_its_pick() {
    // The user picks carol; the method then states alice paid, on her own record. The host
    // confirms, or verifies, carol's record: the call learns the method's statement, so
    // carol's pick ends there, the host told. The method then stops stating anyone, and
    // carol's proof isn't credited on the old pick: the user picks again (Paykit spec 8.4,
    // "Who paid").
    for verify in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let _carol = w
            .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
            .await;
        let mut shop = w.shop().await;
        let (attempt, _alice, carol) = carol_picked_beside_alice(&w, &mut wallet, &mut shop).await;
        w.rail.state_payer(&attempt, w.alice_id());
        if verify {
            let verified = shop.verify_payment(&carol.record).await;
            assert!(!matches!(verified, Ok(Some(_))), "{verified:?}");
        } else {
            let confirmed = shop.confirm_payment(&carol.record).await;
            assert!(!matches!(confirmed, Ok(Some(_))), "{confirmed:?}");
        }
        assert!(
            crate::stored::kept(&shop, "wp/").await.is_empty(),
            "{verify}"
        );
        let notices = shop.notices().await.unwrap();
        assert!(
            notices.iter().any(|n| n.kind == NoticeKind::PayerPickEnded
                && matches!(n.settlement,
                    Some(SettlementSubject::PickEnded { record, .. }) if record == carol.record)),
            "{verify}: {notices:?}"
        );
        w.rail.forget_payer(&attempt);
        shop.receive(None).await.unwrap();
        let sales = shop.payee_activity().await.unwrap();
        assert!(
            sales.iter().all(|s| s.payer != w.carol_id()),
            "{verify}: {sales:?}"
        );
        let waiting = shop.waiting_proofs().await.unwrap();
        let carol_now = waiting.iter().find(|p| p.sender == w.carol_id()).unwrap();
        assert!(
            matches!(carol_now.wait, ProofWait::PayerToPick { .. }),
            "{verify}: {waiting:?}"
        );
    }
}

#[tokio::test]
async fn test_waiting_proofs_overruled_pick_ends_in_one_commit() {
    // The user picks carol; the method then states alice paid, and the host verifies
    // alice's record. A stop after any commit of the call never leaves carol's pick standing
    // with the record's notice that it waits for a pick gone: the notices and the pick end
    // together (Paykit spec 8.4, "Who paid").
    let mut n = 1;
    loop {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let _carol = w
            .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
            .await;
        let base = crate::common::store();
        let mut shop = w
            .join_with(
                &w.bob,
                "shop",
                AppScopes::new().request().build().unwrap(),
                Default::default(),
                std::sync::Arc::clone(&base),
            )
            .await;
        let (attempt, alice, carol) = carol_picked_beside_alice(&w, &mut wallet, &mut shop).await;
        assert_eq!(pick_notices(&mut shop, carol.record).await, 1);
        w.rail.state_payer(&attempt, w.alice_id());
        let app_id = shop.app_id();
        drop(shop);
        let faulty = std::sync::Arc::new(pubky_dispatch_client::store::FaultStore::new(
            std::sync::Arc::clone(&base),
            pubky_dispatch_client::store::Fault::StopAfter(n),
        ));
        let mut crashing = Box::pin(w.load_on_clock(
            &w.bob,
            std::sync::Arc::clone(&faulty)
                as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
            app_id,
            std::sync::Arc::clone(&w.clock),
        ))
        .await;
        let _ = crashing.verify_payment(&alice.record).await;
        let hit = faulty.stopped();
        drop(crashing);
        let mut shop = Box::pin(w.load_on_clock(
            &w.bob,
            std::sync::Arc::clone(&base),
            app_id,
            std::sync::Arc::clone(&w.clock),
        ))
        .await;
        if !crate::stored::kept(&shop, "wp/").await.is_empty() {
            assert_eq!(
                pick_notices(&mut shop, carol.record).await,
                1,
                "stop after {n}"
            );
        }
        if !hit {
            break;
        }
        n += 1;
        assert!(n < 64, "the call never finished");
    }
}

/// Carol picked beside alice's proof on another endpoint, and carol's record opened with
/// her proof alone; then the method states alice. Returns the shop, alice's waiting proof and
/// carol's record.
async fn carol_opened_then_alice_stated(w: &World) -> (Paykit, [u8; 32]) {
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let (attempt, _alice, carol) = carol_picked_beside_alice(w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].record, carol.record);
    w.rail.state_payer(&attempt, w.alice_id());
    (shop, carol.record)
}

#[tokio::test]
async fn test_waiting_proofs_open_record_credit_waits_while_another_proof_is_in_doubt() {
    // Carol's record opened on the user's pick; the method then states alice, whose proof
    // waits on another endpoint. Before any receive, the host confirms carol's record while
    // one settlement lookup at a time answers not now, alice's included. Carol is never
    // credited: a proof whose settlement the method can't name now may be of this one, so
    // what the method states of it can't be ruled out (Paykit spec 8.4, "Who paid").
    let lookups = {
        let w = World::new();
        let (mut shop, carol) = carol_opened_then_alice_stated(&w).await;
        let before = w.rail.settlement_lookups();
        let credited = shop.confirm_payment(&carol).await;
        assert!(!matches!(credited, Ok(Some(_))), "{credited:?}");
        w.rail.settlement_lookups() - before
    };
    assert!(lookups > 0);
    for failing in 0..lookups {
        let w = World::new();
        let (mut shop, carol) = carol_opened_then_alice_stated(&w).await;
        w.rail.fail_settlement_lookup(failing);
        let credited = shop.confirm_payment(&carol).await;
        assert!(
            !matches!(credited, Ok(Some(_))),
            "{failing}/{lookups}: {credited:?}"
        );
        let sales = shop.payee_activity().await.unwrap();
        assert!(
            sales
                .iter()
                .all(|s| s.record != carol || s.status != PayeeStatus::Receipted),
            "{failing}/{lookups}: {sales:?}"
        );
    }
}

#[tokio::test]
async fn test_waiting_proofs_method_stated_proof_beside_a_record_open_for_another() {
    // The user picks carol, and her record opens with her proof alone, not credited. The
    // method then states alice paid, and alice's record, on another endpoint, opens with
    // her proof alone. Neither is credited by itself: the user is shown both senders before
    // crediting either (Paykit spec 8.4, "Who paid").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let (attempt, alice, carol) = carol_picked_beside_alice(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].record, carol.record);
    w.rail.state_payer(&attempt, w.alice_id());
    shop.receive(None).await.unwrap();
    for record in [alice.record, carol.record] {
        let credited = shop.confirm_payment(&record).await;
        assert!(
            matches!(&credited, Err(e) if e.refusal() == Some(&Refusal::MaybeCredited)),
            "{credited:?}"
        );
    }
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 2, "{sales:?}");
    assert!(
        sales.iter().all(|s| s.status == PayeeStatus::ProofReceived),
        "{sales:?}"
    );
}

#[tokio::test]
async fn test_waiting_proofs_refused_opening_leaves_the_settlement_to_its_next_record() {
    // Alice's proof and her copy on another endpoint: two records of one settlement, both
    // stated hers. The batch that opens the first is refused for good: the settlement isn't
    // decided by it, and the next record opens in the same pass, after the read (Paykit spec
    // 8.4, "Opened once verified": "a proof that may not doesn't hold up another payer's").
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    copy_on_endpoint(&w, &shop, attempt, &w.alice, "btc-onchain").await;
    shop.receive(None).await.unwrap();
    assert_eq!(shop.waiting_proofs().await.unwrap().len(), 2);
    w.rail.state_no_payer(false);
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
            current: serde_json::Value::Null,
        });
    let before = shop.waiting_proofs().await.unwrap();
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].record, before[1].record, "{before:?}");
}

#[tokio::test]
async fn test_waiting_proofs_pick_notice_goes_once_no_proof_asks() {
    // Alice's proof and carol's copy wait for a pick; the method then stops confirming the
    // payment. No proof of the record asks for a pick any more: its notice goes (Paykit spec
    // 8.4, "Who paid").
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
    let record = shop.waiting_proofs().await.unwrap()[0].record;
    assert_eq!(pick_notices(&mut shop, record).await, 1);
    no_longer_confirmed(&w, attempt);
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    assert!(
        waiting.iter().all(|p| p.wait == ProofWait::NotConfirmed),
        "{waiting:?}"
    );
    assert_eq!(pick_notices(&mut shop, record).await, 0);
}

#[tokio::test]
async fn test_waiting_proofs_open_record_credit_waits_once_the_method_states_another() {
    // The user picks carol, and a receive opens her record with her proof alone. The method
    // then states alice paid, and before any other receive the host confirms carol's open
    // record: the credit asks who may be credited for the settlement now, sees alice's kept
    // proof stated, and leaves the credit to the user, shown both senders (Paykit spec 8.4,
    // "Who paid").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let (attempt, _alice, carol) = carol_picked_beside_alice(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].record, carol.record);
    w.rail.state_payer(&attempt, w.alice_id());
    for verify in [true, false] {
        let credited = if verify {
            shop.verify_payment(&carol.record).await.map(|_| ())
        } else {
            shop.confirm_payment(&carol.record).await.map(|_| ())
        };
        assert!(
            matches!(&credited, Err(e) if e.refusal() == Some(&Refusal::MaybeCredited)),
            "{verify}: {credited:?}"
        );
    }
    let sales = shop.payee_activity().await.unwrap();
    assert!(
        sales.iter().all(|s| s.status == PayeeStatus::ProofReceived),
        "{sales:?}"
    );
}

#[tokio::test]
async fn test_waiting_proofs_proof_behind_an_unreadable_record_is_asked_who_paid() {
    // Alice's proof names an endpoint whose record another own app wrote as a value the shop
    // can't read: it stays kept, not listed. Carol's copy names another endpoint. The method
    // states alice paid: carol can't be picked, and nothing opens for her, since every kept
    // proof of the settlement is asked (Paykit spec 8.4, "Who paid").
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let mut other = w
        .join(
            &w.bob,
            "other-shop",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    let Some(paykit_sdk::rail::RailOutcome::Paid(proof)) =
        paykit_sdk::rail::Rail::payment(&*w.rail, attempt)
            .await
            .unwrap()
    else {
        panic!("not paid")
    };
    let settlement = paykit_sdk::rail::Rail::settlement_id(
        &*w.rail,
        &endpoint("btc-lightning-bolt12"),
        &proof.proof,
    )
    .unwrap();
    let collection = paykit_lib::collections::Collection::PayeeActivity;
    let target = pubky_dispatch_client::app::RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(collection.name(), collection.policy(None)),
        &paykit_lib::derive::natural_key::payee_payment_record(
            &endpoint("btc-lightning-bolt12"),
            &settlement,
        ),
    );
    let op = other
        .app_mut()
        .record_op(&target, Some(br#"{"v":99}"#), Vec::new())
        .await
        .unwrap();
    other
        .app_mut()
        .submit_batch(pubky_dispatch_client::app::OpBatch::for_protocol("paykit").entry(op))
        .await
        .unwrap();
    copy_on_endpoint(&w, &shop, attempt, &w.carol, "btc-onchain").await;
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    let carol = waiting[0].clone();
    assert_eq!(carol.sender, w.carol_id());
    w.rail.state_payer(&attempt, w.alice_id());
    let picked = shop
        .pick_payer(
            &carol.record,
            &carol.sender,
            &carol.msg_id,
            UserConfirmed::new(),
        )
        .await;
    assert_eq!(
        picked.as_ref().err().and_then(|e| e.refusal()),
        Some(&Refusal::Rejected),
        "{picked:?}"
    );
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert!(sales.iter().all(|s| s.payer != w.carol_id()), "{sales:?}");
}

#[tokio::test]
async fn test_waiting_proofs_record_opened_elsewhere_ends_the_pick_with_its_notice() {
    // Alice's proof and carol's copy name one endpoint. The shop's user picks alice; another
    // own app's user picks carol, and that app opens the record for carol. Once the shop
    // reads it, alice's pick ends, and the host is told in the same commit (Paykit spec 8.4,
    // "Who paid").
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let mut other = w
        .join(
            &w.bob,
            "other-shop",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    let Some(paykit_sdk::rail::RailOutcome::Paid(proof)) =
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
        proof: proof.proof,
    }
    .to_body(0)
    .unwrap();
    for signer in [&w.alice, &w.carol] {
        w.inject(
            signer,
            "wallet",
            &w.bob,
            &[shop.app_id(), other.app_id()],
            "paykit.payment_proof",
            Vec::new(),
            body.clone(),
        );
    }
    shop.receive(None).await.unwrap();
    other.receive(None).await.unwrap();
    let pick = |waiting: &[paykit_sdk::WaitingProof], sender: [u8; 32]| {
        waiting
            .iter()
            .find(|p| p.sender == sender)
            .unwrap_or_else(|| panic!("{waiting:?}"))
            .clone()
    };
    let alice = pick(&shop.waiting_proofs().await.unwrap(), w.alice_id());
    shop.pick_payer(
        &alice.record,
        &alice.sender,
        &alice.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    let carol = pick(&other.waiting_proofs().await.unwrap(), w.carol_id());
    assert_eq!(carol.record, alice.record);
    other
        .pick_payer(
            &carol.record,
            &carol.sender,
            &carol.msg_id,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    other.receive(None).await.unwrap();
    assert_eq!(other.payee_activity().await.unwrap()[0].payer, w.carol_id());
    shop.receive(None).await.unwrap();
    assert!(crate::stored::kept(&shop, "wp/").await.is_empty());
    let notices = shop.notices().await.unwrap();
    assert!(
        notices.iter().any(|n| n.kind == NoticeKind::PayerPickEnded
            && matches!(n.settlement,
                Some(SettlementSubject::PickEnded { record, .. }) if record == alice.record)),
        "{notices:?}"
    );
}

/// A shop whose state store counts the reads of the retained receipts, and alice's proof
/// picked there, the method naming no payer.
async fn counting_shop_with_alice_picked(
    w: &World,
) -> (
    Paykit,
    std::sync::Arc<crate::common::FailingRecordReads>,
    WaitingProofOf,
) {
    let mut wallet = w.wallet("wallet").await;
    let store = std::sync::Arc::new(crate::common::FailingRecordReads::default());
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            AppScopes::new().request().build().unwrap(),
            Default::default(),
            std::sync::Arc::clone(&store)
                as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
        )
        .await;
    w.rail.state_no_payer(true);
    let picked = picked_alice(w, &mut wallet, &mut shop).await;
    (shop, store, picked)
}

#[tokio::test]
async fn test_waiting_proofs_confirm_with_a_conflict_reads_the_retained_receipts_again() {
    // A confirmation whose write meets a conflict prepares its credit again from nothing:
    // the retained receipts are read once for each attempt, twice in all.
    let w = World::new();
    let (mut shop, store, (_, alice)) = counting_shop_with_alice_picked(&w).await;
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::Conflict,
            current: serde_json::Value::Null,
        });
    let before = store.retained_scans();
    assert!(shop.confirm_payment(&alice.record).await.unwrap().is_some());
    assert_eq!(store.retained_scans() - before, 2);
}

/// Alice's proof and carol's copy wait for one record, the method naming no payer, and the
/// user picks carol. Returns the shop, the payment and carol's proof.
async fn carol_picked_on_one_record(
    w: &World,
) -> (Paykit, paykit_lib::AttemptId, paykit_sdk::WaitingProof) {
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let attempt = paid(w, &mut wallet, &mut shop).await;
    copied_by_carol(w, &shop, attempt).await;
    shop.receive(None).await.unwrap();
    let carol = shop
        .waiting_proofs()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.sender == w.carol_id())
        .unwrap();
    shop.pick_payer(
        &carol.record,
        &carol.sender,
        &carol.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    (shop, attempt, carol)
}

#[tokio::test]
async fn test_waiting_proofs_confirm_retry_asks_the_method_again() {
    // The user picks carol, the method naming no payer. The confirmation's write meets a
    // conflict, and the method meanwhile states alice paid. The retry prepares from nothing
    // and asks the method again: carol isn't credited on the answer the method gave before
    // the conflict (Paykit spec 8.4, "Who paid").
    let calibration = World::new();
    let (mut shop, attempt, carol) = carol_picked_on_one_record(&calibration).await;
    let before = calibration.rail.paid_by_asked(&attempt);
    assert!(shop.confirm_payment(&carol.record).await.unwrap().is_some());
    // The asks of one attempt, none after its write.
    let one_attempt = calibration.rail.paid_by_asked(&attempt) - before;
    assert!(one_attempt > 0);

    let w = World::new();
    let (mut shop, attempt, carol) = carol_picked_on_one_record(&w).await;
    let before = w.rail.paid_by_asked(&attempt);
    w.rail
        .state_payer_from(&attempt, w.alice_id(), before + one_attempt + 1);
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::Conflict,
            current: serde_json::Value::Null,
        });
    let confirmed = shop.confirm_payment(&carol.record).await;
    assert!(!matches!(confirmed, Ok(Some(_))), "{confirmed:?}");
    assert!(w.rail.paid_by_asked(&attempt) > before + one_attempt);
    assert!(shop
        .payee_activity()
        .await
        .unwrap()
        .iter()
        .all(|record| record.payer != w.carol_id()));
}

#[tokio::test]
async fn test_waiting_proofs_new_pick_tells_its_own_end_again() {
    // The user picks carol; the method states alice, and the confirmation ends the pick, the
    // host told. The host acknowledges the notice. The method stops stating anyone, the user
    // picks carol again, and the method states alice again: the new pick's end is told too.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let (attempt, _alice, carol) = carol_picked_beside_alice(&w, &mut wallet, &mut shop).await;
    let ended = |notices: &[paykit_sdk::Notice]| {
        notices
            .iter()
            .filter(|n| {
                n.kind == NoticeKind::PayerPickEnded
                    && matches!(n.settlement,
                        Some(SettlementSubject::PickEnded { record, .. }) if record == carol.record)
            })
            .map(|n| n.id.clone())
            .collect::<Vec<_>>()
    };
    w.rail.state_payer(&attempt, w.alice_id());
    let _ = shop.confirm_payment(&carol.record).await;
    let first = ended(&shop.notices().await.unwrap());
    assert_eq!(first.len(), 1);
    shop.acknowledge_notice(&first[0]).await.unwrap();
    assert!(ended(&shop.notices().await.unwrap()).is_empty());
    w.rail.forget_payer(&attempt);
    shop.pick_payer(
        &carol.record,
        &carol.sender,
        &carol.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    w.rail.state_payer(&attempt, w.alice_id());
    let _ = shop.confirm_payment(&carol.record).await;
    assert!(crate::stored::kept(&shop, "wp/").await.is_empty());
    assert_eq!(ended(&shop.notices().await.unwrap()).len(), 1);
}

#[tokio::test]
async fn test_waiting_proofs_expired_proof_statement_still_ends_a_younger_pick() {
    // Alice's proof is kept; carol's copy on another endpoint comes days later, and the user
    // picks carol. Once alice's proof is past its 30 days, the method states alice paid. Age
    // decides whether a proof can open, never whether the method's statement is heard: the
    // pass ends carol's pick, the host told, and her record doesn't open. Alice's expired
    // proof itself neither opens nor is credited (Paykit spec 8.1, 8.4).
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    let alice = shop.waiting_proofs().await.unwrap()[0].clone();
    w.clock.advance_ms(20 * 24 * HOUR_MS);
    copy_on_endpoint(&w, &shop, attempt, &w.carol, "btc-onchain").await;
    shop.receive(None).await.unwrap();
    let carol = shop
        .waiting_proofs()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.sender == w.carol_id())
        .unwrap();
    shop.pick_payer(
        &carol.record,
        &carol.sender,
        &carol.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    w.clock.advance_ms(11 * 24 * HOUR_MS);
    w.rail.state_payer(&attempt, w.alice_id());
    shop.receive(None).await.unwrap();
    assert!(crate::stored::kept(&shop, "wp/").await.is_empty());
    assert!(shop.notices().await.unwrap().iter().any(|n| {
        n.kind == NoticeKind::PayerPickEnded
            && matches!(n.settlement,
                Some(SettlementSubject::PickEnded { record, .. }) if record == carol.record)
    }));
    assert!(shop.payee_activity().await.unwrap().is_empty());
    for record in [carol.record, alice.record] {
        let confirmed = shop.confirm_payment(&record).await;
        assert!(!matches!(confirmed, Ok(Some(_))), "{confirmed:?}");
    }
    assert!(shop.payee_activity().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_waiting_proofs_proof_lost_to_the_full_pool_is_asked_again() {
    // Alice's proof waits, the method naming no payer, with 63 later replies of hers, 63 of
    // carol's and one of dave's: the pool is full, and alice holds the most. The method then
    // states alice paid, and a second reply of dave's arrives: admission makes room before
    // the pass runs, and alice's earliest, her proof, goes. She is asked to send again (her
    // drop mark), and nothing is credited (Paykit spec 8.1, "Replies before their record").
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let (dave, _dave_wallet) = Box::pin(crate::allowances::dave_app(
        &w,
        "wallet",
        AppScopes::new().pay().build().unwrap(),
    ))
    .await;
    let mut shop = w.shop().await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    let alice = shop.waiting_proofs().await.unwrap()[0].clone();
    for n in 1..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
        unconfirmed_proof(&w, &shop, &w.alice, &format!("alice-{n}"));
        unconfirmed_proof(&w, &shop, &w.carol, &format!("carol-{n}"));
    }
    unconfirmed_proof(&w, &shop, &dave, "dave-1");
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.waiting_proofs().await.unwrap().len(),
        paykit_sdk::MAX_KEPT_REPLIES
    );
    assert!(crate::stored::kept(&shop, "pd/").await.is_empty());
    w.rail.state_payer(&attempt, w.alice_id());
    unconfirmed_proof(&w, &shop, &dave, "dave-2");
    shop.receive(None).await.unwrap();
    assert!(shop
        .waiting_proofs()
        .await
        .unwrap()
        .iter()
        .all(|p| p.msg_id != alice.msg_id));
    assert_eq!(
        crate::common::mark_senders(&shop, "pd/").await,
        vec![w.alice_id()]
    );
    assert!(shop.payee_activity().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_waiting_proofs_another_senders_reply_evicts_in_the_spec_order() {
    // Alice holds the most replies of a full pool: first her proof of an unrelated payment,
    // picked and no longer confirmed, then her genuine proof of a second payment. Carol holds
    // a copy of that second proof on another endpoint, which the user picks; dave holds two.
    // The method starts stating alice for the second payment, and carol sends one more reply.
    // Admission takes alice's earliest reply, the unrelated picked proof, its pick ending with
    // its notice: the genuine proof stays, the pass hears the method's statement, carol's
    // pick ends, and alice's record opens (Paykit spec 8.1, "Replies before their record";
    // 8.4).
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let (dave, _dave_wallet) = Box::pin(crate::allowances::dave_app(
        &w,
        "wallet",
        AppScopes::new().pay().build().unwrap(),
    ))
    .await;
    let mut shop = w.shop().await;
    let unrelated = paid(&w, &mut wallet, &mut shop).await;
    let outcome = wallet
        .pay_without_request(to_bob(&w))
        .await
        .outcome
        .unwrap();
    let PayOutcome::Paid {
        attempt_id: genuine,
        ..
    } = outcome
    else {
        panic!("{outcome:?}")
    };
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting.len(), 2, "{waiting:?}");
    let (first, second) = (waiting[0].clone(), waiting[1].clone());
    shop.pick_payer(
        &first.record,
        &first.sender,
        &first.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    no_longer_confirmed(&w, unrelated);
    copy_on_endpoint(&w, &shop, genuine, &w.carol, "btc-onchain").await;
    for n in 2..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
        unconfirmed_proof(&w, &shop, &w.alice, &format!("alice-{n}"));
    }
    for n in 3..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
        unconfirmed_proof(&w, &shop, &w.carol, &format!("carol-{n}"));
    }
    unconfirmed_proof(&w, &shop, &dave, "dave-1");
    unconfirmed_proof(&w, &shop, &dave, "dave-2");
    shop.receive(None).await.unwrap();
    assert!(shop.payee_activity().await.unwrap().is_empty());
    assert!(crate::stored::kept(&shop, "pd/").await.is_empty());
    assert_eq!(
        crate::stored::kept(&shop, "pr/").await.len(),
        paykit_sdk::MAX_KEPT_REPLIES
    );
    let carol = shop
        .waiting_proofs()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.sender == w.carol_id() && p.endpoint == endpoint("btc-onchain"))
        .unwrap();
    shop.pick_payer(
        &carol.record,
        &carol.sender,
        &carol.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    w.rail.state_payer(&genuine, w.alice_id());
    unconfirmed_proof(&w, &shop, &w.carol, "carol-last");
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(
        (sales[0].record, sales[0].payer),
        (second.record, w.alice_id())
    );
    assert!(crate::stored::kept(&shop, "wp/").await.is_empty());
    let ended: Vec<[u8; 32]> = shop
        .notices()
        .await
        .unwrap()
        .iter()
        .filter_map(|n| match n.settlement {
            Some(SettlementSubject::PickEnded { record, .. }) => Some(record),
            _ => None,
        })
        .collect();
    assert!(ended.contains(&first.record), "{ended:?}");
    assert!(ended.contains(&carol.record), "{ended:?}");
    assert!(shop
        .waiting_proofs()
        .await
        .unwrap()
        .iter()
        .all(|p| p.msg_id != first.msg_id || p.sender != first.sender));
    assert_eq!(
        crate::common::mark_senders(&shop, "pd/").await,
        vec![w.alice_id()]
    );
}

#[tokio::test]
async fn test_waiting_proofs_new_pick_clears_every_earlier_end_notice_of_its_record() {
    // Alice's proof and carol's copy wait for one record. The user picks alice; the method
    // states carol, and alice's pick ends, the host told. The method stops stating anyone and
    // the user picks carol on the record: the notice about the record's earlier pick goes, as
    // it was about the record's pick, not about a proof.
    let w = World::new();
    let (mut shop, attempt, carol) = carol_picked_on_one_record(&w).await;
    let alice = shop
        .waiting_proofs()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.sender == w.alice_id())
        .unwrap();
    shop.pick_payer(
        &alice.record,
        &alice.sender,
        &alice.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    // Listing the waiting proofs judges carol's, so learns the statement, and opens nothing.
    w.rail.state_payer(&attempt, w.carol_id());
    shop.waiting_proofs().await.unwrap();
    let ended = |notices: &[paykit_sdk::Notice]| {
        notices
            .iter()
            .filter(|n| {
                matches!(n.settlement,
                    Some(SettlementSubject::PickEnded { record, .. }) if record == alice.record)
            })
            .count()
    };
    assert_eq!(ended(&shop.notices().await.unwrap()), 1);
    w.rail.forget_payer(&attempt);
    shop.pick_payer(
        &carol.record,
        &carol.sender,
        &carol.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    assert_eq!(ended(&shop.notices().await.unwrap()), 0);
}

/// Junk at `at` in `shop`'s local state, where a marker was.
async fn damage(shop: &mut Paykit, at: &str) {
    shop.app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: at.as_bytes().to_vec(),
                value: b"not a marker".to_vec(),
            }],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn test_waiting_proofs_unreadable_opening_marker_of_no_kept_batch_goes() {
    // Alice's proof waits, the method naming no payer, and a marker of an opening batch of
    // hers doesn't read. The client keeps no receipt batch this app recorded for her record,
    // so the marker names no batch that could still apply: the pick, the receive and the
    // opening go on, and the marker goes.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    let alice = shop.waiting_proofs().await.unwrap()[0].clone();
    let at = format!(
        "ob/{}/{}",
        pubky_dispatch_core::enc::b64(&alice.sender),
        alice.msg_id
    );
    damage(&mut shop, &at).await;
    shop.pick_payer(
        &alice.record,
        &alice.sender,
        &alice.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    shop.receive(None).await.unwrap();
    assert!(crate::stored::kept(&shop, "ob/").await.is_empty());
    let sales = shop.payee_activity().await.unwrap();
    assert!(sales.iter().any(|s| s.record == alice.record), "{sales:?}");
}

#[tokio::test]
async fn test_waiting_proofs_unreadable_opening_marker_of_a_kept_batch_holds() {
    // The confirmation of alice's picked proof leaves its batch kept, and its marker then
    // doesn't read. An opening of the settlement may be pending: a pick of carol's proof on
    // another record is refused for now, and the marker stays. Once the batch applies, the
    // marker goes and alice is credited.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let mut other = w
        .join(&w.bob, "other", AppScopes::new().request().build().unwrap())
        .await;
    w.rail.state_no_payer(true);
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    copy_on_endpoint(&w, &shop, attempt, &w.carol, "btc-onchain").await;
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    let of = |sender: [u8; 32]| waiting.iter().find(|p| p.sender == sender).unwrap().clone();
    let (alice, carol) = (of(w.alice_id()), of(w.carol_id()));
    shop.pick_payer(
        &alice.record,
        &alice.sender,
        &alice.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    over_quota(&w, 1);
    assert!(shop.confirm_payment(&alice.record).await.is_err());
    let markers = crate::stored::kept(&shop, "ob/").await;
    assert_eq!(markers.len(), 1);
    let at = String::from_utf8(markers[0].clone()).unwrap();
    damage(&mut shop, &at).await;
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
    over_quota(&w, 20);
    shop.receive(None).await.unwrap();
    assert_eq!(crate::stored::kept(&shop, "ob/").await.len(), 1);
    drain_ops_faults(&w, &mut other).await;
    shop.receive(None).await.unwrap();
    assert!(crate::stored::kept(&shop, "ob/").await.is_empty());
    let sales = shop.payee_activity().await.unwrap();
    assert!(
        sales
            .iter()
            .any(|s| s.payer == w.alice_id() && s.record == alice.record),
        "{sales:?}"
    );
}

#[tokio::test]
async fn test_waiting_proofs_confirm_without_a_conflict_reads_the_retained_receipts_once() {
    // One confirmation of a waiting proof that meets no conflict reads the settlement's
    // standing, and with it the retained receipts, once.
    let w = World::new();
    let (mut shop, store, (_, alice)) = counting_shop_with_alice_picked(&w).await;
    let before = store.retained_scans();
    assert!(shop.confirm_payment(&alice.record).await.unwrap().is_some());
    assert_eq!(store.retained_scans() - before, 1);
}

#[tokio::test]
async fn test_waiting_proofs_opening_refused_for_good_counts_its_proof_in_the_bounds() {
    // Alice's batch is kept with 65 of her proofs waiting, her picked one outside the bounds
    // while the batch stands. A backup taken then is restored where no batch is kept, and the
    // method now states that she paid, so the restore's first receive opens her record with
    // her earliest proof; the service refuses that write for good (`413 too_large`). The
    // later-write marker goes with the batch, so her proof counts again in the trim that
    // follows: her earliest, that proof, goes for room, counted in her mark, and the pool is
    // back to 64 of hers (Paykit spec 8.1, "Replies before their record").
    let w = World::new();
    let mut shop = w.shop().await;
    let mut other = w
        .join(&w.bob, "other", AppScopes::new().request().build().unwrap())
        .await;
    let (attempt, alice) = opening_kept_beside_64(&w, &mut shop).await;
    drain_ops_faults(&w, &mut other).await;
    let backup = shop.backup().await.unwrap();
    drop(shop);
    w.rail.state_payer(&attempt, w.alice_id());
    let mut restored = Paykit::restore(
        w.env(&w.bob, crate::common::store()),
        paykit_sdk::PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::TooLarge,
            current: serde_json::Value::Null,
        });
    restored.receive(None).await.unwrap();
    assert!(crate::stored::kept(&restored, "hw/").await.is_empty());
    back_to_64(&w, &mut restored, &alice).await;
    let waiting = restored.waiting_proofs().await.unwrap();
    assert!(
        waiting.iter().all(|p| p.msg_id != alice.msg_id),
        "{waiting:?}"
    );
}

#[tokio::test]
async fn test_waiting_proofs_stored_receipt_refused_for_good_counts_its_proof_in_the_bounds() {
    // The user picks alice and confirms her payment with the receipt only stored; the
    // service refuses the batch for good (`permission_missing`). The batch's ID goes from
    // the proof's later-write marker with it. The method then stops confirming, and 64 later
    // proofs of hers come: her picked proof counts in the bounds as her earliest and goes,
    // counted in her mark, its pick ended (Paykit spec 8.1, "Replies before their record").
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (attempt, alice) = picked_alice(&w, &mut wallet, &mut shop).await;
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
            current: serde_json::Value::Null,
        });
    assert!(shop
        .confirm_payment_with(
            &alice.record,
            paykit_sdk::ReceiptDetails::new().store_only()
        )
        .await
        .is_err());
    assert!(crate::stored::kept(&shop, "hw/").await.is_empty());
    no_longer_confirmed(&w, attempt);
    for n in 0..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
        unconfirmed_proof(&w, &shop, &w.alice, &format!("later-{n}"));
    }
    shop.receive(None).await.unwrap();
    back_to_64(&w, &mut shop, &alice).await;
    let waiting = shop.waiting_proofs().await.unwrap();
    assert!(
        waiting.iter().all(|p| p.msg_id != alice.msg_id),
        "{waiting:?}"
    );
    assert!(crate::stored::kept(&shop, "wp/").await.is_empty());
}

/// The shop holds alice's proof and carol's copy on another endpoint; its user picks carol,
/// and the batch that opens carol's record is kept. Bob's other app holds alice's proof and a
/// copy of carol's on a third endpoint; its user picks carol, and it opens that record for
/// her, uncredited. The shop imports it. Returns the attempt, the shop, carol's waiting proof at the shop and the
/// other app's record.
async fn carol_pick_pending_beside_her_record_elsewhere(
    w: &World,
) -> (
    paykit_lib::AttemptId,
    Paykit,
    Paykit,
    paykit_sdk::WaitingProof,
    [u8; 32],
) {
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let mut other = w
        .join(&w.bob, "other", AppScopes::new().request().build().unwrap())
        .await;
    let attempt = paid(w, &mut wallet, &mut shop).await;
    copy_on_endpoint(w, &shop, attempt, &w.carol, "btc-onchain").await;
    copy_to(
        w,
        &shop,
        attempt,
        &w.carol,
        "btc-lightning-bolt11",
        other.app_id(),
    )
    .await;
    shop.receive(None).await.unwrap();
    let carol = shop
        .waiting_proofs()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.sender == w.carol_id())
        .unwrap();
    shop.pick_payer(
        &carol.record,
        &carol.sender,
        &carol.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    over_quota(w, 1);
    assert!(shop.confirm_payment(&carol.record).await.is_err());
    assert_eq!(crate::stored::kept(&shop, "ob/").await.len(), 1);
    other.receive(None).await.unwrap();
    let elsewhere = other
        .waiting_proofs()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.sender == w.carol_id())
        .unwrap();
    other
        .pick_payer(
            &elsewhere.record,
            &elsewhere.sender,
            &elsewhere.msg_id,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    other.receive(None).await.unwrap();
    let held = other.payee_activity().await.unwrap();
    let elsewhere = held
        .iter()
        .find(|a| a.payer == w.carol_id())
        .map(|a| a.record)
        .unwrap();
    over_quota(w, 20);
    shop.receive(None).await.unwrap();
    (attempt, shop, other, carol, elsewhere)
}

/// The `PayerPickEnded` notices the shop holds for `record`.
async fn ended_notices(shop: &mut Paykit, record: [u8; 32]) -> usize {
    shop.notices()
        .await
        .unwrap()
        .iter()
        .filter(|n| {
            n.kind == NoticeKind::PayerPickEnded
                && matches!(n.settlement, Some(SettlementSubject::PickEnded { record: r, .. })
                    if r == record)
        })
        .count()
}

#[tokio::test]
async fn test_waiting_proofs_credit_elsewhere_leaves_a_pending_pick_until_its_batch_ends() {
    // Carol's pick is pending: the batch that opens her record is kept. The method then
    // states that alice paid, and the host confirms the record opened elsewhere for carol.
    // The credit holds (`MaybeCredited`), and the pending pick neither ends nor is told
    // ended while its batch may still land (Paykit spec 8.4, "Who paid": the app "shows that
    // pick as pending until the batch's outcome is known, doesn't tell its user that it
    // ended"). Once the batch ends: applied, carol's record opens and her pick is
    // fulfilled, nothing told; refused, every proof is judged again, and the method's
    // statement ends her pick then, the host told.
    for applies in [true, false] {
        let w = World::new();
        let (attempt, mut shop, mut other, carol, elsewhere) =
            carol_pick_pending_beside_her_record_elsewhere(&w).await;
        w.rail.state_payer(&attempt, w.alice_id());
        for confirm in [false, true] {
            let credited = if confirm {
                shop.confirm_payment(&elsewhere).await.map(|r| r.is_some())
            } else {
                shop.verify_payment(&elsewhere).await.map(|r| r.is_some())
            };
            assert!(
                matches!(&credited, Err(e) if e.refusal() == Some(&Refusal::MaybeCredited)),
                "{applies} {confirm}: {credited:?}"
            );
            assert_eq!(
                crate::stored::kept(&shop, "wp/").await.len(),
                1,
                "{confirm}"
            );
            assert_eq!(ended_notices(&mut shop, carol.record).await, 0, "{confirm}");
        }
        drain_ops_faults(&w, &mut other).await;
        if !applies {
            w.bob
                .dispatch()
                .fail_next(pubky_dispatch_client::testing::Fault::Error {
                    path: "/ops".into(),
                    code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
                    current: serde_json::Value::Null,
                });
        }
        shop.receive(None).await.unwrap();
        assert!(
            crate::stored::kept(&shop, "ob/").await.is_empty(),
            "{applies}"
        );
        assert!(
            crate::stored::kept(&shop, "wp/").await.is_empty(),
            "{applies}"
        );
        let opened = shop
            .payee_activity()
            .await
            .unwrap()
            .iter()
            .any(|a| a.record == carol.record && a.payer == w.carol_id());
        assert_eq!(opened, applies, "{applies}");
        assert_eq!(
            ended_notices(&mut shop, carol.record).await,
            usize::from(!applies),
            "{applies}"
        );
    }
}

#[tokio::test]
async fn test_waiting_proofs_unanswered_proof_hides_no_statement_of_another() {
    // Alice's proof, carol's copy and dave's copy are of one settlement, on three
    // endpoints. The method states carol paid, and can't say now of alice, whose proof is
    // the earliest. A pick of dave's proof is refused and keeps nothing, and his proof is
    // paid by another: the proof the method can't
    // answer for says nothing either way, and the others are still asked (Paykit spec 8.4,
    // "Who paid"). With carol's statement gone too, dave's proof waits on the method.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let (dave, _dave_wallet) = Box::pin(crate::allowances::dave_app(
        &w,
        "wallet",
        AppScopes::new().pay().build().unwrap(),
    ))
    .await;
    let mut shop = w.shop().await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    copy_on_endpoint(&w, &shop, attempt, &w.carol, "btc-onchain").await;
    copy_on_endpoint(&w, &shop, attempt, &dave, "btc-lightning-bolt11").await;
    shop.receive(None).await.unwrap();
    let before = shop.waiting_proofs().await.unwrap();
    let dave_proof = before
        .iter()
        .find(|p| p.endpoint == endpoint("btc-lightning-bolt11"))
        .map(|p| (p.record, p.sender, p.msg_id.clone()))
        .unwrap();
    w.rail.set_paid_by_unanswered(w.alice_id(), true);
    w.rail.state_payer(&attempt, w.carol_id());
    // The pick is asked first, before any listing could learn the statement: alice's proof,
    // the earliest, goes unanswered, and carol's, a later one, states another sender.
    let (record, sender, msg_id) = dave_proof;
    let picked = shop
        .pick_payer(&record, &sender, &msg_id, UserConfirmed::new())
        .await;
    assert!(
        matches!(&picked, Err(e) if e.refusal() == Some(&Refusal::Rejected)),
        "{picked:?}"
    );
    assert!(crate::stored::kept(&shop, "wp/").await.is_empty());
    let waiting = shop.waiting_proofs().await.unwrap();
    let daves = waiting
        .iter()
        .find(|p| p.endpoint == endpoint("btc-lightning-bolt11"))
        .unwrap()
        .clone();
    assert_eq!(daves.wait, ProofWait::PaidByOther, "{waiting:?}");
    w.rail.forget_payer(&attempt);
    let waiting = shop.waiting_proofs().await.unwrap();
    let daves = waiting
        .iter()
        .find(|p| p.endpoint == endpoint("btc-lightning-bolt11"))
        .unwrap();
    assert_eq!(daves.wait, ProofWait::MethodUnavailable, "{waiting:?}");
}

#[tokio::test]
async fn test_waiting_proofs_pick_notice_stays_while_the_method_cant_answer() {
    // Alice's copy may still be picked and carol's is paid by another, both for one record,
    // whose notice stands. The method then can't say now whether alice paid: what alice's
    // proof would ask isn't known, so carol's, which asks nothing, doesn't clear the notice,
    // whichever came first (Paykit spec 8.4, "Who paid").
    for carol_first in [false, true] {
        let w = World::new();
        let (mut shop, record) = alice_and_carol_on_a_second_endpoint(&w, carol_first).await;
        assert_eq!(pick_notices(&mut shop, record).await, 1, "{carol_first}");
        w.rail.set_paid_by_unanswered(w.alice_id(), true);
        shop.receive(None).await.unwrap();
        let waiting = shop.waiting_proofs().await.unwrap();
        assert!(
            waiting
                .iter()
                .any(|p| p.sender == w.alice_id() && p.wait == ProofWait::MethodUnavailable),
            "{carol_first}: {waiting:?}"
        );
        assert_eq!(pick_notices(&mut shop, record).await, 1, "{carol_first}");
    }
}

#[tokio::test]
async fn test_waiting_proofs_proof_named_once_in_its_receive_step() {
    // Alice's proof arrives while the method answers every lookup but one. Whichever lookup
    // fails, the step that takes her proof asks the method once and acts on that answer: a
    // failure there keeps the proof with no record yet, an answer keeps it for its record, and her record opens (Paykit spec
    // 8.4, "Opened once verified"; Paykit wire 1.5).
    let lookups = {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        paid(&w, &mut wallet, &mut shop).await;
        let before = w.rail.settlement_lookups();
        for _ in 0..3 {
            shop.receive(None).await.unwrap();
        }
        w.rail.settlement_lookups() - before
    };
    assert!(lookups > 1);
    for after in 0..lookups {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        paid(&w, &mut wallet, &mut shop).await;
        let before = w.rail.settlement_lookups();
        w.rail.fail_settlement_lookup(after);
        for _ in 0..3 {
            shop.receive(None).await.unwrap();
        }
        assert!(w.rail.settlement_lookups() - before > after, "{after}");
        let sales = shop.payee_activity().await.unwrap();
        assert_eq!(sales.len(), 1, "{after}/{lookups}: {sales:?}");
        assert_eq!(sales[0].payer, w.alice_id(), "{after}");
    }
}

/// The endpoint of the kept proofs whose settlement the method can't name now, in the
/// tests below.
const UNNAMED_ON: &str = "btc-onchain";

/// Carol sends bob's shop a proof of a made-up payment `tx` on [`UNNAMED_ON`].
fn made_up_by_carol(w: &World, shop: &Paykit, tx: &str) {
    made_up_on(w, shop, &w.carol, tx);
}

/// `signer`'s wallet sends bob's shop a proof of a made-up payment `tx` on [`UNNAMED_ON`].
fn made_up_on(
    w: &World,
    shop: &Paykit,
    signer: &pubky_dispatch_client::testing::TestSigner,
    tx: &str,
) {
    made_up_at(w, shop, signer, tx, UNNAMED_ON);
}

/// [`made_up_on`], on the endpoint `on`.
fn made_up_at(
    w: &World,
    shop: &Paykit,
    signer: &pubky_dispatch_client::testing::TestSigner,
    tx: &str,
    on: &str,
) {
    let body = paykit_lib::bodies::PaymentProof {
        attempt_id: paykit_lib::AttemptId::generate().unwrap(),
        billing_period: None,
        payment_endpoint_identifier: endpoint(on),
        payment_app_id: shop.app_id(),
        list_version: None,
        amount: Some(btc("0.0015")),
        allowance_id: None,
        label: None,
        payment_reference: None,
        proof: serde_json::json!({ "rail": "fake", "tx": tx })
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

/// A world with alice's and carol's wallets and bob's shop, where carol's proof of a made-up
/// payment is kept with no record yet while the method can't say which settlement it names.
async fn carol_kept_unnamed(w: &World) -> (Paykit, Paykit) {
    let wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    w.rail.settlement_not_now_on(UNNAMED_ON, true);
    made_up_by_carol(w, &shop, "carol-made-up");
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 1);
    (wallet, shop)
}

#[tokio::test]
async fn test_waiting_proofs_pick_waits_while_a_kept_proof_is_unnamed() {
    // Carol's proof is kept with no record yet while the method can't say which settlement
    // it names; alice pays. Carol's proof may be of alice's settlement, so no pick is taken
    // and alice's record opens by no receive and no credit meanwhile (Paykit spec 8.4, "Who
    // paid").
    let w = World::new();
    w.rail.state_no_payer(true);
    let (mut wallet, mut shop) = carol_kept_unnamed(&w).await;
    paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    let alice = shop
        .waiting_proofs()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.sender == w.alice_id())
        .unwrap();
    assert_eq!(alice.wait, ProofWait::MethodUnavailable);
    let picked = shop
        .pick_payer(
            &alice.record,
            &alice.sender,
            &alice.msg_id,
            UserConfirmed::new(),
        )
        .await;
    assert!(picked.is_err(), "{picked:?}");
    shop.receive(None).await.unwrap();
    assert!(shop.payee_activity().await.unwrap().is_empty());
    let credited = shop.confirm_payment(&alice.record).await;
    assert!(!matches!(credited, Ok(Some(_))), "{credited:?}");
    assert!(shop.payee_activity().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_waiting_proofs_pick_opens_once_the_unnamed_proof_names_another() {
    // As above; the method then names carol's proof a settlement of its own, alice's pick
    // is offered and taken, and at the next receive alice's record opens on the pick.
    let w = World::new();
    w.rail.state_no_payer(true);
    let (mut wallet, mut shop) = carol_kept_unnamed(&w).await;
    paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    w.rail.settlement_not_now_on(UNNAMED_ON, false);
    shop.receive(None).await.unwrap();
    assert_eq!(pick_offered(&mut shop).await, Some(vec![w.alice_id()]));
    let alice = shop
        .waiting_proofs()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.sender == w.alice_id())
        .unwrap();
    shop.pick_payer(
        &alice.record,
        &alice.sender,
        &alice.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 0);
    let sales = shop.payee_activity().await.unwrap();
    assert!(
        sales
            .iter()
            .any(|s| s.record == alice.record && s.payer == w.alice_id()),
        "{sales:?}"
    );
}

#[tokio::test]
async fn test_waiting_proofs_unnamed_copy_named_later_joins_the_pick() {
    // Carol's copy of alice's proof, on another endpoint, is kept with no record yet while
    // the method can't say which settlement it names. Alice isn't offered alone to be picked meanwhile; once
    // the method names the copy's settlement, alice's, both senders are offered (Paykit spec
    // 8.4, "Who paid").
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    w.rail.settlement_not_now_on(UNNAMED_ON, true);
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    copy_on_endpoint(&w, &shop, attempt, &w.carol, UNNAMED_ON).await;
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 1);
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(waiting[0].wait, ProofWait::MethodUnavailable);
    w.rail.settlement_not_now_on(UNNAMED_ON, false);
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    let alice = waiting.iter().find(|p| p.sender == w.alice_id()).unwrap();
    let mut senders = vec![w.alice_id(), w.carol_id()];
    senders.sort_unstable();
    assert_eq!(alice.wait, ProofWait::PayerToPick { senders });
    assert!(shop.payee_activity().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_waiting_proofs_unnamed_proof_holds_no_stated_or_requested_credit() {
    // With carol's proof kept unnamed, a payment the method states alice made opens her
    // record, and a requested payment is credited: only what a pick or the user decides
    // waits on that proof (Paykit spec 8.4, "Who paid"; 8.1 step 4).
    let w = World::new();
    let (mut wallet, mut shop) = carol_kept_unnamed(&w).await;
    paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].payer, w.alice_id());
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", pubky_dispatch_client::clock::Clock::now_ms(&*w.clock)),
    )
    .await;
    wallet.receive(None).await.unwrap();
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    shop.receive(None).await.unwrap();
    let requested = shop
        .payee_activity()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.record != sales[0].record)
        .unwrap();
    if requested.status != PayeeStatus::Receipted {
        assert!(shop
            .confirm_payment(&requested.record)
            .await
            .unwrap()
            .is_some());
    }
    assert_eq!(unnamed(&shop).await, 1);
}

/// The `msg_id` of the proof alice's wallet sent bob.
async fn sent_proof_id(w: &World, wallet: &Paykit) -> String {
    wallet
        .app()
        .sent_to(&w.bob_id(), 0, u64::MAX)
        .await
        .unwrap()
        .into_iter()
        .find(|m| m.kind == "paykit.payment_proof")
        .unwrap()
        .msg_id
}

#[tokio::test]
async fn test_waiting_proofs_unnamed_proof_counted_once_the_kept_opening_is_dropped() {
    // As above: alice's opening batch is kept, 63 more of her proofs are kept and one is
    // kept with no record yet. Then the client drops the opening batch: her opening proof
    // counts in the bounds again, 65 in all, and the earliest of hers goes, counted in her
    // mark, so she holds 64 (Paykit spec 8.1, "Replies before their record"; 8.4, "Opened
    // once verified").
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut other = w
        .join(&w.bob, "other", AppScopes::new().request().build().unwrap())
        .await;
    let (attempt, alice) = picked_alice(&w, &mut wallet, &mut shop).await;
    over_quota(&w, 1);
    assert!(shop.confirm_payment(&alice.record).await.is_err());
    for n in 0..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER - 1 {
        made_up_proof(&w, &shop, n);
    }
    over_quota(&w, 40);
    shop.receive(None).await.unwrap();
    w.rail.settlement_not_now(true);
    made_up_proof(&w, &shop, paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER);
    over_quota(&w, 40);
    shop.receive(None).await.unwrap();
    assert_eq!(crate::stored::kept(&shop, "ob/").await.len(), 1);
    assert_eq!(unnamed(&shop).await, 1);
    // Let bob's other app take the faults still queued for the quota.
    let before = w.bob.dispatch().applied().len();
    let _ = other
        .send_request(
            w.carol_id(),
            crate::common::draft("1", pubky_dispatch_client::clock::Clock::now_ms(&*w.clock)),
        )
        .await;
    for _ in 0..200 {
        if w.bob.dispatch().applied().len() > before {
            break;
        }
        let _ = other.flush().await;
    }
    assert!(w.bob.dispatch().applied().len() > before);
    no_longer_confirmed(&w, attempt);
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
            current: serde_json::Value::Null,
        });
    shop.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    assert!(crate::stored::kept(&shop, "ob/").await.is_empty());
    assert_eq!(
        crate::stored::kept(&shop, "pr/").await.len(),
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER
    );
    assert_eq!(unnamed(&shop).await, 1);
    assert_eq!(
        crate::common::mark_senders(&shop, "pd/").await,
        vec![w.alice_id()]
    );
}

#[tokio::test]
async fn test_waiting_proofs_proof_stored_for_unknown_lists_opens_once_they_are_known() {
    // Alice's proof, which the method names and whose payer it states, is stored only
    // because the shop's copy of the lists isn't known. Once they are known, 64 later proofs
    // of hers are kept before her stored proof runs again: with it she holds 65 replies
    // before their record, and the earliest, her stored proof, goes as the bounds on kept
    // replies select, counted in her mark. She is asked for it, and her copy sent again
    // opens its record (Paykit spec 8.1, "Replies before their record"; 8.4, "Opened once
    // verified").
    let w = World::new();
    w.rail.state_no_payer(true);
    let lists = std::sync::Arc::new(crate::common::ListsStore::default());
    let mut wallet = w.wallet("wallet").await;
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
    w.rail.state_payer(&attempt, w.alice_id());
    lists.lists_unknown(true);
    shop.receive(None).await.unwrap();
    w.clock.advance_ms(25 * HOUR_MS);
    shop.receive(None).await.unwrap();
    assert_eq!(shop.app_mut().parked_entries().await.unwrap().len(), 1);
    lists.lists_unknown(false);
    for n in 0..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
        unconfirmed_proof(&w, &shop, &w.alice, &format!("kept-{n}"));
    }
    assert_eq!(shop.receive(None).await.unwrap().resends, 1);
    assert!(shop.app_mut().parked_entries().await.unwrap().is_empty());
    assert_eq!(
        crate::stored::kept(&shop, "pr/").await.len(),
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER
    );
    assert_eq!(
        crate::common::mark_senders(&shop, "pd/").await,
        vec![w.alice_id()]
    );
    assert!(shop.payee_activity().await.unwrap().is_empty());
    wallet.receive(None).await.unwrap();
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert!(
        sales
            .iter()
            .any(|s| s.payer == w.alice_id() && s.status == PayeeStatus::ProofReceived),
        "{sales:?}"
    );
}

#[tokio::test]
async fn test_waiting_proofs_unnamed_proof_dropped_first_for_the_sender_bound_then_resent() {
    // Alice's proof is kept with no record yet, then 64 later proofs of hers are kept the
    // same way: past her bound, her earliest goes, as any kept reply, counted in her mark.
    // Once the method answers, she is asked for it, and her copy sent again is taken and
    // opens its record (Paykit spec 8.1, "Replies before their record"; 8.4, "Opened once
    // verified").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.rail.settlement_not_now(true);
    paid(&w, &mut wallet, &mut shop).await;
    let msg_id = sent_proof_id(&w, &wallet).await;
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 1);
    for n in 0..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
        made_up_proof(&w, &shop, n);
    }
    shop.receive(None).await.unwrap();
    assert_eq!(
        unnamed(&shop).await,
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER
    );
    assert_eq!(
        crate::common::mark_senders(&shop, "pd/").await,
        vec![w.alice_id()]
    );
    assert!(shop.payee_activity().await.unwrap().is_empty());
    // The method names no settlement for the made-up proofs, so they go, and her proof
    // sent again is taken as a new message.
    w.rail.settlement_not_now(false);
    let mut applied = false;
    for _ in 0..4 {
        shop.receive(None).await.unwrap();
        wallet.receive(None).await.unwrap();
        applied |= shop.receive(None).await.unwrap().applied.contains(&msg_id);
    }
    assert!(applied);
    assert_eq!(unnamed(&shop).await, 0);
    let sales = shop.payee_activity().await.unwrap();
    assert!(sales.iter().any(|s| s.payer == w.alice_id()), "{sales:?}");
}

#[tokio::test]
async fn test_waiting_proofs_kept_reply_dropped_first_for_later_unnamed_proofs() {
    // Alice's proof kept for its record comes first, then 64 later proofs of hers kept with
    // no record yet: past her bound, the earliest goes whichever kind it is, her proof kept
    // for its record, counted in her mark (Paykit spec 8.1, "Replies before their record").
    let w = World::new();
    w.rail.state_no_payer(true);
    let _wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    unconfirmed_proof(&w, &shop, &w.alice, "kept-0");
    shop.receive(None).await.unwrap();
    assert_eq!(crate::stored::kept(&shop, "pr/").await.len(), 1);
    assert_eq!(unnamed(&shop).await, 0);
    w.rail.settlement_not_now_on(UNNAMED_ON, true);
    for n in 0..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
        made_up_on(&w, &shop, &w.alice, &format!("unnamed-{n}"));
    }
    shop.receive(None).await.unwrap();
    assert_eq!(
        crate::stored::kept(&shop, "pr/").await.len(),
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER
    );
    assert_eq!(
        unnamed(&shop).await,
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER
    );
    assert_eq!(
        crate::common::mark_senders(&shop, "pd/").await,
        vec![w.alice_id()]
    );
}

#[tokio::test]
async fn test_waiting_proofs_unnamed_proofs_dropped_from_the_largest_sender_past_the_total() {
    // 64 of alice's proofs and 63 of carol's are kept with no record yet, then two of dave's:
    // 129 in all, one past the total bound. The earliest of the largest sender's goes,
    // alice's, counted in her mark (Paykit spec 8.1, "Replies before their record").
    let w = World::new();
    let _wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let (dave, _dave_wallet) =
        crate::allowances::dave_app(&w, "wallet", AppScopes::new().pay().build().unwrap()).await;
    w.rail.settlement_not_now(true);
    for n in 0..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
        made_up_proof(&w, &shop, n);
    }
    for n in 0..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER - 1 {
        made_up_by_carol(&w, &shop, &format!("carol-{n}"));
    }
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, paykit_sdk::MAX_KEPT_REPLIES - 1);
    made_up_on(&w, &shop, &dave, "dave-0");
    made_up_on(&w, &shop, &dave, "dave-1");
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, paykit_sdk::MAX_KEPT_REPLIES);
    assert_eq!(
        crate::common::mark_senders(&shop, "pd/").await,
        vec![w.alice_id()]
    );
}

#[tokio::test]
async fn test_waiting_proofs_unnamed_proof_named_but_unconfirmed_stays_kept_under_its_record() {
    // Alice's proof is kept with no record yet. The method then names its settlement but
    // can't say who paid: the proof is filed under its record, still one kept reply, and
    // opens nothing. Once the method states her payment, it opens the record (Paykit spec
    // 8.4, "Opened once verified").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.rail.settlement_not_now(true);
    paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 1);
    w.rail.set_paid_by_unanswered(w.alice_id(), true);
    w.rail.settlement_not_now(false);
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 0);
    assert_eq!(crate::stored::kept(&shop, "pr/").await.len(), 1);
    assert!(shop.payee_activity().await.unwrap().is_empty());
    // The method then can't say again which settlement it names: the proof stays where it
    // is filed.
    w.rail.settlement_not_now(true);
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 0);
    assert_eq!(crate::stored::kept(&shop, "pr/").await.len(), 1);
    w.rail.settlement_not_now(false);
    w.rail.set_paid_by_unanswered(w.alice_id(), false);
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert!(sales.iter().any(|s| s.payer == w.alice_id()), "{sales:?}");
    assert!(crate::stored::kept(&shop, "pr/").await.is_empty());
}

#[tokio::test]
async fn test_waiting_proofs_unnamed_proof_of_a_blocked_sender_opens_once_unblocked() {
    // Alice's proof is kept with no record yet; the user blocks her. Once the method names
    // its settlement, the proof is filed under its record and opens nothing while she is
    // shown blocked; once unblocked, it opens the record for her (Paykit spec 8.4, "Opened
    // once verified"; 8.1).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(&w).await;
    w.rail.settlement_not_now(true);
    paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 1);
    shop.block(&w.alice_id()).await.unwrap();
    w.rail.settlement_not_now(false);
    shop.receive(None).await.unwrap();
    assert!(shop.payee_activity().await.unwrap().is_empty());
    assert_eq!(unnamed(&shop).await, 0);
    assert_eq!(crate::stored::kept(&shop, "pr/").await.len(), 1);
    shop.unblock(&w.alice_id()).await.unwrap();
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert!(sales.iter().any(|s| s.payer == w.alice_id()), "{sales:?}");
}

#[tokio::test]
async fn test_waiting_proofs_unnamed_proof_carried_by_a_backup_opens_after_the_restore() {
    // Bob's shop keeps alice's proof with no record yet and is backed up. The app restored
    // from the backup keeps it the same way, and once the method names its settlement, it
    // opens the record (Paykit spec 8.4, "Opened once verified"; Dispatch spec 12.4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.rail.settlement_not_now(true);
    paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 1);
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let mut restored = Paykit::restore(
        w.env(&w.bob, crate::common::store()),
        paykit_sdk::PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::rail::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    assert_eq!(unnamed(&restored).await, 1);
    w.rail.settlement_not_now(false);
    for _ in 0..3 {
        restored.receive(None).await.unwrap();
    }
    assert_eq!(unnamed(&restored).await, 0);
    let sales = restored.payee_activity().await.unwrap();
    assert!(sales.iter().any(|s| s.payer == w.alice_id()), "{sales:?}");
}

#[tokio::test]
async fn test_waiting_proofs_unnamed_copies_under_two_msg_ids_credit_once() {
    // Alice's proof and a copy of it under another `msg_id` are both kept with no record
    // yet. Once the method names their one settlement, both are filed under its record, and
    // the record opens once, credited once (Paykit spec 8.4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.rail.settlement_not_now(true);
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    copy_with_msg_id(
        &w,
        &shop,
        attempt,
        &w.alice,
        "5f0c3b4e-1d2a-4c6b-9e7f-0a1b2c3d4e5f",
    )
    .await;
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 2);
    w.rail.settlement_not_now(false);
    for _ in 0..3 {
        shop.receive(None).await.unwrap();
    }
    assert_eq!(unnamed(&shop).await, 0);
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].payer, w.alice_id());
    let record = sales[0].record;
    let receipt = shop.confirm_payment(&record).await.unwrap().unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].status, PayeeStatus::Receipted);
    let again = shop.confirm_payment(&record).await.unwrap().unwrap();
    assert_eq!(again, receipt);
    assert!(crate::stored::kept(&shop, "pr/").await.is_empty());
}

/// Bob's shop with alice's proof kept with no record yet while the method can't say which
/// settlement it names, the method unable to say who paid, beside 63 later proofs of hers
/// and 64 of carol's kept the same way: alice holds 64, the pool 128. Returns the wallet,
/// the shop and the `msg_id` of alice's proof.
async fn full_pool_with_alice_unnamed(w: &World) -> (Paykit, Paykit, String) {
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    w.rail.set_paid_by_unanswered(w.alice_id(), true);
    w.rail.settlement_not_now_on("btc-lightning-bolt12", true);
    w.rail.settlement_not_now_on(UNNAMED_ON, true);
    paid(w, &mut wallet, &mut shop).await;
    let msg_id = sent_proof_id(w, &wallet).await;
    shop.receive(None).await.unwrap();
    for n in 0..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER - 1 {
        made_up_on(w, &shop, &w.alice, &format!("alice-{n}"));
    }
    for n in 0..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
        made_up_by_carol(w, &shop, &format!("carol-{n}"));
    }
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, paykit_sdk::MAX_KEPT_REPLIES);
    assert!(crate::stored::kept(&shop, "pd/").await.is_empty());
    (wallet, shop, msg_id)
}

#[tokio::test]
async fn test_waiting_proofs_unnamed_proof_filed_in_place_in_a_full_pool() {
    // With alice at 64 and the pool at 128, the method names her proof's settlement 20 days
    // after its acceptance: the proof takes its record key in place, one kept reply before
    // and after, nothing dropped and no mark. It then waits under its record, and is given
    // up 30 days after its original acceptance, the host told (Paykit spec 8.4, "Opened once
    // verified"; 8.1, "Replies before their record").
    let w = World::new();
    let (_wallet, mut shop, msg_id) = full_pool_with_alice_unnamed(&w).await;
    w.clock.advance_ms(20 * 24 * HOUR_MS);
    w.rail.settlement_not_now_on("btc-lightning-bolt12", false);
    shop.receive(None).await.unwrap();
    assert_eq!(
        crate::stored::kept(&shop, "pr/").await.len(),
        paykit_sdk::MAX_KEPT_REPLIES
    );
    assert_eq!(unnamed(&shop).await, paykit_sdk::MAX_KEPT_REPLIES - 1);
    assert!(crate::stored::kept(&shop, "pd/").await.is_empty());
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(waiting[0].sender, w.alice_id());
    w.clock.advance_ms(11 * 24 * HOUR_MS);
    shop.receive(None).await.unwrap();
    assert!(shop.waiting_proofs().await.unwrap().is_empty());
    assert!(shop.notices().await.unwrap().iter().any(|n| {
        n.kind == NoticeKind::MessageGivenUp
            && n.counterparty == Some(w.alice_id())
            && n.msg_id.as_deref() == Some(msg_id.as_str())
    }));
}

#[tokio::test]
async fn test_waiting_proofs_unnamed_proof_survives_a_restore_before_and_after_it_is_filed() {
    // The full pool is backed up before alice's proof is filed under its record and after:
    // an app restored from either holds it, with no record yet or under its record, and
    // once the method states her payment, it opens her record (Paykit spec 8.4, "Opened once
    // verified"; Dispatch spec 12.4).
    let w = World::new();
    let (_wallet, mut shop, _) = full_pool_with_alice_unnamed(&w).await;
    let before = shop.backup().await.unwrap();
    w.rail.settlement_not_now_on("btc-lightning-bolt12", false);
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, paykit_sdk::MAX_KEPT_REPLIES - 1);
    let after = shop.backup().await.unwrap();
    drop(shop);
    for (backup, unnamed_restored) in [
        (&before, paykit_sdk::MAX_KEPT_REPLIES),
        (&after, paykit_sdk::MAX_KEPT_REPLIES - 1),
    ] {
        w.rail.settlement_not_now_on("btc-lightning-bolt12", true);
        w.rail.set_paid_by_unanswered(w.alice_id(), true);
        let mut restored = Paykit::restore(
            w.env(&w.bob, crate::common::store()),
            paykit_sdk::PaykitConfig::default(),
            backup,
            std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::rail::Rail>,
            w.timer(),
        )
        .await
        .unwrap();
        restored.receive(None).await.unwrap();
        assert_eq!(unnamed(&restored).await, unnamed_restored);
        assert_eq!(
            crate::stored::kept(&restored, "pr/").await.len(),
            paykit_sdk::MAX_KEPT_REPLIES
        );
        w.rail.settlement_not_now_on("btc-lightning-bolt12", false);
        w.rail.set_paid_by_unanswered(w.alice_id(), false);
        for _ in 0..3 {
            restored.receive(None).await.unwrap();
        }
        let sales = restored.payee_activity().await.unwrap();
        assert!(sales.iter().any(|s| s.payer == w.alice_id()), "{sales:?}");
    }
}

#[tokio::test]
async fn test_waiting_proofs_unnamed_proof_not_given_up_while_records_unlisted() {
    // Alice's proof is kept with no record yet past its 30 days while the shop's copy of its
    // records may lack some: it isn't given up meanwhile, as a kept reply whose record is
    // absent isn't; once the records are listed, it is given up, the host told (Paykit spec
    // 8.1, "Records not listed yet"; 8.4, "Opened once verified").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.rail.settlement_not_now(true);
    paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 1);
    w.clock
        .advance_ms(paykit_sdk::KEPT_MESSAGE_MS + pubky_dispatch_core::records::DAY_MS);
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let now = pubky_dispatch_client::clock::Clock::now_ms(&*w.clock);
    w.bob.dispatch().push_missed(1, now - 1_000, now);
    crate::allowances::fail_paykit_listing(
        &w.bob,
        crate::certificate::client_listing_requests(shop.app().cert()),
    );
    let got = shop.receive(None).await.unwrap();
    assert!(got.records_unlisted.is_some(), "{got:?}");
    assert_eq!(unnamed(&shop).await, 1);
    shop.receive(None).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 0);
    assert!(shop
        .notices()
        .await
        .unwrap()
        .iter()
        .any(|n| n.kind == NoticeKind::MessageGivenUp && n.counterparty == Some(w.alice_id())));
}

/// The `msg_id` of the proof `shop`'s payee record `record` holds.
async fn record_proof_msg_id(shop: &Paykit, record: &[u8; 32]) -> String {
    let held = shop.app().shared_record(record).await.unwrap().unwrap();
    paykit_lib::records::ActivityRecord::read(
        held.content.value().unwrap(),
        &shop.identity(),
        paykit_lib::records::ActivitySide::Payee,
    )
    .unwrap()
    .proof
    .unwrap()
    .message()
    .msg_id
    .clone()
}

#[tokio::test]
async fn test_waiting_proofs_earliest_proof_opens_though_kept_with_no_record_yet() {
    // Alice's proof is kept with no record yet. The method then names settlements again,
    // and a copy of her proof under another `msg_id` arrives and is kept under its record.
    // The earliest her inbox accepted opens the record, her first proof, filed under the
    // record in the same receive, not the later copy (Paykit spec 8.4, "Opened once
    // verified").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.rail.settlement_not_now(true);
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    let first = sent_proof_id(&w, &wallet).await;
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 1);
    w.rail.settlement_not_now(false);
    copy_with_msg_id(
        &w,
        &shop,
        attempt,
        &w.alice,
        "5f0c3b4e-1d2a-4c6b-9e7f-0a1b2c3d4e60",
    )
    .await;
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(record_proof_msg_id(&shop, &sales[0].record).await, first);
}

#[tokio::test]
async fn test_waiting_proofs_alternating_answers_give_up_once_at_thirty_days() {
    // Alice's proof is kept with no record yet; around its 30 days the method answers "not
    // now", then names its settlement, then "not now" again. Once named it stays under its
    // record, and it is given up once, the host told, 30 days after its original acceptance
    // (Paykit spec 8.4, "Opened once verified").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.rail.set_paid_by_unanswered(w.alice_id(), true);
    w.rail.settlement_not_now(true);
    paid(&w, &mut wallet, &mut shop).await;
    let msg_id = sent_proof_id(&w, &wallet).await;
    shop.receive(None).await.unwrap();
    w.clock.advance_ms(29 * 24 * HOUR_MS);
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 1);
    w.rail.settlement_not_now(false);
    w.clock.advance_ms(12 * HOUR_MS);
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 0);
    assert_eq!(crate::stored::kept(&shop, "pr/").await.len(), 1);
    w.rail.settlement_not_now(true);
    w.clock.advance_ms(6 * HOUR_MS);
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 0);
    assert_eq!(crate::stored::kept(&shop, "pr/").await.len(), 1);
    let given_up = |notices: &[paykit_sdk::Notice]| {
        notices
            .iter()
            .filter(|n| {
                n.kind == NoticeKind::MessageGivenUp && n.msg_id.as_deref() == Some(msg_id.as_str())
            })
            .count()
    };
    assert_eq!(given_up(&shop.notices().await.unwrap()), 0);
    w.clock.advance_ms(12 * HOUR_MS);
    shop.receive(None).await.unwrap();
    assert!(crate::stored::kept(&shop, "pr/").await.is_empty());
    assert_eq!(given_up(&shop.notices().await.unwrap()), 1);
    w.rail.settlement_not_now(false);
    shop.receive(None).await.unwrap();
    assert_eq!(given_up(&shop.notices().await.unwrap()), 1);
}

#[tokio::test]
async fn test_waiting_proofs_credit_waits_while_a_credited_proof_is_unnamed() {
    // Alice's record opens with a credit the user confirmed without a mark; carol's copy,
    // on another endpoint, waits. The method then can't say which settlement alice's proof
    // names, and states that carol paid: whether alice's record credits the settlement can't
    // be told, so carol's record opens with no credit and its credit waits for the user,
    // shown that the settlement may be credited already (Paykit spec 8.1 step 4; 8.4,
    // "Opened once verified" and "Who paid").
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    copy_on_endpoint(&w, &shop, attempt, &w.carol, UNNAMED_ON).await;
    shop.receive(None).await.unwrap();
    let alice = shop
        .waiting_proofs()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.sender == w.alice_id())
        .unwrap();
    shop.pick_payer(
        &alice.record,
        &alice.sender,
        &alice.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::TooLarge,
            current: serde_json::Value::Null,
        });
    let details =
        paykit_sdk::ReceiptDetails::new().with_unmarked_credit_confirmed(UserConfirmed::new());
    assert!(shop
        .confirm_payment_with(&alice.record, details)
        .await
        .unwrap()
        .is_some());
    w.rail.settlement_not_now_on("btc-lightning-bolt12", true);
    w.rail.state_payer(&attempt, w.carol_id());
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    let sales = shop.payee_activity().await.unwrap();
    let carol = sales.iter().find(|s| s.payer == w.carol_id()).unwrap();
    let credited = shop.confirm_payment(&carol.record).await;
    assert!(
        matches!(&credited, Err(e) if e.refusal() == Some(&Refusal::MaybeCredited)),
        "{credited:?}"
    );
    w.rail.settlement_not_now_on("btc-lightning-bolt12", false);
    let sales = shop.payee_activity().await.unwrap();
    let credited: Vec<_> = sales
        .iter()
        .filter(|s| s.status == PayeeStatus::Receipted)
        .map(|s| s.payer)
        .collect();
    assert_eq!(credited, vec![w.alice_id()], "{sales:?}");
}

#[tokio::test]
async fn test_waiting_proofs_pick_stands_over_a_later_proof_of_another_sender() {
    // The user picks alice; carol's copy of her proof arrives before the record opens. The
    // pick names alice's proof, which still waits, so the record opens for alice at that
    // receive (Paykit spec 8.4, "Who paid").
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let (attempt, alice) = picked_alice(&w, &mut wallet, &mut shop).await;
    copied_by_carol(&w, &shop, attempt).await;
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].record, alice.record);
    assert_eq!(sales[0].payer, w.alice_id());
}

#[tokio::test]
async fn test_waiting_proofs_pick_stands_over_a_later_proof_filed_under_its_record() {
    // As above, carol's copy kept with no record yet while the method can't say which
    // settlement it names: the pick waits meanwhile, and once the copy is filed under the
    // picked record the record opens for alice, as for a copy that arrives named (Paykit
    // spec 8.4, "Opened once verified" and "Who paid").
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let (attempt, alice) = picked_alice(&w, &mut wallet, &mut shop).await;
    w.rail.settlement_not_now(true);
    copied_by_carol(&w, &shop, attempt).await;
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 1);
    assert!(shop.payee_activity().await.unwrap().is_empty());
    w.rail.settlement_not_now(false);
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].record, alice.record);
    assert_eq!(sales[0].payer, w.alice_id());
}

#[tokio::test]
async fn test_waiting_proofs_parked_copy_restored_waits_for_an_earlier_unnamed_proof() {
    // Alice's proof is kept with no record yet. A copy of it under another `msg_id` is held
    // by the client while the shop's copy of the lists isn't known, and the shop is backed
    // up and restored. Once the method names settlements again, the earliest her inbox
    // accepted opens the record, her first proof, not the copy taken after the restore
    // (Paykit spec 8.4, "Opened once verified"; Dispatch spec 12.4).
    let w = World::new();
    let lists = std::sync::Arc::new(crate::common::ListsStore::default());
    let mut wallet = w.wallet("wallet").await;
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
    w.rail.settlement_not_now(true);
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    let first = sent_proof_id(&w, &wallet).await;
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 1);
    copy_with_msg_id(
        &w,
        &shop,
        attempt,
        &w.alice,
        "5f0c3b4e-1d2a-4c6b-9e7f-0a1b2c3d4e61",
    )
    .await;
    lists.lists_unknown(true);
    shop.receive(None).await.unwrap();
    w.clock.advance_ms(25 * HOUR_MS);
    shop.receive(None).await.unwrap();
    assert_eq!(shop.app_mut().parked_entries().await.unwrap().len(), 1);
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let mut shop = Paykit::restore(
        w.env(&w.bob, crate::common::store()),
        paykit_sdk::PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::rail::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_eq!(unnamed(&shop).await, 1);
    w.rail.settlement_not_now(false);
    shop.receive(None).await.unwrap();
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(record_proof_msg_id(&shop, &sales[0].record).await, first);
}

#[tokio::test]
async fn test_waiting_proofs_unnamed_answer_asked_once_per_receive() {
    // Alice's proof waits under its record, unconfirmed; the method then can't say which
    // settlement it names. Each receive asks the method about it once, and acts on that one
    // answer throughout (Paykit spec 8.4, "Opened once verified").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.rail.set_paid_by_unanswered(w.alice_id(), true);
    paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    assert_eq!(crate::stored::kept(&shop, "pr/").await.len(), 1);
    w.rail.settlement_not_now(true);
    for _ in 0..2 {
        let before = w.rail.settlement_lookups();
        shop.receive(None).await.unwrap();
        assert_eq!(w.rail.settlement_lookups() - before, 1);
    }
}

#[tokio::test]
async fn test_waiting_proofs_kept_opening_holds_while_its_proof_is_unnamed() {
    // Carol's copy on another endpoint is picked and its opening write kept for the quota.
    // The method then can't say which settlement carol's proof names, and states alice
    // paid: carol's kept batch still holds the settlement, so alice's record doesn't open
    // over it (Paykit spec 8.4, "Who paid").
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    copy_on_endpoint(&w, &shop, attempt, &w.carol, UNNAMED_ON).await;
    shop.receive(None).await.unwrap();
    let carol = shop
        .waiting_proofs()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.sender == w.carol_id())
        .unwrap();
    shop.pick_payer(
        &carol.record,
        &carol.sender,
        &carol.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    over_quota(&w, 40);
    shop.receive(None).await.unwrap();
    let kept_batches = crate::stored::kept(&shop, "hw/").await;
    assert_eq!(kept_batches.len(), 1);
    w.rail.settlement_not_now_on(UNNAMED_ON, true);
    w.rail.state_payer(&attempt, w.alice_id());
    shop.receive(None).await.unwrap();
    assert_eq!(crate::stored::kept(&shop, "hw/").await, kept_batches);
    assert!(crate::stored::kept(&shop, "ob/").await.is_empty());
    let alice = shop
        .waiting_proofs()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.sender == w.alice_id())
        .unwrap();
    assert_eq!(alice.wait, ProofWait::OpeningPending);
}

/// Bob's shop holding alice's proof kept with no record yet while the method can't say
/// which settlement it names, and a copy of it under another `msg_id`, not received yet;
/// the method then names settlements again. `scopes` are the shop's. Returns the shop and
/// the `msg_id` of alice's first proof.
async fn unnamed_then_copy(w: &World, scopes: paykit_sdk::RequestedScopes) -> (Paykit, String) {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.join(&w.bob, "shop", scopes).await;
    w.rail.settlement_not_now(true);
    let attempt = paid(w, &mut wallet, &mut shop).await;
    let first = sent_proof_id(w, &wallet).await;
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 1);
    copy_with_msg_id(
        w,
        &shop,
        attempt,
        &w.alice,
        "5f0c3b4e-1d2a-4c6b-9e7f-0a1b2c3d4e71",
    )
    .await;
    (shop, first)
}

/// The one payee record of `shop` holds the proof `first`.
async fn opened_with(shop: &Paykit, first: &str) {
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(record_proof_msg_id(shop, &sales[0].record).await, first);
}

#[tokio::test]
async fn test_waiting_proofs_block_after_a_restore_opens_with_the_earliest_proof() {
    // Alice's proof is kept with no record yet, and the shop is restored. Its first read is
    // made by a block, which takes a later copy of her proof once the method names
    // settlements again: the passes after that read file her first proof under its record,
    // so the earliest her inbox accepted opens it, as after a receive (Paykit spec 8.4,
    // "Opened once verified").
    let w = World::new();
    let scopes = AppScopes::new()
        .request()
        .manage_contacts()
        .build()
        .unwrap();
    let (mut shop, first) = unnamed_then_copy(&w, scopes).await;
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let mut shop = Paykit::restore(
        w.env(&w.bob, crate::common::store()),
        paykit_sdk::PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::rail::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    w.rail.settlement_not_now(false);
    shop.block(&w.carol_id()).await.unwrap();
    opened_with(&shop, &first).await;
}

#[tokio::test]
async fn test_waiting_proofs_allowance_proposal_read_opens_with_the_earliest_proof() {
    // Alice's proof is kept with no record yet; an Allowance proposal makes the read that
    // takes a later copy of her proof once the method names settlements again. The passes
    // after that read file her first proof under its record, so the earliest her inbox
    // accepted opens it, as after a receive (Paykit spec 8.4, "Opened once verified").
    let w = World::new();
    let scopes = AppScopes::new().request().allowance().build().unwrap();
    let (mut shop, first) = unnamed_then_copy(&w, scopes).await;
    w.rail.settlement_not_now(false);
    let _ = Box::pin(shop.propose_allowance(
        w.alice_id(),
        paykit_sdk::AllowanceRole::Allowee,
        allowance_terms(),
    ))
    .await;
    opened_with(&shop, &first).await;
}

fn allowance_terms() -> paykit_lib::allowances::AllowanceTerms {
    paykit_lib::allowances::AllowanceTerms::from_json(&serde_json::json!({
        "asset": "btc",
        "per_payment_amount": { "minimum": "0.0001", "maximum": "0.01" },
        "period_limits": [],
        "lifetime_amount_limit": "0.10",
        "active_from": null,
        "expires_at": null,
        "allowed_payment_endpoint_identifiers": null
    }))
    .unwrap()
}

#[tokio::test]
async fn test_waiting_proofs_first_receive_asks_once() {
    // Alice's proof arrives while the method can't say which settlement it names. Its first
    // receive asks the method about it once, the receive step and every pass after the read
    // alike (Paykit spec 8.4, "Opened once verified").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.rail.settlement_not_now(true);
    paid(&w, &mut wallet, &mut shop).await;
    for _ in 0..3 {
        let before = w.rail.settlement_lookups();
        shop.receive(None).await.unwrap();
        assert_eq!(w.rail.settlement_lookups() - before, 1);
    }
    assert_eq!(unnamed(&shop).await, 1);
}

#[tokio::test]
async fn test_waiting_proofs_first_receive_opens_nothing_on_a_second_answer() {
    // Only the method's first answer about alice's new proof fails. Her first receive acts
    // on that answer throughout, so the proof is kept with no record yet and opens nothing
    // in that receive; the next receive asks again and opens it (Paykit spec 8.4, "Opened
    // once verified").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    paid(&w, &mut wallet, &mut shop).await;
    w.rail.fail_settlement_lookup(0);
    shop.receive(None).await.unwrap();
    assert!(shop.payee_activity().await.unwrap().is_empty());
    assert_eq!(unnamed(&shop).await, 1);
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 0);
    assert_eq!(shop.payee_activity().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_waiting_proofs_filed_proof_not_given_up_while_records_unlisted() {
    // Alice's proof waits under its record, unconfirmed, past its 30 days, and the method
    // then can't say which settlement it names, while the shop's copy of its records may
    // lack some: it isn't given up meanwhile, as a kept reply whose record is absent isn't;
    // once the records are listed, it is given up, the host told (Paykit spec 8.1, "Records
    // not listed yet").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.rail.set_paid_by_unanswered(w.alice_id(), true);
    paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    assert_eq!(crate::stored::kept(&shop, "pr/").await.len(), 1);
    assert_eq!(unnamed(&shop).await, 0);
    w.clock
        .advance_ms(paykit_sdk::KEPT_MESSAGE_MS + pubky_dispatch_core::records::DAY_MS);
    w.rail.settlement_not_now(true);
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let now = pubky_dispatch_client::clock::Clock::now_ms(&*w.clock);
    w.bob.dispatch().push_missed(1, now - 1_000, now);
    crate::allowances::fail_paykit_listing(
        &w.bob,
        crate::certificate::client_listing_requests(shop.app().cert()),
    );
    let got = shop.receive(None).await.unwrap();
    assert!(got.records_unlisted.is_some(), "{got:?}");
    assert_eq!(crate::stored::kept(&shop, "pr/").await.len(), 1);
    shop.receive(None).await.unwrap();
    shop.receive(None).await.unwrap();
    assert!(crate::stored::kept(&shop, "pr/").await.is_empty());
    assert!(shop
        .notices()
        .await
        .unwrap()
        .iter()
        .any(|n| n.kind == NoticeKind::MessageGivenUp && n.counterparty == Some(w.alice_id())));
}

#[tokio::test]
async fn test_waiting_proofs_opening_ends_a_pick_on_a_record_the_method_cant_name() {
    // Alice's proof names one endpoint, carol's copy another: two records of one settlement.
    // The user picks carol; the method then can't say which settlement carol's proof names,
    // and states alice paid, and the batch that would open alice's record is refused. The
    // pick of carol ends on the statement, the host told, though carol's record is known
    // only from its key: once the method names it again, carol is never credited (Paykit
    // spec 8.4, "Who paid").
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    copy_on_endpoint(&w, &shop, attempt, &w.carol, UNNAMED_ON).await;
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    let alice = waiting.iter().find(|p| p.sender == w.alice_id()).unwrap();
    let carol = waiting.iter().find(|p| p.sender == w.carol_id()).unwrap();
    let (_, carol) = (alice.record, carol.clone());
    shop.pick_payer(
        &carol.record,
        &carol.sender,
        &carol.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    w.rail.settlement_not_now_on(UNNAMED_ON, true);
    w.rail.state_payer(&attempt, w.alice_id());
    // The batch that would open alice's record is refused for good: only the statement
    // ends the pick.
    crate::common::refuse_writes(&w.bob, 1);
    let _ = shop.receive(None).await;
    assert!(shop
        .payee_activity()
        .await
        .unwrap()
        .iter()
        .all(|s| s.record != carol.record));
    assert!(shop
        .notices()
        .await
        .unwrap()
        .iter()
        .any(|n| n.kind == NoticeKind::PayerPickEnded
            && matches!(n.settlement,
                Some(SettlementSubject::PickEnded { record, .. }) if record == carol.record)));
    assert!(crate::stored::kept(&shop, "wp/").await.is_empty());
    w.rail.settlement_not_now_on(UNNAMED_ON, false);
    shop.receive(None).await.unwrap();
    assert!(shop.confirm_payment(&carol.record).await.unwrap().is_none());
    let sales = shop.payee_activity().await.unwrap();
    assert!(sales.iter().all(|s| s.payer == w.alice_id()), "{sales:?}");
}

#[tokio::test]
async fn test_waiting_proofs_pick_of_a_proof_given_up_unnamed_ends_with_it() {
    // The user picks alice; her proof is then given up at its 30 days while the method can't
    // say which settlement it names. The pick goes in the receive that gives the proof up,
    // the host told of both (Paykit spec 8.4, "Who paid").
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    picked_alice(&w, &mut wallet, &mut shop).await;
    assert_eq!(crate::stored::kept(&shop, "wp/").await.len(), 1);
    w.rail.settlement_not_now(true);
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    shop.receive(None).await.unwrap();
    assert!(crate::stored::kept(&shop, "pr/").await.is_empty());
    assert!(crate::stored::kept(&shop, "wp/").await.is_empty());
    assert!(shop
        .notices()
        .await
        .unwrap()
        .iter()
        .any(|n| n.kind == NoticeKind::MessageGivenUp));
}

/// Bob's shop with alice's proof of its paid request, the request's endpoint
/// `btc-lightning-bolt11`, credited by a receipt, the user confirming it without a mark
/// unless `marked`, and carol's wallet. Returns alice's wallet, the shop, the request's
/// record and the attempt.
async fn request_credit(
    w: &World,
    marked: bool,
) -> (Paykit, Paykit, [u8; 32], paykit_lib::AttemptId) {
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let now = pubky_dispatch_client::clock::Clock::now_ms(&*w.clock);
    let request =
        crate::common::request_from(&mut shop, w.alice_id(), crate::common::draft("1", now)).await;
    wallet.receive(None).await.unwrap();
    let attempt = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
        .attempt_id();
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    let record = sales[0].record;
    if marked {
        assert!(shop.confirm_payment(&record).await.unwrap().is_some());
    } else {
        w.bob
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::TooLarge,
                current: serde_json::Value::Null,
            });
        let details =
            paykit_sdk::ReceiptDetails::new().with_unmarked_credit_confirmed(UserConfirmed::new());
        assert!(shop
            .confirm_payment_with(&record, details)
            .await
            .unwrap()
            .is_some());
    }
    (wallet, shop, record, attempt)
}

/// The payers of `shop`'s receipted payee records.
async fn receipted(shop: &Paykit) -> Vec<[u8; 32]> {
    shop.payee_activity()
        .await
        .unwrap()
        .iter()
        .filter(|s| s.status == PayeeStatus::Receipted)
        .map(|s| s.payer)
        .collect()
}

/// Carol's record, once her copy opened it, is credited while the method can't say which
/// settlement the request's proof names: refused as possibly credited already, so the
/// settlement keeps one receipt (Paykit spec 8.1 step 4; 8.4, "Who paid").
async fn second_credit_refused(w: &World, shop: &mut Paykit) {
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    let sales = shop.payee_activity().await.unwrap();
    let carol = sales.iter().find(|s| s.payer == w.carol_id());
    if let Some(carol) = carol {
        let credited = shop.confirm_payment(&carol.record).await;
        assert!(
            matches!(&credited, Err(e) if e.refusal() == Some(&Refusal::MaybeCredited)),
            "{credited:?}"
        );
    }
    assert_eq!(receipted(shop).await, vec![w.alice_id()]);
    // The request's endpoint answers again, naming the same settlement: carol's credit is
    // refused as credited already by another, with no user action.
    w.rail.settlement_not_now_on("btc-lightning-bolt11", false);
    if let Some(carol) = carol {
        let credited = shop.confirm_payment(&carol.record).await;
        assert!(matches!(credited, Ok(None)), "{credited:?}");
        assert!(credited_elsewhere_told(shop, &carol.record).await);
    }
    assert_eq!(receipted(shop).await, vec![w.alice_id()]);
}

/// Whether `shop` told its host that `record`'s settlement is credited to another
/// occurrence already ([`NoticeKind::SettlementCreditedElsewhere`]).
async fn credited_elsewhere_told(shop: &Paykit, record: &[u8; 32]) -> bool {
    shop.notices().await.unwrap().iter().any(|n| {
        n.kind == NoticeKind::SettlementCreditedElsewhere
            && matches!(
                n.settlement,
                Some(SettlementSubject::CreditedElsewhere { record: at, .. }) if at == *record
            )
    })
}

#[tokio::test]
async fn test_waiting_proofs_unmarked_request_credit_unnamed_holds_a_copy_on_another_endpoint() {
    // The request's record credits the settlement with a receipt the user confirmed without
    // a mark. The method then can't say which settlement the request's proof names, and
    // carol sends a copy on another endpoint, which the method states she paid.
    let w = World::new();
    let (_wallet, mut shop, _, attempt) = request_credit(&w, false).await;
    w.rail.settlement_not_now_on("btc-lightning-bolt11", true);
    w.rail.state_payer(&attempt, w.carol_id());
    copy_of_amount(&w, &shop, attempt, &w.carol, UNNAMED_ON, "1").await;
    second_credit_refused(&w, &mut shop).await;
}

#[tokio::test]
async fn test_waiting_proofs_unmarked_request_credit_unnamed_holds_a_copy_kept_unnamed() {
    // As above, carol's copy arriving while the method can't name any settlement: it is
    // kept with no record yet, and the method then names it, but still not the request's.
    let w = World::new();
    let (_wallet, mut shop, _, attempt) = request_credit(&w, false).await;
    w.rail.settlement_not_now(true);
    w.rail.state_payer(&attempt, w.carol_id());
    copy_of_amount(&w, &shop, attempt, &w.carol, UNNAMED_ON, "1").await;
    shop.receive(None).await.unwrap();
    w.rail.settlement_not_now(false);
    w.rail.settlement_not_now_on("btc-lightning-bolt11", true);
    second_credit_refused(&w, &mut shop).await;
}

/// Alice pays bob's shop again, without a request, a payment of its own settlement, which
/// the method states she made: the shop's record of it.
async fn unrequested_after(w: &World, wallet: &mut Paykit, shop: &mut Paykit) -> [u8; 32] {
    let before: Vec<_> = shop
        .payee_activity()
        .await
        .unwrap()
        .iter()
        .map(|s| s.record)
        .collect();
    paid(w, wallet, shop).await;
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    let sales = shop.payee_activity().await.unwrap();
    let opened: Vec<_> = sales
        .iter()
        .filter(|s| !before.contains(&s.record))
        .collect();
    assert_eq!(opened.len(), 1, "{sales:?}");
    opened[0].record
}

#[tokio::test]
async fn test_waiting_proofs_unmarked_credit_unnamed_holds_another_credit_until_it_answers() {
    // The request's record credits its settlement with a receipt the user confirmed without
    // a mark, and the method can't say now which settlement its proof names. A payment of
    // another settlement, which the method states alice made, still opens its record; its
    // credit waits, refused as possibly credited already, and goes through with no user
    // action once the request's endpoint answers again (Paykit spec 8.1 step 4; 8.4, "Who
    // paid").
    let w = World::new();
    let (mut wallet, mut shop, _, _) = request_credit(&w, false).await;
    w.rail.settlement_not_now_on("btc-lightning-bolt11", true);
    let record = unrequested_after(&w, &mut wallet, &mut shop).await;
    let credited = shop.confirm_payment(&record).await;
    assert!(
        matches!(&credited, Err(e) if e.refusal() == Some(&Refusal::MaybeCredited)),
        "{credited:?}"
    );
    w.rail.settlement_not_now_on("btc-lightning-bolt11", false);
    assert!(shop.confirm_payment(&record).await.unwrap().is_some());
}

#[tokio::test]
async fn test_waiting_proofs_marked_credit_unnamed_holds_no_other_credit() {
    // As above with the request's credit marked: it is decided by its mark, so the method
    // being unable to name its proof holds no other credit (Paykit wire 5.7).
    let w = World::new();
    let (mut wallet, mut shop, _, _) = request_credit(&w, true).await;
    w.rail.settlement_not_now_on("btc-lightning-bolt11", true);
    let record = unrequested_after(&w, &mut wallet, &mut shop).await;
    assert!(shop.confirm_payment(&record).await.unwrap().is_some());
}

#[tokio::test]
async fn test_waiting_proofs_unmarked_credit_unnamed_holds_no_requested_credit() {
    // The request's record credits its settlement with a receipt the user confirmed without
    // a mark, and the method can't say now which settlement its proof names. A second
    // request, paid on another endpoint, is still credited (Paykit spec 8.1 step 4).
    let w = World::new();
    let (mut wallet, mut shop, first, _) = request_credit(&w, false).await;
    w.rail.settlement_not_now_on("btc-lightning-bolt11", true);
    let now = pubky_dispatch_client::clock::Clock::now_ms(&*w.clock);
    let mut endpoints = std::collections::BTreeMap::new();
    endpoints.insert(
        endpoint("btc-lightning-bolt12"),
        paykit_lib::PaymentEndpointPayload::new("lno1offer").unwrap(),
    );
    let draft = paykit_sdk::RequestDraft::new(
        btc("1"),
        paykit_lib::PaymentReference::new("order-2").unwrap(),
        paykit_lib::bodies::RequestDestination::Endpoints(endpoints),
    )
    .with_proposal_expires_at_ms(now + 24 * HOUR_MS);
    let request = crate::common::request_from(&mut shop, w.alice_id(), draft).await;
    wallet.receive(None).await.unwrap();
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    let second = sales.iter().find(|s| s.record != first).unwrap().record;
    assert!(shop.confirm_payment(&second).await.unwrap().is_some());
}

#[tokio::test]
async fn test_waiting_proofs_unmarked_credit_unnamed_lets_the_user_credit_by_hand() {
    // While the request's endpoint can't say which settlement its proof names, the user can
    // still credit the other payment by hand, confirming it may be credited already (Paykit
    // spec 8.1 step 4).
    let w = World::new();
    let (mut wallet, mut shop, _, _) = request_credit(&w, false).await;
    w.rail.settlement_not_now_on("btc-lightning-bolt11", true);
    let record = unrequested_after(&w, &mut wallet, &mut shop).await;
    assert!(shop.confirm_payment(&record).await.is_err());
    let details =
        paykit_sdk::ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
    assert!(shop
        .confirm_payment_with(&record, details)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn test_waiting_proofs_held_proof_not_named_by_the_incoming_proofs_answer() {
    // Alice's record is open with her proof. A second, distinct proof of the payment arrives
    // on the same endpoint; the method names the new one, but can't say now which
    // settlement the held one names. The held record is left as it is, and the new proof
    // waits: one proof's answer is never another's (Paykit spec 8.4, "Opened once
    // verified"; Paykit wire 1.5).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    let first = sent_proof_id(&w, &wallet).await;
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    let record = sales[0].record;
    let held = shop.app().shared_record(&record).await.unwrap().unwrap();
    copy_with_member(
        &w,
        &shop,
        attempt,
        &w.alice,
        "5f0c3b4e-1d2a-4c6b-9e7f-0a1b2c3d4e81",
        Some("copy"),
    )
    .await;
    w.rail.settlement_not_now_without(Some("copy"));
    shop.receive(None).await.unwrap();
    let now = shop.app().shared_record(&record).await.unwrap().unwrap();
    assert_eq!(
        String::from_utf8_lossy(now.content.value().unwrap()),
        String::from_utf8_lossy(held.content.value().unwrap())
    );
    assert_eq!(record_proof_msg_id(&shop, &record).await, first);
    assert_eq!(crate::stored::kept(&shop, "pr/").await.len(), 1);
}

/// Bob's shop, its method stating no payer and declaring it can't, with alice's proof and
/// carol's copy of it on another endpoint, carol's kept with no record yet while the method
/// can't say which settlement it names. Returns the shop and the attempt.
async fn no_payer_with_carol_unnamed(w: &World) -> (Paykit, paykit_lib::AttemptId) {
    w.rail.state_no_payer(true);
    w.rail.declare_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    w.rail.settlement_not_now_on(UNNAMED_ON, true);
    let attempt = paid(w, &mut wallet, &mut shop).await;
    copy_on_endpoint(w, &shop, attempt, &w.carol, UNNAMED_ON).await;
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 1);
    (shop, attempt)
}

/// Whether `shop` offers a pick of who paid, and among which senders.
async fn pick_offered(shop: &mut Paykit) -> Option<Vec<[u8; 32]>> {
    shop.waiting_proofs()
        .await
        .unwrap()
        .into_iter()
        .find_map(|p| match p.wait {
            ProofWait::PayerToPick { senders } => Some(senders),
            _ => None,
        })
}

#[tokio::test]
async fn test_waiting_proofs_no_pick_while_another_proof_is_unnamed() {
    // A method that can't state who paid leaves it to the user's pick. While carol's copy is
    // kept with no record yet, alice alone is not offered, and a pick of her is refused;
    // once the method names carol's copy, both are offered (Paykit spec 8.4, "Who paid").
    let w = World::new();
    let (mut shop, _) = no_payer_with_carol_unnamed(&w).await;
    assert_eq!(pick_offered(&mut shop).await, None);
    let waiting = shop.waiting_proofs().await.unwrap();
    let alice = waiting.iter().find(|p| p.sender == w.alice_id()).unwrap();
    assert_eq!(alice.wait, ProofWait::MethodUnavailable);
    assert!(shop
        .pick_payer(
            &alice.record,
            &alice.sender,
            &alice.msg_id,
            UserConfirmed::new()
        )
        .await
        .is_err());
    assert!(!shop
        .notices()
        .await
        .unwrap()
        .iter()
        .any(|n| n.kind == NoticeKind::PayerToPick));
    w.rail.settlement_not_now_on(UNNAMED_ON, false);
    shop.receive(None).await.unwrap();
    let offered = pick_offered(&mut shop).await.unwrap();
    assert!(offered.contains(&w.alice_id()), "{offered:?}");
    assert!(
        shop.waiting_proofs()
            .await
            .unwrap()
            .iter()
            .any(|p| p.sender == w.carol_id() && matches!(p.wait, ProofWait::PayerToPick { .. })),
        "carol is offered too"
    );
}

#[tokio::test]
async fn test_waiting_proofs_pick_offered_again_once_the_unnamed_proof_is_given_up() {
    // As above; carol's copy is never named, and is given up at its 30 days. A later payment
    // of alice's is offered with no other action, and the host is told at the next receive
    // (Paykit spec 8.4).
    let w = World::new();
    let (mut shop, _) = no_payer_with_carol_unnamed(&w).await;
    assert_eq!(pick_offered(&mut shop).await, None);
    // Alice's proof comes back within its own window: carol's alone passes its 30 days.
    w.clock.advance_ms(29 * 24 * HOUR_MS);
    let mut wallet = w.wallet("wallet2").await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    let _ = attempt;
    w.clock.advance_ms(2 * 24 * HOUR_MS);
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 0);
    assert!(pick_offered(&mut shop).await.is_some());
    // The notice comes with the next receive's pass.
    shop.receive(None).await.unwrap();
    assert!(shop
        .notices()
        .await
        .unwrap()
        .iter()
        .any(|n| n.kind == NoticeKind::PayerToPick));
}

#[tokio::test]
async fn test_waiting_proofs_pick_offered_again_once_the_unnamed_proof_is_dropped() {
    // As above; carol's copy is dropped for the bounds on kept replies by her later
    // proofs, which the method names but doesn't confirm. Alice is offered again with no
    // other action (Paykit spec 8.1, "Replies before their record"; 8.4).
    let w = World::new();
    let (mut shop, _) = no_payer_with_carol_unnamed(&w).await;
    assert_eq!(pick_offered(&mut shop).await, None);
    for n in 0..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
        made_up_at(
            &w,
            &shop,
            &w.carol,
            &format!("carol-{n}"),
            "btc-lightning-bolt11",
        );
    }
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 0);
    assert!(pick_offered(&mut shop).await.is_some());
}

#[tokio::test]
async fn test_waiting_proofs_stale_pick_ends_while_another_proof_is_unnamed() {
    // The user picks alice; her proof is then given up at its 30 days while carol's copy of
    // another payment is kept with no record yet. The pick names a proof kept no more, so it
    // ends in that receive, the host told, whatever the method can't say (Paykit spec 8.4).
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    picked_alice(&w, &mut wallet, &mut shop).await;
    assert_eq!(crate::stored::kept(&shop, "wp/").await.len(), 1);
    w.clock.advance_ms(29 * 24 * HOUR_MS);
    w.rail.settlement_not_now_on(UNNAMED_ON, true);
    made_up_by_carol(&w, &shop, "carol-late");
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 1);
    w.clock.advance_ms(2 * 24 * HOUR_MS);
    shop.receive(None).await.unwrap();
    assert_eq!(unnamed(&shop).await, 1);
    assert!(crate::stored::kept(&shop, "wp/").await.is_empty());
}

#[tokio::test]
async fn test_waiting_proofs_live_record_proof_asked_once_per_receive() {
    // Alice's payment without a request opened its record; carol's copy of the proof waits
    // on another endpoint, the method stating no payer. Each receive judges carol's copy
    // against the settlement's records, alice's read and bound included: the method is
    // asked once per proof, carol's and alice's, and the receive acts on that one answer
    // (Paykit spec 8.4, "Opened once verified").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    w.rail.state_no_payer(true);
    copy_on_endpoint(&w, &shop, attempt, &w.carol, "btc-onchain").await;
    for _ in 0..2 {
        let before = w.rail.settlement_lookups();
        shop.receive(None).await.unwrap();
        assert_eq!(w.rail.settlement_lookups() - before, 2);
        assert_eq!(shop.waiting_proofs().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn test_waiting_proofs_retained_receipt_proof_asked_once_per_receive() {
    // Only the retained receipt holds the credit of alice's payment ([`retained_only`]), and
    // carol's copy of the proof waits on another endpoint. Each receive judges carol's copy
    // against the retained receipt, matched to the settlement and then checked: the method
    // is asked once per proof, carol's and the receipt's (Paykit spec 6, "Verified
    // receipts"; 8.4, "Opened once verified").
    let w = World::new();
    let mut only = retained_only(&w, true).await;
    only.carol_copy_on(&w, "btc-onchain").await;
    only.shop.receive(None).await.unwrap();
    for _ in 0..2 {
        let before = w.rail.settlement_lookups();
        only.shop.receive(None).await.unwrap();
        assert_eq!(w.rail.settlement_lookups() - before, 2);
        let waiting = only.shop.waiting_proofs().await.unwrap();
        assert_eq!(waiting.len(), 1, "{waiting:?}");
        assert_eq!(waiting[0].wait, ProofWait::PaidByOther, "{waiting:?}");
    }
}

/// Alice's payment without a request opened bob's shop's record, and the shop is restored
/// from a backup taken then: its first read is pending. The restored shop and the record.
async fn restored_with_open_record(w: &World) -> (Paykit, [u8; 32]) {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    paid(w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    let record = shop.payee_activity().await.unwrap()[0].record;
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let shop = Paykit::restore(
        w.env(&w.bob, crate::common::store()),
        paykit_sdk::PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::rail::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    (shop, record)
}

#[tokio::test]
async fn test_waiting_proofs_verify_after_a_restore_asks_once_per_proof() {
    // The restored shop's first read is made by `verify_payment` itself. The rest of the
    // call keeps one answer of the method per proof, begun after that read: the record's
    // proof is asked about once more, and a lookup failing after that answer changes
    // nothing (Paykit spec 8.4, "Opened once verified"; Paykit wire 1.5).
    let lookups = {
        let w = World::new();
        let (mut shop, record) = restored_with_open_record(&w).await;
        let before = w.rail.settlement_lookups();
        assert!(shop.verify_payment(&record).await.unwrap().is_some());
        w.rail.settlement_lookups() - before
    };
    // Once by the first read's receive, once by the rest of the call.
    assert_eq!(lookups, 2);
    let w = World::new();
    let (mut shop, record) = restored_with_open_record(&w).await;
    w.rail.fail_settlement_lookup(lookups);
    assert!(shop.verify_payment(&record).await.unwrap().is_some());
}

#[tokio::test]
async fn test_waiting_proofs_kept_copy_on_the_open_record_uses_the_receive_answer() {
    // Alice's proof and carol's distinct copy of it, on the same endpoint, arrive together:
    // alice's opens the record and carol's is kept for it. The kept copy is placed against
    // the open record bound with the receive's one answer for alice's proof, never a
    // further question to the method, so a lookup failing after the receive's answers
    // changes nothing (Paykit spec 8.4, "Opened once verified"; Paykit wire 1.5).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    w.rail.state_payer(&attempt, w.alice_id());
    copy_with_member(
        &w,
        &shop,
        attempt,
        &w.carol,
        "8a6f1d6e-3b2c-4c4e-9f1a-2b3c4d5e6f70",
        Some("again"),
    )
    .await;
    let before = w.rail.settlement_lookups();
    // The steps and the passes before the placement ask the method four times; the
    // placement asks nothing more, so a fifth lookup, set to fail, is never made.
    w.rail.fail_settlement_lookup(4);
    shop.receive(None).await.unwrap();
    assert_eq!(w.rail.settlement_lookups() - before, 4);
    assert!(crate::stored::kept(&shop, "pr/").await.is_empty());
    // The failure set above is withdrawn before the record is read back.
    w.rail.fail_settlement_lookup(usize::MAX);
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].payer, w.alice_id());
}
