//! A credit looks its settlement up among the receipts the app kept of its sales, and judges
//! only the records in doubt (`paykit-sdk/src/deletions/lookup.rs`, `waiting.rs`), so it reads
//! none of the earlier sales (Paykit spec 6, "Verified receipts"; 8.1 step 4).

use std::sync::atomic::AtomicU64;

use pubky_dispatch_client::app::{AppError, LocalWrite};
use pubky_dispatch_client::error::StoreError;
use pubky_dispatch_client::store::{
    client_namespace, AcquireOutcome, CommitOutcome, KeyValue, MemoryStore, StateStore, StoreOwner,
    WriteBatch,
};
use pubky_dispatch_core::enc::b64;

use super::*;
use crate::divergent::{
    confirm_refused, edit_held, kept_at_the_shop, set_divergent, shop_on, shown_for_a_credit,
};
use crate::periods::{
    january, payee_period_at, payee_request_at, signed_period_payment, subscribed, writes_value,
};
use crate::provider_loss::receipt_recovered_without_a_proof;

/// A third settlement.
const THIRD: [u8; 32] = [0x53; 32];
/// A fourth settlement.
const FOURTH: [u8; 32] = [0x54; 32];

/// Paykit's rows of `shop` under `prefix`.
async fn rows(shop: &Paykit, prefix: &str) -> Vec<(Vec<u8>, Vec<u8>)> {
    shop.app()
        .protocol_scan("paykit", prefix.as_bytes())
        .await
        .unwrap()
}

/// `shop` loses the row at `key`.
async fn lose(shop: &mut Paykit, key: Vec<u8>) {
    shop.app_mut()
        .protocol_commit("paykit", &[LocalWrite::Delete { key }])
        .await
        .unwrap();
}

/// Take `members` out of the value of `row`, a record held.
fn without(row: &mut serde_json::Value, members: &[&str]) {
    let held = row["content"]["Value"].as_str().unwrap();
    let held = held.strip_prefix(':').unwrap();
    let mut value: serde_json::Value = serde_json::from_str(held).unwrap();
    for member in members {
        assert!(value.as_object_mut().unwrap().remove(*member).is_some());
    }
    row["content"]["Value"] = format!(":{value}").into();
}

/// Bob's app restored from `backup` onto `device`, which has taken in his records.
pub(crate) async fn restored(
    w: &World,
    device: &Arc<dyn StateStore>,
    backup: &paykit_sdk::PaykitBackup,
) -> Paykit {
    let mut app = Paykit::restore(
        w.env(&w.bob, Arc::clone(device)),
        Default::default(),
        backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    app.receive(None).await.unwrap();
    app
}

/// Open `app_id`'s store on `device` again.
async fn reopened(w: &World, device: &Arc<dyn StateStore>, app_id: [u8; 16]) -> Paykit {
    w.load_on_clock(&w.bob, Arc::clone(device), app_id, Arc::clone(&w.clock))
        .await
}

#[tokio::test]
async fn test_credit_once_by_hand_over_a_divergent_bucket_counts_once_the_bucket_reads_again() {
    // The user credits a request while its settlement's bucket is divergent, so no mark goes
    // in. The bucket reads again later and marks nothing: the receipt alone refuses a second
    // request paid in the settlement.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, first) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let (_, second) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let target = bucket_target(&w, &shop, SETTLEMENT);
    inject_raw_value(&w.bob, "shop", &mut shop, &target, &bucket_of(1)).await;
    let bucket = shop.app().record_key(&target).unwrap();
    w.bob
        .dispatch()
        .make_divergent([0x5a; 16], bucket, [1; 32])
        .unwrap();
    let refused = shop.confirm_payment(&first).await.unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::MaybeCredited));
    let credit = shop.confirm_payment_with(&first, all_confirmed()).await;
    assert!(matches!(credit, Ok(Some(_))), "{credit:?}");
    inject_raw_value(&w.bob, "shop", &mut shop, &target, &bucket_of(2)).await;
    shop.receive(None).await.unwrap();
    let held = shop.app().shared_record(&bucket).await.unwrap().unwrap();
    assert!(!held.divergent);
    let credit = shop.confirm_payment_with(&second, all_confirmed()).await;
    assert!(matches!(credit, Ok(None)), "{credit:?}");
    assert!(credited_elsewhere_told(&shop, &second).await);
    assert_eq!(credited(&shop).await, vec![first]);
}

#[tokio::test]
async fn test_credit_once_mark_gone_from_the_bucket_counts_by_the_receipt() {
    // The settlement's mark is gone from the Dispatch before the till ever read it. The till
    // read the credited sale, and refuses a second one by its receipt.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, first) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let (_, second) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    assert!(shop.confirm_payment(&first).await.unwrap().is_some());
    let bucket = shop
        .app()
        .record_key(&bucket_target(&w, &shop, SETTLEMENT))
        .unwrap();
    w.bob.dispatch().drop_record(&bucket).unwrap();
    let mut till = w.join(&w.bob, "till", selling()).await;
    till.receive(None).await.unwrap();
    assert!(till.app().shared_record(&bucket).await.unwrap().is_none());
    refused_as_credited_elsewhere(&mut till, &second).await;
    assert_eq!(credited(&till).await, vec![first]);
}

#[tokio::test]
async fn test_credit_once_two_own_apps_credit_one_settlement_once() {
    // Two apps of the payee hold both sales of one settlement. The shop credits one. The till
    // credits the other nothing: by the settlement's mark, though it hasn't read the credit,
    // or, where the user had it made without a mark, by the receipt it has read.
    for marked in [true, false] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let mut till = w.join(&w.bob, "till", selling()).await;
        let (_, first) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
        let (_, second) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
        till.receive(None).await.unwrap();
        assert!(till.verify_payment(&second).await.unwrap().is_some());
        if marked {
            assert!(shop.confirm_payment(&first).await.unwrap().is_some());
        } else {
            credited_without_a_mark(&w.bob, &mut shop, &first).await;
            till.receive(None).await.unwrap();
        }
        refused_as_credited_elsewhere(&mut till, &second).await;
        refused_as_credited_elsewhere(&mut shop, &second).await;
        till.receive(None).await.unwrap();
        assert_eq!(credited(&till).await, vec![first]);
    }
}

#[tokio::test]
async fn test_credit_once_receipt_in_a_record_with_no_proof_of_its_version_refuses_another() {
    // The shop's write of a receipt never reached the Dispatch it was sent to, which is then
    // lost, and reaches the next one with nothing that proves its version. The till takes it
    // on the next service's word alone and keeps no receipt of it. The record still refuses a
    // second request paid in the settlement, and once it no longer opens the user is asked.
    let w = World::new();
    let mut shop = w.join(&w.alice, "shop", selling()).await;
    let device = store();
    let mut till = w
        .join_with(
            &w.alice,
            "till",
            selling(),
            Default::default(),
            Arc::clone(&device),
        )
        .await;
    let pay = AppScopes::new().pay().build().unwrap();
    let mut wallet = w.join(&w.bob, "wallet", pay).await;
    wallet.app_mut().invite(&w.alice_id()).await.unwrap();
    let (_, first) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let (_, second) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    receipt_recovered_without_a_proof(&w, &mut shop, "shop", &first).await;
    follow_loss(&mut till).await;
    let held = till.app().shared_record(&first).await.unwrap().unwrap();
    assert!(!held.authenticated);
    let value: serde_json::Value = serde_json::from_slice(held.content.value().unwrap()).unwrap();
    assert!(value.get("receipt").is_some(), "{value}");
    assert!(rows(&till, "rc/").await.is_empty());
    refused_as_credited_elsewhere(&mut till, &second).await;
    let ns = client_namespace(&till.app_id());
    let noted = device.scan(&ns, b"rcare/", None, u32::MAX).unwrap();
    edit_held(&device, &till.app_id(), &first, |row| {
        row["content"] = "DoesNotOpen".into();
    });
    assert_eq!(
        device.scan(&ns, b"rcare/", None, u32::MAX).unwrap(),
        noted,
        "the client listed the record already"
    );
    for refused in [
        till.verify_payment(&second).await.map(|_| ()),
        till.confirm_payment(&second).await.map(|_| ()),
    ] {
        let refused = refused.unwrap_err();
        assert_eq!(refused.refusal(), Some(&Refusal::MaybeCredited));
    }
}

#[tokio::test]
async fn test_credit_once_period_receipt_taken_before_its_request_holds_its_settlement_only() {
    // The till takes a Billing Period's receipt before the request it is checked against,
    // which isn't there yet or doesn't read. A second request paid in the settlement is
    // credited nothing, by hand either, until the till takes the request. The receipt then
    // refuses it, or, where it names another end than the request's period, holds nothing.
    // It never holds the credit of another settlement.
    for (there, agrees) in [(false, true), (false, false), (true, true), (true, false)] {
        let case = format!("request there {there}, period agrees {agrees}");
        let w = World::new();
        let mut shop = w.shop().await;
        let mut wallet = w.wallet("wallet").await;
        let (request, sale) = subscribed(&w, &mut shop, &mut wallet).await;
        let mut period = january();
        period.ends_at += u64::from(!agrees);
        w.rail.next(Behaviour::InSettlement(SETTLEMENT));
        let paid = signed_period_payment(&w, &shop, &wallet, &request, period).await;
        let at = payee_period_at(&request, january());
        writes_value(&mut shop, &at, &paid.to_json().unwrap()).await;
        let good = serde_json::to_vec(&value_of(&shop, &sale).await).unwrap();
        let target = payee_request_at(&request);
        if there {
            inject_raw_value(&w.bob, "shop", &mut shop, &target, br#"{"v":2}"#).await;
        } else {
            w.bob.dispatch().drop_record(&sale).unwrap();
        }
        let mut till = w.join(&w.bob, "till", selling()).await;
        let (_, second) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
        let (_, other) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, OTHER).await;
        till.receive(None).await.unwrap();
        assert_eq!(rows(&till, "rc/").await.len(), 1, "{case}");
        assert!(rows(&till, "rq/").await.is_empty(), "{case}");
        assert!(till.verify_payment(&second).await.is_err(), "{case}");
        let by_hand = till.confirm_payment_with(&second, all_confirmed()).await;
        assert!(
            matches!(
                by_hand.as_ref().map_err(PaykitError::refusal),
                Err(Some(Refusal::HeldForUser(
                    paykit_sdk::HeldForUserReason::RecordUnreadable(_)
                )))
            ),
            "{case}: {by_hand:?}"
        );
        // A record that doesn't read may hold any credit, so the user is asked first.
        let credit = if there {
            till.confirm_payment_with(&other, all_confirmed()).await
        } else {
            till.confirm_payment(&other).await
        };
        assert!(matches!(credit, Ok(Some(_))), "{case}: {credit:?}");
        inject_raw_value(&w.bob, "shop", &mut shop, &target, &good).await;
        till.receive(None).await.unwrap();
        assert_eq!(rows(&till, "rq/").await.len(), 1, "{case}");
        if agrees {
            let credit = till.confirm_payment_with(&second, all_confirmed()).await;
            assert!(matches!(credit, Ok(None)), "{case}: {credit:?}");
            assert!(credited_elsewhere_told(&till, &second).await, "{case}");
        } else {
            let credit = till.confirm_payment(&second).await;
            assert!(matches!(credit, Ok(Some(_))), "{case}: {credit:?}");
        }
    }
}

#[tokio::test]
async fn test_credit_once_period_receipt_only_held_waits_for_its_request() {
    // The till reads a Billing Period's receipt in a record whose version nothing proves, so
    // it keeps none of it, and the request it is checked against isn't there. A second request
    // paid in the settlement is credited nothing, by hand either, until the till takes the
    // request. The receipt then refuses it, or, where it names another end than the request's
    // period, holds nothing. It never holds the credit of another settlement.
    for agrees in [true, false] {
        let w = World::new();
        let mut shop = w.shop().await;
        let mut wallet = w.wallet("wallet").await;
        let (request, sale) = subscribed(&w, &mut shop, &mut wallet).await;
        let mut period = january();
        period.ends_at += u64::from(!agrees);
        w.rail.next(Behaviour::InSettlement(SETTLEMENT));
        let paid = signed_period_payment(&w, &shop, &wallet, &request, period).await;
        let at = payee_period_at(&request, january());
        writes_value(&mut shop, &at, &paid.to_json().unwrap()).await;
        let good = serde_json::to_vec(&value_of(&shop, &sale).await).unwrap();
        w.bob.dispatch().drop_record(&sale).unwrap();
        let (scopes, config, device) = (selling(), Default::default(), store());
        let mut till = w
            .join_with(&w.bob, "till", scopes, config, Arc::clone(&device))
            .await;
        let (_, second) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
        let (_, other) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, OTHER).await;
        till.receive(None).await.unwrap();
        let held = till.app().record_key(&at).unwrap();
        edit_held(&device, &till.app_id(), &held, |row| {
            row["authenticated"] = false.into();
        });
        for prefix in ["rc/", "rcs/", "rcr/"] {
            let [(key, _)] = rows(&till, prefix).await.try_into().unwrap();
            lose(&mut till, key).await;
        }
        for refused in [
            till.verify_payment(&second).await.map(|_| ()),
            till.confirm_payment_with(&second, all_confirmed())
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
                "agrees {agrees}: {refused:?}"
            );
        }
        assert!(till.confirm_payment(&other).await.unwrap().is_some());
        let target = payee_request_at(&request);
        inject_raw_value(&w.bob, "shop", &mut shop, &target, &good).await;
        till.receive(None).await.unwrap();
        if agrees {
            refused_as_credited_elsewhere(&mut till, &second).await;
        } else {
            assert!(till.confirm_payment(&second).await.unwrap().is_some());
        }
    }
}

#[tokio::test]
async fn test_credit_once_period_receipt_counts_where_either_record_is_only_held() {
    // The shop keeps nothing of a record whose version nothing proves, but reads it. The
    // receipt of a Billing Period refuses a second request paid in the settlement all the
    // same where that is the request record, or the period record.
    for of_request in [true, false] {
        let w = World::new();
        let base = store();
        let mut shop = shop_on(&w, Arc::clone(&base)).await;
        let mut wallet = w.wallet("wallet").await;
        let period = paid_period(&w, &mut shop, &mut wallet, SETTLEMENT).await;
        let sale = shop.payee_activity().await.unwrap()[0].record;
        credited_without_a_mark(&w.bob, &mut shop, &period).await;
        let (_, second) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
        let (record, kept) = if of_request {
            (sale, &["rq/"][..])
        } else {
            (period, &["rc/", "rcs/", "rcr/"][..])
        };
        edit_held(&base, &shop.app_id(), &record, |row| {
            row["authenticated"] = false.into();
        });
        for prefix in kept {
            let [(key, _)] = rows(&shop, prefix).await.try_into().unwrap();
            lose(&mut shop, key).await;
        }
        refused_as_credited_elsewhere(&mut shop, &second).await;
    }
}

#[tokio::test]
async fn test_credit_once_period_receipt_counts_once_its_request_record_is_lost() {
    // The shop credits a Billing Period with no mark. Its request record then no longer
    // opens, or is gone, from the Dispatch too, and the shop is restored in place from a
    // backup made before the sale. The receipt refuses a second request paid in the
    // settlement all the same.
    let w = World::new();
    let base = store();
    let mut shop = shop_on(&w, Arc::clone(&base)).await;
    let mut wallet = w.wallet("wallet").await;
    let backup = shop.backup().await.unwrap();
    let period = paid_period(&w, &mut shop, &mut wallet, SETTLEMENT).await;
    let sale = shop.payee_activity().await.unwrap()[0].record;
    credited_without_a_mark(&w.bob, &mut shop, &period).await;
    let (_, second) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    edit_held(&base, &shop.app_id(), &sale, |row| {
        row["content"] = "DoesNotOpen".into();
    });
    let credit = shop.confirm_payment_with(&second, all_confirmed()).await;
    assert!(matches!(credit, Ok(None)), "{credit:?}");
    w.bob.dispatch().drop_record(&sale).unwrap();
    drop(shop);
    let mut shop = restored(&w, &base, &backup).await;
    assert!(shop.app().shared_record(&sale).await.unwrap().is_none());
    refused_as_credited_elsewhere(&mut shop, &second).await;
}

#[tokio::test]
async fn test_credit_once_unopened_record_holds_other_credits_until_it_opens() {
    // One sale's record doesn't open, so nobody can tell what it credits: another settlement
    // is credited only once the user says so. The receipt kept of a sale still counts while
    // its record doesn't open. Once both records open again, nothing is asked.
    let w = World::new();
    let base = store();
    let mut shop = shop_on(&w, Arc::clone(&base)).await;
    let mut wallet = w.wallet("wallet").await;
    let (first_request, first) =
        paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let (_, second) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let (closed_request, closed) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, THIRD).await;
    let (_, other) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, OTHER).await;
    let (_, later) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, FOURTH).await;
    credited_without_a_mark(&w.bob, &mut shop, &first).await;
    let mut good = Vec::new();
    for (request, record) in [(closed_request, closed), (first_request, first)] {
        let value = serde_json::to_vec(&value_of(&shop, &record).await).unwrap();
        good.push((activity_target(&request, Collection::PayeeActivity), value));
        edit_held(&base, &shop.app_id(), &record, |row| {
            row["content"] = "DoesNotOpen".into();
        });
        for refused in [
            shop.verify_payment(&other).await.map(|_| ()),
            shop.confirm_payment(&other).await.map(|_| ()),
        ] {
            let refused = refused.unwrap_err();
            assert_eq!(refused.refusal(), Some(&Refusal::MaybeCredited));
        }
    }
    let credit = shop.confirm_payment_with(&second, all_confirmed()).await;
    assert!(matches!(credit, Ok(None)), "{credit:?}");
    assert!(credited_elsewhere_told(&shop, &second).await);
    let credit = shop.confirm_payment_with(&other, all_confirmed()).await;
    assert!(matches!(credit, Ok(Some(_))), "{credit:?}");
    let refused = shop.confirm_payment(&later).await.unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::MaybeCredited));
    for (target, value) in good {
        inject_raw_value(&w.bob, "shop", &mut shop, &target, &value).await;
    }
    shop.receive(None).await.unwrap();
    assert!(shop.confirm_payment(&later).await.unwrap().is_some());
}

#[tokio::test]
async fn test_credit_once_record_that_opens_but_does_not_read_holds_other_credits() {
    // Another own app wrote a value into a sale's record that opens and isn't one of Paykit's.
    // Whether it is credited can't be told, so another settlement waits for the user, also
    // after the shop is opened again and in an app that joins later, until a write that reads.
    let w = World::new();
    let base = store();
    let mut shop = shop_on(&w, Arc::clone(&base)).await;
    let mut wallet = w.wallet("wallet").await;
    let (request, unread) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, THIRD).await;
    let (_, other) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, OTHER).await;
    let good = serde_json::to_vec(&value_of(&shop, &unread).await).unwrap();
    let target = activity_target(&request, Collection::PayeeActivity);
    inject_raw_value(&w.bob, "shop", &mut shop, &target, br#"{"v":2}"#).await;
    shop.receive(None).await.unwrap();
    let app_id = shop.app_id();
    drop(shop);
    let mut shop = reopened(&w, &base, app_id).await;
    let mut till = w.join(&w.bob, "till", selling()).await;
    till.receive(None).await.unwrap();
    for app in [&mut shop, &mut till] {
        let name = Collection::PayeeActivity.name();
        let needing = app.app().records_needing_care(name).await;
        assert!(needing.unwrap().is_empty(), "the client opened the value");
        let refused = app.verify_payment(&other).await.unwrap_err();
        assert_eq!(refused.refusal(), Some(&Refusal::MaybeCredited));
    }
    inject_raw_value(&w.bob, "shop", &mut shop, &target, &good).await;
    for app in [&mut till, &mut shop] {
        app.receive(None).await.unwrap();
        assert!(rows(app, "ur").await.is_empty());
        assert!(app.verify_payment(&other).await.unwrap().is_some());
    }
    assert!(shop.confirm_payment(&other).await.unwrap().is_some());
}

#[tokio::test]
async fn test_credit_once_record_under_another_key_holds_other_credits() {
    record_under_another_key(false).await;
}

#[tokio::test]
async fn test_credit_once_unread_record_stays_listed_under_a_value_of_another_key() {
    record_under_another_key(true).await;
}

/// A value that reads, but stands under a key its content doesn't derive to, is a write no
/// app takes (Paykit wire 5.3): the record there stays in doubt, so another settlement waits
/// for the user (Paykit spec 8.1 step 4). With `unreadable_first` it is written over a value
/// that doesn't read, which stays listed.
async fn record_under_another_key(unreadable_first: bool) {
    let w = World::new();
    let mut shop = shop_on(&w, store()).await;
    let mut wallet = w.wallet("wallet").await;
    let (_, sale) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, THIRD).await;
    let (_, other) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, OTHER).await;
    let misbound = serde_json::to_vec(&value_of(&shop, &sale).await).unwrap();
    let elsewhere = natural_key::request_record(&w.bob_id(), &[0x99; 32]);
    let target = payee_target(Collection::PayeeActivity, &elsewhere);
    if unreadable_first {
        inject_raw_value(&w.bob, "shop", &mut shop, &target, br#"{"v":2}"#).await;
        shop.receive(None).await.unwrap();
    }
    inject_raw_value(&w.bob, "shop", &mut shop, &target, &misbound).await;
    shop.receive(None).await.unwrap();
    for refused in [
        shop.verify_payment(&other).await.map(|_| ()),
        shop.confirm_payment(&other).await.map(|_| ()),
    ] {
        let refused = refused.unwrap_err();
        assert_eq!(refused.refusal(), Some(&Refusal::MaybeCredited));
    }
    let name = Collection::PayeeActivity.name();
    let needing = shop.app().records_needing_care(name).await.unwrap();
    assert_eq!(needing.len(), 1);
    assert_eq!(
        rows(&shop, "ur/").await.len(),
        usize::from(unreadable_first)
    );
}

#[tokio::test]
async fn test_credit_once_record_seen_divergent_holds_the_next_credit_of_its_payer() {
    // Another sale of the payer is seen divergent: the next credit of the payer waits for the
    // user, and that of another payer doesn't (Paykit spec 6, "Divergent records").
    let w = World::new();
    let base = store();
    let mut shop = shop_on(&w, Arc::clone(&base)).await;
    let mut wallet = w.wallet("wallet").await;
    let mut carol = carols_wallet(&w).await;
    let (_, first) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let (_, second) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, OTHER).await;
    let (_, carols) = paid_request(&w, &mut shop, &mut carol, SECOND_ON, THIRD).await;
    set_divergent(&base, &shop, &first, true);
    assert!(shop.confirm_payment(&carols).await.unwrap().is_some());
    let refused = shop.confirm_payment(&second).await.unwrap_err();
    assert!(shown_for_a_credit(&refused));
    confirm_refused(&mut shop, &refused).await;
    assert!(shop.confirm_payment(&second).await.unwrap().is_some());
}

#[tokio::test]
async fn test_credit_once_labelled_sales_are_in_no_doubt_at_the_plain_app() {
    // The identity's plain app reads the sales of a labelled shop under a key of its own
    // (Paykit spec 3.1), so none of them is in doubt there, and they hold none of its
    // credits. The labelled shop is shown none of the plain app's.
    let w = World::new();
    let mut till = w.shop().await;
    let mut shop = w.labelled_shop("shop1", "shop1").await;
    let mut wallet = w.wallet("wallet").await;
    let (_, first) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let (_, open) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, OTHER).await;
    assert!(shop.confirm_payment(&first).await.unwrap().is_some());
    let (_, plain) = paid_request(&w, &mut till, &mut wallet, SECOND_ON, THIRD).await;
    shop.receive(None).await.unwrap();
    let name = Collection::PayeeActivity.name();
    for (app, mut held) in [
        (&till, vec![first, open, plain]),
        (&shop, vec![first, open]),
    ] {
        let in_doubt = app.app().records_needing_care(name).await.unwrap();
        assert!(in_doubt.is_empty(), "{in_doubt:?}");
        assert!(rows(app, "ur").await.is_empty());
        let sales = app.payee_activity().await.unwrap();
        let mut sales: Vec<_> = sales.iter().map(|sale| sale.record).collect();
        sales.sort_unstable();
        held.sort_unstable();
        assert_eq!(sales, held);
    }
    assert!(till.confirm_payment(&plain).await.unwrap().is_some());
}

#[tokio::test]
async fn test_credit_once_short_list_missing_an_entry_refuses_every_credit() {
    // A list says how many it holds. The till lists a receipt the method named no settlement
    // for, and lost that entry: the store is corrupt, and nothing is credited past it, nor
    // with a number of none, which no list keeps.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, first) = paid_request(&w, &mut shop, &mut wallet, FIRST_ON, SETTLEMENT).await;
    let (_, second) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, OTHER).await;
    credited_without_a_mark(&w.bob, &mut shop, &first).await;
    cant_name_first(&w, true);
    let mut till = w.join(&w.bob, "till", selling()).await;
    till.receive(None).await.unwrap();
    assert!(till.verify_payment(&second).await.unwrap().is_some());
    let [(name, number), (entry, _)] = rows(&till, "rcu").await.try_into().unwrap();
    let mut none: serde_json::Value = serde_json::from_slice(&number).unwrap();
    none["d"] = 0.into();
    lose(&mut till, entry).await;
    for value in [number, serde_json::to_vec(&none).unwrap()] {
        let key = name.clone();
        till.app_mut()
            .protocol_commit("paykit", &[LocalWrite::Put { key, value }])
            .await
            .unwrap();
        let refused = till.verify_payment(&second).await;
        assert!(
            matches!(
                refused,
                Err(PaykitError::Client(AppError::Store(StoreError::Corrupt)))
            ),
            "{refused:?}"
        );
    }
}

#[tokio::test]
async fn test_credit_once_messages_kept_over_a_record_hold_the_next_credit_of_its_payer() {
    // The shop kept a payer's messages over a sale seen divergent, and stopped before it
    // marked the sale, which a later write shows whole. The payer's next credit waits until
    // the messages are written.
    let w = World::new();
    let (base, mut shop, mut wallet, _, record) = kept_at_the_shop(&w).await;
    let (_, second) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, OTHER).await;
    set_divergent(&base, &shop, &record, false);
    lose(&mut shop, format!("dv/{}", b64(&record)).into_bytes()).await;
    let refused = shop.confirm_payment(&second).await.unwrap_err();
    assert!(shown_for_a_credit(&refused), "{refused:?}");
    shop.receive(None).await.unwrap();
    assert!(shop.confirm_payment(&second).await.unwrap().is_some());
}

#[tokio::test]
async fn test_credit_once_receipt_named_late_is_found_and_asked_about_no_more() {
    // The till's method couldn't name the settlement of a receipt when the till took it, and
    // its record names none either, which alone holds no other credit. The till asks again at
    // each check. Once the method names it, the receipt refuses a second request paid in the
    // settlement, also while the method can't say again.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (request, first) = paid_request(&w, &mut shop, &mut wallet, FIRST_ON, SETTLEMENT).await;
    credited_without_a_mark(&w.bob, &mut shop, &first).await;
    let (_, second) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let mut value = value_of(&shop, &first).await;
    value["settlement_id"] = serde_json::Value::Null;
    inject_raw_value(
        &w.bob,
        "shop",
        &mut shop,
        &activity_target(&request, Collection::PayeeActivity),
        &serde_json::to_vec(&value).unwrap(),
    )
    .await;
    cant_name_first(&w, true);
    let mut till = w.join(&w.bob, "till", selling()).await;
    till.receive(None).await.unwrap();
    // The number of the receipts to ask about, and the one.
    assert_eq!(rows(&till, "rcu").await.len(), 2);
    assert!(till.verify_payment(&second).await.unwrap().is_some());
    assert_eq!(rows(&till, "rcu").await.len(), 2);
    cant_name_first(&w, false);
    refused_as_credited_elsewhere(&mut till, &second).await;
    assert!(rows(&till, "rcu").await.is_empty());
    cant_name_first(&w, true);
    refused_as_credited_elsewhere(&mut till, &second).await;
}

#[tokio::test]
async fn test_credit_once_settlement_once_named_stays_with_the_receipt() {
    // The till's method names the settlement of a receipt, whose record names none, at one
    // check only. It names none before and after, or can't say. The till still refuses a
    // second request paid in the settlement once it takes the record again, and once it is
    // restored, whichever of the two copies has the answer.
    for none in [false, true] {
        let w = World::new();
        let silent = |on: bool| {
            if none {
                w.rail.names_no_settlement_on(FIRST_ON, on);
            } else {
                cant_name_first(&w, on);
            }
        };
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (request, first) = paid_request(&w, &mut shop, &mut wallet, FIRST_ON, SETTLEMENT).await;
        credited_without_a_mark(&w.bob, &mut shop, &first).await;
        let (_, second) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
        let mut value = value_of(&shop, &first).await;
        value["settlement_id"] = serde_json::Value::Null;
        let value = serde_json::to_vec(&value).unwrap();
        let target = activity_target(&request, Collection::PayeeActivity);
        inject_raw_value(&w.bob, "shop", &mut shop, &target, &value).await;
        silent(true);
        let (scopes, config, device) = (selling(), Default::default(), store());
        let mut till = w
            .join_with(&w.bob, "till", scopes, config, Arc::clone(&device))
            .await;
        till.receive(None).await.unwrap();
        assert!(till.verify_payment(&second).await.unwrap().is_some());
        let unnamed = till.backup().await.unwrap();
        silent(false);
        refused_as_credited_elsewhere(&mut till, &second).await;
        let known = till.backup().await.unwrap();
        silent(true);
        inject_raw_value(&w.bob, "shop", &mut shop, &target, &value).await;
        till.receive(None).await.unwrap();
        assert!(rows(&till, "rcu").await.is_empty());
        refused_as_credited_elsewhere(&mut till, &second).await;
        drop(till);
        let mut till = restored(&w, &device, &unnamed).await;
        assert!(rows(&till, "rcu").await.is_empty());
        refused_as_credited_elsewhere(&mut till, &second).await;
        drop(till);
        let device = store();
        let mut till = restored(&w, &device, &unnamed).await;
        assert!(till.verify_payment(&second).await.unwrap().is_some());
        drop(till);
        let mut till = restored(&w, &device, &known).await;
        assert!(rows(&till, "rcu").await.is_empty());
        refused_as_credited_elsewhere(&mut till, &second).await;
        // No listing shows the record again: the restore says whether the method is to be asked.
        drop(till);
        w.bob.dispatch().drop_record(&first).unwrap();
        let mut till = restored(&w, &device, &unnamed).await;
        assert!(rows(&till, "rcu").await.is_empty());
        refused_as_credited_elsewhere(&mut till, &second).await;
        drop(till);
        silent(false);
        let mut till = restored(&w, &store(), &unnamed).await;
        refused_as_credited_elsewhere(&mut till, &second).await;
    }
}

#[tokio::test]
async fn test_credit_once_lookup_row_without_its_receipt_refuses_the_credit() {
    // The store lost a receipt that its look-up rows still name. Nothing of its settlement is
    // credited, and nothing in its record either, also once the record shows no receipt.
    let w = World::new();
    let base = store();
    let mut shop = shop_on(&w, Arc::clone(&base)).await;
    let mut wallet = w.wallet("wallet").await;
    let (_, first) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let (_, second) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let (_, other) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, OTHER).await;
    credited_without_a_mark(&w.bob, &mut shop, &first).await;
    for prefix in ["rcs/", "rcr/"] {
        assert_eq!(rows(&shop, prefix).await.len(), 1, "{prefix}");
    }
    let [(receipt, _)] = rows(&shop, "rc/").await.try_into().unwrap();
    lose(&mut shop, receipt).await;
    edit_held(&base, &shop.app_id(), &first, |row| {
        without(row, &["receipt", "settlement_id"]);
    });
    for refused in [
        shop.verify_payment(&second).await.map(|_| ()),
        shop.confirm_payment_with(&second, all_confirmed())
            .await
            .map(|_| ()),
        shop.verify_payment(&first).await.map(|_| ()),
    ] {
        assert!(
            matches!(
                refused,
                Err(PaykitError::Client(AppError::Store(StoreError::Corrupt)))
            ),
            "{refused:?}"
        );
    }
    assert!(shop.confirm_payment(&other).await.unwrap().is_some());
}

#[tokio::test]
async fn test_credit_once_damaged_lookup_row_refuses_the_credit() {
    // A look-up row that isn't of the settlement or the record its key names, that holds a
    // receipt twice, in part or not at all, or that names another record's receipt is a
    // corrupt store: nothing it may hold back is credited.
    let w = World::new();
    let base = store();
    let mut shop = shop_on(&w, Arc::clone(&base)).await;
    let mut wallet = w.wallet("wallet").await;
    let (_, first) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let (_, second) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let (_, other) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, OTHER).await;
    credited_without_a_mark(&w.bob, &mut shop, &first).await;
    let [settlement] = rows(&shop, "rcs/").await.try_into().unwrap();
    let [record] = rows(&shop, "rcr/").await.try_into().unwrap();
    let of_other = format!("rcr/{}", b64(&other)).into_bytes();
    let read = |row: &[u8]| serde_json::from_slice::<serde_json::Value>(row).unwrap();
    let hash = read(&settlement.1)["d"]["receipts"].clone();
    let hash = pubky_dispatch_core::enc::unb64(hash.as_str().unwrap()).unwrap();
    // The row damaged, its key, the members changed, and the sale that then can't be judged.
    let cases = [
        (
            "another settlement",
            &settlement,
            &settlement.0,
            "of",
            named(&w, OTHER),
            second,
        ),
        (
            "a receipt twice",
            &settlement,
            &settlement.0,
            "receipts",
            hash.repeat(2),
            second,
        ),
        (
            "a part",
            &settlement,
            &settlement.0,
            "receipts",
            hash[1..].to_vec(),
            second,
        ),
        (
            "no receipt",
            &settlement,
            &settlement.0,
            "receipts",
            Vec::new(),
            second,
        ),
        (
            "another record's",
            &record,
            &of_other,
            "of",
            other.to_vec(),
            other,
        ),
    ];
    for (name, (_, good), key, member, value, sale) in cases {
        let mut row = read(good);
        row["d"][member] = b64(&value).into();
        let put = |key: &Vec<u8>, value: Vec<u8>| LocalWrite::Put {
            key: key.clone(),
            value,
        };
        let damaged = [put(key, serde_json::to_vec(&row).unwrap())];
        shop.app_mut()
            .protocol_commit("paykit", &damaged)
            .await
            .unwrap();
        let refused = shop.verify_payment(&sale).await;
        assert!(
            matches!(
                refused,
                Err(PaykitError::Client(AppError::Store(StoreError::Corrupt)))
            ),
            "{name}: {refused:?}"
        );
        shop.app_mut()
            .protocol_commit("paykit", &[put(&settlement.0, settlement.1.clone())])
            .await
            .unwrap();
        lose(&mut shop, of_other.clone()).await;
    }
    refused_as_credited_elsewhere(&mut shop, &second).await;
    assert!(shop.confirm_payment(&other).await.unwrap().is_some());
}

#[tokio::test]
async fn test_credit_once_restored_app_finds_the_receipts_kept() {
    // The shop credits a request with no mark. A restore onto another device and one in place
    // find the receipt again, from a backup made after the credit or before it, also while
    // the method can't name its proof.
    for (after, in_place) in [(true, false), (true, true), (false, false), (false, true)] {
        let w = World::new();
        let base = store();
        let mut shop = shop_on(&w, Arc::clone(&base)).await;
        let mut wallet = w.wallet("wallet").await;
        let (_, first) = paid_request(&w, &mut shop, &mut wallet, FIRST_ON, SETTLEMENT).await;
        let (_, second) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
        let before = shop.backup().await.unwrap();
        credited_without_a_mark(&w.bob, &mut shop, &first).await;
        let backup = if after {
            shop.backup().await.unwrap()
        } else {
            before
        };
        drop(shop);
        cant_name_first(&w, true);
        let device = if in_place { base } else { store() };
        let mut shop = Paykit::restore(
            w.env(&w.bob, device),
            Default::default(),
            &backup,
            w.rail.clone(),
            w.timer(),
        )
        .await
        .unwrap();
        let case = format!("after {after}, in place {in_place}");
        if after || in_place {
            for prefix in ["rc/", "rcs/", "rcr/"] {
                assert_eq!(rows(&shop, prefix).await.len(), 1, "{case}: {prefix}");
            }
        }
        shop.receive(None).await.unwrap();
        for prefix in ["rc/", "rcs/", "rcr/"] {
            assert_eq!(rows(&shop, prefix).await.len(), 1, "{case}: {prefix}");
        }
        let credit = shop.confirm_payment_with(&second, all_confirmed()).await;
        assert!(matches!(credit, Ok(None)), "{case}: {credit:?}");
        assert!(credited_elsewhere_told(&shop, &second).await, "{case}");
        assert_eq!(credited(&shop).await, vec![first], "{case}");
    }
}

/// Another own app of bob's wrote the credited record of a payment without a request a second time,
/// under [`OTHER`], a settlement its proof isn't of. The till has read both.
pub(crate) struct TwoRecords {
    pub(crate) w: World,
    pub(crate) wallet: Paykit,
    pub(crate) shop: Paykit,
    pub(crate) till: Paykit,
    /// The till's store.
    pub(crate) device: Arc<dyn StateStore>,
    /// The till's backup of before it read either.
    pub(crate) early: paykit_sdk::PaykitBackup,
    pub(crate) genuine: [u8; 32],
    pub(crate) copied: [u8; 32],
}

pub(crate) async fn receipt_in_two_records() -> TwoRecords {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.rail.next(Behaviour::InSettlement(SETTLEMENT));
    paid(&w, &mut wallet, &mut shop).await;
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    let genuine = shop.payee_activity().await.unwrap()[0].record;
    assert!(shop.confirm_payment(&genuine).await.unwrap().is_some());
    let (scopes, config, device) = (selling(), Default::default(), store());
    let mut till = w
        .join_with(&w.bob, "till", scopes, config, Arc::clone(&device))
        .await;
    let early = till.backup().await.unwrap();
    till.receive(None).await.unwrap();
    let false_id = named(&w, OTHER);
    let mut value = value_of(&shop, &genuine).await;
    value["settlement_id"] = b64(&false_id).into();
    let target = payee_target(
        Collection::PayeeActivity,
        &natural_key::payee_payment_record(&endpoint(FIRST_ON), &false_id),
    );
    let value = serde_json::to_vec(&value).unwrap();
    inject_raw_value(&w.bob, "shop", &mut shop, &target, &value).await;
    let copied = shop.app().record_key(&target).unwrap();
    till.receive(None).await.unwrap();
    TwoRecords {
        w,
        wallet,
        shop,
        till,
        device,
        early,
        genuine,
        copied,
    }
}

#[tokio::test]
async fn test_credit_once_receipt_in_two_records_is_found_at_the_one_kept() {
    // The till, restored in place, keeps the signed receipt once, at the record it took first, and
    // finds it there and by both settlements. The other record, once it shows no receipt, is
    // credited nothing.
    let TwoRecords {
        w,
        mut till,
        device,
        genuine,
        copied,
        ..
    } = receipt_in_two_records().await;
    let found_by = |of: Vec<(Vec<u8>, Vec<u8>)>| of.into_iter().map(|(key, _)| key);
    let before: Vec<_> = found_by(rows(&till, "rcr/").await).collect();
    assert_eq!(before, [format!("rcr/{}", b64(&genuine)).into_bytes()]);
    let backup = till.backup().await.unwrap();
    drop(till);
    let mut till = restored(&w, &device, &backup).await;
    let after: Vec<_> = found_by(rows(&till, "rcr/").await).collect();
    assert_eq!(after, before);
    assert_eq!(rows(&till, "rc/").await.len(), 1);
    assert_eq!(rows(&till, "rcs/").await.len(), 2);
    edit_held(&device, &till.app_id(), &copied, |row| {
        without(row, &["receipt"]);
    });
    let credit = till.verify_payment(&copied).await;
    assert!(matches!(credit, Ok(None)), "{credit:?}");
}

#[tokio::test]
async fn test_credit_once_restore_finds_a_receipt_by_what_its_kept_copy_names() {
    // The backup's copy of a receipt names another settlement for its proof than the copy on
    // the device, which a restore in place keeps. A request paid in the settlement only the
    // backup named is credited, and one paid in the receipt's own is refused.
    let w = World::new();
    let base = store();
    let mut shop = shop_on(&w, Arc::clone(&base)).await;
    let mut wallet = w.wallet("wallet").await;
    let (_, first) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let (_, second) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let (_, other) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, OTHER).await;
    credited_without_a_mark(&w.bob, &mut shop, &first).await;
    let [(key, kept)] = rows(&shop, "rc/").await.try_into().unwrap();
    let mut row: serde_json::Value = serde_json::from_slice(&kept).unwrap();
    assert_eq!(row["d"]["named"], b64(&named(&w, SETTLEMENT)));
    row["d"]["named"] = b64(&named(&w, OTHER)).into();
    let changed = LocalWrite::Put {
        key: key.clone(),
        value: serde_json::to_vec(&row).unwrap(),
    };
    shop.app_mut()
        .protocol_commit("paykit", &[changed])
        .await
        .unwrap();
    let backup = shop.backup().await.unwrap();
    let installed = LocalWrite::Put { key, value: kept };
    shop.app_mut()
        .protocol_commit("paykit", &[installed])
        .await
        .unwrap();
    drop(shop);
    let mut shop = restored(&w, &base, &backup).await;
    assert_eq!(rows(&shop, "rcs/").await.len(), 1);
    refused_as_credited_elsewhere(&mut shop, &second).await;
    assert!(shop.confirm_payment(&other).await.unwrap().is_some());
}

#[tokio::test]
async fn test_credit_once_receipt_kept_counts_after_a_provider_loss() {
    // The marks go with the lost Dispatch. The receipts the shop kept don't: a second request
    // paid in the settlement credited before the loss is refused, whatever the user confirms.
    let w = World::new();
    let mut shop = w.join(&w.alice, "shop", selling()).await;
    let pay = AppScopes::new().pay().build().unwrap();
    let mut wallet = w.join(&w.bob, "wallet", pay).await;
    wallet.app_mut().invite(&w.alice_id()).await.unwrap();
    let (_, first) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let (_, second) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    credited_without_a_mark(&w.alice, &mut shop, &first).await;
    crate::provider_loss::declare_loss(&w);
    follow_loss(&mut shop).await;
    refused_as_credited_elsewhere(&mut shop, &second).await;
}

#[tokio::test]
async fn test_credit_once_renewed_own_certificate_finds_the_receipts_kept() {
    // A credit under a renewed certificate of the shop's own finds what it kept under the
    // one before.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let (_, first) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let (_, second) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let (_, other) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, OTHER).await;
    credited_without_a_mark(&w.bob, &mut shop, &first).await;
    refused_as_credited_elsewhere(&mut shop, &second).await;
    let (old, app_id) = (shop.app().cert().clone(), shop.app_id());
    let renewed = crate::certificate::renew_for(&w, &w.bob, "shop", app_id, &selling(), 1_000);
    crate::certificate::list_for(&w.bob, app_id, &old, &renewed);
    shop.receive(None).await.unwrap();
    assert_eq!(shop.app().cert().hash(), renewed.hash());
    refused_as_credited_elsewhere(&mut shop, &second).await;
    assert!(shop.confirm_payment(&other).await.unwrap().is_some());
}

/// A store that counts what is read of it.
#[derive(Default)]
struct Counted {
    inner: MemoryStore,
    gets: AtomicU64,
    scans: AtomicU64,
    /// The entries the scans gave.
    entries: AtomicU64,
}

/// What was read of a [`Counted`] store: reads by key, searches by prefix, and the entries
/// those gave.
type Read = (u64, u64, u64);

impl Counted {
    /// What was read since the last call.
    fn take(&self) -> Read {
        (
            self.gets.swap(0, Ordering::SeqCst),
            self.scans.swap(0, Ordering::SeqCst),
            self.entries.swap(0, Ordering::SeqCst),
        )
    }
}

impl StateStore for Counted {
    fn get(&self, ns: &str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.inner.get(ns, key)
    }

    fn scan(
        &self,
        ns: &str,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: u32,
    ) -> Result<Vec<KeyValue>, StoreError> {
        let found = self.inner.scan(ns, prefix, after, limit)?;
        self.scans.fetch_add(1, Ordering::SeqCst);
        self.entries
            .fetch_add(found.len().try_into().unwrap(), Ordering::SeqCst);
        Ok(found)
    }

    fn commit(&self, batch: WriteBatch) -> Result<(), StoreError> {
        self.inner.commit(batch)
    }

    fn acquire(&self, ns: &str, owner: StoreOwner) -> Result<AcquireOutcome, StoreError> {
        self.inner.acquire(ns, owner)
    }

    fn commit_if(
        &self,
        ns: &str,
        owner: StoreOwner,
        batch: WriteBatch,
    ) -> Result<CommitOutcome, StoreError> {
        self.inner.commit_if(ns, owner, batch)
    }
}

/// Every row the shop `app_id` keeps on `store` of the credited sale `record` and its receipt,
/// `count` times more, each under keys of its own: what as many more sales leave there.
fn more_sales(store: &dyn StateStore, app_id: [u8; 16], record: &[u8; 32], count: u32) {
    let ns = client_namespace(&app_id);
    let name = b64(record);
    let kept = store.scan(&ns, b"", None, u32::MAX).unwrap();
    let of_the_sale: Vec<(String, &Vec<u8>)> = kept
        .iter()
        .map(|(key, value)| (String::from_utf8(key.clone()).unwrap(), value))
        .filter(|(key, _)| {
            key.ends_with(&name)
                || ["p/paykit/rc/", "p/paykit/rcs/"]
                    .iter()
                    .any(|prefix| key.starts_with(prefix))
        })
        .collect();
    let families: std::collections::BTreeSet<&str> = of_the_sale
        .iter()
        .filter_map(|(key, _)| key.split('/').next())
        .collect();
    for family in ["rec", "recc", "hw", "p"] {
        assert!(families.contains(family), "{families:?}");
    }
    for n in 0..count {
        let mut batch = WriteBatch::new();
        let other = b64(&pubky_dispatch_core::enc::hash(&n.to_be_bytes()));
        for (key, value) in &of_the_sale {
            let (list, _) = key.rsplit_once('/').unwrap();
            batch
                .put(
                    &ns,
                    format!("{list}/{other}").into_bytes(),
                    (*value).clone(),
                )
                .unwrap();
        }
        store.commit(batch).unwrap();
    }
}

/// The marks `count` more credited sales leave on `store`, `shop`'s, each of a settlement of
/// its own, beside the one of [`SETTLEMENT`] there: the mark in its settlement's bucket, and
/// the rows of each bucket. None goes in the bucket of [`OTHER`].
fn more_marks(w: &World, shop: &Paykit, store: &dyn StateStore, count: u32) {
    let ns = client_namespace(&shop.app_id());
    let bucket_of = |settlement| {
        let key = shop.app().record_key(&bucket_target(w, shop, settlement));
        b64(&key.unwrap())
    };
    let (first, next) = (bucket_of(SETTLEMENT), bucket_of(OTHER));
    let kept = store.scan(&ns, b"", None, u32::MAX).unwrap();
    let kept: Vec<(String, Vec<u8>)> = kept
        .into_iter()
        .map(|(key, value)| (String::from_utf8(key).unwrap(), value))
        .collect();
    let marks = format!("p/paykit/sm/{first}/");
    let mut of_mark = kept.iter().filter(|(key, _)| key.starts_with(&marks));
    let (_, mark) = of_mark.next().unwrap();
    let mark: serde_json::Value = serde_json::from_slice(mark).unwrap();
    let seen = pubky_dispatch_core::enc::unb64(mark["d"]["mark"].as_str().unwrap()).unwrap();
    let seen = SettlementMark::from_bytes(&seen.try_into().unwrap());
    let of_bucket: Vec<_> = kept
        .iter()
        .filter_map(|(key, value)| Some((key.strip_suffix(&first)?, value)))
        .collect();
    assert!(of_bucket.iter().any(|(list, _)| *list == "p/paykit/sb/"));
    let mut buckets = std::collections::BTreeSet::from([first.clone()]);
    for n in 0..count {
        let settlement = pubky_dispatch_core::enc::hash(&n.to_be_bytes());
        let tag = settlement_tag(shop.app().naming_key(), &named(w, settlement));
        let bucket = bucket_of(settlement);
        if bucket == next {
            continue;
        }
        let mut batch = WriteBatch::new();
        let mut put = |key: String, value: Vec<u8>| {
            batch.put(&ns, key.into_bytes(), value).unwrap();
        };
        let of_sale = SettlementMark {
            settlement: mark_settlement_tag(&tag),
            ..seen
        }
        .to_bytes();
        let mut row = mark.clone();
        row["d"]["bucket"] = settlement_bucket(&tag).into();
        row["d"]["mark"] = b64(&of_sale).into();
        put(
            format!("p/paykit/sm/{bucket}/{}", b64(&of_sale)),
            serde_json::to_vec(&row).unwrap(),
        );
        if buckets.insert(bucket.clone()) {
            for (list, value) in &of_bucket {
                let mut value = (*value).clone();
                if *list == "p/paykit/sb/" {
                    let mut row: serde_json::Value = serde_json::from_slice(&value).unwrap();
                    row["d"]["number"] = settlement_bucket(&tag).into();
                    value = serde_json::to_vec(&row).unwrap();
                }
                put(format!("{list}{bucket}"), value);
            }
        }
        store.commit(batch).unwrap();
    }
}

#[tokio::test]
async fn test_credit_once_reads_the_same_whatever_the_number_of_sales() {
    // A shop with 1, 50 and 1,000 credited sales reads the same number of store entries to
    // open, for the first check of a payment after that, for another, and for the credit. A
    // check also reads the marks of the payment's own bucket, one for about every 1,024 sales,
    // which the shop has none of here.
    let mut costs: Vec<[Read; 4]> = Vec::new();
    for sales in [1, 50, 1_000] {
        let w = World::new();
        let counted = Arc::new(Counted::default());
        let base = Arc::clone(&counted) as Arc<dyn StateStore>;
        let mut shop = shop_on(&w, Arc::clone(&base)).await;
        let mut wallet = w.wallet("wallet").await;
        let (_, first) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
        assert!(shop.confirm_payment(&first).await.unwrap().is_some());
        let (_, open) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, OTHER).await;
        let app_id = shop.app_id();
        more_marks(&w, &shop, &*base, sales - 1);
        drop(shop);
        more_sales(&*base, app_id, &first, sales - 1);
        counted.take();
        let mut shop = reopened(&w, &base, app_id).await;
        let mut cost = vec![counted.take()];
        for _ in 0..2 {
            assert!(shop.verify_payment(&open).await.unwrap().is_some());
            cost.push(counted.take());
        }
        assert!(shop.confirm_payment(&open).await.unwrap().is_some());
        cost.push(counted.take());
        costs.push(cost.try_into().unwrap());
    }
    assert!(costs.iter().all(|cost| *cost == costs[0]), "{costs:?}");
}
