//! Paying under an Allowance doesn't grow with the payments made under it before: the
//! wallet pays one request after another under the one Allowance it executes, and from the
//! second payment on, each costs the same requests, rounds and own-Dispatch claim reads
//! before money moves. An earlier payment's entry holds its `done` outcome, so the count
//! doesn't depend on its claim, which is read once, on the first read that takes the
//! method's history after the payment went through (a payment, an automatic acceptance or a
//! reconciliation) (Paykit spec 8.3, Outcomes in the ledger; Paykit spec 14). Counted on the
//! scripted backend only, with and without the payee's receipts.

use paykit_lib::allowances::AllowanceTerms;
use paykit_sdk::{AppScopes, PayOutcome, PaykitConfig};
use pubky_dispatch_client::app::UserConfirmed;

use crate::calls::{CallKind, Callee};
use crate::lab::{on_scripted_backend, Lab, Parties};
use crate::report::{rounds, Action};
use crate::scenarios::{invoice, read_all};
use crate::TestResult;

/// Payments made under the one Allowance.
const PAYMENTS: usize = 6;

const PAY: Action = Action {
    name: "pay_under_allowance_repeat",
    what: "the wallet pays one more one-time request under the Allowance it executes",
    window: false,
    store_bytes_vary: true,
};

#[tokio::test]
async fn test_request_counts_allowance_payments_do_not_grow_with_history() -> TestResult {
    on_scripted_backend(with_receipts).await
}

#[tokio::test]
async fn test_request_counts_allowance_payments_without_receipts_do_not_grow() -> TestResult {
    on_scripted_backend(without_receipts).await
}

async fn with_receipts(lab: &Lab) -> TestResult {
    repeat(lab, true).await
}

async fn without_receipts(lab: &Lab) -> TestResult {
    repeat(lab, false).await
}

/// What one payment cost before the rail was asked to pay.
#[derive(Debug)]
struct Before {
    requests: usize,
    rounds: u64,
    /// The own-Dispatch claim reads among `requests`.
    claim_reads: usize,
}

async fn repeat(lab: &Lab, receipts: bool) -> TestResult {
    let parties = Parties {
        admit: true,
        wallet: AppScopes::new()
            .pay()
            .allowance_execute()
            .manage_contacts()
            .build()?,
        shop: AppScopes::new()
            .request()
            .allowance()
            .manage_contacts()
            .build()?,
        shop_config: PaykitConfig::default(),
    };
    let mut checkout = Box::pin(lab.checkout_with(parties)).await?;
    let (wallet, shop) = (&mut checkout.wallet, &mut checkout.shop);
    lab.fake_rail.set_history_payer(wallet.identity());
    let proposed = Box::pin(wallet.propose_executable_allowance(
        shop.identity(),
        AllowanceTerms::from_json(&serde_json::json!({
            "asset": "btc", "lifetime_amount_limit": "1",
            "per_payment_amount": { "minimum": "0.0001", "maximum": "0.0005" },
            "period_limits": [], "active_from": null, "expires_at": null,
            "allowed_payment_endpoint_identifiers": null
        }))?,
        UserConfirmed::new(),
    ))
    .await?;
    Box::pin(read_all(shop)).await?;
    let offer = Box::pin(shop.allowances())
        .await?
        .into_iter()
        .find(|view| view.allowance_id == proposed.allowance_id)
        .ok_or("the Allowance proposal never reached the shop")?;
    Box::pin(shop.accept_allowance(&offer.record)).await?;
    Box::pin(read_all(wallet)).await?;
    let key = proposed.record;
    Box::pin(wallet.resume_allowance_executor(&key)).await?;

    let mut seen = Vec::new();
    for payment in 0..PAYMENTS {
        let reference = format!("auto-{payment}");
        let draft = invoice("0.0003", &reference, &format!("lnbc-{reference}"))?
            .with_proposal_expires_at_ms(lab.world.now_ms() + 7 * 86_400_000);
        let sent = Box::pin(shop.send_request(wallet.identity(), draft)).await?;
        let request = sent.request.ok_or("the request was not recorded")?;
        Box::pin(wallet.receive(None)).await?;
        let (outcome, span, calls) = Box::pin(lab.measure_unfiled(&PAY, async {
            Ok(Box::pin(wallet.pay_under_allowance(&request, &key))
                .await
                .outcome?)
        }))
        .await?;
        assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
        let money = calls
            .iter()
            .find(|call| matches!(call.kind, CallKind::Rail { method: "pay", .. }))
            .ok_or("the rail was never asked to pay")?
            .at;
        let before: Vec<_> = calls
            .iter()
            .filter(|call| call.at.seq < money.seq)
            .filter_map(|call| match &call.kind {
                CallKind::Net(net) => Some(net),
                _ => None,
            })
            .collect();
        let claim_reads = before
            .iter()
            .filter(|net| {
                net.callee == Callee::OwnDispatch
                    && net.method == "GET"
                    && net.path.contains("/claims/")
            })
            .count();
        let measured = Before {
            requests: before.len(),
            rounds: rounds(money.ms.saturating_sub(span.start.ms)),
            claim_reads,
        };
        println!("payment {}: {measured:?}", payment + 1);
        seen.push(measured);
        Box::pin(read_all(shop)).await?;
        if !receipts {
            Box::pin(read_all(wallet)).await?;
            continue;
        }
        // The shop has taken the proof; it verifies and confirms it; the wallet reads the
        // receipt.
        let sale = Box::pin(shop.payee_activity())
            .await?
            .into_iter()
            .find(|sale| sale.request_hash == Some(request.request_hash))
            .ok_or("the shop has no record of the payment")?;
        assert!(Box::pin(shop.verify_payment(&sale.record)).await?.is_some());
        Box::pin(shop.confirm_payment(&sale.record))
            .await?
            .ok_or("the shop could not confirm the payment")?;
        Box::pin(read_all(wallet)).await?;
    }
    let second = &seen[1];
    for (index, later) in seen.iter().enumerate().skip(2) {
        assert_eq!(
            (later.requests, later.rounds, later.claim_reads),
            (second.requests, second.rounds, second.claim_reads),
            "payment {} before money: {later:?}, payment 2: {second:?}",
            index + 1
        );
    }
    Ok(())
}
