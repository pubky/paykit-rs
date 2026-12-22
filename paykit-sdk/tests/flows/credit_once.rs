//! A settlement is credited at most once per payee identity, whatever the payment method can
//! say at that moment (Paykit spec 6, "Verified receipts"; 8.1 step 4): a payee's record
//! names the settlement its receipt is for (Paykit wire 5.3, Settlement credited), so a
//! method that can't say now which settlement an earlier proof names hides no credit.

use std::collections::BTreeMap;

use paykit_lib::bodies::RequestDestination;
use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::periods::{AnchoredRule, PeriodRef, Recurrence, Unit};
use paykit_lib::{PaymentEndpointPayload, PaymentReference};
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AppScopes, PayOptions, PayOutcome, PayeeStatus, Paykit, Rail, ReceiptDetails, RequestDraft,
    RequestRef,
};
use pubky_dispatch_client::app::{Collection as DispatchCollection, RecordTarget, UserConfirmed};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::{Fault, TestSigner, START_MS};

use crate::common::{btc, draft, endpoint, inject_raw_value, request_from, store, World, HOUR_MS};
use crate::provider_loss::{activity_target, follow_loss, recover_activity_writes};
use crate::waiting_proofs::{credited_elsewhere_told, no_credit_needs_user, paid};

/// The endpoint the settlement is paid on first: the one the method can't name proofs of
/// while [`cant_name_first`] holds.
const FIRST_ON: &str = "btc-lightning-bolt12";
/// The endpoint of the second occurrence, whose proofs the method always names.
const SECOND_ON: &str = "btc-lightning-bolt11";
/// The settlement both occurrences are paid in.
const SETTLEMENT: [u8; 32] = [0x51; 32];
/// Another settlement.
const OTHER: [u8; 32] = [0x52; 32];

fn cant_name_first(w: &World, cant: bool) {
    w.rail.settlement_not_now_on(FIRST_ON, cant);
}

fn selling() -> paykit_sdk::RequestedScopes {
    AppScopes::new().request().build().unwrap()
}

/// `shop` sends `payer` a request of 1 BTC on the endpoint `on`; `payer` pays it in
/// `settlement`, and the shop takes the proof. Returns the request and the shop's record.
async fn paid_request(
    w: &World,
    shop: &mut Paykit,
    payer: &mut Paykit,
    on: &str,
    settlement: [u8; 32],
) -> (RequestRef, [u8; 32]) {
    let mut endpoints = BTreeMap::new();
    endpoints.insert(
        endpoint(on),
        PaymentEndpointPayload::new("lnbc1invoice").unwrap(),
    );
    let draft = RequestDraft::new(
        btc("1"),
        PaymentReference::new("order").unwrap(),
        RequestDestination::Endpoints(endpoints),
    )
    .with_proposal_expires_at_ms(w.clock.now_ms() + 24 * HOUR_MS);
    let request = request_from(shop, payer.identity(), draft).await;
    payer.receive(None).await.unwrap();
    w.rail.next(Behaviour::InSettlement(settlement));
    let outcome = payer
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    shop.receive(None).await.unwrap();
    let record = shop
        .payee_activity()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.request_hash == Some(request.request_hash))
        .unwrap()
        .record;
    (request, record)
}

/// Carol's wallet, which lets bob's requests in.
async fn carols_wallet(w: &World) -> Paykit {
    let mut carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    carol.app_mut().invite(&w.bob_id()).await.unwrap();
    carol
}

/// `shop`, an app of `payee`, credits `record` with no mark: its settlement's bucket takes
/// none, and the user confirms the credit (Paykit spec 8.1 step 4). Returns the receipt.
async fn credited_without_a_mark(
    payee: &TestSigner,
    shop: &mut Paykit,
    record: &[u8; 32],
) -> String {
    payee.dispatch().fail_next(Fault::Error {
        path: "/ops".into(),
        code: pubky_dispatch_core::http::ErrorCode::TooLarge,
        current: serde_json::Value::Null,
    });
    let details = ReceiptDetails::new().with_unmarked_credit_confirmed(UserConfirmed::new());
    shop.confirm_payment_with(record, details)
        .await
        .unwrap()
        .unwrap()
}

/// The records `shop` lists with a receipt, Billing Periods included.
async fn credited(shop: &Paykit) -> Vec<[u8; 32]> {
    let mut records = Vec::new();
    for sale in shop.payee_activity().await.unwrap() {
        if sale.status == PayeeStatus::Receipted {
            records.push(sale.record);
        }
        records.extend(
            sale.periods
                .iter()
                .filter(|p| p.receipt.is_some())
                .map(|p| p.record),
        );
    }
    records
}

/// `shop` credits `record` nothing, also when the user confirms that it may be credited
/// already: its settlement is credited to another occurrence. The host is told so, and
/// nothing is asked of the user.
async fn refused_as_credited_elsewhere(shop: &mut Paykit, record: &[u8; 32]) {
    for details in [
        ReceiptDetails::new(),
        ReceiptDetails::new()
            .with_maybe_credited_confirmed(UserConfirmed::new())
            .with_unmarked_credit_confirmed(UserConfirmed::new()),
    ] {
        let credit = shop.confirm_payment_with(record, details).await;
        assert!(matches!(credit, Ok(None)), "{credit:?}");
    }
    assert!(credited_elsewhere_told(shop, record).await);
    assert!(no_credit_needs_user(shop).await);
}

/// The ID the method names `settlement` by.
fn named(w: &World, settlement: [u8; 32]) -> Vec<u8> {
    let tx: String = settlement.iter().map(|b| format!("{b:02x}")).collect();
    let proof = serde_json::json!({ "rail": "fake", "tx": tx });
    w.rail
        .settlement_id(&endpoint(SECOND_ON), proof.as_object().unwrap())
        .unwrap()
}

/// The value of `record` in `shop`'s copy.
async fn value_of(shop: &Paykit, record: &[u8; 32]) -> serde_json::Value {
    let held = shop.app().shared_record(record).await.unwrap().unwrap();
    serde_json::from_slice(held.content.value().unwrap()).unwrap()
}

fn payee_target(collection: Collection, natural: &[u8]) -> RecordTarget {
    RecordTarget::new(
        DispatchCollection::new(collection.name(), collection.fixed_policy()),
        natural,
    )
}

#[tokio::test]
async fn test_credit_once_request_refused_while_the_method_cant_name_the_earlier_proof() {
    // The first request is credited with no mark, so only its record says so. The method then
    // can't say which settlement its proof names. A second request paid in the same
    // settlement, by the same payer or another, is refused as credited elsewhere all the
    // same, and so it stays once the method answers. The first, checked and confirmed by the
    // user again, keeps the one receipt it has.
    for same_payer in [true, false] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut carol = carols_wallet(&w).await;
        let mut shop = w.shop().await;
        let (_, first) = paid_request(&w, &mut shop, &mut wallet, FIRST_ON, SETTLEMENT).await;
        let receipt = credited_without_a_mark(&w.bob, &mut shop, &first).await;
        let payer = if same_payer { &mut wallet } else { &mut carol };
        let (_, second) = paid_request(&w, &mut shop, payer, SECOND_ON, SETTLEMENT).await;
        cant_name_first(&w, true);
        refused_as_credited_elsewhere(&mut shop, &second).await;
        cant_name_first(&w, false);
        refused_as_credited_elsewhere(&mut shop, &second).await;
        let writes = w.record_writes(&w.bob, &first);
        assert!(shop.verify_payment(&first).await.unwrap().is_some());
        let again = ReceiptDetails::new()
            .with_maybe_credited_confirmed(UserConfirmed::new())
            .with_unmarked_credit_confirmed(UserConfirmed::new());
        let repeated = shop.confirm_payment_with(&first, again).await.unwrap();
        assert_eq!(repeated, Some(receipt));
        assert_eq!(w.record_writes(&w.bob, &first), writes);
        assert_eq!(credited(&shop).await, vec![first]);
    }
}

#[tokio::test]
async fn test_credit_once_another_own_app_goes_by_the_settlement_recorded() {
    // Another own app joins after the credit. Its method has never been able to say which
    // settlement the first request's proof names: the record tells it.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, first) = paid_request(&w, &mut shop, &mut wallet, FIRST_ON, SETTLEMENT).await;
    credited_without_a_mark(&w.bob, &mut shop, &first).await;
    cant_name_first(&w, true);
    let (_, second) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let mut till = w.join(&w.bob, "till", selling()).await;
    till.receive(None).await.unwrap();
    refused_as_credited_elsewhere(&mut till, &second).await;
    assert_eq!(credited(&till).await, vec![first]);
}

#[tokio::test]
async fn test_credit_once_billing_period_refused_while_the_method_cant_name_the_earlier_proof() {
    // As a request, a Billing Period paid in the settlement of a request credited with no
    // mark is refused while the method can't name the request's proof.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, first) = paid_request(&w, &mut shop, &mut wallet, FIRST_ON, SETTLEMENT).await;
    credited_without_a_mark(&w.bob, &mut shop, &first).await;
    let recurrence = Recurrence::new(
        AnchoredRule::new(START_MS, 1, Unit::Month).unwrap(),
        START_MS,
        None,
    )
    .unwrap();
    let period = PeriodRef::from(recurrence.periods(1).unwrap()[0]);
    let monthly = draft("1", w.clock.now_ms()).with_recurrence(recurrence);
    let request = request_from(&mut shop, w.alice_id(), monthly).await;
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&request).await.unwrap();
    w.rail.next(Behaviour::InSettlement(SETTLEMENT));
    wallet
        .pay_period(&request, &period, PayOptions::default())
        .await
        .outcome
        .unwrap();
    shop.receive(None).await.unwrap();
    let second = shop
        .app()
        .record_key(&payee_target(
            Collection::PayeeActivity,
            &natural_key::period_record(&w.bob_id(), &request.request_hash, period.start_secs()),
        ))
        .unwrap();
    cant_name_first(&w, true);
    refused_as_credited_elsewhere(&mut shop, &second).await;
    assert_eq!(credited(&shop).await, vec![first]);
}

#[tokio::test]
async fn test_credit_once_divergent_record_of_another_payer_keeps_its_settlement() {
    // Alice's identity sells here. Bob's request is credited with no mark, and its record is
    // then divergent after a provider loss. Carol's request is another payer's, and paid in
    // the same settlement: bob's receipt still refuses its credit by the settlement his
    // record names, whatever the method can say (Paykit spec 6, "Verified receipts").
    let w = World::new();
    let mut shop = w.join(&w.alice, "shop", selling()).await;
    let mut phone = w.join(&w.alice, "phone", selling()).await;
    let pay = || AppScopes::new().pay().build().unwrap();
    let mut bob = w.join(&w.bob, "wallet", pay()).await;
    let mut carol = w.join(&w.carol, "wallet", pay()).await;
    bob.app_mut().invite(&w.alice_id()).await.unwrap();
    carol.app_mut().invite(&w.alice_id()).await.unwrap();
    let (request, first) = paid_request(&w, &mut shop, &mut bob, FIRST_ON, SETTLEMENT).await;
    credited_without_a_mark(&w.alice, &mut shop, &first).await;
    let (_, second) = paid_request(&w, &mut shop, &mut carol, SECOND_ON, SETTLEMENT).await;
    let target = activity_target(&request, Collection::PayeeActivity);
    recover_activity_writes(&w, &mut shop, &mut phone, &[(&target, false)]).await;
    follow_loss(&mut shop).await;
    let held = shop.app().shared_record(&first).await.unwrap().unwrap();
    assert!(held.divergent);
    cant_name_first(&w, true);
    refused_as_credited_elsewhere(&mut shop, &second).await;
    assert!(!credited(&shop).await.contains(&second));
}

#[tokio::test]
async fn test_credit_once_retained_receipt_counts_while_the_method_cant_name_its_proof() {
    // The till retained the receipt of a payment without a request. Another own app then wrote
    // the record back to its value before the receipt, the till was restored from a backup
    // older than it, and the settlement's bucket is gone: the retained receipt alone says that
    // the settlement is credited. It is listed, and refuses a request paid in the same
    // settlement, while the method can't name its proof (Paykit spec 6, "Verified receipts").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let device = store();
    let mut till = w
        .join_with(
            &w.bob,
            "till",
            selling(),
            Default::default(),
            device.clone(),
        )
        .await;
    w.rail.next(Behaviour::InSettlement(SETTLEMENT));
    paid(&w, &mut wallet, &mut shop).await;
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    let first = shop.payee_activity().await.unwrap()[0].record;
    let before = value_of(&shop, &first).await;
    let id = named(&w, SETTLEMENT);
    let earlier = till.backup().await.unwrap();
    let receipt = shop.confirm_payment(&first).await.unwrap().unwrap();
    till.receive(None).await.unwrap();
    let target = payee_target(
        Collection::PayeeActivity,
        &natural_key::payee_payment_record(&endpoint(FIRST_ON), &id),
    );
    shop.app_mut()
        .put_record(&target, &serde_json::to_vec(&before).unwrap(), Vec::new())
        .await
        .unwrap();
    drop(till);
    let mut till = Paykit::restore(
        w.env(&w.bob, device),
        Default::default(),
        &earlier,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    let (_, second) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    till.receive(None).await.unwrap();
    let tag = paykit_lib::derive::settlement_tag(shop.app().naming_key(), &id);
    let bucket = shop
        .app()
        .record_key(&payee_target(
            Collection::Settlements,
            &natural_key::settlement_bucket(paykit_lib::derive::settlement_bucket(&tag)),
        ))
        .unwrap();
    w.bob.dispatch().drop_record(&bucket).unwrap();
    cant_name_first(&w, true);
    let retained = till.retained_payee_receipts().await.unwrap();
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].record, first);
    assert_eq!(retained[0].receipt.message().msg_id, receipt);
    refused_as_credited_elsewhere(&mut till, &second).await;
    assert!(credited(&till).await.is_empty());
}

#[tokio::test]
async fn test_credit_once_open_record_without_a_receipt_holds_no_other_credit() {
    // A payment without a request opened its record, and the method then can't name its proof.
    // The record stays listed and is credited nothing for now. It is no credit: it holds
    // neither a request of another settlement nor one paid in its own, and once that one
    // is credited, the open record isn't (Paykit spec 8.1 step 4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.rail.next(Behaviour::InSettlement(SETTLEMENT));
    paid(&w, &mut wallet, &mut shop).await;
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    let open = shop.payee_activity().await.unwrap()[0].record;
    cant_name_first(&w, true);
    shop.receive(None).await.unwrap();
    let listed = shop.payee_activity().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].record, open);
    assert_eq!(listed[0].status, PayeeStatus::ProofReceived);
    assert_eq!(shop.confirm_payment(&open).await.unwrap(), None);
    let mut sold = Vec::new();
    for settlement in [OTHER, SETTLEMENT] {
        let (_, record) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, settlement).await;
        assert!(shop.confirm_payment(&record).await.unwrap().is_some());
        sold.push(record);
    }
    assert!(no_credit_needs_user(&shop).await);
    cant_name_first(&w, false);
    refused_as_credited_elsewhere(&mut shop, &open).await;
    let mut listed = credited(&shop).await;
    listed.sort_unstable();
    sold.sort_unstable();
    assert_eq!(listed, sold);
}

#[tokio::test]
async fn test_credit_once_open_record_credited_once_the_method_answers() {
    // The wait of a payment without a request ends by itself: its record is credited as soon
    // as the method names its proof's settlement again.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    paid(&w, &mut wallet, &mut shop).await;
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    let open = shop.payee_activity().await.unwrap()[0].record;
    cant_name_first(&w, true);
    assert_eq!(shop.confirm_payment(&open).await.unwrap(), None);
    assert!(no_credit_needs_user(&shop).await);
    cant_name_first(&w, false);
    assert!(shop.confirm_payment(&open).await.unwrap().is_some());
    assert_eq!(credited(&shop).await, vec![open]);
}

#[tokio::test]
async fn test_credit_once_false_settlement_in_a_receipted_record_refuses_both() {
    // Another own app recorded a settlement the receipted proof isn't of. The app that reads
    // it first refuses a second credit of the settlement recorded and of the one its own
    // method names, and still lists the record as credited (Paykit wire 5.3, Settlement
    // credited).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (request, first) = paid_request(&w, &mut shop, &mut wallet, FIRST_ON, SETTLEMENT).await;
    credited_without_a_mark(&w.bob, &mut shop, &first).await;
    let (_, same) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let (_, other) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, OTHER).await;
    let false_id = named(&w, OTHER);
    let mut value = value_of(&shop, &first).await;
    value["settlement_id"] = pubky_dispatch_core::enc::b64(&false_id).into();
    inject_raw_value(
        &w.bob,
        "shop",
        &mut shop,
        &activity_target(&request, Collection::PayeeActivity),
        &serde_json::to_vec(&value).unwrap(),
    )
    .await;
    let mut till = w.join(&w.bob, "till", selling()).await;
    till.receive(None).await.unwrap();
    refused_as_credited_elsewhere(&mut till, &same).await;
    refused_as_credited_elsewhere(&mut till, &other).await;
    // The settlement recorded still counts while the method can't say.
    cant_name_first(&w, true);
    refused_as_credited_elsewhere(&mut till, &other).await;
    assert_eq!(credited(&till).await, vec![first]);
}

#[tokio::test]
async fn test_credit_once_false_settlement_in_an_open_record_credits_nothing() {
    // Another own app opened a record of a payment without a request under a settlement its
    // proof isn't of. The record is listed and credited nothing, whatever the user confirms,
    // and a request paid in the settlement it names is credited (Paykit spec 8.1 step 4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.rail.next(Behaviour::InSettlement(SETTLEMENT));
    paid(&w, &mut wallet, &mut shop).await;
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    let open = shop.payee_activity().await.unwrap()[0].record;
    let (_, other) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, OTHER).await;
    let false_id = named(&w, OTHER);
    let mut value = value_of(&shop, &open).await;
    value["settlement_id"] = pubky_dispatch_core::enc::b64(&false_id).into();
    let target = payee_target(
        Collection::PayeeActivity,
        &natural_key::payee_payment_record(&endpoint(FIRST_ON), &false_id),
    );
    inject_raw_value(
        &w.bob,
        "shop",
        &mut shop,
        &target,
        &serde_json::to_vec(&value).unwrap(),
    )
    .await;
    let falsely = shop.app().record_key(&target).unwrap();
    let mut till = w.join(&w.bob, "till", selling()).await;
    till.receive(None).await.unwrap();
    let listed = till.payee_activity().await.unwrap();
    assert!(listed.iter().any(|s| s.record == falsely), "{listed:?}");
    let details = ReceiptDetails::new()
        .with_maybe_credited_confirmed(UserConfirmed::new())
        .with_unmarked_credit_confirmed(UserConfirmed::new());
    let credit = till.confirm_payment_with(&falsely, details).await;
    assert!(matches!(credit, Ok(None)), "{credit:?}");
    assert!(no_credit_needs_user(&till).await);
    assert!(till.confirm_payment(&other).await.unwrap().is_some());
    assert_eq!(credited(&till).await, vec![other]);
}

#[tokio::test]
async fn test_credit_once_another_labels_credit_refused_by_its_mark() {
    // A selling app under one label credits its request. An app under another label can't read
    // that record, which names its settlement as any other, and the method can't name its
    // proof: the settlement's mark refuses the second credit (Paykit wire 5.3, 5.7).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop1 = w.labelled_shop("shop1", "shop1").await;
    let mut shop2 = w.labelled_shop("shop2", "shop2").await;
    let (_, first) = paid_request(&w, &mut shop1, &mut wallet, FIRST_ON, SETTLEMENT).await;
    assert!(shop1.confirm_payment(&first).await.unwrap().is_some());
    assert_eq!(
        value_of(&shop1, &first).await["settlement_id"],
        serde_json::json!(pubky_dispatch_core::enc::b64(&named(&w, SETTLEMENT)))
    );
    cant_name_first(&w, true);
    let (_, second) = paid_request(&w, &mut shop2, &mut wallet, SECOND_ON, SETTLEMENT).await;
    refused_as_credited_elsewhere(&mut shop2, &second).await;
    assert!(credited(&shop2).await.is_empty());
}

#[tokio::test]
async fn test_credit_once_record_names_the_settlement_of_its_receipt() {
    // The write that stores a receipt names its settlement in the record; a proof alone
    // names none in a request's record (Paykit wire 5.3, Settlement credited).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, record) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let before = value_of(&shop, &record).await;
    assert!(before.get("settlement_id").is_none(), "{before}");
    let id = named(&w, SETTLEMENT);
    assert!(shop.confirm_payment(&record).await.unwrap().is_some());
    let after = value_of(&shop, &record).await;
    assert_eq!(
        after["settlement_id"],
        serde_json::json!(pubky_dispatch_core::enc::b64(&id))
    );
}
