//! A payer that paid one occurrence twice sends a proof of each payment. The payee's record
//! stores one proof and its app credits the occurrence once; the second proof is processed,
//! and shows the payee a duplicate payment (Paykit spec 6, "One message per role").

use paykit_lib::bodies::PaymentProof;
use paykit_lib::AttemptId;
use paykit_sdk::rail::RailOutcome;
use paykit_sdk::{NoticeKind, PayOptions, PayOutcome, Paykit, Rail, RequestRef, SettlementSubject};
use pubky_dispatch_client::clock::Clock;
use serde_json::{Map, Value};

use crate::common::{btc, draft, endpoint, request_from, World};
use crate::paid_after_failure::{handed_off_with, user_resolved_failed};
use crate::period_payments::{by_user, february, january, paid_over_a_pending_payment, subscribed};
use crate::provider_loss::doubt_of;
use crate::waiting_proofs::paid;

/// Alice pays bob's one-time request by hand, confirms that the payment left pending failed,
/// and pays it again. The first payment then completes too. Returns its attempt and the
/// second's, whose proof is on its way; the first's goes once alice's `wallet` resumes.
async fn paid_twice(w: &World, wallet: &mut Paykit, shop: &mut Paykit) -> (AttemptId, AttemptId) {
    let sent = draft("3", w.clock.now_ms());
    let (request, first) = handed_off_with(w, wallet, shop, sent).await;
    user_resolved_failed(wallet, first).await;
    let shown = wallet.pay_request(&request, PayOptions::default()).await;
    let confirmed = PayOptions::default().with_may_be_paid_confirmed(doubt_of(&shown.outcome));
    let second = wallet
        .pay_request(&request, confirmed)
        .await
        .outcome
        .unwrap();
    assert!(matches!(second, PayOutcome::Paid { .. }), "{second:?}");
    wallet.flush().await.unwrap();
    w.rail.settle(&first, true);
    (first, second.attempt_id())
}

/// Alice's `wallet` finishes the payment of `attempt` and sends its proof.
async fn finished(wallet: &mut Paykit, attempt: AttemptId) {
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        resumed.iter().any(|outcome| matches!(
            outcome,
            PayOutcome::Paid { attempt_id, proof_msg_id: Some(_), .. } if *attempt_id == attempt
        )),
        "{resumed:?}"
    );
    wallet.flush().await.unwrap();
}

/// The records `shop` tells its host were paid twice by alice, and nothing else it tells.
pub(crate) async fn told(w: &World, shop: &Paykit) -> Vec<[u8; 32]> {
    let notices = shop.notices().await.unwrap();
    notices
        .iter()
        .map(|notice| match (notice.kind, notice.settlement) {
            (
                NoticeKind::DuplicatePaymentProof,
                Some(SettlementSubject::DuplicateProof { record }),
            ) if notice.counterparty == Some(w.alice_id()) => record,
            _ => panic!("{notice:?}"),
        })
        .collect()
}

/// `shop`'s host acknowledges every notice, and has none left to show.
async fn acknowledged(shop: &mut Paykit) {
    for notice in shop.notices().await.unwrap() {
        shop.acknowledge_notice(&notice.id).await.unwrap();
    }
    assert!(shop.notices().await.unwrap().is_empty());
}

/// Alice's wallet app sends `shop` the proof of `attempt` with the evidence `proof`, of a
/// payment of `request`, or of one without a request, and the shop takes it.
async fn proves(
    w: &World,
    shop: &mut Paykit,
    request: Option<&RequestRef>,
    attempt: AttemptId,
    proof: Map<String, Value>,
) {
    let on = match request {
        Some(_) => "btc-lightning-bolt11",
        None => "btc-lightning-bolt12",
    };
    let refs: Vec<_> = request.iter().map(|request| request.request_hash).collect();
    let body = PaymentProof {
        attempt_id: attempt,
        billing_period: None,
        payment_endpoint_identifier: endpoint(on),
        payment_app_id: shop.app_id(),
        list_version: None,
        amount: request.is_none().then(|| btc("0.0015")),
        allowance_id: None,
        label: None,
        payment_reference: None,
        proof,
    };
    let body = body.to_body(refs.len()).unwrap();
    let (kind, to) = ("paykit.payment_proof", [shop.app_id()]);
    w.inject(&w.alice, "wallet", &w.bob, &to, kind, refs, body);
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
}

/// The evidence `tx`, as the fake payment method gives it.
fn evidence(tx: &str) -> Map<String, Value> {
    Map::from_iter([
        ("rail".to_owned(), "fake".into()),
        ("tx".to_owned(), tx.into()),
    ])
}

#[tokio::test]
async fn test_paid_twice_payee_is_told_of_the_second_payment() {
    // Both proofs of one request reach the shop. Its record keeps the first to arrive and
    // the request is credited once. Each of the shop's own apps tells its host, once, that
    // the payer paid the request again, whichever of them wrote the record.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut till = w.join(&w.bob, "till", crate::credit_once::selling()).await;
    let (first, second) = paid_twice(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    assert!(told(&w, &shop).await.is_empty());
    finished(&mut wallet, first).await;
    shop.receive(None).await.unwrap();
    till.receive(None).await.unwrap();
    let sale = shop.payee_activity().await.unwrap()[0].clone();
    for app in [&mut shop, &mut till] {
        assert_eq!(told(&w, app).await, [sale.record]);
        acknowledged(app).await;
    }
    assert_eq!(sale.attempt_id, Some(second));
    assert!(shop.confirm_payment(&sale.record).await.unwrap().is_some());
    shop.receive(None).await.unwrap();
    assert!(shop.notices().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_paid_twice_payee_is_told_of_a_period_paid_again() {
    // The same for a Billing Period: the notice names the period's record.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let (request, _) = subscribed(&w, &mut shop, &mut wallet).await;
    let (first, _) = paid_over_a_pending_payment(&w, &mut wallet, None, &request).await;
    wallet.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    assert!(told(&w, &shop).await.is_empty());
    w.rail.settle(&first, true);
    finished(&mut wallet, first).await;
    shop.receive(None).await.unwrap();
    let period = shop.payee_activity().await.unwrap()[0].periods[0].record;
    assert_eq!(told(&w, &shop).await, [period]);
}

#[tokio::test]
async fn test_paid_twice_payee_is_told_of_a_period_paid_again_under_details_it_lacks() {
    // The second proof names period details the period's record doesn't hold. The record
    // stores the first proof only, so the second needs no details there: the payee is told at
    // once. The first proof of February naming details it lacks waits for them (Paykit spec
    // 6, "One message per role"; 8.1, "Replies before their record").
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let (request, _) = subscribed(&w, &mut shop, &mut wallet).await;
    let paid = by_user(&mut wallet, &request, january(), PayOptions::default()).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    wallet.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    assert!(told(&w, &shop).await.is_empty());
    let january_record = shop.payee_activity().await.unwrap()[0].periods[0].record;
    for (period, waiting) in [(january(), 0), (february(), 1)] {
        let body = crate::periods::period_proof(&w, shop.app_id(), period).await;
        let refs = vec![request.request_hash, [5; 32]];
        let (kind, to) = ("paykit.payment_proof", [shop.app_id()]);
        w.inject(&w.alice, "wallet", &w.bob, &to, kind, refs, body);
        shop.receive(None).await.unwrap();
        assert_eq!(crate::stored::kept(&shop, "pr/").await.len(), waiting);
        assert_eq!(told(&w, &shop).await, [january_record]);
    }
}

#[tokio::test]
async fn test_paid_twice_another_proof_of_one_payment_tells_nothing() {
    // A proof signed again for the same attempt, whatever its evidence, and one with the same
    // evidence under another attempt show no second payment. Another attempt with other
    // evidence does, and a third such proof tells the host nothing more.
    let w = World::new();
    let mut shop = w.shop().await;
    let _wallet = w.wallet("wallet").await;
    let sent = draft("3", w.clock.now_ms());
    let request = request_from(&mut shop, w.alice_id(), sent).await;
    let attempt = |n: u8| AttemptId::from_bytes([n; 16]);
    for (again, tx) in [(1, "one"), (1, "one"), (1, "two"), (2, "one")] {
        proves(&w, &mut shop, Some(&request), attempt(again), evidence(tx)).await;
        assert!(told(&w, &shop).await.is_empty(), "{again} {tx}");
    }
    let sale = shop.payee_activity().await.unwrap()[0].clone();
    assert_eq!(sale.attempt_id, Some(attempt(1)));
    proves(&w, &mut shop, Some(&request), attempt(2), evidence("two")).await;
    assert_eq!(told(&w, &shop).await, [sale.record]);
    acknowledged(&mut shop).await;
    proves(&w, &mut shop, Some(&request), attempt(3), evidence("three")).await;
    assert!(told(&w, &shop).await.is_empty());
}

#[tokio::test]
async fn test_paid_twice_payee_is_told_where_only_the_second_payment_counts() {
    // The proof that comes first is of a payment the shop can't credit: its method doesn't
    // confirm it, or confirms less than the request asks for. The second payment is right. The
    // record stores one proof, which no later write replaces (Paykit spec 6, "One message per
    // role"; Paykit wire 5.3, "Seen roles"), so the request isn't credited, and the notice is
    // what shows the shop the payment to look for in its method.
    for first in [None, Some("1")] {
        let w = World::new();
        let mut shop = w.shop().await;
        let _wallet = w.wallet("wallet").await;
        let sent = draft("3", w.clock.now_ms());
        let request = request_from(&mut shop, w.alice_id(), sent).await;
        let attempts = [1, 2].map(|n| AttemptId::from_bytes([n; 16]));
        for (attempt, paid, tx) in [(attempts[0], first, "one"), (attempts[1], Some("3"), "two")] {
            if let Some(amount) = paid {
                w.rail
                    .confirm_payment(&attempt, None, btc(amount), evidence(tx));
            }
            proves(&w, &mut shop, Some(&request), attempt, evidence(tx)).await;
        }
        let sale = shop.payee_activity().await.unwrap()[0].clone();
        assert_eq!(sale.attempt_id, Some(attempts[0]));
        assert_eq!(shop.confirm_payment(&sale.record).await.unwrap(), None);
        assert_eq!(told(&w, &shop).await, [sale.record], "{first:?}");
        // Nothing is wrong with the second payment: it credits a request whose record its
        // proof is the first to reach.
        let sent = draft("3", w.clock.now_ms());
        let request = request_from(&mut shop, w.alice_id(), sent).await;
        proves(&w, &mut shop, Some(&request), attempts[1], evidence("two")).await;
        let sales = shop.payee_activity().await.unwrap();
        let hash = Some(request.request_hash);
        let sale = sales.iter().find(|sale| sale.request_hash == hash);
        let record = sale.unwrap().record;
        assert!(shop.confirm_payment(&record).await.unwrap().is_some());
    }
}

#[tokio::test]
async fn test_paid_twice_another_proof_without_a_request_tells_nothing() {
    // A payment without a request has a record of its own, keyed by its settlement. Another
    // proof there, under another attempt and with other evidence, names the same payment
    // (Paykit spec 8.4, "Credited once").
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let first = paid(&w, &mut wallet, &mut shop).await;
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    let Some(RailOutcome::Paid(made)) = Rail::payment(&*w.rail, first).await.unwrap() else {
        panic!("not paid");
    };
    let mut other = made.proof;
    other.insert("note".into(), "again".into());
    let again = AttemptId::from_bytes([2; 16]);
    w.rail
        .confirm_payment(&again, None, btc("0.0015"), other.clone());
    proves(&w, &mut shop, None, again, other).await;
    let held = shop.payee_activity().await.unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].attempt_id, Some(first));
    assert!(told(&w, &shop).await.is_empty());
}
