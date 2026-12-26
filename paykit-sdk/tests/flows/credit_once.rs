//! A settlement is credited at most once per payee identity, whatever the payment method can
//! say at that moment (Paykit spec 6, "Verified receipts"; 8.1 step 4): a payee's record
//! names the settlement its receipt is for (Paykit wire 5.3, Settlement credited), so a
//! method that can't say now which settlement an earlier proof names hides no credit.

pub(crate) mod lookup;
mod second_till;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use paykit_lib::bodies::RequestDestination;
use paykit_lib::collections::Collection;
use paykit_lib::derive::{mark_settlement_tag, natural_key, settlement_bucket, settlement_tag};
use paykit_lib::periods::{AnchoredRule, PeriodRef, Recurrence, Unit};
use paykit_lib::records::{OccurrenceKind, SettlementBucket, SettlementMark};
use paykit_lib::{PaymentEndpointPayload, PaymentReference};
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AppScopes, NoticeKind, PayOptions, PayOutcome, PayeeStatus, Paykit, PaykitError, Rail,
    ReceiptDetails, Refusal, RequestDraft, RequestRef,
};
use pubky_dispatch_client::app::{
    Collection as DispatchCollection, KeptReason, RecordRead, RecordTarget, UserConfirmed,
};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::error::TransportError;
use pubky_dispatch_client::testing::{Fault, TestSigner, START_MS};
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport};
use pubky_dispatch_core::http::header;
use pubky_dispatch_core::records::RemovedApp;

use crate::common::{
    btc, draft, endpoint, inject_raw_value, inject_value_sealed_at, request_from, sign_again,
    store, World, HOUR_MS,
};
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
pub(crate) const OTHER: [u8; 32] = [0x52; 32];

fn cant_name_first(w: &World, cant: bool) {
    w.rail.settlement_not_now_on(FIRST_ON, cant);
}

pub(crate) fn selling() -> paykit_sdk::RequestedScopes {
    AppScopes::new().request().build().unwrap()
}

/// `shop` sends `payer` a request of 1 BTC on the endpoint `on`; `payer` pays it in
/// `settlement`, and the shop takes the proof. Returns the request and the shop's record.
pub(crate) async fn paid_request(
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

/// Bob's `shop` sends alice's `wallet` a monthly subscription, whose first Billing Period it
/// pays in `settlement`, and the shop takes the proof. Returns the shop's record of the period.
pub(crate) async fn paid_period(
    w: &World,
    shop: &mut Paykit,
    wallet: &mut Paykit,
    settlement: [u8; 32],
) -> [u8; 32] {
    let recurrence = Recurrence::new(
        AnchoredRule::new(START_MS, 1, Unit::Month).unwrap(),
        START_MS,
        None,
    )
    .unwrap();
    let period = PeriodRef::from(recurrence.periods(1).unwrap()[0]);
    let monthly = draft("1", w.clock.now_ms()).with_recurrence(recurrence);
    let request = request_from(shop, w.alice_id(), monthly).await;
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&request).await.unwrap();
    w.rail.next(Behaviour::InSettlement(settlement));
    wallet
        .pay_period(&request, &period, PayOptions::default())
        .await
        .outcome
        .unwrap();
    shop.receive(None).await.unwrap();
    shop.app()
        .record_key(&payee_target(
            Collection::PayeeActivity,
            &natural_key::period_record(&w.bob_id(), &request.request_hash, period.start_secs()),
        ))
        .unwrap()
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
pub(crate) async fn credited_without_a_mark(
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
pub(crate) async fn refused_as_credited_elsewhere(shop: &mut Paykit, record: &[u8; 32]) {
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
pub(crate) fn named(w: &World, settlement: [u8; 32]) -> Vec<u8> {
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

pub(crate) fn payee_target(collection: Collection, natural: &[u8]) -> RecordTarget {
    RecordTarget::new(
        DispatchCollection::new(collection.name(), collection.fixed_policy()),
        natural,
    )
}

/// The bucket `settlement`'s mark goes in, of `shop`'s identity.
pub(crate) fn bucket_target(w: &World, shop: &Paykit, settlement: [u8; 32]) -> RecordTarget {
    let tag = settlement_tag(shop.app().naming_key(), &named(w, settlement));
    payee_target(
        Collection::Settlements,
        &natural_key::settlement_bucket(settlement_bucket(&tag)),
    )
}

/// The next settlement after `settlement` whose mark goes in the same bucket.
fn beside(w: &World, shop: &Paykit, settlement: [u8; 32]) -> [u8; 32] {
    let naming = shop.app().naming_key();
    let bucket = |settlement| settlement_bucket(&settlement_tag(naming, &named(w, settlement)));
    let from = u32::from_be_bytes(settlement[28..].try_into().unwrap());
    (1..=100_000)
        .map(|n| {
            let mut other = settlement;
            other[28..].copy_from_slice(&from.wrapping_add(n).to_be_bytes());
            other
        })
        .find(|other| bucket(*other) == bucket(settlement))
        .expect("another settlement of the bucket")
}

/// The path of a read of `settlement`'s bucket at bob's Dispatch.
fn bucket_path(w: &World, shop: &Paykit, settlement: [u8; 32]) -> String {
    let key = shop
        .app()
        .record_key(&bucket_target(w, shop, settlement))
        .unwrap();
    format!("records/{}", pubky_dispatch_core::enc::b64(&key))
}

/// The next read of `settlement`'s bucket doesn't reach bob's Dispatch.
fn bucket_out_of_reach(w: &World, shop: &Paykit, settlement: [u8; 32]) {
    w.bob.dispatch().fail_next(Fault::Unreachable {
        path: bucket_path(w, shop, settlement),
        after: 0,
    });
}

/// The next read of `record` doesn't reach bob's Dispatch.
fn record_out_of_reach(w: &World, record: &[u8; 32]) {
    w.bob.dispatch().fail_next(Fault::Unreachable {
        path: format!("records/{}", pubky_dispatch_core::enc::b64(record)),
        after: 0,
    });
}

/// Every confirmation a user can give of a credit.
pub(crate) fn all_confirmed() -> ReceiptDetails {
    ReceiptDetails::new()
        .with_maybe_credited_confirmed(UserConfirmed::new())
        .with_unmarked_credit_confirmed(UserConfirmed::new())
}

#[tokio::test]
async fn test_credit_once_bucket_out_of_reach_is_credited_at_a_later_read() {
    // The Dispatch can't be reached for the read of the settlement's bucket: a request or a
    // Billing Period is credited nothing, whatever the user confirmed, and its user is told
    // nothing. The same call credits it once the Dispatch answers (Paykit spec 8.1 step 4).
    for period in [false, true] {
        for confirmed in [false, true] {
            let w = World::new();
            let mut wallet = w.wallet("wallet").await;
            let mut shop = w.shop().await;
            let record = if period {
                paid_period(&w, &mut shop, &mut wallet, SETTLEMENT).await
            } else {
                paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT)
                    .await
                    .1
            };
            let details = || {
                if confirmed {
                    all_confirmed()
                } else {
                    ReceiptDetails::new()
                }
            };
            bucket_out_of_reach(&w, &shop, SETTLEMENT);
            let verified = shop.verify_payment(&record).await.unwrap_err();
            assert!(
                matches!(verified.refusal(), Some(Refusal::DispatchUnavailable(_))),
                "{verified:?}"
            );
            bucket_out_of_reach(&w, &shop, SETTLEMENT);
            let refused = shop
                .confirm_payment_with(&record, details())
                .await
                .unwrap_err();
            assert!(
                matches!(refused.refusal(), Some(Refusal::DispatchUnavailable(_))),
                "{refused:?}"
            );
            shop.receive(None).await.unwrap();
            assert!(shop.notices().await.unwrap().is_empty());
            assert!(credited(&shop).await.is_empty());
            let receipt = shop.confirm_payment_with(&record, details()).await.unwrap();
            assert!(receipt.is_some());
            assert_eq!(credited(&shop).await, vec![record]);
            assert!(shop.notices().await.unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn test_credit_once_credited_by_another_own_app_shows_its_receipt_once_the_record_reads() {
    // The shop credits a request. The till, which hasn't read that, finds the settlement's
    // mark naming the same request, and can't reach the Dispatch for the record that holds
    // the shop's receipt. It says so, and never that the payment credits nothing. The next
    // call shows the receipt.
    for confirmed in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let mut till = w.join(&w.bob, "till", selling()).await;
        let (_, record) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
        till.receive(None).await.unwrap();
        let receipt = shop.confirm_payment(&record).await.unwrap();
        assert!(receipt.is_some());
        let details = || {
            if confirmed {
                all_confirmed()
            } else {
                ReceiptDetails::new()
            }
        };
        record_out_of_reach(&w, &record);
        let verified = till.verify_payment(&record).await.map(|_| ());
        record_out_of_reach(&w, &record);
        let confirming = till.confirm_payment_with(&record, details()).await;
        for refused in [verified, confirming.map(|_| ())] {
            let refused = refused.unwrap_err();
            assert!(
                matches!(refused.refusal(), Some(Refusal::DispatchUnavailable(_))),
                "{refused:?}"
            );
        }
        assert!(credited(&till).await.is_empty());
        assert!(till.notices().await.unwrap().is_empty());
        assert!(till.verify_payment(&record).await.unwrap().is_some());
        assert_eq!(credited(&till).await, vec![record]);
        let again = till.confirm_payment_with(&record, details()).await;
        assert_eq!(again.unwrap(), receipt);
    }
}

/// `app` credits `record` nothing, by hand either: its settlement's mark names it, and the
/// record shows no receipt.
async fn refused_as_unreadable(app: &mut Paykit, record: &[u8; 32]) {
    for refused in [
        app.verify_payment(record).await.map(|_| ()),
        app.confirm_payment_with(record, all_confirmed())
            .await
            .map(|_| ()),
    ] {
        assert!(
            matches!(
                refused.as_ref().map_err(PaykitError::refusal),
                Err(Some(Refusal::HeldForUser(
                    paykit_sdk::HeldForUserReason::RecordUnreadable(_)
                )))
            ),
            "{refused:?}"
        );
    }
}

#[tokio::test]
async fn test_credit_once_credited_by_another_own_app_waits_for_the_key_of_its_record() {
    // The shop credits a request and writes its record again at a data epoch the till has no
    // key for yet. The till finds the settlement's mark naming the same request: it says that
    // the record waits for its key, however often it is asked, and shows the shop's receipt
    // once the key is there.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut till = w.join(&w.bob, "till", selling()).await;
    let (request, record) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    till.receive(None).await.unwrap();
    let receipt = shop.confirm_payment(&record).await.unwrap();
    assert!(receipt.is_some());
    w.bob.next_doc(|doc| doc.data_epoch += 1).unwrap();
    crate::periods::store_bob_bundle(&w, shop.app_id(), &shop.app().cert().clone());
    shop.receive(None).await.unwrap();
    let target = activity_target(&request, Collection::PayeeActivity);
    crate::periods::rewrites(&mut shop, &target).await;
    for _ in 0..2 {
        for refused in [
            till.verify_payment(&record).await.map(|_| ()),
            till.confirm_payment_with(&record, all_confirmed())
                .await
                .map(|_| ()),
        ] {
            assert_eq!(
                refused.unwrap_err().refusal(),
                Some(&Refusal::NotNow(paykit_sdk::NotNowReason::ValueAwaitsKey))
            );
        }
    }
    crate::periods::store_bob_bundle(&w, till.app_id(), &till.app().cert().clone());
    till.receive(None).await.unwrap();
    assert!(till.verify_payment(&record).await.unwrap().is_some());
    assert_eq!(credited(&till).await, vec![record]);
    assert_eq!(till.confirm_payment(&record).await.unwrap(), receipt);
}

#[tokio::test]
async fn test_credit_once_credited_by_another_own_app_in_a_record_that_does_not_read() {
    // The till keeps the proof of a payment without a request, which waits there. The shop
    // opens its record with the credit, and another own app writes a value over it that opens
    // and isn't one of Paykit's. The till's user credits the payment: the till finds the
    // settlement's mark naming it, and says that the credit is there and its receipt isn't.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut till = w.join(&w.bob, "till", selling()).await;
    w.rail.set_paid_by_unanswered(w.alice_id(), true);
    w.rail.next(Behaviour::InSettlement(SETTLEMENT));
    paid(&w, &mut wallet, &mut shop).await;
    for app in [&mut shop, &mut till] {
        app.receive(None).await.unwrap();
    }
    let record = till.waiting_proofs().await.unwrap()[0].record;
    w.rail.set_paid_by_unanswered(w.alice_id(), false);
    assert!(shop.confirm_payment(&record).await.unwrap().is_some());
    let target = payee_target(
        Collection::PayeeActivity,
        &natural_key::payee_payment_record(&endpoint(FIRST_ON), &named(&w, SETTLEMENT)),
    );
    inject_raw_value(&w.bob, "shop", &mut shop, &target, br#"{"v":2}"#).await;
    let refused = till.confirm_payment(&record).await.unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(Refusal::HeldForUser(
                paykit_sdk::HeldForUserReason::RecordUnreadable(_)
            ))
        ),
        "{refused:?}"
    );
}

#[tokio::test]
async fn test_credit_once_credited_by_another_own_app_with_its_receipt_gone_says_so() {
    // The settlement's mark names the request the shop credited, but its record is gone from
    // the Dispatch, shows no receipt, or was written over by one that isn't one of Paykit's or
    // that no app takes. The till
    // credits it nothing more, and says that the credit is there and its receipt isn't. Once
    // the shop's receipt is back, the till shows it.
    enum Now {
        Gone,
        NoReceipt,
        NotRead,
        NotTaken,
    }
    for now in [Now::Gone, Now::NoReceipt, Now::NotRead, Now::NotTaken] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let mut till = w.join(&w.bob, "till", selling()).await;
        let (request, record) =
            paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
        till.receive(None).await.unwrap();
        let without = serde_json::to_vec(&value_of(&till, &record).await).unwrap();
        assert!(shop.confirm_payment(&record).await.unwrap().is_some());
        let with = serde_json::to_vec(&value_of(&shop, &record).await).unwrap();
        let target = activity_target(&request, Collection::PayeeActivity);
        match now {
            Now::Gone => w.bob.dispatch().drop_record(&record).unwrap(),
            Now::NoReceipt => {
                inject_raw_value(&w.bob, "shop", &mut shop, &target, &without).await;
            }
            Now::NotRead => {
                inject_raw_value(&w.bob, "shop", &mut shop, &target, br#"{"v":2}"#).await;
            }
            Now::NotTaken => {
                inject_value_sealed_at(&w.bob, "shop", &mut shop, &target, &without, &[7; 32])
                    .await;
            }
        }
        refused_as_unreadable(&mut till, &record).await;
        // What a Dispatch dropped without a loss comes back at another one only.
        if matches!(now, Now::Gone) {
            continue;
        }
        inject_raw_value(&w.bob, "shop", &mut shop, &target, &with).await;
        till.receive(None).await.unwrap();
        assert!(till.verify_payment(&record).await.unwrap().is_some());
        assert_eq!(credited(&till).await, vec![record]);
    }
}

#[tokio::test]
async fn test_credit_once_bucket_read_the_dispatch_refuses_is_its_error() {
    // The Dispatch refuses the read of the settlement's bucket: the credit fails with that
    // answer, whatever the user confirmed, and raises no notice (Paykit spec 8.1 step 4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, record) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let code = pubky_dispatch_core::http::ErrorCode::PermissionMissing;
    w.bob.dispatch().fail_next(Fault::Error {
        path: bucket_path(&w, &shop, SETTLEMENT),
        code,
        current: serde_json::Value::Null,
    });
    let refused = shop
        .confirm_payment_with(&record, all_confirmed())
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, PaykitError::Client(error) if error.code() == Some(code)),
        "{refused:?}"
    );
    assert!(shop.notices().await.unwrap().is_empty());
    assert!(shop.confirm_payment(&record).await.unwrap().is_some());
}

#[tokio::test]
async fn test_credit_once_mark_held_decides_with_the_bucket_out_of_reach() {
    // An app under another label holds the mark of one settlement in its copy of the bucket.
    // With the Dispatch out of reach, a request paid in that settlement is refused as
    // credited elsewhere all the same; one paid in another waits (Paykit spec 8.1 step 4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop1 = w.labelled_shop("shop1", "shop1").await;
    let mut shop2 = w.labelled_shop("shop2", "shop2").await;
    let (_, first) = paid_request(&w, &mut shop1, &mut wallet, SECOND_ON, SETTLEMENT).await;
    assert!(shop1.confirm_payment(&first).await.unwrap().is_some());
    let (_, same) = paid_request(&w, &mut shop2, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let (_, other) = paid_request(&w, &mut shop2, &mut wallet, SECOND_ON, OTHER).await;
    for _ in 0..2 {
        bucket_out_of_reach(&w, &shop2, SETTLEMENT);
    }
    refused_as_credited_elsewhere(&mut shop2, &same).await;
    bucket_out_of_reach(&w, &shop2, OTHER);
    let refused = shop2.confirm_payment(&other).await.unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::DispatchUnavailable(_))),
        "{refused:?}"
    );
    assert!(no_credit_needs_user(&shop2).await);
    assert!(shop2.confirm_payment(&other).await.unwrap().is_some());
    assert_eq!(credited(&shop2).await, vec![other]);
}

#[tokio::test]
async fn test_credit_once_mark_first_read_in_a_divergent_bucket_refuses_the_credit() {
    // An app under another label credited the settlement, and this app reads its mark for the
    // first time in a view that is divergent by then: the settlement is credited, whatever the
    // user confirms (Paykit spec 8.1 step 4, wire 5.7, Reading).
    for confirmed in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop1 = w.labelled_shop("shop1", "shop1").await;
        let mut shop2 = w.labelled_shop("shop2", "shop2").await;
        let (_, first) = paid_request(&w, &mut shop1, &mut wallet, SECOND_ON, SETTLEMENT).await;
        let (_, same) = paid_request(&w, &mut shop2, &mut wallet, SECOND_ON, SETTLEMENT).await;
        assert!(shop1.confirm_payment(&first).await.unwrap().is_some());
        let key = shop2
            .app()
            .record_key(&bucket_target(&w, &shop2, SETTLEMENT))
            .unwrap();
        assert!(shop2.app().shared_record(&key).await.unwrap().is_none());
        w.bob
            .dispatch()
            .make_divergent([0x5a; 16], key, [1; 32])
            .unwrap();
        let details = if confirmed {
            all_confirmed()
        } else {
            ReceiptDetails::new()
        };
        let credit = shop2.confirm_payment_with(&same, details).await;
        assert!(matches!(credit, Ok(None)), "{confirmed}: {credit:?}");
        let held = shop2.app().shared_record(&key).await.unwrap().unwrap();
        assert!(held.divergent, "{confirmed}");
        assert!(credited_elsewhere_told(&shop2, &same).await, "{confirmed}");
        assert!(no_credit_needs_user(&shop2).await, "{confirmed}");
        assert!(credited(&shop2).await.is_empty(), "{confirmed}");
    }
}

/// A bucket's value with `marks` marks of other settlements, one more keeping all before.
fn bucket_of(marks: u8) -> Vec<u8> {
    let bytes: Vec<u8> = (0..marks)
        .flat_map(|n| {
            SettlementMark {
                settlement: [n; 12],
                kind: OccurrenceKind::OneTimeRequest.code(),
                occurrence: [0; 8],
                day: 0,
            }
            .to_bytes()
        })
        .collect();
    let marks = pubky_dispatch_core::enc::b64(&bytes);
    serde_json::to_vec(&serde_json::json!({ "v": 1, "marks": marks })).unwrap()
}

#[tokio::test]
async fn test_credit_once_mark_of_a_later_kind_is_credited_elsewhere_and_kept() {
    // The settlement's bucket holds its mark of a kind this version doesn't know, as a later
    // version's app writes it. The settlement is credited to another occurrence, whatever the
    // user confirms, and the bucket stays usable: a credit of another settlement of it writes
    // that mark again as it is (Paykit wire 5.7, Kinds).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let naming = shop.app().naming_key().clone();
    let tag = settlement_tag(&naming, &named(&w, SETTLEMENT));
    let beside = beside(&w, &shop, SETTLEMENT);
    let later = SettlementMark {
        settlement: mark_settlement_tag(&tag),
        kind: 4,
        occurrence: [0x44; 8],
        day: 20_500,
    };
    let marks = pubky_dispatch_core::enc::b64(&later.to_bytes());
    let value = serde_json::to_vec(&serde_json::json!({ "v": 1, "marks": marks })).unwrap();
    let target = bucket_target(&w, &shop, SETTLEMENT);
    inject_raw_value(&w.bob, "shop", &mut shop, &target, &value).await;
    let (_, marked) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    refused_as_credited_elsewhere(&mut shop, &marked).await;
    assert!(credited(&shop).await.is_empty());
    let (_, other) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, beside).await;
    assert!(shop.confirm_payment(&other).await.unwrap().is_some());
    let key = shop.app().record_key(&target).unwrap();
    let held = shop.app().shared_record(&key).await.unwrap().unwrap();
    let bucket = SettlementBucket::bind(
        held.content.value().unwrap(),
        settlement_bucket(&tag),
        &shop.identity(),
        &naming,
        &key,
    )
    .unwrap();
    assert_eq!(bucket.marks().len(), 2);
    assert_eq!(bucket.find(&later.settlement), Some(&later));
}

/// A transport that keeps the first answer to a read at `path`, and gives it again for the
/// next such read once `overtaken` is set, signed for it: an answer the write the app has
/// read since overtook on its way (Dispatch spec 10.3). While `rolled_back` is set it gives it
/// for every such read, as a service gone back to that state; where that is a claim, the list
/// of claims shows it so too.
pub(crate) struct EarlierAnswer {
    inner: Arc<dyn Transport>,
    service_secret: [u8; 32],
    pub(crate) path: Mutex<Option<String>>,
    kept: Mutex<Option<Response>>,
    pub(crate) overtaken: AtomicBool,
    pub(crate) rolled_back: AtomicBool,
}

impl EarlierAnswer {
    /// Over the service `w` reaches, whose key is of `service_secret`; it keeps nothing until
    /// `path` is set.
    pub(crate) fn new(w: &World, service_secret: [u8; 32]) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::clone(&w.router) as Arc<dyn Transport>,
            service_secret,
            path: Mutex::new(None),
            kept: Mutex::new(None),
            overtaken: AtomicBool::new(false),
            rolled_back: AtomicBool::new(false),
        })
    }
}

impl Transport for EarlierAnswer {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            let path = self.path.lock().unwrap().clone();
            let read = path.is_some_and(|path| request.path_and_query.contains(&path));
            let mut response = self.inner.send(request.clone()).await?;
            if response.status != 200 {
                return Ok(response);
            }
            let mut kept = self.kept.lock().unwrap();
            let listed = request.method == "GET" && request.path_and_query.ends_with("/claims");
            if listed && self.rolled_back.load(Ordering::SeqCst) {
                let earlier: serde_json::Value =
                    serde_json::from_slice(&kept.as_ref().unwrap().body).unwrap();
                let earlier = &earlier["claim"];
                let mut page: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
                for claim in page["claims"].as_array_mut().unwrap() {
                    if claim["claim_key"] == earlier["claim_key"] {
                        *claim = earlier.clone();
                    }
                }
                response.body = serde_json::to_vec(&page).unwrap();
                sign_again(self.service_secret, &request, &mut response);
            }
            if !read {
                return Ok(response);
            }
            let Some(earlier) = kept.as_ref() else {
                *kept = Some(response.clone());
                return Ok(response);
            };
            let overtaken = self.overtaken.swap(false, Ordering::SeqCst);
            if overtaken || self.rolled_back.load(Ordering::SeqCst) {
                response.body = earlier.body.clone();
                let head = earlier.header(header::HEAD).unwrap().to_owned();
                let shown = response
                    .headers
                    .iter_mut()
                    .find(|h| h.name.eq_ignore_ascii_case(header::HEAD))
                    .unwrap();
                shown.value = head;
                sign_again(self.service_secret, &request, &mut response);
            }
            Ok(response)
        })
    }
}

#[tokio::test]
async fn test_credit_once_overtaken_bucket_read_is_decided_again_later() {
    // The answer to the bucket's read was overtaken by the write the app holds, so it says
    // nothing of the bucket now: the request is credited nothing, whatever the user
    // confirmed, with no notice, and is credited at the next read (Paykit spec 8.1 step 4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let transport = EarlierAnswer::new(&w, w.bob.identity().service_secret());
    let mut shop = w
        .join_through(
            &w.bob,
            "shop",
            selling(),
            Default::default(),
            store(),
            Arc::clone(&transport) as Arc<dyn Transport>,
        )
        .await;
    let (_, record) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let target = bucket_target(&w, &shop, SETTLEMENT);
    *transport.path.lock().unwrap() = Some(bucket_path(&w, &shop, SETTLEMENT));
    for marks in [1, 2] {
        inject_raw_value(&w.bob, "shop", &mut shop, &target, &bucket_of(marks)).await;
        let read = shop.app_mut().read_record_fresh(&target).await.unwrap();
        assert!(matches!(read, RecordRead::Fresh(_)), "{read:?}");
    }
    transport.overtaken.store(true, Ordering::SeqCst);
    let read = shop.app_mut().read_record_fresh(&target).await.unwrap();
    assert!(
        matches!(
            read,
            RecordRead::Kept {
                reason: KeptReason::Overtaken { .. },
                ..
            }
        ),
        "{read:?}"
    );
    for details in [ReceiptDetails::new(), all_confirmed()] {
        transport.overtaken.store(true, Ordering::SeqCst);
        let waits = shop
            .confirm_payment_with(&record, details)
            .await
            .unwrap_err();
        assert!(
            matches!(waits.refusal(), Some(Refusal::DispatchUnavailable(_))),
            "{waits:?}"
        );
    }
    assert!(shop.notices().await.unwrap().is_empty());
    assert!(credited(&shop).await.is_empty());
    assert!(shop.confirm_payment(&record).await.unwrap().is_some());
}

/// What the Dispatch holds of a bucket that can't tell whether it marks a settlement.
#[derive(Clone, Copy, Debug)]
enum Doubtful {
    /// A write every app refuses: its value doesn't open.
    Refused,
    /// A value that is no bucket.
    Invalid,
    /// A divergent view.
    Divergent,
}

#[tokio::test]
async fn test_credit_once_doubtful_bucket_needs_the_user_once_it_is_read() {
    // The Dispatch answers with a bucket the app refuses, one that is invalid or one that is
    // divergent: the settlement may be credited already, and the host is told. While the same
    // bucket is out of reach nothing is told (Paykit spec 8.1 step 4).
    for bucket in [Doubtful::Refused, Doubtful::Invalid, Doubtful::Divergent] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (_, record) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
        let target = bucket_target(&w, &shop, SETTLEMENT);
        let value = br#"{"v":2}"#;
        match bucket {
            Doubtful::Refused => {
                inject_value_sealed_at(&w.bob, "shop", &mut shop, &target, value, &[0; 32]).await;
                let read = shop.app_mut().read_record_fresh(&target).await.unwrap();
                assert!(
                    matches!(
                        read,
                        RecordRead::Kept {
                            reason: KeptReason::Refused,
                            ..
                        }
                    ),
                    "{read:?}"
                );
            }
            Doubtful::Invalid => {
                inject_raw_value(&w.bob, "shop", &mut shop, &target, value).await;
            }
            Doubtful::Divergent => {
                inject_raw_value(&w.bob, "shop", &mut shop, &target, &bucket_of(1)).await;
                let key = shop.app().record_key(&target).unwrap();
                w.bob
                    .dispatch()
                    .make_divergent([0x5a; 16], key, [1; 32])
                    .unwrap();
            }
        }
        bucket_out_of_reach(&w, &shop, SETTLEMENT);
        let waits = shop.confirm_payment(&record).await.unwrap_err();
        assert!(
            matches!(waits.refusal(), Some(Refusal::DispatchUnavailable(_))),
            "{bucket:?}: {waits:?}"
        );
        assert!(no_credit_needs_user(&shop).await, "{bucket:?}");
        let refused = shop.confirm_payment(&record).await.unwrap_err();
        assert_eq!(
            refused.refusal(),
            Some(&Refusal::MaybeCredited),
            "{bucket:?}"
        );
        let told = shop.notices().await.unwrap();
        assert!(
            told.iter().any(|n| n.kind == NoticeKind::CreditNeedsUser),
            "{bucket:?}: {told:?}"
        );
        assert!(credited(&shop).await.is_empty(), "{bucket:?}");

        // Shown that it may be credited already, the user credits it by hand, over the write
        // the read gave: over the divergent bucket with its mark, which replaces it, and over
        // one whose marks can't be told with the receipt alone (Paykit wire 5.7, Repairing).
        let key = shop.app().record_key(&target).unwrap();
        let writes = w.record_writes(&w.bob, &key);
        let by_hand = shop.confirm_payment_with(&record, all_confirmed()).await;
        assert!(matches!(by_hand, Ok(Some(_))), "{bucket:?}: {by_hand:?}");
        assert_eq!(credited(&shop).await, vec![record], "{bucket:?}");
        let replaced = matches!(bucket, Doubtful::Divergent);
        let written = w.record_writes(&w.bob, &key) - writes;
        assert_eq!(written, usize::from(replaced), "{bucket:?}");
        // The settlement is credited once, whatever the user confirms, and the next one of
        // the bucket needs its user only while the bucket is the same.
        let (_, twice) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
        let credit = shop.confirm_payment_with(&twice, all_confirmed()).await;
        assert!(matches!(credit, Ok(None)), "{bucket:?}: {credit:?}");
        let beside = beside(&w, &shop, SETTLEMENT);
        let (_, next) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, beside).await;
        let alone = shop.confirm_payment(&next).await;
        if replaced {
            assert!(matches!(alone, Ok(Some(_))), "{bucket:?}: {alone:?}");
        } else {
            let refused = alone.unwrap_err();
            assert_eq!(refused.refusal(), Some(&Refusal::MaybeCredited));
        }
    }
}

#[tokio::test]
async fn test_credit_once_bucket_last_written_by_a_removed_app_is_credited_by_hand() {
    // The user removes the till and distrusts it from before its last credit: every app of
    // theirs refuses that write of the bucket from then on, and nothing replaces it. A payment
    // of the bucket is credited once the user confirms it, over the write the read gave, and
    // the settlements the shop knows credited stay credited once (Paykit spec 8.1 step 4;
    // Dispatch spec 8.2, 10.3).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut till = w.join(&w.bob, "till", selling()).await;
    let mut shop = w.shop().await;
    till.app_mut().invite(&w.alice_id()).await.unwrap();
    let second = beside(&w, &shop, SETTLEMENT);
    let (_, first) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    assert!(shop.confirm_payment(&first).await.unwrap().is_some());
    w.clock.advance_ms(1_000);
    let removed = RemovedApp {
        app_id: till.app_id(),
        distrust_from: w.clock.now_ms(),
    };
    w.clock.advance_ms(1_000);
    let (_, tills) = paid_request(&w, &mut till, &mut wallet, SECOND_ON, second).await;
    assert!(till.confirm_payment(&tills).await.unwrap().is_some());
    w.bob
        .next_doc(|body| {
            body.apps.retain(|app| app.app_id != removed.app_id);
            body.removed.push(removed);
        })
        .unwrap();
    w.clock.advance_ms(11 * 60_000);
    let (_, same) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let credit = shop.confirm_payment_with(&same, all_confirmed()).await;
    assert!(matches!(credit, Ok(None)), "{credit:?}");
    let third = beside(&w, &shop, second);
    let (_, record) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, third).await;
    for _ in 0..2 {
        let refused = shop.confirm_payment(&record).await.unwrap_err();
        assert_eq!(refused.refusal(), Some(&Refusal::MaybeCredited));
        shop.receive(None).await.unwrap();
        shop.reconcile().await.unwrap();
    }
    let by_hand = shop.confirm_payment_with(&record, all_confirmed()).await;
    assert!(matches!(by_hand, Ok(Some(_))), "{by_hand:?}");
    let (_, twice) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, third).await;
    let credit = shop.confirm_payment_with(&twice, all_confirmed()).await;
    assert!(matches!(credit, Ok(None)), "{credit:?}");
}

#[tokio::test]
async fn test_credit_once_without_a_request_waits_for_the_bucket() {
    // In one outage a payment without a request is credited nothing, with no refusal, and a
    // request is refused for now. Neither raises a notice, and both are credited once the
    // Dispatch answers (Paykit spec 8.1 step 4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.rail.next(Behaviour::InSettlement(SETTLEMENT));
    paid(&w, &mut wallet, &mut shop).await;
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    let open = shop.payee_activity().await.unwrap()[0].record;
    let (_, requested) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, OTHER).await;
    bucket_out_of_reach(&w, &shop, SETTLEMENT);
    let waits = shop.confirm_payment(&open).await;
    assert!(matches!(waits, Ok(None)), "{waits:?}");
    bucket_out_of_reach(&w, &shop, OTHER);
    let refused = shop.confirm_payment(&requested).await.unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::DispatchUnavailable(_))),
        "{refused:?}"
    );
    assert!(shop.notices().await.unwrap().is_empty());
    for record in [open, requested] {
        assert!(shop.confirm_payment(&record).await.unwrap().is_some());
    }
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
    let second = paid_period(&w, &mut shop, &mut wallet, SETTLEMENT).await;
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
    // the settlement is credited. It is listed, shows the payment as credited, and refuses a
    // request paid in the same settlement, while the method can't name its proof (Paykit spec 6,
    // "Verified receipts").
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
    let bucket = shop
        .app()
        .record_key(&bucket_target(&w, &shop, SETTLEMENT))
        .unwrap();
    w.bob.dispatch().drop_record(&bucket).unwrap();
    cant_name_first(&w, true);
    let retained = till.retained_payee_receipts().await.unwrap();
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].record, first);
    assert_eq!(retained[0].receipt.message().msg_id, receipt);
    refused_as_credited_elsewhere(&mut till, &second).await;
    assert_eq!(credited(&till).await, [first]);
}

/// `shop` takes `count` payments of `wallet`'s, each in a settlement of its own, and credits
/// them.
async fn credits(w: &World, shop: &mut Paykit, wallet: &mut Paykit, count: u8) {
    for n in 1..=count {
        let (_, record) = paid_request(w, shop, wallet, SECOND_ON, [n; 32]).await;
        assert!(shop.confirm_payment(&record).await.unwrap().is_some());
    }
}

#[tokio::test]
async fn test_credit_once_retained_receipts_verify_each_certificate_once() {
    // The receipts a shop retained share the certificates of its own and of one payer: a
    // fresh handle verifies each once, and none on a repeat read.
    let w = World::new();
    let device = store();
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            selling(),
            Default::default(),
            Arc::clone(&device),
        )
        .await;
    let mut wallet = w.wallet("wallet").await;
    credits(&w, &mut shop, &mut wallet, 3).await;
    let app_id = shop.app_id();
    drop(shop);
    let shop = w
        .load_on_clock(&w.bob, device, app_id, Arc::clone(&w.clock))
        .await;
    let (verified, reads) = (shop.certificate_verifications(), shop.activity_reads());
    for again in 1..=2 {
        assert_eq!(shop.retained_payee_receipts().await.unwrap().len(), 3);
        assert_eq!(shop.certificate_verifications() - verified, 2);
        assert_eq!(shop.activity_reads() - reads, 3 * again);
    }
}

/// How a retained receipt's row is damaged, and whether the store is then corrupt, or its
/// signed contents break a rule.
type RowDamage = (&'static str, fn(&mut Vec<u8>, &mut serde_json::Value), bool);

/// The signed roles kept in `row`, changed by `edit`.
fn edit_roles(row: &mut serde_json::Value, edit: impl FnOnce(String) -> String) {
    let kept = row["d"]["value"].as_str().unwrap();
    let edited = edit(kept.strip_prefix(':').unwrap().to_owned());
    row["d"]["value"] = format!(":{edited}").into();
}

#[tokio::test]
async fn test_credit_once_damaged_retained_receipt_refuses_the_credits_of_its_settlement() {
    // A retained receipt that doesn't read, isn't what its key names or fails a check still
    // stands at its settlement's look-up row: nothing paid in the settlement is judged while
    // the shop holds one, whatever its damage, and another settlement is credited all the
    // same (Paykit spec 6, "Verified receipts"; 8.1 step 4).
    use pubky_dispatch_client::app::{AppError, LocalWrite};
    use pubky_dispatch_client::store::StoreError;
    use pubky_dispatch_core::enc::b64;
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let (_, first) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    credited_without_a_mark(&w.bob, &mut shop, &first).await;
    let (_, second) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let (_, other) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, OTHER).await;
    let rows = shop.app().protocol_scan("paykit", b"rc/").await.unwrap();
    let [(at, good)] = rows.as_slice() else {
        panic!("one retained receipt: {}", rows.len());
    };
    let damages: [RowDamage; 9] = [
        ("not a row", |_, row| *row = "junk".into(), true),
        (
            "another key",
            |at, _| *at = format!("rc/{}", b64(&[7; 32])).into_bytes(),
            true,
        ),
        (
            "another receipt",
            |_, row| row["d"]["hash"] = b64(&[7; 32]).into(),
            true,
        ),
        (
            "another record",
            |_, row| row["d"]["record"] = b64(&[7; 32]).into(),
            true,
        ),
        ("a label", |_, row| row["d"]["label"] = "till".into(), false),
        (
            "a member it does not know",
            |_, row| row["d"]["parent"] = row["d"]["value"].clone(),
            true,
        ),
        (
            "another form of the same value",
            |_, row| edit_roles(row, |roles| roles + " "),
            true,
        ),
        (
            "no signed value",
            |_, row| edit_roles(row, |_| "{}".into()),
            false,
        ),
        (
            "a changed byte in a signature",
            |_, row| {
                edit_roles(row, |roles| {
                    let from = roles.rfind("\"signature\":\"").unwrap() + 13;
                    let other = if &roles[from..=from] == "A" { "B" } else { "A" };
                    [&roles[..from], other, &roles[from + 1..]].concat()
                })
            },
            false,
        ),
    ];
    for (name, damage, corrupt) in damages {
        let mut key = at.clone();
        let mut row: serde_json::Value = serde_json::from_slice(good).unwrap();
        damage(&mut key, &mut row);
        let swap = |gone: &[u8], key: &[u8], value: Vec<u8>| {
            [
                LocalWrite::Delete { key: gone.to_vec() },
                LocalWrite::Put {
                    key: key.to_vec(),
                    value,
                },
            ]
        };
        let damaged = swap(at, &key, serde_json::to_vec(&row).unwrap());
        shop.app_mut()
            .protocol_commit("paykit", &damaged)
            .await
            .unwrap();
        for refused in [
            shop.verify_payment(&second).await.map(|_| ()),
            shop.confirm_payment(&second).await.map(|_| ()),
            shop.retained_payee_receipts().await.map(|_| ()),
        ] {
            let error = refused.expect_err(name);
            let is_corrupt = matches!(
                error,
                PaykitError::Client(AppError::Store(StoreError::Corrupt))
            );
            assert_eq!(is_corrupt, corrupt, "{name}: {error:?}");
            assert!(
                corrupt || matches!(error, PaykitError::Lib(_)),
                "{name}: {error:?}"
            );
        }
        assert!(!credited(&shop).await.contains(&second), "{name}");
        assert!(
            shop.verify_payment(&other).await.unwrap().is_some(),
            "{name}"
        );
        let mended = swap(&key, at, good.clone());
        shop.app_mut()
            .protocol_commit("paykit", &mended)
            .await
            .unwrap();
    }
    refused_as_credited_elsewhere(&mut shop, &second).await;
    assert!(shop.confirm_payment(&other).await.unwrap().is_some());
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
