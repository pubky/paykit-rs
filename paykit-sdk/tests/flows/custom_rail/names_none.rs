//! A credit whose method names no settlement for its proof: the user makes it by hand, and
//! the record says that the method named none (Paykit wire 5.3, Settlement credited).
use super::{joined, LedgerRail};
use crate::common::{draft, request_from, World};
use crate::waiting_proofs::credited_elsewhere_told;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{AppScopes, PayOptions, PayOutcome, Paykit, ReceiptDetails, Refusal};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_client::clock::Clock;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

/// A ledger over the fake payments of `w`, naming its proofs' settlements or none.
fn ledger(w: &World, names: bool) -> Arc<LedgerRail> {
    Arc::new(LedgerRail {
        fake: w.rail.clone(),
        last: Mutex::new(None),
        supplies_id: AtomicBool::new(names),
        lookalike: false,
        outputs: Mutex::new(None),
    })
}

/// The settlement two requests are paid in.
const SETTLEMENT: [u8; 32] = [0x51; 32];

/// `wallet` pays a request of `shop` in `settlement`, and the shop takes the proof. Returns
/// the shop's record.
async fn paid_request(
    w: &World,
    shop: &mut Paykit,
    wallet: &mut Paykit,
    settlement: [u8; 32],
) -> [u8; 32] {
    let request = request_from(shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::InSettlement(settlement));
    let outcome = Box::pin(wallet.pay_request(&request, PayOptions::default()))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    sales
        .iter()
        .find(|s| s.request_hash == Some(request.request_hash))
        .unwrap()
        .record
}

#[tokio::test]
async fn test_custom_rail_credit_naming_no_settlement_refused_by_an_app_that_names_it() {
    // The shop's method names no settlement: its user credits the request by hand, as any
    // such credit, and the record says that none was named. Another own app's method names
    // the settlement of that proof, so a second request paid in it isn't credited there
    // (Paykit spec 6, "Verified receipts").
    let w = World::new();
    let none = ledger(&w, false);
    let names = ledger(&w, true);
    let selling = || AppScopes::new().request().build().unwrap();
    let mut wallet = joined(
        &w,
        &w.alice,
        "wallet",
        AppScopes::new().pay().build().unwrap(),
        &names,
    )
    .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = joined(&w, &w.bob, "shop", selling(), &none).await;
    let first = paid_request(&w, &mut shop, &mut wallet, SETTLEMENT).await;
    assert_eq!(
        shop.confirm_payment(&first).await.unwrap_err().refusal(),
        Some(&Refusal::MaybeCredited)
    );
    let by_hand = || ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
    assert!(shop
        .confirm_payment_with(&first, by_hand())
        .await
        .unwrap()
        .is_some());
    let held = shop.app().shared_record(&first).await.unwrap().unwrap();
    let value: serde_json::Value = serde_json::from_slice(held.content.value().unwrap()).unwrap();
    assert_eq!(value.get("settlement_id"), Some(&serde_json::Value::Null));
    let second = paid_request(&w, &mut shop, &mut wallet, SETTLEMENT).await;
    let mut till = joined(&w, &w.bob, "till", selling(), &names).await;
    till.receive(None).await.unwrap();
    assert_eq!(
        till.confirm_payment_with(&second, by_hand()).await.unwrap(),
        None
    );
    assert!(credited_elsewhere_told(&till, &second).await);
}

#[tokio::test]
async fn test_custom_rail_method_naming_a_credited_settlement_later_refuses_another_credit() {
    // The shop's method names no settlement for the first request's proof, nor does its
    // record: its user credits it by hand, and then another. Once the method names the first
    // one's settlement, a request paid in it is credited nothing: that a method named none
    // isn't remembered (Paykit wire 1.5).
    let w = World::new();
    let method = ledger(&w, false);
    let names = ledger(&w, true);
    let pay = AppScopes::new().pay().build().unwrap();
    let mut wallet = joined(&w, &w.alice, "wallet", pay, &names).await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let selling = AppScopes::new().request().build().unwrap();
    let mut shop = joined(&w, &w.bob, "shop", selling, &method).await;
    let by_hand = || ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
    for settlement in [SETTLEMENT, [0x52; 32]] {
        let record = paid_request(&w, &mut shop, &mut wallet, settlement).await;
        let credit = shop.confirm_payment_with(&record, by_hand()).await;
        assert!(matches!(credit, Ok(Some(_))), "{credit:?}");
    }
    let again = paid_request(&w, &mut shop, &mut wallet, SETTLEMENT).await;
    let waits = shop.confirm_payment(&again).await.unwrap_err();
    assert_eq!(waits.refusal(), Some(&Refusal::MaybeCredited));
    method
        .supplies_id
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let credit = shop.confirm_payment_with(&again, by_hand()).await;
    assert!(matches!(credit, Ok(None)), "{credit:?}");
    assert!(credited_elsewhere_told(&shop, &again).await);
}
