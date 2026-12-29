//! Payments without a request (Paykit spec 8.4): to a Private Payment List's endpoints, with
//! single-use endpoints reserved in the attempt's batch, and credited once by settlement.

use paykit_sdk::{PayOptions, PayOutcome, PayeeStatus, Paykit, Refusal, UnrequestedPayment};
use pubky_dispatch_client::app::AppEvent;
use pubky_dispatch_client::clock::Clock;

use crate::common::{
    btc, endpoint, inject_raw_value, list_version, single_use_payload, FinishRestore, World,
    HOUR_MS,
};

/// How many `private_payment_list_request`s `shop` takes at its next receive. It publishes no
/// list, so each one is taken with no effect (Paykit spec 8.4).
async fn list_requests(shop: &mut Paykit) -> usize {
    let got = shop.receive(None).await.unwrap();
    got.report
        .events
        .iter()
        .filter(|e| {
            matches!(e, AppEvent::MessageReceived { kind, .. }
                if kind == "paykit.private_payment_list_request")
        })
        .count()
}

fn to_bob(w: &World, value: &str, id: &str) -> UnrequestedPayment {
    UnrequestedPayment::new(w.bob_id(), btc(value))
        .with_options(PayOptions::default().with_endpoint(endpoint(id)))
}

#[tokio::test]
async fn test_unrequested_payment_paid_proven_and_receipted() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    assert_eq!(wallet.receive(None).await.unwrap().applied.len(), 1);

    let outcome = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-lightning-bolt12"))
        .await
        .outcome
        .unwrap();
    let PayOutcome::Paid { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(w.rail.executions(&attempt_id), 1);

    // The payee credits it by its settlement, verifies it and sends a receipt.
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].request_hash, None);
    assert_eq!(sales[0].payment_reference, None);
    assert_eq!(sales[0].destination, None);
    assert_eq!(sales[0].created_at_ms, None);
    assert_eq!(sales[0].metadata, None);
    assert_eq!(sales[0].amount, Some(btc("0.0015")));
    assert_eq!(sales[0].payer, w.alice_id());
    assert_eq!(sales[0].status, PayeeStatus::ProofReceived);
    assert!(shop
        .confirm_payment(&sales[0].record)
        .await
        .unwrap()
        .is_some());
    let applied = wallet.receive(None).await.unwrap().applied;
    assert_eq!(applied.len(), 1);

    // A reusable endpoint consumes nothing: it is paid again at once.
    let again = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-lightning-bolt12"))
        .await
        .outcome
        .unwrap();
    assert!(matches!(again, PayOutcome::Paid { .. }), "{again:?}");
    shop.receive(None).await.unwrap();
    assert_eq!(shop.payee_activity().await.unwrap().len(), 2);
}

/// The transfer a refusal of `wallet`'s payment of `value` to bob's Lightning endpoint shows.
async fn transfer_shown(w: &World, wallet: &mut Paykit, value: &str) -> paykit_sdk::TransferQuote {
    let refused = wallet
        .pay_without_request(to_bob(w, value, "btc-lightning-bolt12"))
        .await
        .outcome
        .unwrap_err();
    let Some(Refusal::Transfer { quote, .. }) = refused.refusal() else {
        panic!("{refused:?}");
    };
    (**quote).clone()
}

/// The amounts `app`'s one payment without a request states: its record's, and its stored
/// proof's.
async fn stated_amounts(app: &Paykit) -> (serde_json::Value, serde_json::Value) {
    let records = app.app().records_of("paykit.payer_activity").await.unwrap();
    let [record] = records.as_slice() else {
        panic!("one payment");
    };
    let value: serde_json::Value = serde_json::from_slice(record.content.value().unwrap()).unwrap();
    let proof =
        pubky_dispatch_core::enc::unb64(value["proof"]["plaintext"]["json"].as_str().unwrap());
    let proof: serde_json::Value = serde_json::from_slice(&proof.unwrap()).unwrap();
    (
        value["unrequested"]["amount"].clone(),
        proof["body"]["amount"].clone(),
    )
}

#[tokio::test]
async fn test_unrequested_confirmed_transfer_is_the_amount_proven_and_receipted() {
    // The user enters 0.001 btc, bob's endpoint fixes 0.0012, and the user confirms that
    // transfer. The payment's record and its proof state the 0.0012 that moved, so bob's
    // method confirms the payment and its receipt comes back, also when the method's answer
    // was lost and its history showed the payment later (Paykit wire 4.10, 5.3).
    for answered in [true, false] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let fixed = lightning("lno1fixed?amount=0.0012");
        w.list_to_alice_with(&mut shop, &[wallet.app_id()], list_version(1, 1), fixed)
            .await;
        wallet.receive(None).await.unwrap();
        let quote = transfer_shown(&w, &mut wallet, "0.001").await;
        assert_eq!(quote.amount, btc("0.001"));
        assert_eq!(quote.transfer.amount, Some(btc("0.0012")));
        if !answered {
            w.rail.next(paykit_sdk::rail::Behaviour::LoseAnswer);
        }
        let mut confirmed = to_bob(&w, "0.001", "btc-lightning-bolt12");
        confirmed.options = confirmed.options.with_transfer_confirmed(quote);
        let outcome = wallet.pay_without_request(confirmed).await.outcome.unwrap();
        if !answered {
            assert!(matches!(outcome, PayOutcome::Pending { .. }), "{outcome:?}");
            wallet.resume_payments().await.unwrap();
        }
        let paid = wallet.payments().await.unwrap().remove(0);
        assert_eq!(paid.stage, paykit_sdk::Stage::Finished);
        assert_eq!(paid.amount, btc("0.001"));
        assert_eq!(paid.paid, Some(btc("0.0012")));
        assert_eq!(w.rail.paid_amount(&paid.attempt_id), paid.paid);
        let stated = serde_json::json!({ "value": "0.0012", "asset": "btc" });
        assert_eq!(
            stated_amounts(&wallet).await,
            (stated.clone(), stated),
            "answered: {answered}"
        );

        wallet.flush().await.unwrap();
        shop.receive(None).await.unwrap();
        shop.receive(None).await.unwrap();
        let sale = shop.payee_activity().await.unwrap()[0].clone();
        assert_eq!(sale.amount, Some(btc("0.0012")));
        assert!(shop.confirm_payment(&sale.record).await.unwrap().is_some());
        wallet.receive(None).await.unwrap();
        assert!(wallet.payments().await.unwrap()[0].receipt.is_some());
    }
}

#[tokio::test]
async fn test_unrequested_transfer_of_unknown_amount_states_the_amount_asked() {
    // The method can't tell what bob's endpoint transfers, and the user pays it anyway: the
    // record and the proof state the amount the method was asked for (Paykit spec 7.2 step 1,
    // wire 4.10).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let unknown = lightning("lno1fixed?amount=unknown");
    w.list_to_alice_with(&mut shop, &[wallet.app_id()], list_version(1, 1), unknown)
        .await;
    wallet.receive(None).await.unwrap();
    let quote = transfer_shown(&w, &mut wallet, "0.001").await;
    assert_eq!(quote.transfer.amount, None);
    let mut confirmed = to_bob(&w, "0.001", "btc-lightning-bolt12");
    confirmed.options = confirmed.options.with_transfer_confirmed(quote);
    let outcome = wallet.pay_without_request(confirmed).await.outcome.unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(wallet.payments().await.unwrap()[0].paid, None);
    let stated = serde_json::json!({ "value": "0.001", "asset": "btc" });
    assert_eq!(stated_amounts(&wallet).await, (stated.clone(), stated));
}

#[tokio::test]
async fn test_unrequested_single_use_endpoint_used_once() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    w.list_to_alice(
        &mut shop,
        &[wallet.app_id(), phone.app_id()],
        list_version(1, 1),
    )
    .await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();

    let outcome = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-bitcoin-p2wpkh"))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");

    // The phone still holds the list as it was: its attempt's batch fails the list record's
    // version, and nothing is paid.
    let raced = phone
        .pay_without_request(to_bob(&w, "0.0015", "btc-bitcoin-p2wpkh"))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(raced, paykit_sdk::PaykitError::Conflict(_)),
        "{raced:?}"
    );

    // Once it reads the mark, the endpoint is used; so it is for the wallet.
    phone.receive(None).await.unwrap();
    let used = phone
        .pay_without_request(to_bob(&w, "0.0015", "btc-bitcoin-p2wpkh"))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(used.refusal(), Some(Refusal::WaitingForList { .. })),
        "{used:?}"
    );
    let used = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-bitcoin-p2wpkh"))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(used.refusal(), Some(Refusal::WaitingForList { .. })),
        "{used:?}"
    );
    assert_eq!(w.rail.all_executions().len(), 1);

    // A newer list carries a fresh single-use endpoint.
    w.clock.advance_ms(1000);
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 2))
        .await;
    wallet.receive(None).await.unwrap();
    let fresh = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-bitcoin-p2wpkh"))
        .await
        .outcome
        .unwrap();
    assert!(matches!(fresh, PayOutcome::Paid { .. }), "{fresh:?}");
}

#[tokio::test]
async fn test_unrequested_without_a_list_refused() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let refused = wallet
        .pay_without_request(to_bob(&w, "1", "btc-lightning-bolt12"))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::WaitingForList { .. })),
        "{refused:?}"
    );
    let public = wallet
        .pay_without_request(to_bob(&w, "1", "btc-lightning-bolt12").with_options(
            PayOptions::default().with_mode(paykit_sdk::PaymentMode::Public(
                pubky_dispatch_client::app::UserConfirmed::new(),
            )),
        ))
        .await
        .outcome
        .unwrap_err();
    // Nor can bob be paid publicly: he has no identity.json, so no current app (Paykit spec
    // 4).
    assert!(
        matches!(public.refusal(), Some(Refusal::IdentityUnavailable(_))),
        "{public:?}"
    );
}

#[tokio::test]
async fn test_unrequested_expired_list_refused() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    shop.receive(None).await.unwrap();
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    let refused = wallet
        .pay_without_request(to_bob(&w, "1", "btc-lightning-bolt12"))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::WaitingForList { .. })),
        "{refused:?}"
    );
    // An expired list is treated as missing: the payee is asked for its current one
    // (Paykit wire 4.13).
    assert_eq!(list_requests(&mut shop).await, 1);
}

/// The refusal of paying bob's Lightning offer, which `wallet` holds no usable list for.
async fn pay_lightning(w: &World, wallet: &mut Paykit) -> paykit_sdk::PaykitError {
    wallet
        .pay_without_request(to_bob(w, "1", "btc-lightning-bolt12"))
        .await
        .outcome
        .unwrap_err()
}

#[tokio::test]
async fn test_unrequested_without_a_list_asks_the_payee_once_while_outstanding() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    // Bob shares nothing yet, but takes alice's messages.
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let refused = pay_lightning(&w, &mut wallet).await;
    assert!(
        matches!(refused.refusal(), Some(Refusal::WaitingForList { .. })),
        "{refused:?}"
    );
    assert_eq!(list_requests(&mut shop).await, 1);
    // Asked again while that request is outstanding, nothing more is sent.
    let refused = pay_lightning(&w, &mut wallet).await;
    assert!(
        matches!(refused.refusal(), Some(Refusal::WaitingForList { .. })),
        "{refused:?}"
    );
    assert_eq!(list_requests(&mut shop).await, 0);
    // A day on, unanswered, it is asked once more.
    w.clock.advance_ms(24 * HOUR_MS + 1);
    pay_lightning(&w, &mut wallet).await;
    assert_eq!(list_requests(&mut shop).await, 1);
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_unrequested_used_up_list_asks_again_for_each_newer_version() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-bitcoin-p2wpkh"))
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    shop.receive(None).await.unwrap();
    // The single-use endpoint is used: the list is used up for it, and the payee is asked.
    let used = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-bitcoin-p2wpkh"))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(used.refusal(), Some(Refusal::WaitingForList { .. })),
        "{used:?}"
    );
    assert_eq!(list_requests(&mut shop).await, 1);
    wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-bitcoin-p2wpkh"))
        .await
        .outcome
        .unwrap_err();
    assert_eq!(list_requests(&mut shop).await, 0);
    // A newer list, used up in turn, is a new version held: asked at once, within the day.
    w.clock.advance_ms(1000);
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 2))
        .await;
    wallet.receive(None).await.unwrap();
    wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-bitcoin-p2wpkh"))
        .await
        .outcome
        .unwrap();
    shop.receive(None).await.unwrap();
    let used = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-bitcoin-p2wpkh"))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(used.refusal(), Some(Refusal::WaitingForList { .. })),
        "{used:?}"
    );
    assert_eq!(list_requests(&mut shop).await, 1);
}

#[tokio::test]
async fn test_unrequested_after_an_idle_spell_not_refused_for_its_deadline() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    // The wallet hears nothing from its Dispatch for 11 minutes: the highest service time it
    // verified is older than the deadline's 10 minutes. The deadline is set from the latest
    // service time, read first, never from that old one (Paykit spec 8.4, Dispatch spec 10.1).
    w.clock.advance_ms(11 * 60_000);
    let outcome = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-lightning-bolt12"))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

#[tokio::test]
async fn test_unrequested_proof_and_receipt_carry_the_attempt_and_no_request_members() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    let outcome = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-bitcoin-p2wpkh"))
        .await
        .outcome
        .unwrap();
    let PayOutcome::Paid { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };
    // The payee takes the proof: one without refs carries no label, Billing Period, payment
    // reference or Allowance, and the list version of its list destination (Paykit wire
    // 4.10, 5.3).
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "the proof wasn't taken");
    assert_eq!(sales[0].attempt_id, Some(attempt_id));
    assert!(shop
        .confirm_payment(&sales[0].record)
        .await
        .unwrap()
        .is_some());
    wallet.receive(None).await.unwrap();
    // The payer's record holds both: the receipt names the proof's attempt, which is the
    // record's (Paykit wire 4.11, 5.3).
    let held = wallet
        .app()
        .records_of("paykit.payer_activity")
        .await
        .unwrap()
        .into_iter()
        .find_map(|r| r.content.value().map(<[u8]>::to_vec))
        .unwrap();
    let record: serde_json::Value = serde_json::from_slice(&held).unwrap();
    let body = |member: &str| {
        let json = record[member]["plaintext"]["json"].as_str().unwrap();
        let bytes = pubky_dispatch_core::enc::unb64(json).unwrap();
        let message: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        message["body"].clone()
    };
    let proof = body("proof");
    for member in [
        "label",
        "billing_period",
        "payment_reference",
        "allowance_id",
    ] {
        assert!(proof[member].is_null(), "{member} in a proof without refs");
    }
    assert_eq!(
        proof["list_version"], record["unrequested"]["list_version"],
        "the proof's list version isn't the destination's"
    );
    assert!(!record["unrequested"]["list_version"].is_null());
    let receipt = body("receipt");
    assert_eq!(receipt["attempt_id"], proof["attempt_id"]);
    assert_eq!(receipt["attempt_id"], record["attempt_id"]);
    assert!(receipt["billing_period"].is_null());
}

#[tokio::test]
async fn test_unrequested_next_generation_list_replaces_the_last_counter() {
    // Versions compare generation first, then counter: the shop's list at the next
    // generation's first counter is newer than one at the last counter of the generation
    // before, replaces it, and is the one paid (Paykit wire 4.13).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let last = list_version(1, pubky_dispatch_core::json::MAX_INT);
    let next = list_version(2, 1);
    w.list_to_alice(&mut shop, &[wallet.app_id()], last).await;
    wallet.receive(None).await.unwrap();
    w.list_to_alice(&mut shop, &[wallet.app_id()], next).await;
    wallet.receive(None).await.unwrap();
    assert!(wallet.held_lists().await.unwrap().is_empty());
    // A list is paid from only once bob's verified identity has reached its generation
    // (Paykit wire 4.13): his identity moves to generation 2 first.
    let old = w.homeserver.identity_doc(&w.bob_id()).unwrap();
    w.bob
        .sign_next(|body| {
            body.service_keys
                .push(pubky_dispatch_core::records::ServiceKeyEntry {
                    generation: old.generation(),
                    key: old.body().inbox.service_key,
                });
            body.generation = old.generation() + 1;
        })
        .unwrap();
    let outcome = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-bitcoin-p2wpkh"))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    let held = wallet
        .app()
        .records_of("paykit.payer_activity")
        .await
        .unwrap()
        .into_iter()
        .find_map(|r| r.content.value().map(<[u8]>::to_vec))
        .unwrap();
    let record: serde_json::Value = serde_json::from_slice(&held).unwrap();
    assert_eq!(
        record["unrequested"]["list_version"],
        serde_json::to_value(next).unwrap()
    );
    assert_eq!(record["unrequested"]["payload"], single_use_payload(next));
}

// ---------------------------------------------------------------------------------------
// A later `payment_lists` write another own app makes (Paykit wire 5.4, "Seen lists")

/// A `private_payment_list` from bob's `shop` to alice at `version`, with one single-use
/// on-chain endpoint paying `payload`, as a record stores it: signed, not delivered.
pub(crate) fn stored_list(
    w: &World,
    version: paykit_lib::ListVersion,
    payload: &str,
) -> serde_json::Value {
    let mut endpoints = std::collections::BTreeMap::new();
    endpoints.insert(
        crate::common::endpoint("btc-bitcoin-p2wpkh"),
        paykit_lib::bodies::ListEndpoint {
            payload: paykit_lib::PaymentEndpointPayload::new(payload).unwrap(),
            single_use: true,
        },
    );
    let body = paykit_lib::bodies::PrivatePaymentList {
        version,
        payment_endpoints: endpoints,
        expires_at: w.clock.now_ms() + 30 * 24 * crate::common::HOUR_MS,
    }
    .to_body()
    .unwrap();
    let plaintext = w.sign_as(
        &w.bob,
        "shop",
        &w.alice,
        "paykit.private_payment_list",
        vec![],
        body,
    );
    let keys = w.bob.identity().app_keys("shop");
    let cert = w.bob.dispatch().app(&keys.app_id_bytes()).cert.unwrap();
    serde_json::json!({
        "sender": pubky_dispatch_core::enc::pubky_id(&w.bob_id()),
        "cert": { "body": cert.signed().body, "sig": cert.signed().sig },
        "plaintext": {
            "sender_app": pubky_dispatch_core::enc::b64(&plaintext.sender_app_id()),
            "signature": pubky_dispatch_core::enc::b64(&plaintext.signature()),
            "json": pubky_dispatch_core::enc::b64(plaintext.json()),
        },
        "accepted_at": null,
    })
}

/// The `payment_lists` record of bob's shop, as `app` holds it, and its target.
pub(crate) async fn list_record(
    app: &paykit_sdk::Paykit,
    w: &World,
) -> (pubky_dispatch_client::app::RecordTarget, serde_json::Value) {
    use paykit_lib::collections::Collection;
    let shop = w.bob.identity().app_keys("shop").app_id_bytes();
    let target = pubky_dispatch_client::app::RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(
            Collection::PaymentLists.name(),
            Collection::PaymentLists.policy(None),
        ),
        &paykit_lib::derive::natural_key::payment_list(&w.bob_id(), &shop),
    );
    let key = app.app().record_key(&target).unwrap();
    let held = app.app().shared_record(&key).await.unwrap().unwrap();
    let value = serde_json::from_slice(held.content.value().unwrap()).unwrap();
    (target, value)
}

/// The version of the list [`written_by_the_phone`] starts from.
fn phone_list_version() -> paykit_lib::ListVersion {
    list_version(1, 1)
}

/// The phone, another own app, writes the record `change` makes of the one it holds, a list of
/// [`phone_list_version`] paid to its single-use endpoint; the wallet then reads its feed. Returns what the wallet holds after, and its flagged writes.
async fn written_by_the_phone(
    w: &World,
    change: impl FnOnce(&World, &mut serde_json::Value),
) -> (
    serde_json::Value,
    Vec<pubky_dispatch_client::app::FlaggedWrite>,
    serde_json::Value,
) {
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], phone_list_version())
        .await;
    wallet.receive(None).await.unwrap();
    // The wallet pays its single-use endpoint: the record marks it used.
    let paid = wallet
        .pay_without_request(to_bob(w, "0.0015", "btc-bitcoin-p2wpkh"))
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    phone.receive(None).await.unwrap();
    let (target, mut value) = list_record(&phone, w).await;
    let before = list_record(&wallet, w).await.1;
    assert_eq!(before["used"].as_array().unwrap().len(), 1);
    change(w, &mut value);
    let bytes = serde_json::to_vec(&value).unwrap();
    let entry = phone
        .app_mut()
        .record_op(&target, Some(&bytes), Vec::new())
        .await
        .unwrap();
    phone
        .app_mut()
        .submit_batch(pubky_dispatch_client::app::OpBatch::for_protocol("paykit").entry(entry))
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    let after = list_record(&wallet, w).await.1;
    let flagged = wallet.app().flagged_writes().await.unwrap();
    (before, flagged, after)
}

#[tokio::test]
async fn test_unrequested_later_list_record_with_another_list_at_its_version_flagged() {
    let w = World::new();
    let (before, flagged, after) = written_by_the_phone(&w, move |w, value| {
        // Another list at the version held: an equivocation, never taken.
        let other = stored_list(w, phone_list_version(), "bc1qother");
        assert_ne!(value["list"], other);
        value["list"] = other;
    })
    .await;
    assert_eq!(flagged.len(), 1, "{flagged:?}");
    assert_eq!(after, before, "the write was taken");
}

#[tokio::test]
async fn test_unrequested_later_list_record_dropping_a_used_mark_flagged() {
    let w = World::new();
    let (before, flagged, after) = written_by_the_phone(&w, move |_, value| {
        // The same list, but the single-use mark seen of it dropped (Paykit wire 5.4).
        value["used"] = serde_json::json!([]);
    })
    .await;
    assert_eq!(flagged.len(), 1, "{flagged:?}");
    assert_eq!(after, before, "the write was taken");
}

#[tokio::test]
async fn test_unrequested_newer_list_record_without_the_older_lists_mark_taken() {
    let w = World::new();
    let (before, flagged, after) = written_by_the_phone(&w, move |w, value| {
        // The marks go with their list: a newer one carries none over (Paykit wire 5.4).
        let newer = phone_list_version().next().unwrap();
        value["list"] = stored_list(w, newer, "bc1qnewer");
        value["used"] = serde_json::json!([]);
    })
    .await;
    assert!(flagged.is_empty(), "{flagged:?}");
    assert_ne!(after["list"], before["list"]);
    assert_eq!(after["used"], serde_json::json!([]));
}

// ---------------------------------------------------------------------------------------
// A `payment_lists` record that doesn't read is never written over without its marks

#[tokio::test]
async fn test_unrequested_list_over_a_record_that_doesnt_read_keeps_single_use_marks() {
    use paykit_lib::collections::Collection;
    use pubky_dispatch_client::app::{Collection as DispatchCollection, OpBatch, RecordTarget};

    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut tool = w.wallet("tool").await;
    let mut shop = w.shop().await;
    w.list_to_alice(
        &mut shop,
        &[wallet.app_id(), phone.app_id()],
        list_version(1, 1),
    )
    .await;
    // The wallet pays the single-use endpoint: it is marked used in the record, in the
    // attempt's batch.
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-bitcoin-p2wpkh"))
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    // A faulty own app writes a value that doesn't read over the record.
    let collection = Collection::PaymentLists;
    let target = RecordTarget::new(
        DispatchCollection::new(collection.name(), collection.policy(None)),
        &paykit_lib::derive::natural_key::payment_list(&w.bob_id(), &shop.app_id()),
    );
    tool.app_mut().read_record(&target).await.unwrap();
    let op = tool
        .app_mut()
        .record_op(&target, Some(b"{\"not\":\"a list record\"}"), Vec::new())
        .await
        .unwrap();
    tool.app_mut()
        .submit_batch(OpBatch::for_protocol("paykit").entry(op))
        .await
        .unwrap();

    // The phone reads the list only now. It never saw the record read, so it takes the
    // value that doesn't read; it doesn't write the list over it, which would drop the
    // single-use mark, and keeps it until the record reads.
    phone.receive(None).await.unwrap();
    let held = phone.held_lists().await.unwrap();
    assert_eq!(held.len(), 1, "{held:?}");
    assert_eq!(held[0].payee, w.bob_id());
    assert_eq!(held[0].version, list_version(1, 1));
    let refused = phone
        .pay_without_request(to_bob(&w, "0.0015", "btc-bitcoin-p2wpkh"))
        .await
        .outcome;
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(w.rail.all_executions().len(), 1);
}

/// A store whose reads of Paykit's kept list deletes (`lgone/`) fail once `lost_reads` is
/// armed, and whose commits keeping a batch the client signed fail once `batch_keeps` is.
#[derive(Default)]
struct FailingListStore {
    inner: pubky_dispatch_client::store::MemoryStore,
    lost_reads: std::sync::atomic::AtomicBool,
    batch_keeps: std::sync::atomic::AtomicBool,
}

impl FailingListStore {
    /// Whether `batch` is to fail: armed, it keeps a batch, as its next creation number shows.
    fn fails(&self, batch: &pubky_dispatch_client::store::WriteBatch) -> bool {
        use pubky_dispatch_client::store::Write;
        self.batch_keeps.load(std::sync::atomic::Ordering::SeqCst)
            && batch.writes().iter().any(|write| match write {
                Write::Put { key, .. } | Write::Delete { key, .. } => key.ends_with(b"keptn"),
                Write::DeletePrefix { .. } => false,
            })
    }
}

impl pubky_dispatch_client::store::StateStore for FailingListStore {
    fn get(
        &self,
        ns: &str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, pubky_dispatch_client::error::StoreError> {
        if self.lost_reads.load(std::sync::atomic::Ordering::SeqCst)
            && key.windows(6).any(|part| part == b"lgone/")
        {
            return Err(pubky_dispatch_client::error::StoreError::Unavailable);
        }
        self.inner.get(ns, key)
    }

    fn scan(
        &self,
        ns: &str,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: u32,
    ) -> Result<Vec<pubky_dispatch_client::store::KeyValue>, pubky_dispatch_client::error::StoreError>
    {
        self.inner.scan(ns, prefix, after, limit)
    }

    fn commit(
        &self,
        batch: pubky_dispatch_client::store::WriteBatch,
    ) -> Result<(), pubky_dispatch_client::error::StoreError> {
        if self.fails(&batch) {
            return Err(pubky_dispatch_client::error::StoreError::Unavailable);
        }
        self.inner.commit(batch)
    }

    fn acquire(
        &self,
        ns: &str,
        owner: pubky_dispatch_client::store::StoreOwner,
    ) -> Result<
        pubky_dispatch_client::store::AcquireOutcome,
        pubky_dispatch_client::error::StoreError,
    > {
        self.inner.acquire(ns, owner)
    }

    fn commit_if(
        &self,
        ns: &str,
        owner: pubky_dispatch_client::store::StoreOwner,
        batch: pubky_dispatch_client::store::WriteBatch,
    ) -> Result<pubky_dispatch_client::store::CommitOutcome, pubky_dispatch_client::error::StoreError>
    {
        if self.fails(&batch) {
            return Err(pubky_dispatch_client::error::StoreError::Unavailable);
        }
        self.inner.commit_if(ns, owner, batch)
    }
}

#[tokio::test]
async fn test_unrequested_held_list_placement_reports_a_failed_batch_keep_keeping_its_hold() {
    let w = World::new();
    let failing = std::sync::Arc::new(FailingListStore::default());
    let mut wallet = w
        .wallet_on(
            "wallet",
            std::sync::Arc::clone(&failing)
                as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
        )
        .await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    // A newer list whose record write is refused is held, the record still reading.
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 2))
        .await;
    crate::common::refuse_writes(&w.alice, 2);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.held_lists().await.unwrap().len(), 1);
    // The store fails keeping the placement's batch: the receive reports it, rather than
    // end as if the write were sent or refused by the Dispatch (Paykit spec 6).
    failing
        .batch_keeps
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let error = wallet.receive(None).await.unwrap_err();
    assert!(
        matches!(
            error,
            paykit_sdk::PaykitError::Client(pubky_dispatch_client::app::AppError::Store(_))
        ),
        "{error:?}"
    );
    failing
        .batch_keeps
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let held = wallet.held_lists().await.unwrap();
    assert_eq!(held.len(), 1, "{held:?}");
    assert_eq!(held[0].version, list_version(1, 2));
    // Healed, the next receives place it.
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert!(wallet.held_lists().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_unrequested_with_the_own_dispatch_down_refused_and_nothing_paid() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    // Alice's Dispatch stops answering: the SDK makes no payment without it (Paykit spec 8.4
    // allows one to a reusable public endpoint; this SDK pays attempt-first only).
    w.router.remove(w.alice.origin());
    let refused = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-lightning-bolt12"))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::DispatchUnavailable(_))),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    assert!(wallet.payments().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_unrequested_with_the_own_dispatch_unavailable_refused_and_nothing_paid() {
    // The Dispatch answers `503 unavailable`: the same refusal as one that doesn't answer.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/claims".into(),
            code: pubky_dispatch_core::http::ErrorCode::Unavailable,
            current: serde_json::Value::Null,
        });
    let refused = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-lightning-bolt12"))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::DispatchUnavailable(_))),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    assert!(wallet.payments().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_unrequested_paid_with_its_outcome_unwritten_is_no_error() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    // The attempt's batch goes through; the outcome's, after the method paid, can't connect.
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/ops".into(),
            after: 1,
        });
    let outcome = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-lightning-bolt12"))
        .await
        .outcome
        .unwrap();
    let PayOutcome::PaidOutcomeUnwritten { attempt_id, .. } = outcome else {
        panic!("money moved, so the call reports it paid: {outcome:?}");
    };
    assert_eq!(w.rail.executions(&attempt_id), 1);
    // A resume writes the outcome and sends the proof, paying nothing again.
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::RailPaid
    );
    wallet.resume_payments().await.unwrap();
    wallet.flush().await.unwrap();
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Finished
    );
    assert_eq!(w.rail.executions(&attempt_id), 1);
    shop.receive(None).await.unwrap();
    assert_eq!(shop.payee_activity().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_unrequested_list_ask_mark_backs_up_and_restores() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let refused = pay_lightning(&w, &mut wallet).await;
    assert!(
        matches!(refused.refusal(), Some(Refusal::WaitingForList { .. })),
        "{refused:?}"
    );
    let marks = crate::stored::kept(&wallet, "lq/").await;
    assert!(!marks.is_empty());
    let backup = wallet.backup().await.expect("a backup with an lq/ mark");
    let backup = paykit_sdk::PaykitBackup::from_bytes(&backup.to_bytes().unwrap()).unwrap();
    let mut restored = Paykit::restore(
        w.env(&w.alice, crate::common::store()),
        paykit_sdk::PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .expect("restore of a backup with an lq/ mark");
    assert_eq!(crate::stored::kept(&restored, "lq/").await, marks);
    let _ = restored.backup().await.expect("backup after restore");
}

/// The signer stores app `app`'s key bundle for `cert`, every data epoch up to the current.
pub(crate) fn store_bundle(w: &World, app: [u8; 16], cert: &pubky_dispatch_core::records::AppCert) {
    store_bundle_from(w, app, cert, 1);
}

/// The signer stores app `app`'s key bundle for `cert`, the data epochs from `first` to the
/// current.
pub(crate) fn store_bundle_from(
    w: &World,
    app: [u8; 16],
    cert: &pubky_dispatch_core::records::AppCert,
    first: u64,
) {
    store_bundle_at(&w.alice, w.alice.dispatch(), app, cert, first);
}

pub(crate) fn store_bundle_at(
    signer: &pubky_dispatch_client::testing::TestSigner,
    dispatch: &pubky_dispatch_client::testing::ScriptedDispatch,
    app: [u8; 16],
    cert: &pubky_dispatch_core::records::AppCert,
    first: u64,
) {
    use pubky_dispatch_client::app::Protocol as _;
    let epoch = dispatch.identity_doc().unwrap().data_epoch();
    let protocol = paykit_sdk::PaykitProtocol::new();
    let parts = pubky_dispatch_core::records::seal_bundle_parts(
        signer.identity().key(),
        cert,
        first,
        epoch,
        &|scope| scope == "chat" || protocol.has_keys(scope),
    )
    .unwrap();
    for part in parts {
        dispatch
            .signer_op(pubky_dispatch_core::ops::OpKind::KeyBundlePut(
                pubky_dispatch_core::ops::KeyBundlePut {
                    target_app_id: app,
                    bundle: part.bundle,
                    first_epoch: part.first_epoch,
                    last_epoch: part.last_epoch,
                },
            ))
            .unwrap();
    }
}

#[tokio::test]
async fn test_unrequested_list_over_a_value_awaiting_its_epoch_key_placed_once_it_opens() {
    // The wallet paid the single-use endpoint, marked used in the record. The data epoch
    // rotates; the phone gets the new key and writes the record again, sealed at the new
    // epoch, which the wallet holds unopened for now. A newer list is held. Once the
    // wallet's key comes, late, the record opens and the list is placed over the older one,
    // whose mark goes with it (Paykit wire 5.4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    w.list_to_alice(
        &mut shop,
        &[wallet.app_id(), phone.app_id()],
        list_version(1, 1),
    )
    .await;
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-bitcoin-p2wpkh"))
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    phone.receive(None).await.unwrap();
    assert_eq!(
        list_record(&phone, &w).await.1["used"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    store_bundle(&w, phone.app_id(), &phone.app().cert().clone());
    phone.receive(None).await.unwrap();
    let (target, value) = list_record(&phone, &w).await;
    let bytes = serde_json::to_vec(&value).unwrap();
    let op = phone
        .app_mut()
        .record_op(&target, Some(&bytes), Vec::new())
        .await
        .unwrap();
    phone
        .app_mut()
        .submit_batch(pubky_dispatch_client::app::OpBatch::for_protocol("paykit").entry(op))
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    let record_key = wallet.app().record_key(&target).unwrap();
    let held = wallet
        .app()
        .shared_record(&record_key)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            held.content,
            pubky_dispatch_client::app::RecordContent::Unreadable(
                pubky_dispatch_client::app::Unopened::KeyNotHeld { .. }
            )
        ),
        "{:?}",
        held.content
    );
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 2))
        .await;
    wallet.receive(None).await.unwrap();
    assert!(wallet.held_lists().await.unwrap().is_empty());
    // The key comes late: the record opens, and the list is placed on it.
    store_bundle(&w, wallet.app_id(), &wallet.app().cert().clone());
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    let (_, value) = list_record(&wallet, &w).await;
    assert_eq!(value["used"], serde_json::json!([]), "{value}");
    assert_eq!(value["msg_ids"].as_array().unwrap().len(), 2, "{value}");
    assert!(wallet.held_lists().await.unwrap().is_empty());
}

/// The `paykit.payment_receipt` body of `attempt_id`, for a payment without a request: its
/// `refs` name only the proof.
fn receipt_body(attempt_id: paykit_lib::AttemptId) -> serde_json::Map<String, serde_json::Value> {
    paykit_lib::bodies::PaymentReceipt {
        attempt_id,
        billing_period: None,
        metadata: None,
        payment_reference: None,
    }
    .to_body(1)
    .unwrap()
}

#[tokio::test]
async fn test_unrequested_receipt_from_another_identity_refused() {
    // Carol sends alice a receipt for her payment to bob, naming its attempt and its proof.
    // She isn't the payment's payee, so the record takes nothing of it; bob's own receipt is
    // placed (Paykit wire 4.11, 5.3).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let _carol = w
        .join(
            &w.carol,
            "shop",
            paykit_sdk::AppScopes::new().request().build().unwrap(),
        )
        .await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    let PayOutcome::Paid { attempt_id, .. } = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-lightning-bolt12"))
        .await
        .outcome
        .unwrap()
    else {
        panic!("paid");
    };
    let proof = wallet
        .app()
        .sent_to(&w.bob_id(), 0, u64::MAX)
        .await
        .unwrap()
        .into_iter()
        .find(|sent| sent.kind == "paykit.payment_proof")
        .unwrap()
        .plaintext
        .hash();
    let from_carol = w.inject(
        &w.carol,
        "shop",
        &w.alice,
        &[wallet.app_id()],
        "paykit.payment_receipt",
        vec![proof],
        receipt_body(attempt_id),
    );
    // Taken with no effect: nothing is written, and nothing is kept to write later.
    let got = wallet.receive(None).await.unwrap();
    assert!(got.applied.contains(&from_carol), "{got:?}");
    assert!(wallet.payments().await.unwrap()[0].receipt.is_none());
    assert!(wallet.app_mut().parked_entries().await.unwrap().is_empty());
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"se/")
        .await
        .unwrap()
        .is_empty());
    // Bob's receipt of the same payment goes beside the proof.
    w.inject(
        &w.bob,
        "shop",
        &w.alice,
        &[wallet.app_id()],
        "paykit.payment_receipt",
        vec![proof],
        receipt_body(attempt_id),
    );
    wallet.receive(None).await.unwrap();
    assert!(wallet.payments().await.unwrap()[0].receipt.is_some());
}

/// One reusable Lightning endpoint with `payload`.
fn lightning(
    payload: &str,
) -> std::collections::BTreeMap<
    paykit_lib::PaymentEndpointIdentifier,
    paykit_lib::bodies::ListEndpoint,
> {
    std::collections::BTreeMap::from([(
        endpoint("btc-lightning-bolt12"),
        paykit_lib::bodies::ListEndpoint {
            payload: paykit_lib::PaymentEndpointPayload::new(payload).unwrap(),
            single_use: false,
        },
    )])
}

/// The destination of `app`'s one payment without a request, as its activity record holds it.
async fn paid_destination(app: &Paykit) -> serde_json::Value {
    let held = app
        .app()
        .records_of("paykit.payer_activity")
        .await
        .unwrap()
        .into_iter()
        .find_map(|r| r.content.value().map(<[u8]>::to_vec))
        .unwrap();
    let record: serde_json::Value = serde_json::from_slice(&held).unwrap();
    record["unrequested"].clone()
}

/// The `used` entries of `app`'s record of bob's shop's list.
pub(crate) async fn used_entries(app: &Paykit, w: &World) -> Vec<serde_json::Value> {
    let (_, held) = list_record(app, w).await;
    held.get("used")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default()
}

#[tokio::test]
async fn test_unrequested_list_above_the_payees_generation_not_paid() {
    // A list bob's shop signed at a generation his identity hasn't reached is no evidence of
    // it: it plays no part in a payment, and the payer waits for a list. Once bob's verified
    // identity reaches that generation, the same list is paid, not sent again (Paykit wire
    // 4.13).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let generation = w.homeserver.identity_doc(&w.bob_id()).unwrap().generation();
    let ahead = list_version(generation + 1, 1);
    w.list_to_alice(&mut shop, &[wallet.app_id()], ahead).await;
    assert_eq!(wallet.receive(None).await.unwrap().applied.len(), 1);
    // Installed by its pair before any payment.
    let (_, held) = list_record(&wallet, &w).await;
    assert!(held["list"].is_object(), "{held}");
    for id in ["btc-bitcoin-p2wpkh", "btc-lightning-bolt12"] {
        let refused = wallet
            .pay_without_request(to_bob(&w, "0.0015", id))
            .await
            .outcome
            .unwrap_err();
        assert!(
            matches!(refused.refusal(), Some(Refusal::WaitingForList { .. })),
            "{refused:?}"
        );
    }
    assert!(w.rail.all_executions().is_empty());
    // The generation is checked before the reserving batch: nothing is reserved, and the
    // list's version is not consumed (Paykit spec 7.2).
    assert!(used_entries(&wallet, &w).await.is_empty());
    assert_eq!(list_requests(&mut shop).await, 1);
    // The request names the pair held, though the list isn't paid (Paykit wire 4.14).
    assert_eq!(
        crate::destinations::held_versions(&w, &wallet).await,
        vec![Some(ahead)]
    );
    // Bob's identity reaches the list's generation: once the payer's copy is read again,
    // past the 10 minutes a copy stays fresh (Paykit spec 7.2), the list held is paid.
    let old = w.homeserver.identity_doc(&w.bob_id()).unwrap();
    w.bob
        .sign_next(|body| {
            body.service_keys
                .push(pubky_dispatch_core::records::ServiceKeyEntry {
                    generation: old.generation(),
                    key: old.body().inbox.service_key,
                });
            body.generation = ahead.generation();
        })
        .unwrap();
    w.clock.advance_ms(HOUR_MS);
    let outcome = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-bitcoin-p2wpkh"))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    let paid = paid_destination(&wallet).await;
    assert_eq!(paid["list_version"], serde_json::to_value(ahead).unwrap());
    assert_eq!(paid["payload"], single_use_payload(ahead));
    assert_eq!(used_entries(&wallet, &w).await.len(), 1);
}

#[tokio::test]
async fn test_unrequested_single_use_endpoint_used_consumes_the_whole_version() {
    // Paying one single-use endpoint of a list version consumes that version: neither its
    // other single-use endpoint nor its reusable one is paid, and the payee is asked for a
    // newer list. A mark goes with its list and consumes nothing of a newer one (Paykit wire
    // 5.4, spec 8.4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let endpoints = |version: paykit_lib::ListVersion| {
        let mut endpoints = lightning("lno1reusable");
        for id in ["btc-bitcoin-p2tr", "btc-bitcoin-p2wpkh"] {
            endpoints.insert(
                endpoint(id),
                paykit_lib::bodies::ListEndpoint {
                    payload: paykit_lib::PaymentEndpointPayload::new(&format!(
                        "{}{id}",
                        single_use_payload(version)
                    ))
                    .unwrap(),
                    single_use: true,
                },
            );
        }
        endpoints
    };
    let first = list_version(1, 1);
    w.list_to_alice_with(&mut shop, &[wallet.app_id()], first, endpoints(first))
        .await;
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-bitcoin-p2wpkh"))
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    shop.receive(None).await.unwrap();
    let refused = wallet
        .pay_without_request(UnrequestedPayment::new(w.bob_id(), btc("0.0015")))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::WaitingForList { .. })),
        "{refused:?}"
    );
    assert_eq!(list_requests(&mut shop).await, 1);
    let refused = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-lightning-bolt12"))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::WaitingForList { .. })),
        "{refused:?}"
    );
    assert_eq!(w.rail.all_executions().len(), 1);
    // A newer list: the endpoint used at the older version is paid again at this one.
    w.clock.advance_ms(1000);
    let second = list_version(1, 2);
    w.list_to_alice_with(&mut shop, &[wallet.app_id()], second, endpoints(second))
        .await;
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-bitcoin-p2wpkh"))
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_executions().len(), 2);
    let used = used_entries(&wallet, &w).await;
    assert_eq!(used.len(), 1, "{used:?}");
    assert_eq!(used[0]["version"], serde_json::to_value(second).unwrap());
}

#[tokio::test]
async fn test_unrequested_list_of_the_held_pair_never_replaces_the_held_one() {
    // Two lists of one version from one app: the second never replaces the list the record
    // holds, which stays the one paid (Paykit wire 4.13, 5.4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let version = paykit_lib::ListVersion::new(1, 5).unwrap();
    w.list_to_alice_with(
        &mut shop,
        &[wallet.app_id()],
        version,
        lightning("lno1first"),
    )
    .await;
    assert_eq!(wallet.receive(None).await.unwrap().applied.len(), 1);
    w.list_to_alice_with(
        &mut shop,
        &[wallet.app_id()],
        version,
        lightning("lno1second"),
    )
    .await;
    wallet.receive(None).await.unwrap();
    let outcome = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-lightning-bolt12"))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    let handed: Vec<String> = w
        .rail
        .selections()
        .into_iter()
        .flat_map(|(candidates, _)| candidates)
        .map(|c| c.payload.as_str().to_owned())
        .collect();
    assert_eq!(handed, vec!["lno1first".to_owned()]);
}

#[tokio::test]
async fn test_unrequested_reusable_endpoint_over_a_refused_marking_write_not_paid() {
    // The phone writes a record marking the list's version used, but holding another list at
    // that version: the wallet sees the write and refuses it, keeping the unmarked list it
    // selects from. Its attempts on the single-use and the reusable endpoint are conditioned
    // on the version of the write it took, not the refused one, fail, and nothing is paid (Paykit spec 8.4,
    // wire 5.4; Dispatch spec 8.2).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let version = list_version(1, 1);
    w.list_to_alice(&mut shop, &[wallet.app_id(), phone.app_id()], version)
        .await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    let (target, mut value) = list_record(&phone, &w).await;
    value["list"] = stored_list(&w, version, "bc1qother");
    value["used"] = serde_json::json!([{
        "version": version,
        "endpoint": "btc-bitcoin-p2wpkh",
        "attempt_id": paykit_lib::AttemptId::generate().unwrap().to_text(),
    }]);
    let bytes = serde_json::to_vec(&value).unwrap();
    let entry = phone
        .app_mut()
        .record_op(&target, Some(&bytes), Vec::new())
        .await
        .unwrap();
    phone
        .app_mut()
        .submit_batch(pubky_dispatch_client::app::OpBatch::for_protocol("paykit").entry(entry))
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().flagged_writes().await.unwrap().len(), 1);
    assert!(used_entries(&wallet, &w).await.is_empty());

    for id in ["btc-bitcoin-p2wpkh", "btc-lightning-bolt12"] {
        let refused = wallet
            .pay_without_request(to_bob(&w, "0.0015", id))
            .await
            .outcome
            .unwrap_err();
        assert!(
            matches!(refused, paykit_sdk::PaykitError::Conflict(_)),
            "{id}: {refused:?}"
        );
    }
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_unrequested_reusable_endpoint_of_a_version_used_elsewhere_not_paid() {
    // The wallet pays the list's single-use endpoint, which consumes the whole version. The
    // phone still holds the record unmarked: its attempt on the reusable endpoint of that
    // version is conditioned on the record's version, fails it, and nothing is paid; once it
    // reads the mark, the list is used up (Paykit spec 8.4, wire 5.4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    w.list_to_alice(
        &mut shop,
        &[wallet.app_id(), phone.app_id()],
        list_version(1, 1),
    )
    .await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    let paid = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-bitcoin-p2wpkh"))
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");

    let raced = phone
        .pay_without_request(to_bob(&w, "0.0015", "btc-lightning-bolt12"))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(raced, paykit_sdk::PaykitError::Conflict(_)),
        "{raced:?}"
    );
    phone.receive(None).await.unwrap();
    let used = phone
        .pay_without_request(to_bob(&w, "0.0015", "btc-lightning-bolt12"))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(used.refusal(), Some(Refusal::WaitingForList { .. })),
        "{used:?}"
    );
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_unrequested_list_read_again_once_its_version_check_fails() {
    // The wallet pays the list's single-use endpoint, which consumes the version, while the
    // phone still holds the list unmarked. The phone's payment fails the list record's
    // version check and reads the record again, so its next try finds the list used up and
    // asks for a newer one, with no sync between (Paykit spec 7.2 step 1).
    for id in ["btc-bitcoin-p2wpkh", "btc-lightning-bolt12"] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut phone = w.wallet("phone").await;
        let mut shop = w.shop().await;
        let apps = [wallet.app_id(), phone.app_id()];
        w.list_to_alice(&mut shop, &apps, list_version(1, 1)).await;
        wallet.receive(None).await.unwrap();
        phone.receive(None).await.unwrap();
        let paid = wallet
            .pay_without_request(to_bob(&w, "0.0015", "btc-bitcoin-p2wpkh"))
            .await
            .outcome
            .unwrap();
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");

        let raced = phone.pay_without_request(to_bob(&w, "0.0015", id)).await;
        let raced = raced.outcome.unwrap_err();
        assert!(
            matches!(raced, paykit_sdk::PaykitError::Conflict(_)),
            "{raced:?}"
        );
        let again = phone.pay_without_request(to_bob(&w, "0.0015", id)).await;
        let again = again.outcome.unwrap_err();
        assert!(
            matches!(again.refusal(), Some(Refusal::WaitingForList { .. })),
            "{id}: {again:?}"
        );
        assert_eq!(w.rail.all_executions().len(), 1);
    }
}

#[tokio::test]
async fn test_unrequested_newer_list_paid_after_the_older_ones_version_check_fails() {
    // The phone took bob's newer list, which the wallet hasn't read. The wallet's payment to
    // the older one fails its version check, and its next try pays the newer list, with no
    // sync between: a request's payment does the same (Paykit spec 7.2 step 1).
    for requested in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut phone = w.wallet("phone").await;
        let mut shop = w.shop().await;
        let apps = [wallet.app_id(), phone.app_id()];
        w.list_to_alice(&mut shop, &apps, list_version(1, 1)).await;
        let mut any = crate::common::draft("1", w.clock.now_ms());
        any.destination = paykit_lib::bodies::RequestDestination::Any;
        let request = crate::common::request_from(&mut shop, w.alice_id(), any).await;
        wallet.receive(None).await.unwrap();
        w.clock.advance_ms(1000);
        w.list_to_alice(&mut shop, &[phone.app_id()], list_version(1, 2))
            .await;
        phone.receive(None).await.unwrap();

        let id = "btc-bitcoin-p2wpkh";
        let mut outcomes = Vec::new();
        for _ in 0..2 {
            let options = PayOptions::default().with_endpoint(endpoint(id));
            let paid = if requested {
                wallet.pay_request(&request, options).await
            } else {
                wallet.pay_without_request(to_bob(&w, "1", id)).await
            };
            outcomes.push(paid.outcome);
        }
        let paid = outcomes.pop().unwrap();
        let raced = outcomes.pop().unwrap().unwrap_err();
        assert!(
            matches!(raced, paykit_sdk::PaykitError::Conflict(_)),
            "{raced:?}"
        );
        let attempt = paid.unwrap().attempt_id();
        assert_eq!(
            w.rail.paid_payload(&attempt),
            Some(single_use_payload(list_version(1, 2))),
            "requested: {requested}"
        );
        assert_eq!(w.rail.all_executions().len(), 1);
    }
}

/// The `payment_lists` record of bob's shop list, in alice's switch.
fn shop_list_target(w: &World, shop: &Paykit) -> pubky_dispatch_client::app::RecordTarget {
    payment_list_target(&w.bob_id(), &shop.app_id())
}

/// The `payment_lists` record of the list of `payee`'s app `app_id`.
fn payment_list_target(
    payee: &[u8; 32],
    app_id: &[u8; 16],
) -> pubky_dispatch_client::app::RecordTarget {
    use paykit_lib::collections::Collection;
    use pubky_dispatch_client::app::{Collection as DispatchCollection, RecordTarget};
    let collection = Collection::PaymentLists;
    RecordTarget::new(
        DispatchCollection::new(collection.name(), collection.policy(None)),
        &paykit_lib::derive::natural_key::payment_list(payee, app_id),
    )
}

/// Restore `backup` onto `storage`, list the restored app's side and end its reconcile.
async fn restored_onto(
    w: &World,
    storage: std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
    backup: &paykit_sdk::PaykitBackup,
) -> Paykit {
    let mut restored = Paykit::restore(
        w.env(&w.alice, storage),
        paykit_sdk::PaykitConfig::default(),
        backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut restored).await;
    restored.reconcile().await.unwrap();
    restored.finish_restore().await.unwrap();
    restored
}

#[tokio::test]
async fn test_unrequested_marks_kept_through_a_fresh_restore() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    // The phone pays the list's single-use endpoint, and the wallet reads the mark.
    w.list_to_alice(
        &mut shop,
        &[wallet.app_id(), phone.app_id()],
        list_version(1, 1),
    )
    .await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    let target = shop_list_target(&w, &shop);
    let paid = phone
        .pay_without_request(to_bob(&w, "0.0015", "btc-bitcoin-p2wpkh"))
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    wallet.receive(None).await.unwrap();
    let (_, marked) = list_record(&wallet, &w).await;
    assert_eq!(marked["used"].as_array().unwrap().len(), 1, "{marked}");
    // Restored onto a fresh store, the wallet keeps what it saw of the record (Dispatch spec
    // 12.4): a newly joined app's write of the same list without the mark isn't taken, and
    // the paid endpoint isn't paid again (Paykit wire 5.4, "Seen lists").
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut restored = restored_onto(&w, crate::common::store(), &backup).await;
    restored.receive(None).await.unwrap();
    let mut unmarked = marked.clone();
    unmarked["used"] = serde_json::json!([]);
    let mut tablet = w.wallet("tablet").await;
    tablet.app_mut().read_record(&target).await.unwrap();
    put_list_record(&mut tablet, &target, Some(&unmarked)).await;
    restored.receive(None).await.unwrap();
    assert_eq!(restored.app().flagged_writes().await.unwrap().len(), 1);
    let again = restored
        .pay_without_request(to_bob(&w, "0.0015", "btc-bitcoin-p2wpkh"))
        .await
        .outcome;
    assert!(
        !matches!(again, Ok(PayOutcome::Paid { .. })),
        "the paid single-use endpoint was paid again: {again:?}"
    );
    assert_eq!(w.rail.all_executions().len(), 1);
}

/// `app` writes `value`, or a delete, at the `payment_lists` record `target`, outside the
/// SDK's own writes.
async fn put_list_record(
    app: &mut Paykit,
    target: &pubky_dispatch_client::app::RecordTarget,
    value: Option<&serde_json::Value>,
) {
    let bytes = value.map(|v| serde_json::to_vec(v).unwrap());
    let op = app
        .app_mut()
        .record_op(target, bytes.as_deref(), Vec::new())
        .await
        .unwrap();
    app.app_mut()
        .submit_batch(pubky_dispatch_client::app::OpBatch::for_protocol("paykit").entry(op))
        .await
        .unwrap();
}

#[tokio::test]
async fn test_unrequested_older_list_written_back_not_paid() {
    for fresh in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut phone = w.wallet("phone").await;
        let mut shop = w.shop().await;
        w.list_to_alice_with(
            &mut shop,
            &[wallet.app_id()],
            list_version(1, 1),
            lightning("lno1withdrawn"),
        )
        .await;
        wallet.receive(None).await.unwrap();
        let target = shop_list_target(&w, &shop);
        phone.app_mut().read_record(&target).await.unwrap();
        let (_, older) = list_record(&phone, &w).await;
        // The payee replaces its endpoint with a newer list; the wallet takes it.
        w.list_to_alice_with(
            &mut shop,
            &[wallet.app_id()],
            list_version(1, 2),
            lightning("lno1newoffer"),
        )
        .await;
        wallet.receive(None).await.unwrap();
        // Restored onto a fresh store or not, the wallet holds what it saw of the record.
        let mut wallet = if fresh {
            let backup = wallet.backup().await.unwrap();
            drop(wallet);
            let mut restored = restored_onto(&w, crate::common::store(), &backup).await;
            restored.receive(None).await.unwrap();
            restored
        } else {
            wallet
        };
        // A newly joined app writes the older list back over it, holding every mark: the
        // version rule refuses it (Paykit wire 5.4, "Seen lists").
        let mut tablet = w.wallet("tablet").await;
        tablet.app_mut().read_record(&target).await.unwrap();
        put_list_record(&mut tablet, &target, Some(&older)).await;
        wallet.receive(None).await.unwrap();
        let again = wallet
            .pay_without_request(to_bob(&w, "0.0015", "btc-lightning-bolt12"))
            .await
            .outcome;
        assert!(
            !matches!(again, Ok(PayOutcome::Paid { .. })),
            "fresh {fresh}: a withdrawn endpoint was paid: {again:?}"
        );
        assert!(w.rail.all_executions().is_empty());
    }
}

#[tokio::test]
async fn test_unrequested_other_list_at_the_same_version_not_paid() {
    for fresh in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        w.list_to_alice_with(
            &mut shop,
            &[wallet.app_id()],
            list_version(1, 2),
            lightning("lno1newoffer"),
        )
        .await;
        wallet.receive(None).await.unwrap();
        // Restored onto a fresh store or not, the wallet holds what it saw of the record.
        let mut wallet = if fresh {
            let backup = wallet.backup().await.unwrap();
            drop(wallet);
            let mut restored = restored_onto(&w, crate::common::store(), &backup).await;
            restored.receive(None).await.unwrap();
            restored
        } else {
            wallet
        };
        // Another list signed at the same version comes: equivocation, which the version rule
        // refuses (Paykit wire 4.13, 5.4, "Seen lists").
        let mut laptop = w.wallet("laptop").await;
        w.list_to_alice_with(
            &mut shop,
            &[laptop.app_id(), wallet.app_id()],
            list_version(1, 2),
            lightning("lno1other"),
        )
        .await;
        laptop.receive(None).await.unwrap();
        wallet.receive(None).await.unwrap();
        // The list seen at that version is the one offered for the payment, never the other.
        let paid = wallet
            .pay_without_request(to_bob(&w, "0.0015", "btc-lightning-bolt12"))
            .await
            .outcome;
        assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
        let offered: Vec<String> = w
            .rail
            .selections()
            .into_iter()
            .flat_map(|(candidates, _)| candidates)
            .map(|c| c.payload.as_str().to_owned())
            .collect();
        assert!(
            offered.iter().any(|p| p == "lno1newoffer"),
            "fresh {fresh}: {offered:?}"
        );
        assert!(
            !offered.iter().any(|p| p == "lno1other"),
            "fresh {fresh}: {offered:?}"
        );
    }
}

#[tokio::test]
async fn test_unrequested_list_over_another_payee_apps_record_at_its_key_held() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let second = w
        .join(
            &w.bob,
            "second",
            paykit_sdk::AppScopes::new().request().build().unwrap(),
        )
        .await;
    // The phone writes the shop's list record at the second shop app's key.
    w.list_to_alice(&mut shop, &[phone.app_id()], list_version(1, 1))
        .await;
    phone.receive(None).await.unwrap();
    let (_, foreign) = list_record(&phone, &w).await;
    let target = payment_list_target(&w.bob_id(), &second.app_id());
    let foreign = serde_json::to_vec(&foreign).unwrap();
    inject_raw_value(&w.alice, "phone", &mut phone, &target, &foreign).await;
    wallet.receive(None).await.unwrap();
    let key = wallet.app().record_key(&target).unwrap();
    let writes = w.record_writes(&w.alice, &key);
    // The second shop's own list, at the foreign record's version, is never written over it
    // nor dropped against it: that record doesn't bind at the key.
    let body = paykit_lib::bodies::PrivatePaymentList {
        version: list_version(1, 1),
        payment_endpoints: lightning("lno1second"),
        expires_at: w.clock.now_ms() + 30 * 24 * HOUR_MS,
    }
    .to_body()
    .unwrap();
    w.inject(
        &w.bob,
        "second",
        &w.alice,
        &[wallet.app_id()],
        "paykit.private_payment_list",
        Vec::new(),
        body,
    );
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(w.record_writes(&w.alice, &key), writes);
    assert_eq!(wallet.held_lists().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_unrequested_list_after_a_loss_stays_held_and_its_single_use_endpoint_unpaid() {
    use pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;

    // After a provider loss leaves the `paykit.payment_lists` record absent, a list received
    // on intake whose `created_at` is before `uncertain_until_ms + CLOCK_TOLERANCE_MS` stays
    // held (not created at `{0, 0}` with empty `used` marks), and its single-use endpoint is
    // never paid again. The same holds for a newly joined post-loss app that sees
    // `recovery_from` without a local `LossBoundary`. Only a list signed and accepted past
    // `uncertain_until_ms + CLOCK_TOLERANCE_MS` creates cleanly at `{0, 0}` (Paykit spec 6,
    // "Continuous history" and "Missing history"; Paykit spec 7.3).
    let w = World::new();
    let mut phone = w.wallet("phone").await;
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    // `phone` receives and pays Bob's single-use list while `wallet` is offline (never sees
    // the gen-1 `payment_lists` record).
    w.list_to_alice(&mut shop, &[phone.app_id()], list_version(1, 1))
        .await;
    phone.receive(None).await.unwrap();
    let paid = phone
        .pay_without_request(to_bob(&w, "0.0015", "btc-bitcoin-p2wpkh"))
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    let target = payment_list_target(&w.bob_id(), &shop.app_id());
    let key = wallet.app().record_key(&target).unwrap();

    // Provider loss on Alice's Dispatch: generation 2 has no `payment_lists` record, and
    // `wallet` never held a gen-1 copy.
    let next = crate::provider_loss::declare_loss(&w);
    let uncertain_until_ms = crate::provider_loss::follow_loss(&mut wallet).await;
    assert!(wallet.app().shared_record(&key).await.unwrap().is_none());

    // Bob sends a list of the same single-use endpoint signed before
    // `uncertain_until_ms + CLOCK_TOLERANCE_MS`: on intake (`list_effect`), it is held in
    // `lh/` instead of creating a fresh record with `used: []`, and `pay_without_request`
    // refuses to pay the single-use endpoint again.
    let mut single_use_endpoints = std::collections::BTreeMap::new();
    single_use_endpoints.insert(
        crate::common::endpoint("btc-bitcoin-p2wpkh"),
        paykit_lib::bodies::ListEndpoint {
            payload: paykit_lib::PaymentEndpointPayload::new("bc1qsingleuse11").unwrap(),
            single_use: true,
        },
    );
    let stale_body = paykit_lib::bodies::PrivatePaymentList {
        version: list_version(1, 2),
        payment_endpoints: single_use_endpoints,
        expires_at: uncertain_until_ms + 30 * 24 * HOUR_MS,
    }
    .to_body()
    .unwrap();
    let stale_signed = w.sign_as(
        &w.bob,
        "shop",
        &w.alice,
        "paykit.private_payment_list",
        Vec::new(),
        stale_body,
    );
    next.send_plaintext(
        w.bob_id(),
        shop.app().cert(),
        &stale_signed,
        &[wallet.app_id()],
    )
    .unwrap();
    wallet.receive(None).await.unwrap();
    assert!(wallet.app().shared_record(&key).await.unwrap().is_none());
    assert_eq!(wallet.held_lists().await.unwrap().len(), 1);
    let refused = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-bitcoin-p2wpkh"))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::WaitingForList { .. })),
        "{refused:?}"
    );
    assert_eq!(w.rail.all_executions().values().sum::<u64>(), 1);

    // A newly joined post-loss app sees `recovery_from: Some(1)` with no local `LossBoundary`
    // and holds incoming lists on intake too.
    let join_req = w.approve(
        &w.alice,
        "post-loss-tablet",
        &paykit_sdk::AppScopes::new().pay().build().unwrap(),
    );
    next.deliver_identity(&w.homeserver.identity_doc(&w.alice_id()).unwrap())
        .unwrap();
    let mut joined = paykit_sdk::Paykit::join(
        w.env(&w.alice, crate::common::store()),
        Default::default(),
        join_req,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut joined).await;
    next.send_plaintext(
        w.bob_id(),
        shop.app().cert(),
        &stale_signed,
        &[joined.app_id()],
    )
    .unwrap();
    joined.receive(None).await.unwrap();
    assert!(joined.app().shared_record(&key).await.unwrap().is_none());
    assert_eq!(joined.held_lists().await.unwrap().len(), 1);

    // Advance strictly past `uncertain_until_ms + CLOCK_TOLERANCE_MS`: a newer list signed
    // and accepted there has continuous history on `wallet` and creates cleanly at `{0, 0}`.
    let after_window = uncertain_until_ms + CLOCK_TOLERANCE_MS + 60_000;
    let now = w.clock.now_ms();
    if after_window > now {
        w.clock.advance_ms(after_window - now);
    }
    let fresh_body = paykit_lib::bodies::PrivatePaymentList {
        version: list_version(1, 3),
        payment_endpoints: lightning("lno1afterloss"),
        expires_at: after_window + 30 * 24 * HOUR_MS,
    }
    .to_body()
    .unwrap();
    let fresh_signed = w.sign_as(
        &w.bob,
        "shop",
        &w.alice,
        "paykit.private_payment_list",
        Vec::new(),
        fresh_body,
    );
    next.send_plaintext(
        w.bob_id(),
        shop.app().cert(),
        &fresh_signed,
        &[wallet.app_id()],
    )
    .unwrap();
    wallet.receive(None).await.unwrap();
    assert!(wallet
        .app()
        .shared_record(&key)
        .await
        .unwrap()
        .is_some_and(|r| r.content.value().is_some()));
    assert!(wallet.held_lists().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_unrequested_proof_of_a_settlement_seen_not_credited_again_after_loss() {
    use crate::common::BOB_ORIGIN;
    use paykit_sdk::ReceiptDetails;
    use pubky_dispatch_client::app::UserConfirmed;
    use pubky_dispatch_client::testing::ScriptedDispatch;
    use pubky_dispatch_core::records::Inbox;
    use std::sync::Arc;

    // The shop credited Alice's payment without a request and retained its receipt; a
    // provider loss then leaves Bob's `payee_activity` record absent on generation 2, and a
    // proof of the same settlement arrives again. The shop's retained receipt and settlement
    // mark forbid crediting the same settlement a second time (Paykit spec 6, "Verified
    // receipts" and "Missing history"; Paykit spec 8.1 step 4).
    let w = World::new();
    let shop_store = crate::common::store();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            paykit_sdk::AppScopes::new().request().build().unwrap(),
            Default::default(),
            Arc::clone(&shop_store),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let shop_before_payment = shop.backup().await.unwrap();
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    let outcome = wallet
        .pay_without_request(to_bob(&w, "0.0015", "btc-lightning-bolt12"))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    shop.receive(None).await.unwrap();
    let activity = shop.payee_activity().await.unwrap();
    assert_eq!(activity.len(), 1);
    let key = activity[0].record;
    let first_receipt = shop.confirm_payment(&key).await.unwrap().unwrap();
    assert_eq!(shop.retained_payee_receipts().await.unwrap().len(), 1);

    let sent = wallet
        .app()
        .sent_to(&w.bob_id(), 0, u64::MAX)
        .await
        .unwrap()
        .into_iter()
        .find(|sent| sent.kind == "paykit.payment_proof")
        .unwrap();
    let message = pubky_dispatch_core::message::Message::parse(
        sent.plaintext.json(),
        paykit_lib::kinds::OPAQUE_MEMBERS,
    )
    .unwrap();
    let proof_body = message.body.clone();

    // Restore `shop` in-place from its backup taken before the payment (preserving the
    // retained receipt while removing the cached `payee_activity` record) and declare a
    // provider loss on Bob's Dispatch so generation 2 has no `payee_activity` record.
    drop(shop);
    let mut shop = paykit_sdk::Paykit::restore(
        w.env(&w.bob, shop_store),
        Default::default(),
        &shop_before_payment,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_eq!(shop.retained_payee_receipts().await.unwrap().len(), 1);

    // Declare provider loss on Bob's Dispatch so the `payee_activity` record is absent.
    let next_origin = "https://next-bob-unreq.dispatch.test";
    let next = ScriptedDispatch::recovering(
        w.bob.identity().key(),
        [0x6b; 32],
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
    w.router.remove(BOB_ORIGIN);
    w.router.add_dispatch(next_origin, &next);
    let _ = crate::provider_loss::follow_loss(&mut shop).await;
    assert!(shop.app().shared_record(&key).await.unwrap().is_none());

    // Deliver the proof of the same settlement again on generation 2.
    let signed_proof = w.sign_as(
        &w.alice,
        "wallet",
        &w.bob,
        "paykit.payment_proof",
        Vec::new(),
        proof_body,
    );
    next.send_plaintext(
        w.alice_id(),
        wallet.app().cert(),
        &signed_proof,
        &[shop.app_id()],
    )
    .unwrap();
    shop.receive(None).await.unwrap();
    // The settlement's mark names this payment, whose record may have been moved before the loss:
    // it is credited already, and its proof opens no record and isn't kept (Paykit spec 6.1).
    assert!(shop.app().shared_record(&key).await.unwrap().is_none());
    assert!(crate::stored::kept(&shop, "pr/").await.is_empty());
    let confirmed = ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
    for refused in [
        shop.confirm_payment(&key).await.unwrap_err(),
        shop.confirm_payment_with(&key, confirmed)
            .await
            .unwrap_err(),
    ] {
        assert_eq!(refused.refusal(), Some(&Refusal::NotFound));
    }
    let retained = shop.retained_payee_receipts().await.unwrap();
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].receipt.message().msg_id, first_receipt);
}
