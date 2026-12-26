//! A payee app keeps the signed receipts it held across a restore, and checks a payment
//! again after a conflicting write (Paykit spec 6, "Verified receipts").

use crate::common::{draft, request_from, World};
use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_sdk::{AppScopes, PayOptions};
use pubky_dispatch_client::app::{Collection as DispatchCollection, RecordTarget};
use pubky_dispatch_client::clock::Clock;

#[tokio::test]
async fn test_payee_receipt_in_place_restore_keeps_the_installations_signed_receipt() {
    Box::pin(receipt_on_older_restore(true)).await;
}

#[tokio::test]
async fn test_payee_receipt_without_a_mark_prevents_a_second_credit_after_restore() {
    Box::pin(receipt_on_older_restore(false)).await;
}

/// Another own app writes the record back to its value before the receipt; the shop is
/// then restored from a backup older than the receipt, in place and on a fresh device. In place it
/// still has the receipt, and shows the payment as credited by it. The fresh one shows the proof.
async fn receipt_on_older_restore(marked: bool) {
    use crate::receipts::{bucket_key, refuse_next_batch};
    use paykit_sdk::{ReceiptDetails, Refusal};
    use pubky_dispatch_client::app::UserConfirmed;
    use pubky_dispatch_core::http::ErrorCode;

    let w = World::new();
    let device = crate::common::store();
    let scopes = || AppScopes::new().request().build().unwrap();
    let mut shop = w
        .join_with(&w.bob, "shop", scopes(), Default::default(), device.clone())
        .await;
    let mut wallet = w.wallet("wallet").await;
    let mut seller_wallet = w.join(&w.bob, "seller-wallet", scopes()).await;
    let request = request_from(&mut shop, w.alice_id(), draft("0.00025", w.clock.now_ms())).await;
    let backup = shop.backup().await.unwrap();
    wallet.receive(None).await.unwrap();
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    shop.receive(None).await.unwrap();
    let key = shop.payee_activity().await.unwrap()[0].record;
    let target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PayeeActivity.name(),
            Collection::PayeeActivity.fixed_policy(),
        ),
        &natural_key::request_record(&w.bob_id(), &request.request_hash),
    );
    let before = shop
        .app()
        .shared_record(&key)
        .await
        .unwrap()
        .unwrap()
        .content;
    let id = if marked {
        shop.confirm_payment(&key).await.unwrap().unwrap()
    } else {
        refuse_next_batch(&w, ErrorCode::TooLarge, serde_json::Value::Null);
        let refused = shop.confirm_payment(&key).await.unwrap_err();
        let Some(Refusal::SettlementBucketFull { bucket }) = refused.refusal() else {
            panic!("expected a full settlement bucket: {refused:?}");
        };
        refuse_next_batch(&w, ErrorCode::TooLarge, serde_json::Value::Null);
        let details = ReceiptDetails::new().with_unmarked_credit_confirmed(UserConfirmed::new());
        let id = shop
            .confirm_payment_with(&key, details)
            .await
            .unwrap()
            .unwrap();
        let bucket = bucket_key(&shop, *bucket);
        assert_eq!(w.record_writes(&w.bob, &bucket), 0);
        id
    };
    seller_wallet.receive(None).await.unwrap();
    seller_wallet
        .app_mut()
        .put_record(&target, before.value().unwrap(), Vec::new())
        .await
        .unwrap();
    drop(shop);
    let count = w.record_writes(&w.bob, &key);
    let mut fresh = paykit_sdk::Paykit::restore(
        w.env(&w.bob, crate::common::store()),
        Default::default(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    assert!(fresh.retained_payee_receipts().await.unwrap().is_empty());
    fresh.receive(None).await.unwrap();
    assert!(fresh.retained_payee_receipts().await.unwrap().is_empty());
    assert_eq!(
        fresh.payee_activity().await.unwrap()[0].status,
        paykit_sdk::PayeeStatus::ProofReceived
    );
    let mut restored = paykit_sdk::Paykit::restore(
        w.env(&w.bob, device),
        Default::default(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    let retained = restored.retained_payee_receipts().await.unwrap();
    assert_eq!(
        retained.len(),
        1,
        "the existing installation still held the receipt"
    );
    assert_eq!(retained[0].receipt.message().msg_id, id);
    restored.receive(None).await.unwrap();
    assert_eq!(
        restored.payee_activity().await.unwrap()[0].status,
        paykit_sdk::PayeeStatus::Receipted
    );
    let confirmed = ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
    let result = restored.confirm_payment_with(&key, confirmed).await;
    assert_eq!(result.unwrap(), None);
    assert_eq!(w.record_writes(&w.bob, &key), count);
}

#[tokio::test]
async fn test_payee_receipt_conflict_checks_the_payment_again() {
    Box::pin(confirm_after_conflict(false)).await;
}

#[tokio::test]
async fn test_payee_receipt_conflict_rejects_a_different_signed_proof() {
    Box::pin(confirm_after_conflict(true)).await;
}

async fn confirm_after_conflict(changed_proof: bool) {
    use crate::common::{endpoint, store, ReadHook};
    use pubky_dispatch_client::transport::Transport;
    use std::sync::Arc;
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let reads = Arc::new(ReadHook::new(Arc::clone(&w.router)));
    let scopes = || AppScopes::new().request().build().unwrap();
    let mut shop = w
        .join_through(
            &w.bob,
            "shop",
            scopes(),
            Default::default(),
            store(),
            Arc::clone(&reads) as Arc<dyn Transport>,
        )
        .await;
    let mut seller_wallet = w.join(&w.bob, "seller-wallet", scopes()).await;
    let request = request_from(&mut shop, w.alice_id(), draft("0.00025", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    shop.receive(None).await.unwrap();
    seller_wallet.receive(None).await.unwrap();
    let target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PayeeActivity.name(),
            Collection::PayeeActivity.fixed_policy(),
        ),
        &natural_key::request_record(&w.bob_id(), &request.request_hash),
    );
    let key = shop.app().record_key(&target).unwrap();
    let prior = seller_wallet
        .app()
        .shared_record(&key)
        .await
        .unwrap()
        .unwrap()
        .content;
    let mut record = paykit_lib::records::ActivityRecord::read(
        prior.value().unwrap(),
        &w.bob_id(),
        paykit_lib::records::ActivitySide::Payee,
    )
    .unwrap();
    if changed_proof {
        let source = record.proof.as_ref().unwrap();
        let paykit_lib::Body::PaymentProof(mut body) = source.body().clone() else {
            panic!("payment proof")
        };
        body.attempt_id = paykit_lib::AttemptId::from_bytes([33; 16]);
        let refs = source.message().refs.clone();
        let signed = w.sign_as(
            &w.alice,
            "wallet",
            &w.bob,
            "paykit.payment_proof",
            refs.clone(),
            body.to_body(refs.len()).unwrap(),
        );
        record.proof = Some(
            paykit_lib::records::StoredMessage::new(
                w.alice_id(),
                wallet.app().cert().signed(),
                signed,
                Some(w.clock.now_ms()),
                &w.bob_id(),
            )
            .unwrap(),
        );
    }
    let mut winning: serde_json::Value =
        serde_json::from_slice(&record.to_json().unwrap()).unwrap();
    winning["counter_extension"] = serde_json::json!("retained");
    seller_wallet
        .app_mut()
        .put_record(&target, &serde_json::to_vec(&winning).unwrap(), Vec::new())
        .await
        .unwrap();
    let writes = w.record_writes(&w.bob, &key);
    let rail = Arc::clone(&w.rail);
    let count = rail.proof_checks().len();
    if changed_proof {
        assert!(matches!(
            shop.confirm_payment(&key).await.unwrap_err().refusal(),
            Some(paykit_sdk::Refusal::HeldForUser(_))
        ));
        let checks = &w.rail.proof_checks()[count..];
        assert_eq!(checks.len(), 1);
        assert_ne!(
            checks[0].attempt_id,
            paykit_lib::AttemptId::from_bytes([33; 16])
        );
        assert!(
            shop.app()
                .shared_record(&key)
                .await
                .unwrap()
                .unwrap()
                .flagged
        );
        assert_eq!(w.record_writes(&w.bob, &key), writes);
        assert_eq!(w.rail.pay_calls(&checks[0].attempt_id), 1);
        wallet.receive(None).await.unwrap();
        assert!(wallet
            .receipts(paykit_sdk::ReceiptsOf::All)
            .await
            .unwrap()
            .is_empty());
        return;
    }
    let path = format!("records/{}", pubky_dispatch_core::enc::b64(&key));
    reads.after_read(&path, move || {
        rail.set_fraction_digits(endpoint("btc-lightning-bolt11"), Some(0))
    });
    assert_eq!(shop.confirm_payment(&key).await.unwrap(), None);
    assert!(reads.fired());
    let checks = &w.rail.proof_checks()[count..];
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[0].proof, checks[1].proof);
    assert_eq!(checks[0].attempt_id, checks[1].attempt_id);
    assert_ne!(checks[0].amount, checks[1].amount);
    assert_eq!(w.record_writes(&w.bob, &key), writes);
    assert_eq!(w.rail.executions(&checks[0].attempt_id), 1);
    assert_eq!(w.rail.pay_calls(&checks[0].attempt_id), 1);
    let held = shop
        .app()
        .shared_record(&key)
        .await
        .unwrap()
        .unwrap()
        .content;
    let held: serde_json::Value = serde_json::from_slice(held.value().unwrap()).unwrap();
    assert!(held["receipt"].is_null());
    assert_eq!(held["counter_extension"], "retained");
    w.rail
        .set_fraction_digits(endpoint("btc-lightning-bolt11"), Some(8));
    let receipt = shop.confirm_payment(&key).await.unwrap().unwrap();
    assert_eq!(
        shop.confirm_payment(&key).await.unwrap().as_ref(),
        Some(&receipt)
    );
    let latest = shop
        .app()
        .shared_record(&key)
        .await
        .unwrap()
        .unwrap()
        .content;
    let verified = paykit_lib::records::ActivityRecord::read(
        latest.value().unwrap(),
        &w.bob_id(),
        paykit_lib::records::ActivitySide::Payee,
    )
    .unwrap();
    let proof = verified.proof.as_ref().unwrap();
    let settled = verified.receipt.as_ref().unwrap();
    assert_eq!(settled.message().msg_id, receipt);
    assert_eq!(
        settled.message().refs,
        vec![proof.hash(), request.request_hash]
    );
    assert!(
        matches!(settled.body(),paykit_lib::Body::PaymentReceipt(r) if r.attempt_id == checks[0].attempt_id)
    );
    assert_eq!(w.record_writes(&w.bob, &key), writes + 1);
    assert_eq!(w.rail.pay_calls(&checks[0].attempt_id), 1);
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet
            .receipts(paykit_sdk::ReceiptsOf::All)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn test_payee_receipt_retained_immediately_on_issue_and_sibling_observation() {
    use crate::common::store;
    use std::sync::Arc;

    // A payee app durably retains its verified receipt immediately when issuing it (not only
    // during an in-place restore), survives reload, and a sibling payee app retains it on
    // observation (Paykit spec 6, "Verified receipts").
    let w = World::new();
    let shop_store = store();
    let scopes = || AppScopes::new().request().build().unwrap();
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            scopes(),
            Default::default(),
            Arc::clone(&shop_store),
        )
        .await;
    let shop_id = shop.app_id();
    let mut sibling = w.join(&w.bob, "sibling", scopes()).await;
    let mut wallet = w.wallet("wallet").await;

    let request = request_from(&mut shop, w.alice_id(), draft("0.00025", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    shop.receive(None).await.unwrap();
    let key = shop.payee_activity().await.unwrap()[0].record;
    assert!(shop.retained_payee_receipts().await.unwrap().is_empty());

    let receipt_id = shop.confirm_payment(&key).await.unwrap().unwrap();
    let immediate = shop.retained_payee_receipts().await.unwrap();
    assert_eq!(immediate.len(), 1);
    assert_eq!(immediate[0].record, key);
    assert_eq!(immediate[0].receipt.message().msg_id, receipt_id);

    // Reloading the issuing app preserves the retained receipt.
    drop(shop);
    let reloaded = w
        .load_on_clock(&w.bob, shop_store, shop_id, Arc::clone(&w.clock))
        .await;
    let after_reload = reloaded.retained_payee_receipts().await.unwrap();
    assert_eq!(after_reload.len(), 1);
    assert_eq!(after_reload[0].receipt.message().msg_id, receipt_id);

    // A sibling payee app retains the receipt immediately on observing the record.
    sibling.receive(None).await.unwrap();
    let observed = sibling.retained_payee_receipts().await.unwrap();
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0].record, key);
    assert_eq!(observed[0].receipt.message().msg_id, receipt_id);
}

#[tokio::test]
async fn test_payee_receipt_wrong_period_end_not_retained_on_observation() {
    use paykit_lib::bodies::PaymentReceipt;
    use paykit_lib::periods::{AnchoredRule, PeriodRef, Recurrence, Unit};
    use paykit_lib::records::{ActivityRecord, ActivitySide, StoredMessage};
    use pubky_dispatch_client::testing::START_MS;

    // Observing a Billing Period record whose signed receipt carries a wrong Billing Period
    // end time must not retain it in `retained_payee_receipts` (Paykit spec 6, "Verified
    // receipts").
    let w = World::new();
    let scopes = || AppScopes::new().request().build().unwrap();
    let mut shop = w.join(&w.bob, "shop", scopes()).await;
    let mut sibling = w.join(&w.bob, "sibling", scopes()).await;
    let mut wallet = w.wallet("wallet").await;

    let recurrence = Recurrence::new(
        AnchoredRule::new(START_MS, 1, Unit::Month).unwrap(),
        START_MS,
        None,
    )
    .unwrap();
    let two_periods = recurrence.periods(2).unwrap();
    let period = PeriodRef::from(two_periods[0]);
    let request = request_from(
        &mut shop,
        w.alice_id(),
        draft("1", START_MS).with_recurrence(recurrence),
    )
    .await;
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&request).await.unwrap();
    wallet
        .pay_period(&request, &period, PayOptions::default())
        .await
        .outcome
        .unwrap();
    shop.receive(None).await.unwrap();
    sibling.receive(None).await.unwrap();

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
    let proof = activity.proof.as_ref().unwrap();
    let paykit_lib::Body::PaymentProof(mut proof_body) = proof.body().clone() else {
        panic!("expected proof");
    };
    let bad_period = PeriodRef {
        starts_at: period.starts_at,
        ends_at: period.ends_at + 1_000,
    };
    // Both proof and receipt agree on `bad_period` (so the record is structurally valid on
    // its own), while the signed recurring request disagrees on `ends_at`: `observe_receipt`
    // checks `receipt_binding` against the parent request and refuses to retain it.
    proof_body.billing_period = Some(bad_period);
    let proof_refs = vec![request.request_hash];
    let bad_proof_signed = w.sign_as(
        &w.alice,
        "wallet",
        &w.bob,
        "paykit.payment_proof",
        proof_refs.clone(),
        proof_body.to_body(proof_refs.len()).unwrap(),
    );
    let bad_proof = StoredMessage::new(
        w.alice_id(),
        wallet.app().cert().signed(),
        bad_proof_signed,
        Some(w.clock.now_ms()),
        &w.bob_id(),
    )
    .unwrap();
    let receipt_body = PaymentReceipt {
        attempt_id: proof_body.attempt_id,
        billing_period: Some(bad_period),
        metadata: None,
        payment_reference: None,
    };
    let refs = vec![bad_proof.hash(), request.request_hash];
    let signed = w.sign_as(
        &w.bob,
        "shop",
        &w.alice,
        "paykit.payment_receipt",
        refs.clone(),
        receipt_body.to_body(refs.len()).unwrap(),
    );
    activity.settlement = crate::common::recorded_settlement(&bad_proof);
    activity.proof = Some(bad_proof);
    activity.receipt = Some(
        StoredMessage::new(
            w.bob_id(),
            shop.app().cert().signed(),
            signed,
            None,
            &w.alice_id(),
        )
        .unwrap(),
    );
    shop.app_mut()
        .put_record(&target, &activity.to_json().unwrap(), Vec::new())
        .await
        .unwrap();
    sibling.receive(None).await.unwrap();

    assert!(shop.retained_payee_receipts().await.unwrap().is_empty());
    assert!(sibling.retained_payee_receipts().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_payee_receipt_billing_period_not_credited_twice_with_different_settlement_after_loss()
{
    use crate::common::{store, BOB_ORIGIN};
    use paykit_lib::periods::{AnchoredRule, PeriodRef, Recurrence, Unit};
    use paykit_sdk::rail::Behaviour;
    use paykit_sdk::{ReceiptDetails, Refusal};
    use pubky_dispatch_client::app::UserConfirmed;
    use pubky_dispatch_client::testing::{ScriptedDispatch, START_MS};
    use pubky_dispatch_core::records::{Inbox, CLOCK_TOLERANCE_MS};
    use std::sync::Arc;

    // A Billing Period credited with Settlement S1 before a provider loss must NOT be
    // credited again from a DIFFERENT Settlement S2 paid after `uncertain_until_ms`:
    // - the payee app that retained S1's receipt refuses S2 even with `maybe_credited_confirmed`;
    // - a second payee app without the local retained receipt refuses S2 with
    //   `Refusal::MaybeCredited` because the subscription's request predates the loss
    //   (Paykit spec 6, "Verified receipts" and "Missing history"; Paykit spec 7.3).
    let w = World::new();
    let shop_store = store();
    let scopes = || AppScopes::new().request().build().unwrap();
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            scopes(),
            Default::default(),
            Arc::clone(&shop_store),
        )
        .await;
    let mut second_shop = w
        .join_with(&w.bob, "second-shop", scopes(), Default::default(), store())
        .await;
    let mut wallet = w.wallet("wallet").await;

    let recurrence = Recurrence::new(
        AnchoredRule::new(START_MS, 1, Unit::Month).unwrap(),
        START_MS,
        None,
    )
    .unwrap();
    let two_periods = recurrence.periods(2).unwrap();
    let period = PeriodRef::from(two_periods[0]);
    let second_period = PeriodRef::from(two_periods[1]);
    let request = request_from(
        &mut shop,
        w.alice_id(),
        draft("1", START_MS).with_recurrence(recurrence),
    )
    .await;
    // Take a backup of `shop` after sending the recurring request and BEFORE January is paid.
    let shop_before_payment = shop.backup().await.unwrap();
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&request).await.unwrap();
    w.rail.next(Behaviour::InSettlement([0x11; 32]));
    wallet
        .pay_period(&request, &period, PayOptions::default())
        .await
        .outcome
        .unwrap();
    shop.receive(None).await.unwrap();
    let natural =
        natural_key::period_record(&w.bob_id(), &request.request_hash, period.start_secs());
    let period_target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PayeeActivity.name(),
            Collection::PayeeActivity.fixed_policy(),
        ),
        &natural,
    );
    let period_key = shop.app().record_key(&period_target).unwrap();
    let req_natural = natural_key::request_record(&w.bob_id(), &request.request_hash);
    let req_target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PayeeActivity.name(),
            Collection::PayeeActivity.fixed_policy(),
        ),
        &req_natural,
    );
    let req_key = shop.app().record_key(&req_target).unwrap();
    let req_bytes = shop
        .app()
        .shared_record(&req_key)
        .await
        .unwrap()
        .unwrap()
        .content
        .value()
        .unwrap()
        .to_vec();

    // `shop` issues the receipt for Settlement S1 and retains it immediately; `second_shop`
    // has NOT received yet so it does NOT hold the local retained receipt.
    let first_receipt = shop.confirm_payment(&period_key).await.unwrap().unwrap();
    assert_eq!(shop.retained_payee_receipts().await.unwrap().len(), 1);
    assert!(second_shop
        .retained_payee_receipts()
        .await
        .unwrap()
        .is_empty());

    // Restore `shop` in-place from its backup taken before January was paid (preserving S1's
    // retained receipt while removing January's `payee_activity` record from `shop`'s cache)
    // and declare provider loss on Bob's Dispatch so generation 2 has no period record.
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

    let next_origin = "https://next-bob.dispatch.test";
    let next = ScriptedDispatch::recovering(
        w.bob.identity().key(),
        [0x5b; 32],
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

    let uncertain_until_ms = crate::provider_loss::follow_loss(&mut shop).await;
    let _ = crate::provider_loss::follow_loss(&mut second_shop).await;
    assert!(shop
        .app()
        .shared_record(&period_key)
        .await
        .unwrap()
        .is_none());
    assert!(second_shop
        .app()
        .shared_record(&period_key)
        .await
        .unwrap()
        .is_none());

    // Re-publish the parent recurring request record on generation 2 (as a recovery upload
    // would) while the Billing Period's activity record remains absent.
    shop.app_mut()
        .put_record(&req_target, &req_bytes, Vec::new())
        .await
        .unwrap();
    second_shop.receive(None).await.unwrap();

    // Advance strictly past `uncertain_until_ms + CLOCK_TOLERANCE_MS` (still inside January's
    // payment deadline) and have `wallet` pay `second_period` in a DIFFERENT Settlement S2 so
    // the fake rail records a genuine 1 BTC payment to `lnbc1invoice` settled at
    // `after_window`, then present that S2 proof for the SAME January Billing Period.
    let after_window = uncertain_until_ms + CLOCK_TOLERANCE_MS + 60_000;
    let now = w.clock.now_ms();
    if after_window > now {
        w.clock.advance_ms(after_window - now);
    }
    w.rail.next(Behaviour::InSettlement([0x22; 32]));
    let s2_attempt = wallet
        .pay_period(
            &request,
            &second_period,
            PayOptions::default().with_early_payment_confirmed(UserConfirmed::new()),
        )
        .await
        .outcome
        .unwrap()
        .attempt_id();
    let s2_sent = wallet
        .app()
        .sent_to(&w.bob_id(), 0, u64::MAX)
        .await
        .unwrap()
        .into_iter()
        .find_map(|sent| {
            if sent.kind != "paykit.payment_proof" {
                return None;
            }
            let msg = pubky_dispatch_core::message::Message::parse(
                sent.plaintext.json(),
                paykit_lib::kinds::OPAQUE_MEMBERS,
            )
            .ok()?;
            match paykit_lib::Body::parse(&msg).ok()? {
                paykit_lib::Body::PaymentProof(p) if p.attempt_id == s2_attempt => Some(p),
                _ => None,
            }
        })
        .unwrap();
    let proof2 = paykit_lib::bodies::PaymentProof {
        payment_endpoint_identifier: s2_sent.payment_endpoint_identifier,
        payment_app_id: shop.app_id(),
        amount: None,
        attempt_id: s2_attempt,
        proof: s2_sent.proof,
        billing_period: Some(period),
        list_version: None,
        allowance_id: None,
        label: None,
        payment_reference: None,
    };
    let refs = vec![request.request_hash];
    let body2 = proof2.to_body(refs.len()).unwrap();
    let signed2 = w.sign_as(
        &w.alice,
        "wallet",
        &w.bob,
        "paykit.payment_proof",
        refs,
        body2,
    );
    next.send_plaintext(
        w.alice_id(),
        wallet.app().cert(),
        &signed2,
        &[shop.app_id(), second_shop.app_id()],
    )
    .unwrap();
    shop.receive(None).await.unwrap();
    second_shop.receive(None).await.unwrap();

    // 1. On `shop` (which retains S1's receipt for this exact Billing Period), S2 is NEVER
    //    credited, even with `maybe_credited_confirmed`.
    let confirmed = ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
    assert_eq!(shop.confirm_payment(&period_key).await.unwrap(), None);
    assert_eq!(
        shop.confirm_payment_with(&period_key, confirmed)
            .await
            .unwrap(),
        None
    );
    let retained = shop.retained_payee_receipts().await.unwrap();
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].receipt.message().msg_id, first_receipt);

    // 2. On `second_shop` (which has no local retained receipt, only missing history after
    //    the loss), S2 STILL requires user confirmation (`Refusal::MaybeCredited`) even though
    //    S2 was paid after `uncertain_until_ms`, because the recurring request predates the loss.
    let err = second_shop.confirm_payment(&period_key).await.unwrap_err();
    assert_eq!(
        err.refusal(),
        Some(&Refusal::MaybeCredited),
        "expected MaybeCredited for pre-loss Billing Period paid after uncertain_until_ms, got {err:?}"
    );
}
