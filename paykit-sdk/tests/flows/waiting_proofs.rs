//! Proofs of payments without a request that wait for their record (Paykit spec 8.4,
//! "Opened once verified" and "Who paid"), as a host meets them: `waiting_proofs`, the
//! notices, then the credit.

use paykit_sdk::{
    AppScopes, NoticeKind, PayOptions, PayOutcome, PayeeStatus, Paykit, ProofWait,
    SettlementSubject, UnrequestedPayment, UserConfirmed,
};

use crate::common::{btc, endpoint, list_version, World, HOUR_MS};

fn to_bob(w: &World) -> UnrequestedPayment {
    UnrequestedPayment::new(w.bob_id(), btc("0.0015"))
        .with_options(PayOptions::default().with_endpoint(endpoint("btc-lightning-bolt12")))
}

/// Alice's wallet pays bob's shop without a request: the payment's attempt and its proof.
pub(crate) async fn paid(
    w: &World,
    wallet: &mut Paykit,
    shop: &mut Paykit,
) -> paykit_lib::AttemptId {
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
pub(crate) async fn copied_by_carol(
    w: &World,
    shop: &Paykit,
    attempt: paykit_lib::AttemptId,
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
pub(crate) async fn copy_with_msg_id(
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

/// Refuse bob's next `n` writes for their timestamp: the client keeps each batch to send again.
fn keep_batches(w: &World, n: usize) {
    for _ in 0..n {
        w.bob
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::StaleTimestamp,
                current: serde_json::Value::Null,
            });
    }
}

/// Alice pays while the method can't say now who paid, so her proof waits, and the method
/// then states that she paid: the shop's record and alice's waiting proof, which may open it.
pub(crate) async fn alice_may_open(
    w: &World,
    wallet: &mut Paykit,
    shop: &mut Paykit,
) -> WaitingProofOf {
    w.rail.set_paid_by_unanswered(w.alice_id(), true);
    let attempt = paid(w, wallet, shop).await;
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    let alice = waiting
        .iter()
        .find(|p| p.sender == w.alice_id())
        .unwrap()
        .clone();
    w.rail.set_paid_by_unanswered(w.alice_id(), false);
    (attempt, alice)
}

pub(crate) type WaitingProofOf = (paykit_lib::AttemptId, paykit_sdk::WaitingProof);

#[tokio::test]
async fn test_waiting_proofs_kept_receipt_batch_marks_the_proof_it_opens_with() {
    // The credit that opens the record is kept unanswered, delivering its receipt or
    // not. The kept batch is marked with the exact proof it opens the record with, which the
    // give-up at the proof's 30 days reads (`held_give_up`), as for a kept write of the proof
    // itself: the proof shows the opening pending.
    for store_only in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (_, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
        keep_batches(&w, 1);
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
async fn test_waiting_proofs_kept_opening_exempts_only_its_own_proof_from_the_bounds() {
    // While a receipt batch that opens the record with alice's proof is kept, carol's
    // copies of the same proof count under the bounds: past her 64, the earliest goes.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let (attempt, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
    keep_batches(&w, 1);
    assert!(shop.confirm_payment(&alice.record).await.is_err());
    for _ in 0..=paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
        copied_by_carol(&w, &shop, attempt).await;
    }
    keep_batches(&w, 20);
    shop.receive(None).await.unwrap();
    let kept = crate::stored::kept(&shop, "pr/").await;
    // Alice's proof, outside the bounds, and carol's 64.
    assert_eq!(kept.len(), paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER + 1);
}

#[tokio::test]
async fn test_waiting_proofs_own_unblock_not_yet_shown_holds_the_opening() {
    // The shop blocks alice, then unblocks her while its Dispatch doesn't answer: the
    // unblock is kept, and the lists don't show it yet. As for the spam rule, alice's proof
    // stays held until they do.
    let w = World::new();
    w.rail.set_paid_by_unanswered(w.alice_id(), true);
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
    assert_eq!(
        shop.waiting_proofs().await.unwrap()[0].wait,
        ProofWait::MethodUnavailable
    );
    w.rail.set_paid_by_unanswered(w.alice_id(), false);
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
    shop.app_mut().receive_and_look_up(None).await.unwrap();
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
async fn test_waiting_proofs_unrequested_credit_never_made_by_hand() {
    // The credit that opens the record, its receipt sent or only stored, is refused for its
    // size. A payment without a request is never credited by hand: the user's confirmation
    // of a credit without a mark, or of one maybe credited already, credits nothing, keeps no
    // receipt and raises neither `CreditNeedsUser` nor `SettlementBucketFull` (Paykit spec
    // 8.1 step 4; Paykit wire 5.7).
    for store_only in [true, false] {
        for maybe in [false, true] {
            let w = World::new();
            let mut wallet = w.wallet("wallet").await;
            let mut shop = w.shop().await;
            let (_, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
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
            let details = if maybe {
                details.with_maybe_credited_confirmed(UserConfirmed::new())
            } else {
                details
            };
            let credited = shop.confirm_payment_with(&alice.record, details).await;
            assert!(
                matches!(credited, Ok(None)),
                "{store_only} {maybe}: {credited:?}"
            );
            assert!(
                shop.retained_payee_receipts().await.unwrap().is_empty(),
                "{store_only} {maybe}"
            );
            assert!(shop
                .payee_activity()
                .await
                .unwrap()
                .iter()
                .all(|s| s.status != PayeeStatus::Receipted));
            assert_no_credit_notice(&shop, &format!("{store_only} {maybe}")).await;
        }
    }
}

/// Neither notice asking the user about a credit was raised: a payment without a request
/// is never credited by hand, so its user is never asked (Paykit spec 8.1 step 4).
async fn assert_no_credit_notice(shop: &Paykit, case: &str) {
    let notices = shop.notices().await.unwrap();
    assert!(
        notices.iter().all(|n| !matches!(
            n.kind,
            NoticeKind::CreditNeedsUser | NoticeKind::SettlementBucketFull
        )),
        "{case}: {notices:?}"
    );
}

/// Fill the shop's settlement bucket of `attempt`'s payment with 8,500 marks of other
/// settlements: the bucket can take no new mark (Paykit wire 5.7).
async fn fill_bucket(w: &World, shop: &mut Paykit, attempt: paykit_lib::AttemptId) {
    write_bucket(
        w,
        shop,
        attempt,
        None,
        paykit_lib::records::MAX_SETTLEMENT_MARKS,
    )
    .await;
}

/// Mark `attempt`'s payment without a request as credited in the shop's settlement bucket, as
/// the own app that credited it does.
pub(crate) async fn mark_credited(w: &World, shop: &mut Paykit, attempt: paykit_lib::AttemptId) {
    let natural = paykit_lib::derive::natural_key::payee_payment_record(
        &endpoint("btc-lightning-bolt12"),
        &settlement_of(w, attempt).await,
    );
    let occurrence = paykit_lib::derive::occurrence_tag(shop.app().naming_key(), &natural);
    let kind = paykit_lib::records::OccurrenceKind::PaymentWithoutRequest;
    write_bucket(w, shop, attempt, Some((kind, occurrence)), 0).await;
}

/// Write the shop's settlement bucket of `attempt`'s payment, a bucket of its own
/// identity, as another own app would: `others` marks of other settlements, and, with
/// `marked`, a mark of the payment's settlement for that occurrence kind and tag. Returns
/// the bucket's record key.
async fn write_bucket(
    w: &World,
    shop: &mut Paykit,
    attempt: paykit_lib::AttemptId,
    marked: Option<(paykit_lib::records::OccurrenceKind, [u8; 8])>,
    others: usize,
) -> [u8; 32] {
    use paykit_lib::collections::Collection;
    use paykit_lib::derive::{mark_settlement_tag, natural_key, settlement_bucket, settlement_tag};
    use paykit_lib::records::{OccurrenceKind, SettlementMark};
    use pubky_dispatch_client::app::{Collection as DispatchCollection, OpBatch, RecordTarget};
    let id = settlement_of(w, attempt).await;
    let tag = settlement_tag(shop.app().naming_key(), &id);
    let number = settlement_bucket(&tag);
    let mut marks = Vec::new();
    let mut n = 0u64;
    while marks.len() < others {
        let mut settlement = [0; 12];
        settlement[4..].copy_from_slice(&n.to_be_bytes());
        n += 1;
        if settlement == mark_settlement_tag(&tag) {
            continue;
        }
        marks.push(SettlementMark {
            settlement,
            kind: OccurrenceKind::OneTimeRequest.code(),
            occurrence: [0; 8],
            day: 0,
        });
    }
    if let Some((kind, occurrence)) = marked {
        marks.push(SettlementMark {
            settlement: mark_settlement_tag(&tag),
            kind: kind.code(),
            occurrence,
            day: 0,
        });
    }
    let mut marks: Vec<_> = marks.iter().map(SettlementMark::to_bytes).collect();
    marks.sort();
    let bytes = marks.concat();
    let collection = Collection::Settlements;
    let target = RecordTarget::new(
        DispatchCollection::new(collection.name(), collection.fixed_policy()),
        &natural_key::settlement_bucket(number),
    );
    let value = serde_json::to_vec(
        &serde_json::json!({"v": 1, "marks": pubky_dispatch_core::enc::b64(&bytes)}),
    )
    .unwrap();
    let put = shop
        .app_mut()
        .record_op(&target, Some(&value), Vec::new())
        .await
        .unwrap();
    shop.app_mut()
        .submit_batch(OpBatch::for_protocol("paykit").entry(put))
        .await
        .unwrap();
    shop.app().record_key(&target).unwrap()
}

#[tokio::test]
async fn test_waiting_proofs_unrequested_full_bucket_raises_no_notice() {
    // The settlement's bucket holds 8,500 marks of other settlements. The credit of a
    // payment without a request credits nothing, keeps no receipt and asks the user
    // nothing, also when the user confirms a credit without a mark (Paykit spec 8.1 step 4;
    // Paykit wire 5.7).
    for unmarked in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (attempt, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
        fill_bucket(&w, &mut shop, attempt).await;
        let details = if unmarked {
            paykit_sdk::ReceiptDetails::new().with_unmarked_credit_confirmed(UserConfirmed::new())
        } else {
            paykit_sdk::ReceiptDetails::new()
        };
        let credited = shop.confirm_payment_with(&alice.record, details).await;
        assert!(matches!(credited, Ok(None)), "{unmarked}: {credited:?}");
        assert!(shop.retained_payee_receipts().await.unwrap().is_empty());
        assert!(shop
            .payee_activity()
            .await
            .unwrap()
            .iter()
            .all(|s| s.status != PayeeStatus::Receipted));
        assert_no_credit_notice(&shop, &format!("{unmarked}")).await;
    }
}

#[tokio::test]
async fn test_waiting_proofs_proof_of_a_sender_who_did_not_pay_goes_where_it_is_learnt() {
    // Alice's proof is kept while the method can't say who paid. The method then states that
    // someone else paid. Whichever call first learns it, listing the waiting proofs or a
    // check or credit of the record, the app keeps nothing of the proof at once: no copy,
    // no drop mark asking for a re-send and no notice, with no receive in between (Paykit
    // spec 8.4, "Who paid").
    for call in ["waiting_proofs", "verify_payment", "confirm_payment"] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (attempt, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
        assert_eq!(crate::stored::kept(&shop, "pr/").await.len(), 1, "{call}");
        w.rail.state_payer(&attempt, w.carol_id());
        match call {
            "waiting_proofs" => assert!(shop.waiting_proofs().await.unwrap().is_empty()),
            "verify_payment" => assert_eq!(shop.verify_payment(&alice.record).await.unwrap(), None),
            _ => assert!(matches!(
                shop.confirm_payment(&alice.record).await,
                Ok(None)
            )),
        }
        assert!(crate::stored::kept(&shop, "pr/").await.is_empty(), "{call}");
        assert!(crate::stored::kept(&shop, "pd/").await.is_empty(), "{call}");
        assert!(shop.notices().await.unwrap().is_empty(), "{call}");
        assert!(shop.payee_activity().await.unwrap().is_empty(), "{call}");
    }
}

#[tokio::test]
async fn test_waiting_proofs_opening_marker_kept_after_an_uncertain_store_error() {
    // The client's commit that keeps the credit's batch applies, but its answer is lost, and
    // so is the read that would tell the batch kept: the error names no kept batch. The batch
    // is kept, so the marker of the proof it opens the record with stays, and the proof
    // shows the opening pending.
    let w = World::new();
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
    let (_, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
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
async fn test_waiting_proofs_proof_past_30_days_is_given_up() {
    // The method states that alice paid only after her proof's 30 days: the next receive
    // gives the proof up, the host told, and opens nothing.
    let w = World::new();
    w.rail.set_paid_by_unanswered(w.alice_id(), true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    w.rail.set_paid_by_unanswered(w.alice_id(), false);
    assert_eq!(
        shop.waiting_proofs().await.unwrap()[0].wait,
        ProofWait::Opens
    );
    shop.receive(None).await.unwrap();
    assert!(shop.payee_activity().await.unwrap().is_empty());
    assert!(shop.waiting_proofs().await.unwrap().is_empty());
    assert!(shop
        .notices()
        .await
        .unwrap()
        .iter()
        .any(|n| n.kind == NoticeKind::MessageGivenUp));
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
async fn test_waiting_proofs_sender_blocked_opens_once_unblocked() {
    // The method states alice paid, and the shop then blocks her: her proof opens nothing
    // while she is shown blocked. Once unblocked and shown so, the record opens for her.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(&w).await;
    let (_, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
    shop.block(&w.alice_id()).await.unwrap();
    shop.receive(None).await.unwrap();
    assert!(shop.payee_activity().await.unwrap().is_empty());
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting[0].wait, ProofWait::SenderHeld, "{waiting:?}");
    shop.unblock(&w.alice_id()).await.unwrap();
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].payer, alice.sender);
}

#[tokio::test]
async fn test_waiting_proofs_dropped_opening_batch_leaves_the_proof_to_open_again() {
    // The credit that opens the record is kept to go again, then refused for good: the
    // client drops it. Its marker goes, the proof is judged again, and
    // the next receive opens the record for alice.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
    keep_batches(&w, 1);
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
    assert_eq!(waiting[0].wait, ProofWait::Opens, "{waiting:?}");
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
    unconfirmed_proof_on(w, shop, signer, tag, "btc-lightning-bolt12");
}

/// [`unconfirmed_proof`], of a payment to `on`.
fn unconfirmed_proof_on(
    w: &World,
    shop: &Paykit,
    signer: &pubky_dispatch_client::testing::TestSigner,
    tag: &str,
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
async fn test_waiting_proofs_opening_proof_goes_in_the_bounds_order() {
    // Alice's proof may open its record; later proofs of hers the method doesn't confirm
    // come in one receive before the pass that opens the record. The proof that may open is
    // a reply like any other for the bounds, and her earliest (Paykit spec 8.1, "Replies
    // before their record"). With 63 later, 64 in all, nothing goes, and the pass opens her
    // record with it. With 64 later, exactly that proof goes, counted in her drop mark;
    // nothing opens.
    for later in [
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER - 1,
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER,
    ] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (_, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
        for n in 0..later {
            unconfirmed_proof(&w, &shop, &w.alice, &format!("later-{n}"));
        }
        shop.receive(None).await.unwrap();
        let sales = shop.payee_activity().await.unwrap();
        let waiting = shop.waiting_proofs().await.unwrap();
        let hers = waiting.iter().filter(|p| p.sender == w.alice_id()).count();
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
        } else {
            assert!(sales.is_empty(), "{later}: {sales:?}");
            // All 64 later proofs stay: exactly the earliest went.
            assert_eq!(hers, later, "{later}");
            assert!(waiting.iter().all(|p| p.msg_id != alice.msg_id), "{later}");
            assert_eq!(marks, vec![w.alice_id()], "{later}");
        }
    }
}

#[tokio::test]
async fn test_waiting_proofs_kept_only_on_an_endpoint_that_states_the_payer() {
    // One shop is paid on an endpoint whose method states who paid and on one where it can't.
    // Alice's proof on the first waits. She then sends as many proofs on the second as would
    // push it out of her 64: each is dropped as it comes. None is listed as waiting or takes
    // room, the method is asked nothing about them, and nothing is told of them. The first
    // payment is credited (Paykit spec 8.4, "Who paid"; 8.1, "Replies before their record").
    let silent = "btc-bitcoin-p2wpkh";
    let w = World::new();
    w.rail.declare_no_payer_on(silent);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
    w.rail.set_paid_by_unanswered(w.alice_id(), true);
    let notices = shop.notices().await.unwrap();
    for n in 0..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
        unconfirmed_proof_on(&w, &shop, &w.alice, &format!("silent-{n}"), silent);
    }
    while shop.receive(None).await.unwrap().report.more {}
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(waiting[0].msg_id, alice.msg_id);
    assert_eq!(crate::stored::kept(&shop, "pr/").await.len(), 1);
    assert!(crate::common::mark_senders(&shop, "pd/").await.is_empty());
    assert_eq!(shop.notices().await.unwrap(), notices);
    let checks = w.rail.proof_checks();
    assert!(checks.iter().all(|c| c.endpoint_id.as_str() != silent));
    w.rail.set_paid_by_unanswered(w.alice_id(), false);
    let receipt = shop.confirm_payment(&alice.record).await.unwrap();
    assert!(receipt.is_some());
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].status, PayeeStatus::Receipted);
}

#[tokio::test]
async fn test_waiting_proofs_kept_update_of_an_open_record_counts_in_the_bounds() {
    // Alice sent her proof twice. The first opens the record; the second's later write to it
    // is kept to go again. That write updates an open record, so the second proof counts
    // in the bounds: with 64 more of alice's, no more than 64 of hers are kept.
    let w = World::new();
    w.rail.set_paid_by_unanswered(w.alice_id(), true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    let second = "123e4567-e89b-42d3-a456-426614174002";
    copy_with_msg_id(&w, &shop, attempt, &w.alice, second).await;
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    let first = waiting.iter().find(|p| p.msg_id != second).unwrap().clone();
    w.rail.set_paid_by_unanswered(first.sender, false);
    assert!(shop.verify_payment(&first.record).await.unwrap().is_some());
    keep_batches(&w, 1);
    shop.receive(None).await.unwrap();
    assert_eq!(crate::stored::kept(&shop, "hw/").await.len(), 1);
    for n in 0..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
        unconfirmed_proof(&w, &shop, &w.alice, &format!("later-{n}"));
    }
    keep_batches(&w, 20);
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
        w.rail.set_paid_by_unanswered(w.alice_id(), true);
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        paid(&w, &mut wallet, &mut shop).await;
        shop.receive(None).await.unwrap();
        let waiting = shop.waiting_proofs().await.unwrap();
        assert_eq!(
            waiting[0].wait,
            ProofWait::MethodUnavailable,
            "{later}: {waiting:?}"
        );
        let record = waiting[0].record;
        w.rail.set_paid_by_unanswered(w.alice_id(), false);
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
async fn test_waiting_proofs_proof_the_method_no_longer_confirms_counts_in_the_bounds() {
    // Alice's proof may open its record, then the method stops confirming her payment: her
    // proof can't open the record, and counts in the bounds as her earliest reply. With 63
    // later proofs of hers nothing goes; with 64 later, exactly that proof goes, counted in
    // her drop mark (Paykit spec 8.1).
    for later in [
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER - 1,
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER,
    ] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (attempt, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
        no_longer_confirmed(&w, attempt);
        for n in 0..later {
            unconfirmed_proof(&w, &shop, &w.alice, &format!("later-{n}"));
        }
        shop.receive(None).await.unwrap();
        assert!(shop.payee_activity().await.unwrap().is_empty(), "{later}");
        let waiting = shop.waiting_proofs().await.unwrap();
        let hers = waiting.iter().filter(|p| p.sender == w.alice_id()).count();
        let kept_first = waiting.iter().any(|p| p.msg_id == alice.msg_id);
        let marks = crate::common::mark_senders(&shop, "pd/").await;
        if later < paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
            assert_eq!(hers, later + 1, "{later}");
            assert!(kept_first, "{later}");
            assert!(marks.is_empty(), "{later}");
        } else {
            assert_eq!(hers, later, "{later}");
            assert!(!kept_first, "{later}: {waiting:?}");
            assert_eq!(marks, vec![w.alice_id()], "{later}");
        }
    }
}

#[tokio::test]
async fn test_waiting_proofs_pool_back_within_its_bounds_once_an_opening_is_dropped() {
    // Alice's opening proof is outside the bounds while the batch that opens her record with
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

/// Alice's opening proof is outside the bounds while the batch that opens her record with it
/// is kept, and 64 more of hers wait at `shop`. The method then stops confirming her payment
/// and the batch is refused for good. Returns her opening proof.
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
/// 65 of hers wait, and faults are still queued at bob's Dispatch.
async fn opening_kept_beside_64(w: &World, shop: &mut Paykit) -> WaitingProofOf {
    let mut wallet = w.wallet("wallet").await;
    let (attempt, alice) = alice_may_open(w, &mut wallet, shop).await;
    keep_batches(w, 1);
    assert!(shop.confirm_payment(&alice.record).await.is_err());
    for n in 0..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
        unconfirmed_proof(w, shop, &w.alice, &format!("later-{n}"));
    }
    keep_batches(w, 20);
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
        None,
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
async fn test_waiting_proofs_credit_opens_nothing_once_the_window_ends_meanwhile() {
    // The method states alice paid and confirms her payment 31 days on, with no receive between: the
    // credit judges her proof on the service time it last verified, then reads the
    // settlement's bucket, which verifies the later time. Her proof's window has ended, so
    // the credit opens nothing.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    assert_eq!(shop.confirm_payment(&alice.record).await.unwrap(), None);
    assert!(shop.payee_activity().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_waiting_proofs_pass_stays_due_while_a_settlement_is_in_doubt() {
    // The method states alice paid, and one receive runs while the method can't say which
    // settlement her proof names. The pass stays due: once the method answers, her record
    // opens with that proof, if the bounds keep it. Later replies of hers admitted in that receive
    // count with it in the spec's order, her opening proof her earliest (Paykit spec 8.1,
    // "Replies before their record"; 8.4): with 63 later nothing goes and the record opens;
    // with 64 later exactly the opening proof goes, counted in her drop mark.
    for later in [
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER - 1,
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER,
    ] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (_, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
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
            assert_eq!(marks, vec![w.alice_id()], "{later}");
        }
    }
}

#[tokio::test]
async fn test_waiting_proofs_answers_forgotten_when_a_receive_is_dropped() {
    // A receive dropped while the method checks a proof it judges keeps none of the method's
    // answers: asked afterwards, the method is read anew.
    let w = World::new();
    w.rail.set_paid_by_unanswered(w.alice_id(), true);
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
async fn test_waiting_proofs_unnamed_proof_counted_beside_a_kept_opening() {
    // Alice's opening batch is kept to go again, so her proof is outside the bounds. With
    // 63 more of her proofs kept and one kept with no record yet while the method can't say,
    // she holds 64 in the bounds: nothing is dropped (Paykit spec 8.1, "Replies before their
    // record"; 8.4, "Opened once verified").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
    keep_batches(&w, 1);
    assert!(shop.confirm_payment(&alice.record).await.is_err());
    for n in 0..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER - 1 {
        made_up_proof(&w, &shop, n);
    }
    keep_batches(&w, 40);
    shop.receive(None).await.unwrap();
    assert_eq!(
        crate::stored::kept(&shop, "pr/").await.len(),
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER
    );
    w.rail.settlement_not_now(true);
    made_up_proof(&w, &shop, paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER);
    keep_batches(&w, 40);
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
    fn sleep(&self, ms: u64) -> pubky_dispatch_client::transport::BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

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
            "ok stopped={} gone={}",
            summary.report.stopped, summary.account_gone
        ),
        Err(error) => format!(
            "err {:?} {:?}",
            error.code(),
            error.refusal().map(std::mem::discriminant)
        ),
    }
}

/// Bob's shop, alice's proof waiting there for the method to answer who paid, enters
/// `stop`; the method then states alice paid when `opens`, so the proof may open its record. Returns how each receive from then
/// on answered.
async fn receives_in(stop: Stop, opens: bool) -> Vec<String> {
    use pubky_dispatch_client::testing::Fault;
    use pubky_dispatch_core::http::ErrorCode;
    let w = World::new();
    w.rail.set_paid_by_unanswered(w.alice_id(), true);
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
    assert_eq!(alice.wait, ProofWait::MethodUnavailable);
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
            assert!(
                matches!(
                    kept.refusal(),
                    Some(paykit_sdk::Refusal::NotNow(
                        paykit_sdk::NotNowReason::FloorUnreadable
                    ))
                ),
                "{kept}"
            );
            let marker = shop.app().protocol_get("paykit", b"fb").await;
            assert!(marker.unwrap().is_some());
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
    if opens {
        w.rail.set_paid_by_unanswered(alice.sender, false);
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
async fn test_waiting_proofs_opening_proof_leaves_every_stop_to_the_read() {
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
        let opening = receives_in(stop, true).await;
        let without = receives_in(stop, false).await;
        assert_eq!(opening, without, "{stop:?}");
    }
}

#[tokio::test]
async fn test_waiting_proofs_opening_proof_opens_only_after_a_read() {
    // The method states alice paid. A receive whose read fails opens nothing: a proof opens
    // only in the pass after a read, under the lists that read leaves. The next receive
    // opens it (Paykit spec 8.4, "Opened once verified").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
    assert!(shop.payee_activity().await.unwrap().is_empty());
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/feed".into(),
            after: 0,
        });
    assert!(shop.receive(None).await.is_err());
    assert!(shop.payee_activity().await.unwrap().is_empty());
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].record, alice.record);
}

/// Bob's contacts shop with its copy of the lists marked behind them (`lf`), as a receive
/// that stopped early or a deny list gap leaves it, and alice's proof sent to it, the method
/// not answering who paid.
async fn proof_over_a_copy_behind(w: &World) -> Paykit {
    w.rail.set_paid_by_unanswered(w.alice_id(), true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(w).await;
    shop.app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: b"lf".to_vec(),
                value: serde_json::to_vec(&serde_json::json!({ "v": 11, "d": true })).unwrap(),
            }],
        )
        .await
        .unwrap();
    paid(w, &mut wallet, &mut shop).await;
    shop
}

#[tokio::test]
async fn test_waiting_proofs_copy_behind_the_lists_read_once_before_judging() {
    // The lists read once, the copy is no longer behind, and alice's proof waits for the
    // method's answer.
    let w = World::new();
    let mut shop = proof_over_a_copy_behind(&w).await;
    shop.receive(None).await.unwrap();
    assert!(crate::stored::kept(&shop, "lf").await.is_empty());
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(waiting[0].wait, ProofWait::MethodUnavailable, "{waiting:?}");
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
    assert_eq!(
        shop.waiting_proofs().await.unwrap()[0].wait,
        ProofWait::MethodUnavailable
    );
}

#[tokio::test]
async fn test_waiting_proofs_no_pass_under_a_recovery_notice() {
    // A recovery notice that stays is kept. Each later receive returns the client's report
    // before its upkeep, so no pass over the waiting proofs runs under the notice: the
    // method is asked nothing, though it would now state alice paid, and nothing opens.
    let w = World::new();
    w.rail.set_paid_by_unanswered(w.alice_id(), true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    assert_eq!(shop.waiting_proofs().await.unwrap().len(), 1);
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
    w.rail.set_paid_by_unanswered(w.alice_id(), false);
    let checks = w.rail.proof_checks().len();
    notice();
    let _ = shop.receive(None).await;
    assert!(shop.app().recovery_required().is_some());
    assert_eq!(w.rail.proof_checks().len(), checks);
    assert!(shop.payee_activity().await.unwrap().is_empty());
}

/// Bob's contacts shop with alice's proof waiting, the method stating she paid when `opens`
/// and not answering otherwise; then another own app of bob's blocks alice, its host reads the
/// lists through the client, which owes the shop the change, and the shop's next receive
/// stops before the client tells it (its `/allow` read can't be reached).
async fn proof_then_a_stopped_receive(w: &World, opens: bool) -> Paykit {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(w).await;
    if opens {
        alice_may_open(w, &mut wallet, &mut shop).await;
    } else {
        w.rail.set_paid_by_unanswered(w.alice_id(), true);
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
async fn test_waiting_proofs_opening_proof_held_after_a_read_that_stops() {
    // The method states alice paid, and another own app blocks her before the shop's next receive.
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
    // Alice's proof waits, the method not answering who paid. The client already
    // shows her blocked, and the read that would tell the shop stops: the stopped read
    // leaves the copy marked behind itself, so her proof is held, not dropped, and the
    // method stating now that she paid opens nothing. The next receive reads the lists once, and she stays held, as
    // blocked (Paykit spec 8.4, "Opened once verified"; Paykit wire 4.1). No test writes
    // the mark: the receive that stopped does.
    let w = World::new();
    let mut shop = proof_then_a_stopped_receive(&w, false).await;
    assert!(shop.payee_activity().await.unwrap().is_empty());
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(waiting[0].wait, ProofWait::SenderHeld, "{waiting:?}");
    let alice = waiting[0].clone();
    w.rail.set_paid_by_unanswered(alice.sender, false);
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
async fn test_waiting_proofs_opening_proof_waits_for_an_unfinished_listing_that_tells_a_block() {
    // The method states alice paid. Another own app then blocks her, and the host reads the lists
    // through the client, which owes the shop the change. The shop's next read finishes no
    // listing (a `missed` item leaves one owed), so the client tells it nothing and the read
    // doesn't stop. No proof opens before the read, and the pass after it opens none on a
    // copy of the lists the client hasn't told: alice's proof stays kept, and once the
    // listing finishes she shows blocked, her proof held and no record opened (Paykit spec
    // 8.4, "Opened once verified").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(&w).await;
    alice_may_open(&w, &mut wallet, &mut shop).await;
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

/// Bob's shop with alice's proof stated hers, whose opening write in the pass after the next
/// read meets the fault `fault` gives for the shop at the Dispatch.
async fn opening_write_meets(
    w: &World,
    fault: impl FnOnce(&Paykit) -> pubky_dispatch_client::testing::Fault,
) -> Paykit {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    alice_may_open(w, &mut wallet, &mut shop).await;
    w.bob.dispatch().fail_next(fault(&shop));
    shop
}

#[tokio::test]
async fn test_waiting_proofs_recovery_answer_at_the_read_opens_nothing() {
    // The Dispatch would answer alice's opening proof's opening write `409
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
    // The opening write of alice's opening proof, in the pass after the read, doesn't reach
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
    // The opening write of alice's opening proof, in the pass after the read, is answered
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
async fn test_waiting_proofs_lists_told_holds_an_opening() {
    // Another own app blocks alice after the method stated she paid, and the client tells the shop
    // the deny change (`lt`), which no read has taken yet. Alice's proof opens nothing on the
    // copy of the lists the change overtook: the lists are read first, and she is held.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(&w).await;
    let (_, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
    shop.app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: b"lt".to_vec(),
                value: serde_json::to_vec(&serde_json::json!({ "v": 11, "d": 1u64 })).unwrap(),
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
    // a copy of the same payment's proof on another endpoint, the method stating she paid:
    // that record credits no one, so her record's credit isn't refused as credited elsewhere.
    let w = World::new();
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
    activity.settlement = crate::common::recorded_settlement(&bad_proof);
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
    let sales = shop.payee_activity().await.unwrap();
    let carol = sales
        .iter()
        .find(|s| s.payer == w.carol_id())
        .unwrap_or_else(|| panic!("{sales:?}"))
        .record;
    let credited = shop.confirm_payment(&carol).await;
    assert!(matches!(credited, Ok(Some(_))), "{credited:?}");
}

#[tokio::test]
async fn test_waiting_proofs_restored_pool_opens_a_confirmed_proof_before_the_trim() {
    // Alice's batch is kept with 65 of her proofs waiting, her opening one outside the bounds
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
    // Alice's opening proof is outside the bounds while the batch that opens her record with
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
}

#[tokio::test]
async fn test_waiting_proofs_opening_proof_trimmed_while_the_payer_side_waits() {
    // Alice's opening proof counts again once her batch is refused and the method no longer
    // confirms her payment, 65 of hers, in a receive where the shop's renewed certificate
    // leaves its payer side waiting for its keys, so no pass over the waiting proofs runs
    // after the read. The trim brings her back to 64 with her earliest, the opening proof
    // (Paykit spec 8.1, "Replies before their record"; 8.4).
    let w = World::new();
    let mut shop = w.shop().await;
    let alice = opening_dropped_beside_64(&w, &mut shop).await;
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
    assert!(shop
        .app()
        .shared_record(&alice.record)
        .await
        .unwrap()
        .is_none());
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

/// [`RetainedOnly`], alice's credit marked.
async fn retained_only(w: &World) -> RetainedOnly {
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
    assert!(shop.confirm_payment(&first).await.unwrap().is_some());
    assert_eq!(shop.retained_payee_receipts().await.unwrap().len(), 1);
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

#[tokio::test]
async fn test_waiting_proofs_refused_opening_leaves_the_settlement_to_its_next_record() {
    // Alice's proof and her copy on another endpoint: two records of one settlement, both
    // stated hers. The batch that opens the first is refused for good: the settlement isn't
    // decided by it, and the next record opens in the same pass, after the read (Paykit spec
    // 8.4, "Opened once verified": "a proof that may not doesn't hold up another payer's").
    let w = World::new();
    w.rail.set_paid_by_unanswered(w.alice_id(), true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    copy_on_endpoint(&w, &shop, attempt, &w.alice, "btc-onchain").await;
    shop.receive(None).await.unwrap();
    assert_eq!(shop.waiting_proofs().await.unwrap().len(), 2);
    w.rail.set_paid_by_unanswered(w.alice_id(), false);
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
async fn test_waiting_proofs_retained_credit_refuses_a_copy_on_another_endpoint() {
    // Only the retained receipt holds the marked credit of alice's payment without a request
    // ([`retained_only`]). Carol's copy arrives on another endpoint, which the method states
    // she paid, and opens its record. Its credit is refused as credited elsewhere: the
    // settlement keeps its one receipt (Paykit spec 6, "Verified receipts"; 8.1 step 4).
    let w = World::new();
    let mut only = retained_only(&w).await;
    w.rail.state_payer(&only.attempt, w.carol_id());
    only.carol_copy_on(&w, "btc-onchain").await;
    let shop = &mut only.shop;
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    let activity = shop.payee_activity().await.unwrap();
    let by = |payer| {
        let mut entries = activity.iter().filter(move |one| one.payer == payer);
        let entry = entries.next().unwrap();
        assert!(entries.next().is_none());
        (entry.record, entry.status.clone())
    };
    assert_eq!(activity.len(), 2, "{activity:?}");
    assert_eq!(by(w.alice_id()).1, paykit_sdk::PayeeStatus::Receipted);
    let (carol, status) = by(w.carol_id());
    assert_eq!(status, paykit_sdk::PayeeStatus::ProofReceived);
    let credited = shop.confirm_payment(&carol).await;
    assert!(matches!(credited, Ok(None)), "{credited:?}");
    assert!(credited_elsewhere_told(shop, &carol).await);
    let retained = shop.retained_payee_receipts().await.unwrap();
    assert_eq!(retained.len(), 1, "{retained:?}");
    assert_eq!(retained[0].record, only.record);
}

#[tokio::test]
async fn test_waiting_proofs_confirm_with_a_conflict_credits_once() {
    // A confirmation whose write meets a conflict prepares its credit again from nothing.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::Conflict,
            current: serde_json::Value::Null,
        });
    assert!(shop.confirm_payment(&alice.record).await.unwrap().is_some());
    assert_eq!(shop.retained_payee_receipts().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_waiting_proofs_proof_lost_to_the_full_pool_is_asked_again() {
    // Alice's proof waits, the method not answering who paid, with 63 later replies of hers, 63 of
    // carol's and one of dave's: the pool is full, and alice holds the most. The method then
    // states alice paid, and a second reply of dave's arrives: admission makes room before
    // the pass runs, and alice's earliest, her proof, goes. She is asked to send again (her
    // drop mark), and nothing is credited (Paykit spec 8.1, "Replies before their record").
    let w = World::new();
    w.rail.set_paid_by_unanswered(w.alice_id(), true);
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
    paid(&w, &mut wallet, &mut shop).await;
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
    w.rail.set_paid_by_unanswered(w.alice_id(), false);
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
    // Alice's proof waits, the method not answering who paid, and a marker of an opening
    // batch of hers doesn't read. The client keeps no receipt batch this app recorded for her
    // record, so the marker names no batch that could still apply: the receive and the
    // opening go on, and the marker goes.
    let w = World::new();
    w.rail.set_paid_by_unanswered(w.alice_id(), true);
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
    w.rail.set_paid_by_unanswered(alice.sender, false);
    shop.receive(None).await.unwrap();
    assert!(crate::stored::kept(&shop, "ob/").await.is_empty());
    let sales = shop.payee_activity().await.unwrap();
    assert!(sales.iter().any(|s| s.record == alice.record), "{sales:?}");
}

#[tokio::test]
async fn test_waiting_proofs_unreadable_opening_marker_of_a_kept_batch_holds() {
    // The confirmation of alice's proof leaves its batch kept, and its marker then doesn't
    // read. An opening of the settlement may be pending: the marker stays, also while the
    // receipt batch this app recorded doesn't read. Once the batch applies, the marker goes
    // and alice is credited.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut other = w
        .join(&w.bob, "other", AppScopes::new().request().build().unwrap())
        .await;
    w.rail.set_paid_by_unanswered(w.alice_id(), true);
    paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    let alice = shop.waiting_proofs().await.unwrap().remove(0);
    w.rail.set_paid_by_unanswered(alice.sender, false);
    keep_batches(&w, 1);
    assert!(shop.confirm_payment(&alice.record).await.is_err());
    let markers = crate::stored::kept(&shop, "ob/").await;
    assert_eq!(markers.len(), 1);
    let at = String::from_utf8(markers[0].clone()).unwrap();
    damage(&mut shop, &at).await;
    keep_batches(&w, 20);
    shop.receive(None).await.unwrap();
    assert_eq!(crate::stored::kept(&shop, "ob/").await.len(), 1);
    let batches = crate::stored::kept(&shop, "ri/").await;
    let [batch] = &batches[..] else {
        panic!("expected one receipt batch, got {}", batches.len());
    };
    let batch = String::from_utf8(batch.clone()).unwrap();
    let recorded = crate::local_state::held(&shop, &batch).await.unwrap();
    damage(&mut shop, &batch).await;
    // The receive goes over the markers, and ends at its own read of that batch.
    let error = shop.receive(None).await.unwrap_err();
    assert!(crate::local_state::corrupt(&error), "{error:?}");
    assert_eq!(crate::stored::kept(&shop, "ob/").await.len(), 1);
    let put = pubky_dispatch_client::app::LocalWrite::Put {
        key: batch.into_bytes(),
        value: recorded,
    };
    shop.app_mut()
        .protocol_commit("paykit", &[put])
        .await
        .unwrap();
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
async fn test_waiting_proofs_opening_refused_for_good_counts_its_proof_in_the_bounds() {
    // Alice's batch is kept with 65 of her proofs waiting, her opening one outside the bounds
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
    crate::common::first_client_read(&mut restored).await;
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
    // The method states alice paid and confirms her payment with the receipt only stored; the
    // service refuses the batch for good (`permission_missing`). The batch's ID goes from
    // the proof's later-write marker with it. The method then stops confirming, and 64 later
    // proofs of hers come: her opening proof counts in the bounds as her earliest and goes,
    // counted in her mark (Paykit spec 8.1, "Replies before their record").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (attempt, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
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
    assert!(lookups > 0);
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
async fn test_waiting_proofs_unnamed_proof_holds_no_stated_or_requested_credit() {
    // With carol's proof kept unnamed, a payment the method states alice made opens her
    // record, and a requested payment is credited: only a payment without a request's credit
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
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut other = w
        .join(&w.bob, "other", AppScopes::new().request().build().unwrap())
        .await;
    let (attempt, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
    keep_batches(&w, 1);
    assert!(shop.confirm_payment(&alice.record).await.is_err());
    for n in 0..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER - 1 {
        made_up_proof(&w, &shop, n);
    }
    keep_batches(&w, 40);
    shop.receive(None).await.unwrap();
    w.rail.settlement_not_now(true);
    made_up_proof(&w, &shop, paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER);
    keep_batches(&w, 40);
    shop.receive(None).await.unwrap();
    assert_eq!(crate::stored::kept(&shop, "ob/").await.len(), 1);
    assert_eq!(unnamed(&shop).await, 1);
    // Let bob's other app take the faults still queued.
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
    paid(&w, &mut wallet, &mut shop).await;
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
/// settlement the request's proof names. The request's record names it, so carol's credit is
/// refused as credited already by another, the host told and the user asked nothing: the
/// settlement keeps one receipt (Paykit spec 8.1 step 4). So it stays once the method
/// answers.
async fn second_credit_refused(w: &World, shop: &mut Paykit) {
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    let sales = shop.payee_activity().await.unwrap();
    let carol = sales
        .iter()
        .find(|s| s.payer == w.carol_id())
        .unwrap_or_else(|| panic!("carol's record not opened: {sales:?}"));
    let credited = shop.confirm_payment(&carol.record).await;
    assert!(matches!(credited, Ok(None)), "{credited:?}");
    assert!(credited_elsewhere_told(shop, &carol.record).await);
    assert!(no_credit_needs_user(shop).await);
    assert_eq!(receipted(shop).await, vec![w.alice_id()]);
    w.rail.settlement_not_now_on("btc-lightning-bolt11", false);
    let credited = shop.confirm_payment(&carol.record).await;
    assert!(matches!(credited, Ok(None)), "{credited:?}");
    assert_eq!(receipted(shop).await, vec![w.alice_id()]);
}

/// Whether `shop` raised no [`NoticeKind::CreditNeedsUser`].
pub(crate) async fn no_credit_needs_user(shop: &Paykit) -> bool {
    shop.notices()
        .await
        .unwrap()
        .iter()
        .all(|n| n.kind != NoticeKind::CreditNeedsUser)
}

/// Whether `shop` told its host that `record`'s settlement is credited to another
/// occurrence already ([`NoticeKind::SettlementCreditedElsewhere`]).
pub(crate) async fn credited_elsewhere_told(shop: &Paykit, record: &[u8; 32]) -> bool {
    shop.notices().await.unwrap().iter().any(|n| {
        n.kind == NoticeKind::SettlementCreditedElsewhere
            && matches!(
                n.settlement,
                Some(SettlementSubject::CreditedElsewhere { record: at, .. }) if at == *record
            )
    })
}

#[tokio::test]
async fn test_waiting_proofs_unmarked_request_credit_unnamed_refuses_a_copy_on_another_endpoint() {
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
async fn test_waiting_proofs_unmarked_request_credit_unnamed_refuses_a_copy_kept_unnamed() {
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
    unrequested_paid_after(w, wallet, shop).await.0
}

/// [`unrequested_after`], with the payment's attempt.
async fn unrequested_paid_after(
    w: &World,
    wallet: &mut Paykit,
    shop: &mut Paykit,
) -> ([u8; 32], paykit_lib::AttemptId) {
    let before: Vec<_> = shop
        .payee_activity()
        .await
        .unwrap()
        .iter()
        .map(|s| s.record)
        .collect();
    let attempt = paid(w, wallet, shop).await;
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    let sales = shop.payee_activity().await.unwrap();
    let opened: Vec<_> = sales
        .iter()
        .filter(|s| !before.contains(&s.record))
        .collect();
    assert_eq!(opened.len(), 1, "{sales:?}");
    (opened[0].record, attempt)
}

#[tokio::test]
async fn test_waiting_proofs_unmarked_credit_unnamed_holds_no_credit_of_another_settlement() {
    // The request's record credits its settlement with a receipt the user confirmed without
    // a mark, and the method can't say now which settlement its proof names. The record
    // names it, so a payment without a request in another settlement is credited at once
    // (Paykit spec 8.1 step 4).
    let w = World::new();
    let (mut wallet, mut shop, _, _) = request_credit(&w, false).await;
    w.rail.settlement_not_now_on("btc-lightning-bolt11", true);
    let record = unrequested_after(&w, &mut wallet, &mut shop).await;
    assert!(shop.confirm_payment(&record).await.unwrap().is_some());
    assert!(no_credit_needs_user(&shop).await);
}

/// Another own app writes a payee record of a value no reader reads: whether it credits a
/// settlement can't be told (Paykit spec 8.1 step 4). `shop` reads it.
async fn unreadable_record(w: &World, shop: &mut Paykit) {
    use paykit_lib::collections::Collection;
    use pubky_dispatch_client::app::{Collection as DispatchCollection, RecordTarget};
    let collection = Collection::PayeeActivity;
    let target = RecordTarget::new(
        DispatchCollection::new(collection.name(), collection.fixed_policy()),
        b"another record",
    );
    crate::common::inject_raw_value(&w.bob, "shop", shop, &target, b"{\"v\":2}").await;
    shop.receive(None).await.unwrap();
    let key = shop.app().record_key(&target).unwrap();
    assert!(shop.app().shared_record(&key).await.unwrap().is_some());
}

#[tokio::test]
async fn test_waiting_proofs_unrequested_credit_while_uncertain_reads_its_bucket() {
    // While another record's credit can't be told, a payment without a request isn't
    // credited, but its bucket is read first (Paykit wire 5.7, "Reading"): a mark of its
    // settlement for another occurrence, written by another own app, refuses it as credited
    // elsewhere, the host told, with no receipt and nothing asked of the user (Paykit spec
    // 8.1 step 4).
    let w = World::new();
    let (mut wallet, mut shop, _, _) = request_credit(&w, false).await;
    let (record, attempt) = unrequested_paid_after(&w, &mut wallet, &mut shop).await;
    write_bucket(
        &w,
        &mut shop,
        attempt,
        Some((paykit_lib::records::OccurrenceKind::OneTimeRequest, [9; 8])),
        0,
    )
    .await;
    unreadable_record(&w, &mut shop).await;
    let credited = shop.confirm_payment(&record).await;
    assert!(matches!(credited, Ok(None)), "{credited:?}");
    assert!(credited_elsewhere_told(&shop, &record).await);
    assert!(no_credit_needs_user(&shop).await);
    assert_eq!(receipted(&shop).await, vec![w.alice_id()]);
}

#[tokio::test]
async fn test_waiting_proofs_unrequested_credit_while_uncertain_returns_another_apps_receipt() {
    // Another own app of the shop credits the payment without a request, its receipt and
    // mark in one batch, while this app's copy is behind. This app's credit, while another
    // record's credit can't be told, reads the bucket, finds the mark of this occurrence and
    // returns that receipt (Paykit wire 5.7, "Reading"; Paykit spec 8.1 step 4).
    let w = World::new();
    let (mut wallet, mut shop, _, _) = request_credit(&w, false).await;
    let record = unrequested_after(&w, &mut wallet, &mut shop).await;
    let mut till = w
        .join(&w.bob, "till", AppScopes::new().request().build().unwrap())
        .await;
    for _ in 0..2 {
        till.receive(None).await.unwrap();
    }
    let msg_id = till.confirm_payment(&record).await.unwrap().unwrap();
    unreadable_record(&w, &mut shop).await;
    let credited = shop.confirm_payment(&record).await.unwrap();
    assert_eq!(credited, Some(msg_id));
    assert!(no_credit_needs_user(&shop).await);
}

#[tokio::test]
async fn test_waiting_proofs_unrequested_credit_while_uncertain_alarms_on_a_lost_bucket() {
    // The shop saw the bucket of a payment without a request live; the service then answers
    // that it holds no such bucket, with no provider loss to explain it. A credit read while
    // another record's credit can't be told still reads the bucket, so the app stops on the
    // rollback alarm rather than taking the bucket as never written (Paykit spec 6;
    // Paykit wire 5.7, "Reading").
    let w = World::new();
    let (mut wallet, mut shop, _, _) = request_credit(&w, false).await;
    let (record, attempt) = unrequested_paid_after(&w, &mut wallet, &mut shop).await;
    let key = write_bucket(&w, &mut shop, attempt, None, 1).await;
    // A read of the live bucket, by a credit refused for its size.
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::TooLarge,
            current: serde_json::Value::Null,
        });
    assert!(matches!(shop.confirm_payment(&record).await, Ok(None)));
    w.bob.dispatch().drop_record(&key).unwrap();
    unreadable_record(&w, &mut shop).await;
    let refused = shop.confirm_payment(&record).await.unwrap_err();
    assert!(
        matches!(
            &refused,
            paykit_sdk::PaykitError::Client(pubky_dispatch_client::app::AppError::Alarm(_))
        ),
        "{refused:?}"
    );
}

#[tokio::test]
async fn test_waiting_proofs_marked_credit_unnamed_holds_no_other_credit() {
    // The request's credit is marked, and the method can't say now which settlement its
    // proof names: a credit of another settlement is held by neither (Paykit wire 5.7).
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
async fn test_waiting_proofs_unrequested_credit_while_uncertain_takes_no_hand_credit() {
    // While another record's credit can't be told, the user's confirmation that a payment
    // without a request may be credited already credits nothing: it is never credited by
    // hand (Paykit spec 8.1 step 4).
    let w = World::new();
    let (mut wallet, mut shop, _, _) = request_credit(&w, false).await;
    let record = unrequested_after(&w, &mut wallet, &mut shop).await;
    unreadable_record(&w, &mut shop).await;
    let details = paykit_sdk::ReceiptDetails::new()
        .with_maybe_credited_confirmed(UserConfirmed::new())
        .with_unmarked_credit_confirmed(UserConfirmed::new());
    let credited = shop.confirm_payment_with(&record, details).await;
    assert!(matches!(credited, Ok(None)), "{credited:?}");
    assert!(no_credit_needs_user(&shop).await);
    assert_eq!(receipted(&shop).await, vec![w.alice_id()]);
}

#[tokio::test]
async fn test_waiting_proofs_later_proof_reflected_while_the_held_one_cant_be_named() {
    // Alice's record is open with her proof. A second, distinct proof of the payment arrives
    // on the same endpoint; the method names the new one, but can't say now which
    // settlement the held one names. The record names it itself, so it reflects the new
    // proof and keeps its first (Paykit wire 5.3). One proof's answer is never another's: the
    // record's own proof isn't named, so nothing is credited (Paykit spec 8.4).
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
    let later = "5f0c3b4e-1d2a-4c6b-9e7f-0a1b2c3d4e81";
    copy_with_member(&w, &shop, attempt, &w.alice, later, Some("copy")).await;
    w.rail.settlement_not_now_without(Some("copy"));
    shop.receive(None).await.unwrap();
    let now = shop.app().shared_record(&record).await.unwrap().unwrap();
    let value = |held: &pubky_dispatch_client::app::SharedRecord| -> serde_json::Value {
        serde_json::from_slice(held.content.value().unwrap()).unwrap()
    };
    let mut expected = value(&held);
    expected["msg_ids"] = serde_json::json!([first, later]);
    assert_eq!(value(&now), expected);
    assert_eq!(record_proof_msg_id(&shop, &record).await, first);
    assert!(crate::stored::kept(&shop, "pr/").await.is_empty());
    assert_eq!(shop.confirm_payment(&record).await.unwrap(), None);
    assert!(no_credit_needs_user(&shop).await);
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
    // The restored shop's first read is made by `verify_payment` itself, and asks the method
    // nothing: the record names its settlement. The rest of the call keeps one answer of the
    // method per proof, so a lookup failing after that answer changes nothing (Paykit spec
    // 8.4, "Opened once verified"; Paykit wire 1.5).
    let lookups = {
        let w = World::new();
        let (mut shop, record) = restored_with_open_record(&w).await;
        let before = w.rail.settlement_lookups();
        assert!(shop.verify_payment(&record).await.unwrap().is_some());
        w.rail.settlement_lookups() - before
    };
    assert_eq!(lookups, 1);
    let w = World::new();
    let (mut shop, record) = restored_with_open_record(&w).await;
    w.rail.fail_settlement_lookup(lookups);
    assert!(shop.verify_payment(&record).await.unwrap().is_some());
}

#[tokio::test]
async fn test_waiting_proofs_kept_copy_on_the_open_record_uses_the_receive_answer() {
    // Alice's proof and carol's distinct copy of it, on the same endpoint, arrive together:
    // alice's opens the record and carol's is kept for it. The kept copy is placed against
    // the open record, bound by the settlement it names, never a further question to the
    // method, so a lookup failing after the receive's answers changes nothing (Paykit spec
    // 8.4, "Opened once verified"; Paykit wire 1.5).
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
    // The receive asks the method once for each of the two proofs; the placement asks
    // nothing more, so a third lookup, set to fail, is never made.
    w.rail.fail_settlement_lookup(2);
    shop.receive(None).await.unwrap();
    assert_eq!(w.rail.settlement_lookups() - before, 2);
    assert!(crate::stored::kept(&shop, "pr/").await.is_empty());
    // The failure set above is withdrawn before the record is read back.
    w.rail.fail_settlement_lookup(usize::MAX);
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].payer, w.alice_id());
}

#[tokio::test]
async fn test_waiting_proofs_method_stating_who_paid_answers_three_ways() {
    // A method that states who paid answers for a payment it confirms: the sender paid, and
    // the record opens for her; the sender didn't, and nothing is kept of the proof, at once
    // and with no notice; or it can't answer now, and the proof is kept and asked about again
    // at the next receive (Paykit spec 8.4, "Who paid").
    for answer in ["paid", "did not", "not now"] {
        let w = World::new();
        match answer {
            "did not" => w.rail.state_no_payer(true),
            "not now" => w.rail.set_paid_by_unanswered(w.alice_id(), true),
            _ => {}
        }
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        paid(&w, &mut wallet, &mut shop).await;
        let notices = shop.notices().await.unwrap();
        shop.receive(None).await.unwrap();
        let sales = shop.payee_activity().await.unwrap();
        let kept = crate::stored::kept(&shop, "pr/").await;
        let waiting = shop.waiting_proofs().await.unwrap();
        match answer {
            "paid" => {
                assert_eq!(sales.len(), 1, "{sales:?}");
                assert_eq!(sales[0].payer, w.alice_id());
                assert!(kept.is_empty() && waiting.is_empty());
            }
            "did not" => {
                assert!(sales.is_empty(), "{sales:?}");
                assert!(kept.is_empty() && waiting.is_empty(), "{waiting:?}");
                assert_eq!(shop.notices().await.unwrap(), notices);
            }
            _ => {
                assert!(sales.is_empty(), "{sales:?}");
                assert_eq!(kept.len(), 1);
                assert_eq!(waiting.len(), 1, "{waiting:?}");
                assert_eq!(waiting[0].wait, ProofWait::MethodUnavailable);
                w.rail.set_paid_by_unanswered(w.alice_id(), false);
                shop.receive(None).await.unwrap();
                let sales = shop.payee_activity().await.unwrap();
                assert_eq!(sales.len(), 1, "{sales:?}");
                assert_eq!(sales[0].payer, w.alice_id());
            }
        }
    }
}

#[tokio::test]
async fn test_waiting_proofs_open_record_credited_only_where_the_method_states_the_payer() {
    // Alice's proof opened bob's shop's record with the proof alone. Bob's other wallet,
    // which joins after, credits it only where its own method states, for the payment it
    // confirms, that alice paid it. A method that doesn't declare it, or states that she
    // didn't, credits nothing: no receipt, no mark, no notice, and a method that doesn't
    // declare it is asked nothing; one that can't say now credits nothing now and
    // credits once it can (Paykit spec 8.4, "Who paid"; 8.1 step 4).
    for answer in ["paid", "not declared", "did not", "not now"] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let attempt = paid(&w, &mut wallet, &mut shop).await;
        shop.receive(None).await.unwrap();
        let record = shop.payee_activity().await.unwrap()[0].record;
        let mut till = w
            .join(&w.bob, "till", AppScopes::new().request().build().unwrap())
            .await;
        till.receive(None).await.unwrap();
        assert_eq!(till.payee_activity().await.unwrap().len(), 1, "{answer}");
        match answer {
            "not declared" => w.rail.declare_no_payer(true),
            "did not" => w.rail.state_no_payer(true),
            "not now" => w.rail.set_paid_by_unanswered(w.alice_id(), true),
            _ => {}
        }
        let notices = till.notices().await.unwrap();
        let asked = (w.rail.paid_by_asked(&attempt), w.rail.proof_checks().len());
        let verified = till.verify_payment(&record).await.unwrap();
        let credited = till.confirm_payment(&record).await.unwrap();
        if answer == "paid" {
            assert!(verified.is_some() && credited.is_some());
            continue;
        }
        assert_eq!((verified, &credited), (None, &None), "{answer}");
        assert!(
            till.payee_activity()
                .await
                .unwrap()
                .iter()
                .all(|s| s.status != PayeeStatus::Receipted),
            "{answer}"
        );
        assert!(till.retained_payee_receipts().await.unwrap().is_empty());
        assert_eq!(till.notices().await.unwrap(), notices, "{answer}");
        if answer == "not declared" {
            let now = (w.rail.paid_by_asked(&attempt), w.rail.proof_checks().len());
            assert_eq!(now, asked);
        }
        if answer == "not now" {
            w.rail.set_paid_by_unanswered(w.alice_id(), false);
            assert!(till.confirm_payment(&record).await.unwrap().is_some());
        }
    }
}

#[tokio::test]
async fn test_waiting_proofs_credit_retried_over_another_senders_opening_credits_no_one() {
    // Alice's proof waits at bob's shop while the method can't say who paid. Carol's copy of
    // it opens the record at bob's other wallet, whose method then stated that carol paid.
    // The method now states that alice paid: the shop's credit, which would open the record
    // for alice, meets carol's opening, reads it and decides again on carol's proof, which
    // the method states carol didn't pay. Nothing is credited (Paykit spec 8.4, "Who paid";
    // 8.1 step 4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let mut till = w
        .join(&w.bob, "till", AppScopes::new().request().build().unwrap())
        .await;
    w.rail.set_paid_by_unanswered(w.alice_id(), true);
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    let record = shop.waiting_proofs().await.unwrap()[0].record;
    let Some(paykit_sdk::rail::RailOutcome::Paid(proved)) =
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
        payment_app_id: till.app_id(),
        list_version: None,
        amount: Some(btc("0.0015")),
        allowance_id: None,
        label: None,
        payment_reference: None,
        proof: proved.proof,
    }
    .to_body(0)
    .unwrap();
    w.inject(
        &w.carol,
        "wallet",
        &w.bob,
        &[till.app_id()],
        "paykit.payment_proof",
        Vec::new(),
        body,
    );
    till.receive(None).await.unwrap();
    let sales = till.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!((sales[0].record, sales[0].payer), (record, w.carol_id()));
    w.rail.set_paid_by_unanswered(w.alice_id(), false);
    w.rail.state_payer(&attempt, w.alice_id());
    let notices = shop.notices().await.unwrap();
    assert_eq!(shop.confirm_payment(&record).await.unwrap(), None);
    assert!(shop.retained_payee_receipts().await.unwrap().is_empty());
    assert_eq!(shop.notices().await.unwrap(), notices);
    till.receive(None).await.unwrap();
    let sales = till.payee_activity().await.unwrap();
    assert!(
        sales.iter().all(|s| s.status != PayeeStatus::Receipted),
        "{sales:?}"
    );
}

/// Another own app writes a value no reader reads at the record of `alice`'s waiting proof.
async fn unreadable_at_its_settlement(
    w: &World,
    shop: &mut Paykit,
    (attempt, alice): &WaitingProofOf,
) {
    use paykit_lib::collections::Collection;
    use pubky_dispatch_client::app::{Collection as DispatchCollection, RecordTarget};
    let settlement = settlement_of(w, *attempt).await;
    let collection = Collection::PayeeActivity;
    let target = RecordTarget::new(
        DispatchCollection::new(collection.name(), collection.fixed_policy()),
        &paykit_lib::derive::natural_key::payee_payment_record(&alice.endpoint, &settlement),
    );
    assert_eq!(shop.app().record_key(&target).unwrap(), alice.record);
    crate::common::inject_raw_value(&w.bob, "shop", shop, &target, b"{\"v\":2}").await;
}

/// The settlement the method names for the payment of `attempt`.
pub(crate) async fn settlement_of(w: &World, attempt: paykit_lib::AttemptId) -> Vec<u8> {
    let Some(paykit_sdk::rail::RailOutcome::Paid(paid)) =
        paykit_sdk::rail::Rail::payment(&*w.rail, attempt)
            .await
            .unwrap()
    else {
        panic!("not paid")
    };
    let on = endpoint("btc-lightning-bolt12");
    paykit_sdk::rail::Rail::settlement_id(&*w.rail, &on, &paid.proof).unwrap()
}

/// `shop` keeps nothing it could ask for, credit or tell of: no notice and no mark of a
/// dropped message.
async fn nothing_told(shop: &Paykit, case: &str) {
    assert!(shop.notices().await.unwrap().is_empty(), "{case}");
    assert!(crate::stored::kept(shop, "pd/").await.is_empty(), "{case}");
}

#[tokio::test]
async fn test_waiting_proofs_sender_who_did_not_pay_goes_whatever_holds_the_opening() {
    // A proof can't open its record now: a batch that opens it with another proof is pending,
    // its sender is blocked, or the record at its key doesn't read. The method states that its
    // sender didn't pay. Nothing is kept of it at the next receive all the same, so it isn't
    // given up with a notice 30 days later (Paykit spec 8.4, "Who paid").
    for case in ["opening pending", "sender blocked", "record unreadable"] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let _carol = w
            .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
            .await;
        let mut shop = contacts_shop(&w).await;
        let waiting = alice_may_open(&w, &mut wallet, &mut shop).await;
        let mut left = Vec::new();
        match case {
            "opening pending" => {
                keep_batches(&w, 1);
                assert!(shop.confirm_payment(&waiting.1.record).await.is_err());
                w.rail.state_payer(&waiting.0, w.alice_id());
                copied_by_carol(&w, &shop, waiting.0).await;
                keep_batches(&w, 20);
                left.push(waiting.1.msg_id.clone());
            }
            "sender blocked" => {
                w.rail.state_payer(&waiting.0, w.carol_id());
                shop.block(&w.alice_id()).await.unwrap();
            }
            _ => {
                w.rail.state_payer(&waiting.0, w.carol_id());
                unreadable_at_its_settlement(&w, &mut shop, &waiting).await;
            }
        }
        shop.receive(None).await.unwrap();
        assert_eq!(
            crate::stored::kept(&shop, "pr/").await.len(),
            left.len(),
            "{case}"
        );
        let listed = shop.waiting_proofs().await.unwrap();
        let listed: Vec<_> = listed.into_iter().map(|p| p.msg_id).collect();
        assert_eq!(listed, left, "{case}");
        nothing_told(&shop, case).await;
    }
}

#[tokio::test]
async fn test_waiting_proofs_kept_proof_goes_once_the_method_no_longer_declares_the_payer() {
    // A proof waits because the method can't say now which settlement it names, or who paid.
    // The method then no longer declares that it states who paid: nothing is kept of the
    // proof, with no notice, and the method is asked nothing about it (Paykit spec 8.4, "Who
    // paid").
    for unnamed_too in [true, false] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        w.rail.settlement_not_now(unnamed_too);
        w.rail.set_paid_by_unanswered(w.alice_id(), true);
        let attempt = paid(&w, &mut wallet, &mut shop).await;
        shop.receive(None).await.unwrap();
        assert_eq!(crate::stored::kept(&shop, "pr/").await.len(), 1);
        w.rail.declare_no_payer(true);
        let asked = || {
            (
                w.rail.settlement_lookups(),
                w.rail.proof_checks().len(),
                w.rail.paid_by_asked(&attempt),
            )
        };
        let before = asked();
        shop.receive(None).await.unwrap();
        assert_eq!(asked(), before, "{unnamed_too}");
        assert!(
            crate::stored::kept(&shop, "pr/").await.is_empty(),
            "{unnamed_too}"
        );
        assert!(shop.payee_activity().await.unwrap().is_empty());
        nothing_told(&shop, "no longer declared").await;
    }
}

#[tokio::test]
async fn test_waiting_proofs_undeclared_payer_asks_nothing_while_the_opening_is_kept() {
    // The batch that opens alice's record is kept over a quota when the method stops declaring
    // that it states who paid. Her proof stays, since that batch may still apply, but the
    // method is asked neither to verify the payment nor who paid it (Paykit spec 8.4, "Who
    // paid"; 8.1, "Kept batch").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (attempt, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
    keep_batches(&w, 1);
    assert!(shop.confirm_payment(&alice.record).await.is_err());
    keep_batches(&w, 20);
    w.rail.declare_no_payer(true);
    let asked = || (w.rail.proof_checks().len(), w.rail.paid_by_asked(&attempt));
    let before = asked();
    shop.receive(None).await.unwrap();
    assert_eq!(asked(), before);
    assert_eq!(crate::stored::kept(&shop, "pr/").await.len(), 1);
    nothing_told(&shop, "opening kept").await;
}

#[tokio::test]
async fn test_waiting_proofs_kept_opening_asks_the_method_nothing() {
    // The batch that opens alice's record is kept over a quota. While it may still apply, no
    // answer of the method could change what becomes of her proof, so it is asked neither to
    // verify the payment nor who paid it (Paykit spec 8.1, "Kept batch"; 8.4, "Who paid").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (attempt, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
    keep_batches(&w, 1);
    assert!(shop.confirm_payment(&alice.record).await.is_err());
    keep_batches(&w, 20);
    let asked = || (w.rail.proof_checks().len(), w.rail.paid_by_asked(&attempt));
    let before = asked();
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].wait, ProofWait::OpeningPending);
    assert_eq!(asked(), before);
}

#[tokio::test]
async fn test_waiting_proofs_proof_kept_over_a_record_now_gone_opens_it_only_for_who_paid() {
    // Carol's copy of alice's proof was kept over a record shown divergent, which the shop no
    // longer holds. It opens that record only as any waiting proof does: not while the method
    // can't say who paid, and never once it states that alice did, whose own proof opens it.
    // Nothing is kept of carol's then, with no notice (Paykit spec 8.4, "Opened once verified"
    // and "Who paid").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    w.rail.set_paid_by_unanswered(w.carol_id(), true);
    let (attempt, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
    w.rail.set_paid_by_unanswered(w.alice_id(), true);
    let copy = copied_by_carol(&w, &shop, attempt).await;
    shop.receive(None).await.unwrap();
    kept_over_its_record(&mut shop, &copy, &settlement_of(&w, attempt).await).await;

    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert!(sales.is_empty(), "{sales:?}");
    assert_eq!(kept_copies(&shop, &copy).await, ["pr/"]);

    w.rail.state_payer(&attempt, w.alice_id());
    w.rail.set_paid_by_unanswered(w.carol_id(), false);
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert!(sales.is_empty(), "{sales:?}");
    assert!(kept_copies(&shop, &copy).await.is_empty());

    w.rail.set_paid_by_unanswered(w.alice_id(), false);
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(
        (sales[0].record, sales[0].payer),
        (alice.record, w.alice_id())
    );
    nothing_told(&shop, "carol didn't pay").await;
    assert!(shop.confirm_payment(&alice.record).await.unwrap().is_some());
}

/// Move the proof `msg_id` that `shop` keeps before its record over that record, as the
/// receive step keeps one while the record is shown divergent.
async fn kept_over_its_record(shop: &mut Paykit, msg_id: &str, settlement: &[u8]) {
    use pubky_dispatch_client::app::LocalWrite;
    let kept = shop.app().protocol_scan("paykit", b"pr/").await.unwrap();
    let (key, value) = kept
        .into_iter()
        .find(|(key, _)| key.ends_with(msg_id.as_bytes()))
        .unwrap();
    let at = String::from_utf8(key.clone()).unwrap();
    let [_, sender, record, _] = at.split('/').collect::<Vec<_>>()[..] else {
        panic!("{at}");
    };
    let mut value: serde_json::Value = serde_json::from_slice(&value).unwrap();
    let message = value["d"].take();
    let settlement = paykit_lib::identifiers::SettlementId::new(settlement.to_vec()).unwrap();
    value["d"] = serde_json::json!({
        "record": record,
        "role": "proof",
        "seen": { "generation": 1, "version": 1 },
        "settlement": settlement.to_text(),
        "message": message,
    });
    let over = LocalWrite::Put {
        key: format!("dw/{record}/proof/{sender}/{msg_id}").into_bytes(),
        value: serde_json::to_vec(&value).unwrap(),
    };
    shop.app_mut()
        .protocol_commit("paykit", &[LocalWrite::Delete { key }, over])
        .await
        .unwrap();
}

#[tokio::test]
async fn test_waiting_proofs_proof_from_a_gone_record_shows_its_kept_opening() {
    // Alice's proof was kept over a record shown divergent, which the shop no longer holds,
    // and the method states that she paid. The batch that opens the record with it is kept
    // over a quota: the proof is one of those waiting, its opening pending, so nothing else
    // of its settlement opens beside it (Paykit spec 8.4, "Opened once verified").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (attempt, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
    kept_over_its_record(&mut shop, &alice.msg_id, &settlement_of(&w, attempt).await).await;
    keep_batches(&w, 20);
    shop.receive(None).await.unwrap();
    assert!(shop.payee_activity().await.unwrap().is_empty());
    let waiting = shop.waiting_proofs().await.unwrap();
    let waiting: Vec<_> = waiting.iter().map(|p| (&p.msg_id, &p.wait)).collect();
    assert_eq!(waiting, [(&alice.msg_id, &ProofWait::OpeningPending)]);
}

#[tokio::test]
async fn test_waiting_proofs_earlier_proof_from_a_gone_record_holds_up_no_other() {
    // Alice's proof was kept over a record shown divergent, which the shop no longer holds,
    // and the method can't say whether she paid. Carol's later proof of the payment, which the
    // method states she made, opens the record all the same: a proof that may not open doesn't
    // hold up another payer's (Paykit spec 8.4, "Opened once verified").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let (attempt, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
    w.rail.set_paid_by_unanswered(w.alice_id(), true);
    w.rail.state_payer(&attempt, w.carol_id());
    kept_over_its_record(&mut shop, &alice.msg_id, &settlement_of(&w, attempt).await).await;
    w.clock.advance_ms(1_000);
    copied_by_carol(&w, &shop, attempt).await;
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    let opened: Vec<_> = sales.iter().map(|s| (s.record, s.payer)).collect();
    assert_eq!(opened, [(alice.record, w.carol_id())]);
}

#[tokio::test]
async fn test_waiting_proofs_kept_opening_from_a_gone_record_holds_its_settlement() {
    // The batch that opens a record with alice's proof, kept before over that record while it
    // was shown divergent, is kept over a quota. Her copy on another endpoint names the same
    // settlement: it opens no second record while that batch may still apply (Paykit spec 8.4,
    // "Opened once verified").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (attempt, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
    kept_over_its_record(&mut shop, &alice.msg_id, &settlement_of(&w, attempt).await).await;
    keep_batches(&w, 1);
    shop.receive(None).await.unwrap();
    assert!(shop.payee_activity().await.unwrap().is_empty());
    copy_on_endpoint(&w, &shop, attempt, &w.alice, "btc-onchain").await;
    keep_batches(&w, 1);
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert!(sales.iter().all(|s| s.record == alice.record), "{sales:?}");
}

/// The values `shop` keeps under `prefix`, each with its key.
async fn kept_rows(shop: &Paykit, prefix: &str) -> Vec<(String, serde_json::Value)> {
    let rows = shop
        .app()
        .protocol_scan("paykit", prefix.as_bytes())
        .await
        .unwrap();
    rows.into_iter()
        .map(|(key, value)| {
            let value = serde_json::from_slice(&value).unwrap();
            (String::from_utf8(key).unwrap(), value)
        })
        .collect()
}

/// Where `shop` keeps the message `msg_id`: over a divergent record (`dw/`), or as a reply
/// before its record (`pr/`); one entry for each copy.
async fn kept_copies(shop: &Paykit, msg_id: &str) -> Vec<&'static str> {
    let mut out = Vec::new();
    for prefix in ["dw/", "pr/"] {
        let rows = kept_rows(shop, prefix).await;
        out.extend(
            rows.iter()
                .filter(|(key, _)| key.ends_with(msg_id))
                .map(|_| prefix),
        );
    }
    out
}

/// Take the record `record` out of the copy `shop` holds on `store`, as if the service listed
/// it no more: what it held there.
fn without_its_record(
    store: &std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
    shop: &Paykit,
    record: &[u8; 32],
) -> Vec<(Vec<u8>, Vec<u8>)> {
    let ns = pubky_dispatch_client::store::client_namespace(&shop.app_id());
    let name = pubky_dispatch_core::enc::b64(record);
    let mut held = Vec::new();
    for prefix in ["rec/", "recc/", "rcdiv/"] {
        held.extend(store.scan(&ns, prefix.as_bytes(), None, 1_000).unwrap());
    }
    held.retain(|(key, _)| key.ends_with(name.as_bytes()));
    assert!(held.len() >= 3, "{held:?}");
    let mut batch = pubky_dispatch_client::store::WriteBatch::new();
    for (key, _) in &held {
        batch.delete(&ns, key.clone()).unwrap();
    }
    store.commit(batch).unwrap();
    held
}

#[tokio::test]
async fn test_waiting_proofs_proof_kept_over_a_divergent_record_waits_as_any_once_it_is_gone() {
    // Another proof of alice's payment comes while the shop's record of it is shown divergent,
    // and is kept over the record. The record goes from the shop's copy. Until the user has
    // confirmed it the proof stays where it is. Then it is one of the waiting proofs of that
    // record: the same message, with the time and the feed position its inbox accepted it at.
    // Where the record is there again first, the proof is written into it, as any message
    // kept over it (Paykit spec 6; 8.4, "Opened once verified").
    for again in [false, true] {
        let w = World::new();
        let base = crate::common::store();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = crate::divergent::shop_on(&w, std::sync::Arc::clone(&base)).await;
        let attempt = paid(&w, &mut wallet, &mut shop).await;
        shop.receive(None).await.unwrap();
        let record = shop.payee_activity().await.unwrap()[0].record;
        crate::divergent::set_divergent(&base, &shop, &record, true);
        let later = "123e4567-e89b-42d3-a456-426614174000";
        copy_with_msg_id(&w, &shop, attempt, &w.alice, later).await;
        shop.receive(None).await.unwrap();
        let over = kept_rows(&shop, "dw/").await;
        assert_eq!(over.len(), 1);
        let message = over[0].1["d"]["message"].clone();
        assert!(message["generation"].is_u64() && message["seq"].is_u64());

        w.rail.set_paid_by_unanswered(w.alice_id(), true);
        let held = without_its_record(&base, &shop, &record);
        shop.receive(None).await.unwrap();
        assert_eq!(kept_copies(&shop, later).await, ["dw/"]);
        if again {
            let ns = pubky_dispatch_client::store::client_namespace(&shop.app_id());
            let mut batch = pubky_dispatch_client::store::WriteBatch::new();
            for (key, value) in held {
                batch.put(&ns, key, value).unwrap();
            }
            base.commit(batch).unwrap();
        }
        crate::divergent::confirm(&mut shop, &record).await.unwrap();
        shop.receive(None).await.unwrap();
        let sales = shop.payee_activity().await.unwrap();
        let waiting = shop.waiting_proofs().await.unwrap();
        if again {
            assert!(kept_copies(&shop, later).await.is_empty());
            assert_eq!((sales.len(), waiting.len()), (1, 0));
        } else {
            assert_eq!(kept_copies(&shop, later).await, ["pr/"]);
            assert_eq!(kept_rows(&shop, "pr/").await[0].1["d"], message);
            // The list still shows the payment, from the copy the shop keeps for it.
            let shown: Vec<_> = sales.iter().map(|s| (s.record, s.status.clone())).collect();
            assert_eq!(shown, [(record, PayeeStatus::ProofReceived)]);
            let waiting: Vec<_> = waiting.iter().map(|p| (&p.msg_id[..], p.record)).collect();
            assert_eq!(waiting, [(later, record)]);
        }
    }
}

#[tokio::test]
async fn test_waiting_proofs_proof_with_its_write_kept_stays_over_a_gone_record() {
    // Another proof of alice's payment was kept over the shop's divergent record of it, and
    // the batch that writes it there, once the user has confirmed the record, is kept over a
    // quota. The record goes from the shop's copy: the proof stays where that batch removes
    // it, and is gone once the batch applies, no other copy left (Paykit spec 8.1, "Kept
    // batch").
    let w = World::new();
    let base = crate::common::store();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = crate::divergent::shop_on(&w, std::sync::Arc::clone(&base)).await;
    let mut other = w
        .join(&w.bob, "other", AppScopes::new().request().build().unwrap())
        .await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    let record = shop.payee_activity().await.unwrap()[0].record;
    crate::divergent::set_divergent(&base, &shop, &record, true);
    let later = "123e4567-e89b-42d3-a456-426614174000";
    copy_with_msg_id(&w, &shop, attempt, &w.alice, later).await;
    shop.receive(None).await.unwrap();
    crate::divergent::confirm(&mut shop, &record).await.unwrap();
    keep_batches(&w, 1);
    shop.receive(None).await.unwrap();
    assert_eq!(kept_copies(&shop, later).await, ["dw/"]);
    assert_eq!(crate::stored::kept(&shop, "hw/").await.len(), 1);

    without_its_record(&base, &shop, &record);
    keep_batches(&w, 20);
    shop.receive(None).await.unwrap();
    assert_eq!(kept_copies(&shop, later).await, ["dw/"]);
    drain_ops_faults(&w, &mut other).await;
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    assert!(kept_copies(&shop, later).await.is_empty());
}

#[tokio::test]
async fn test_waiting_proofs_proof_stays_over_a_record_not_listed_yet() {
    // Alice's proof was kept over a record the shop's copy doesn't hold, and the shop's
    // records aren't all listed: the listing the receive makes fails. The record may be there,
    // so the proof stays where it is. Listed, the record is gone, and the proof opens it as
    // any waiting proof (Paykit spec 8.1, "Records not listed yet"; 8.4, "Opened once
    // verified").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (attempt, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
    kept_over_its_record(&mut shop, &alice.msg_id, &settlement_of(&w, attempt).await).await;
    // The certificate its records were last listed under: none is kept, as after a join.
    let unlisted = pubky_dispatch_client::app::LocalWrite::Delete {
        key: b"lc".to_vec(),
    };
    shop.app_mut()
        .protocol_commit("paykit", &[unlisted])
        .await
        .unwrap();
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/records".into(),
            after: 0,
        });
    let summary = shop.receive(None).await.unwrap();
    assert!(summary.records_unlisted.is_some(), "{summary:?}");
    assert_eq!(kept_copies(&shop, &alice.msg_id).await, ["dw/"]);
    for _ in 0..8 {
        if shop.receive(None).await.unwrap().records_unlisted.is_none() {
            break;
        }
    }
    assert!(kept_copies(&shop, &alice.msg_id).await.is_empty());
    let sales = shop.payee_activity().await.unwrap();
    let opened: Vec<_> = sales.iter().map(|s| (s.record, s.payer)).collect();
    assert_eq!(opened, [(alice.record, w.alice_id())]);
}

#[tokio::test]
async fn test_waiting_proofs_proof_from_a_gone_record_is_moved_in_one_commit() {
    // The app stops right before the commit that files alice's proof, kept over a record now
    // gone, as one of the waiting proofs, or right after it. Loaded again, it holds one copy
    // of the proof either way, and the next receive leaves the one filed, the same message
    // (Paykit spec 8.4, "Opened once verified").
    use pubky_dispatch_client::store::{Fault, FaultStore};
    for applied in [false, true] {
        let w = World::new();
        let store = std::sync::Arc::new(FaultStore::new(crate::common::store(), Fault::None));
        let mut wallet = w.wallet("wallet").await;
        let mut shop = crate::divergent::shop_on(&w, store.clone()).await;
        let (attempt, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
        w.rail.set_paid_by_unanswered(w.alice_id(), true);
        kept_over_its_record(&mut shop, &alice.msg_id, &settlement_of(&w, attempt).await).await;
        let message = kept_rows(&shop, "dw/").await[0].1["d"]["message"].clone();
        if applied {
            store.apply_put_once_as_unknown(b"p/paykit/pr/");
        } else {
            store.fail_put_once(b"p/paykit/pr/");
        }
        assert!(shop.receive(None).await.is_err());
        let app_id = shop.app_id();
        drop(shop);
        let mut shop = w
            .load_on_clock(&w.bob, store.inner(), app_id, w.clock.clone())
            .await;
        let at = if applied { "pr/" } else { "dw/" };
        assert_eq!(kept_copies(&shop, &alice.msg_id).await, [at]);
        shop.receive(None).await.unwrap();
        assert_eq!(kept_copies(&shop, &alice.msg_id).await, ["pr/"]);
        assert_eq!(kept_rows(&shop, "pr/").await[0].1["d"], message);
    }
}

#[tokio::test]
async fn test_waiting_proofs_proof_from_a_gone_record_waits_for_room_among_the_kept() {
    // Alice's proof was kept over a record now gone, and 64 later proofs of hers fill the
    // kept replies one sender may have. Her earlier proof stays where it is and drops none of
    // them, receive after receive. Once one of them goes, it takes the place, and opens its
    // record as any waiting proof (Paykit spec 8.1, "Replies before their record"; 8.4,
    // "Opened once verified").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (attempt, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
    kept_over_its_record(&mut shop, &alice.msg_id, &settlement_of(&w, attempt).await).await;
    for n in 0..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
        unconfirmed_proof(&w, &shop, &w.alice, &format!("later-{n}"));
    }
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
        assert_eq!(kept_copies(&shop, &alice.msg_id).await, ["dw/"]);
        let pool = kept_rows(&shop, "pr/").await;
        assert_eq!(pool.len(), paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER);
        assert!(crate::common::mark_senders(&shop, "pd/").await.is_empty());
        assert!(shop.payee_activity().await.unwrap().is_empty());
    }

    let (key, _) = kept_rows(&shop, "pr/").await.remove(0);
    let key = key.into_bytes();
    shop.app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Delete { key }],
        )
        .await
        .unwrap();
    shop.receive(None).await.unwrap();
    assert!(kept_copies(&shop, &alice.msg_id).await.is_empty());
    let sales = shop.payee_activity().await.unwrap();
    let opened: Vec<_> = sales.iter().map(|s| (s.record, s.payer)).collect();
    assert_eq!(opened, [(alice.record, w.alice_id())]);
}

#[tokio::test]
async fn test_waiting_proofs_proof_without_room_from_a_gone_record_holds_up_no_other() {
    // Alice's proof was kept over a record now gone, the method can't say whether she paid,
    // and her later proofs leave it no room among the kept replies. Carol's later proof of the
    // payment, which the method states she made, opens the record all the same (Paykit spec
    // 8.4, "Opened once verified").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let (attempt, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
    w.rail.set_paid_by_unanswered(w.alice_id(), true);
    w.rail.state_payer(&attempt, w.carol_id());
    kept_over_its_record(&mut shop, &alice.msg_id, &settlement_of(&w, attempt).await).await;
    for n in 0..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
        unconfirmed_proof(&w, &shop, &w.alice, &format!("later-{n}"));
    }
    shop.receive(None).await.unwrap();
    assert_eq!(kept_copies(&shop, &alice.msg_id).await, ["dw/"]);
    copied_by_carol(&w, &shop, attempt).await;
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    let opened: Vec<_> = sales.iter().map(|s| (s.record, s.payer)).collect();
    assert_eq!(opened, [(alice.record, w.carol_id())]);
}

/// `shop`'s backup `bytes` restored into an empty store.
async fn restored_from(w: &World, bytes: &[u8]) -> paykit_sdk::Result<Paykit> {
    Paykit::restore(
        w.env(&w.bob, crate::common::store()),
        paykit_sdk::PaykitConfig::default(),
        &paykit_sdk::PaykitBackup::from_bytes(bytes).unwrap(),
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
}

#[tokio::test]
async fn test_waiting_proofs_backup_with_a_proof_kept_over_its_record_restores() {
    // A backup taken with alice's proof kept over a record now gone, and one taken right after
    // it is filed among the waiting proofs, both restore, and the proof opens its record
    // (Paykit spec 8.4, "Opened once verified").
    for filed in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (attempt, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
        w.rail.set_paid_by_unanswered(w.alice_id(), true);
        kept_over_its_record(&mut shop, &alice.msg_id, &settlement_of(&w, attempt).await).await;
        if filed {
            shop.receive(None).await.unwrap();
        }
        let backup = shop.backup().await.unwrap().to_bytes().unwrap();
        drop(shop);
        let mut shop = restored_from(&w, &backup).await.unwrap();
        let at = if filed { "pr/" } else { "dw/" };
        assert_eq!(kept_copies(&shop, &alice.msg_id).await, [at]);
        shop.receive(None).await.unwrap();
        assert_eq!(kept_copies(&shop, &alice.msg_id).await, ["pr/"]);
        w.rail.set_paid_by_unanswered(w.alice_id(), false);
        shop.receive(None).await.unwrap();
        assert!(kept_copies(&shop, &alice.msg_id).await.is_empty());
        let sales = shop.payee_activity().await.unwrap();
        let opened: Vec<_> = sales.iter().map(|s| (s.record, s.payer)).collect();
        assert_eq!(opened, [(alice.record, w.alice_id())]);
    }
}

#[tokio::test]
async fn test_waiting_proofs_backup_with_a_kept_proof_without_its_generation_is_refused() {
    // A proof kept over a divergent record carries the whole feed position its entry was read
    // at, which orders it among the kept replies once the record is gone (Paykit spec 8.4,
    // "Opened once verified"). A backup that keeps one without its generation isn't restored.
    refused_with_a_kept_proof(|message| assert!(message.remove("generation").is_some())).await;
}

#[tokio::test]
async fn test_waiting_proofs_backup_with_a_kept_proof_marked_as_a_held_list_is_refused() {
    // Only a held list says that it was held under missing history (Paykit spec 6). A proof
    // kept over a divergent record with that member would be filed as a kept reply no read
    // takes, so a backup that holds one isn't restored.
    refused_with_a_kept_proof(|message| {
        assert!(message
            .insert("missing_history".into(), true.into())
            .is_none());
    })
    .await;
}

/// A backup whose proof kept over a divergent record is changed by `change` isn't restored,
/// and the same backup unchanged is.
async fn refused_with_a_kept_proof(
    change: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
) {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (attempt, alice) = alice_may_open(&w, &mut wallet, &mut shop).await;
    kept_over_its_record(&mut shop, &alice.msg_id, &settlement_of(&w, attempt).await).await;
    let backup = shop.backup().await.unwrap().to_bytes().unwrap();
    let good: serde_json::Value = serde_json::from_slice(&backup).unwrap();
    let mut state = crate::restore::layer_of(&good);
    let kept = state.iter_mut().find(|(key, _)| key.starts_with(b"dw/"));
    change(kept.unwrap().1["d"]["message"].as_object_mut().unwrap());
    let bad = crate::restore::with_layer(&good, state);
    let refused = restored_from(&w, &serde_json::to_vec(&bad).unwrap()).await;
    assert!(refused.is_err_and(|error| crate::restore::is_refused(&error)));
    assert!(restored_from(&w, &backup).await.is_ok());
}
