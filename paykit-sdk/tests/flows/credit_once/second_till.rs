//! A shop's second till, whose payment method can't tell of a payment that another of the
//! shop's apps credited, answers a confirmation of it with the receipt that stands (Paykit
//! spec 6, "Verified receipts"; 8.1 step 4).

use paykit_sdk::rail::FAKE_ENDPOINT_IDENTIFIERS;
use paykit_sdk::PaykitConfig;

use super::*;
use crate::divergent::set_divergent;

/// What was paid.
#[derive(Clone, Copy, Debug)]
enum Sale {
    Request,
    Period,
    WithoutRequest,
}

const SALES: [Sale; 3] = [Sale::Request, Sale::Period, Sale::WithoutRequest];

/// Why the till's method can't tell of a payment.
#[derive(Clone, Copy, Debug)]
enum CantTell {
    /// It can't say now which settlement a proof names.
    SettlementNow,
    /// It doesn't confirm the payment, as one it never saw.
    Payment,
    /// It doesn't know the unit of the endpoint paid.
    Unit,
}

/// From now on the payment method can't tell of any payment made, as `why` says.
fn cant_tell(w: &World, why: CantTell) {
    match why {
        CantTell::SettlementNow => w.rail.settlement_not_now(true),
        CantTell::Payment => {
            for attempt in w.rail.all_pay_calls().keys() {
                w.rail
                    .confirm_payment(attempt, None, btc("2"), serde_json::Map::new());
            }
        }
        CantTell::Unit => {
            for on in FAKE_ENDPOINT_IDENTIFIERS {
                w.rail.set_fraction_digits(endpoint(on), None);
            }
        }
    }
}

/// Alice's `wallet` pays bob's `shop` for `sale` in [`SETTLEMENT`], and the shop takes the
/// proof. Returns the shop's record of it.
async fn sold(w: &World, shop: &mut Paykit, wallet: &mut Paykit, sale: Sale) -> [u8; 32] {
    match sale {
        Sale::Request => paid_request(w, shop, wallet, SECOND_ON, SETTLEMENT).await.1,
        Sale::Period => paid_period(w, shop, wallet, SETTLEMENT).await,
        Sale::WithoutRequest => {
            w.rail.next(Behaviour::InSettlement(SETTLEMENT));
            paid(w, wallet, shop).await;
            for _ in 0..2 {
                shop.receive(None).await.unwrap();
            }
            shop.payee_activity().await.unwrap()[0].record
        }
    }
}

/// `till` answers a confirmation of the payment in `record` with `receipt`, whatever the user
/// confirmed: it writes nothing, sends the payer nothing and tells its host nothing.
async fn answers(w: &World, till: &mut Paykit, record: &[u8; 32], receipt: Option<&str>) {
    let writes = w.record_writes(&w.bob, record);
    let sent = w.alice.dispatch().entries_from(&w.bob_id());
    for details in [ReceiptDetails::new(), all_confirmed()] {
        let answer = till.confirm_payment_with(record, details).await.unwrap();
        assert_eq!(answer.as_deref(), receipt);
    }
    assert_eq!(w.record_writes(&w.bob, record), writes);
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), sent);
    assert!(till.notices().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_credit_once_second_till_answers_with_the_receipt_that_stands() {
    // The shop credited the payment, and the till holds the record with its receipt. The
    // till's own method can't tell of the payment: the till says it is credited all the same,
    // by the shop's receipt, as its list of sales does.
    for sale in SALES {
        for why in [CantTell::SettlementNow, CantTell::Payment, CantTell::Unit] {
            let w = World::new();
            let mut wallet = w.wallet("wallet").await;
            let mut shop = w.shop().await;
            let mut till = w.join(&w.bob, "till", selling()).await;
            let record = sold(&w, &mut shop, &mut wallet, sale).await;
            let receipt = shop.confirm_payment(&record).await.unwrap().unwrap();
            till.receive(None).await.unwrap();
            assert_eq!(credited(&till).await, vec![record], "{sale:?}");
            cant_tell(&w, why);
            let answer = till.confirm_payment(&record).await.unwrap();
            assert_eq!(
                answer.as_deref(),
                Some(receipt.as_str()),
                "{sale:?} {why:?}"
            );
            answers(&w, &mut till, &record, Some(&receipt)).await;
        }
    }
}

#[tokio::test]
async fn test_credit_once_second_till_credits_nothing_without_a_receipt() {
    // No own app credited the payment yet. A till whose method can't tell of it credits
    // nothing, whatever the user confirms, until its method can.
    for sale in SALES {
        for why in [CantTell::SettlementNow, CantTell::Payment] {
            let w = World::new();
            let mut wallet = w.wallet("wallet").await;
            let mut shop = w.shop().await;
            let mut till = w.join(&w.bob, "till", selling()).await;
            let record = sold(&w, &mut shop, &mut wallet, sale).await;
            till.receive(None).await.unwrap();
            cant_tell(&w, why);
            answers(&w, &mut till, &record, None).await;
            assert!(credited(&till).await.is_empty(), "{sale:?} {why:?}");
            if matches!(why, CantTell::SettlementNow) {
                w.rail.settlement_not_now(false);
                assert!(till.confirm_payment(&record).await.unwrap().is_some());
                assert_eq!(credited(&till).await, vec![record], "{sale:?}");
            }
        }
    }
}

#[tokio::test]
async fn test_credit_once_second_till_tells_no_receipt_of_a_divergent_record() {
    // The till sees the credited record divergent, and its user hasn't confirmed it: the
    // receipt it holds isn't told as the credit while the till's method can't tell of the
    // payment (Paykit spec 6, "Divergent records").
    for sale in SALES {
        let w = World::new();
        let base = store();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let mut till = w
            .join_with(
                &w.bob,
                "till",
                selling(),
                PaykitConfig::default(),
                Arc::clone(&base),
            )
            .await;
        let record = sold(&w, &mut shop, &mut wallet, sale).await;
        assert!(shop.confirm_payment(&record).await.unwrap().is_some());
        till.receive(None).await.unwrap();
        cant_tell(&w, CantTell::SettlementNow);
        set_divergent(&base, &till, &record, true);
        answers(&w, &mut till, &record, None).await;
    }
}

#[tokio::test]
async fn test_credit_once_second_till_answers_once_a_divergent_record_is_confirmed() {
    // The till's user has seen the divergent record in the list of them and confirmed it, not
    // for a credit, which its own method can't make. The till answers with the receipt that
    // stands, and credits nothing by it. A payment without a request waits until the record
    // isn't divergent any more (Paykit spec 6, "Divergent records").
    for sale in SALES {
        let w = World::new();
        let base = store();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let kept = Arc::clone(&base);
        let mut till = w
            .join_with(&w.bob, "till", selling(), PaykitConfig::default(), kept)
            .await;
        let record = sold(&w, &mut shop, &mut wallet, sale).await;
        let receipt = shop.confirm_payment(&record).await.unwrap().unwrap();
        till.receive(None).await.unwrap();
        cant_tell(&w, CantTell::SettlementNow);
        set_divergent(&base, &till, &record, true);
        answers(&w, &mut till, &record, None).await;
        crate::divergent::confirm(&mut till, &record).await.unwrap();
        let requested = !matches!(sale, Sale::WithoutRequest);
        let standing = requested.then_some(receipt.as_str());
        answers(&w, &mut till, &record, standing).await;
        set_divergent(&base, &till, &record, false);
        answers(&w, &mut till, &record, Some(&receipt)).await;
    }
}

#[tokio::test]
async fn test_credit_once_second_till_tells_no_receipt_of_a_false_settlement() {
    // Another own app recorded the receipt under a settlement the proof isn't of. The till's
    // method names the proof's own and doesn't confirm the payment: the till doesn't tell the
    // receipt as the credit (Paykit wire 5.3, Settlement credited).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (request, record) = paid_request(&w, &mut shop, &mut wallet, SECOND_ON, SETTLEMENT).await;
    let receipt = shop.confirm_payment(&record).await.unwrap().unwrap();
    let mut value = value_of(&shop, &record).await;
    value["settlement_id"] = pubky_dispatch_core::enc::b64(&named(&w, OTHER)).into();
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
    cant_tell(&w, CantTell::Payment);
    answers(&w, &mut till, &record, None).await;
    // While the method can't say which settlement the proof names, nothing shows it false.
    w.rail.settlement_not_now(true);
    answers(&w, &mut till, &record, Some(&receipt)).await;
}
