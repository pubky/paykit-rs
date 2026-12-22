//! What the views say of automatic payments: the Allowance each was made under, from the
//! journal or the stored proof (Paykit wire 4.10), and the amounts its ledger states (Paykit
//! wire 5.5).

use paykit_lib::periods::{AnchoredRule, PeriodRef, Recurrence, Unit};
use paykit_lib::Collection;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{AllowanceRole, AppScopes, PayOptions, PayOutcome, Paykit, RequestStatus};
use pubky_dispatch_client::app::RecordTarget;
use pubky_dispatch_client::clock::Clock;
use serde_json::json;

use super::{first_grant, only_ledger, pays_under, restored_on_a_new_device, terms};
use crate::common::{draft, request_from};

/// The amounts paid and reserved the Allowance at `key` shows at `wallet`, on its own and in
/// the list.
async fn totals(wallet: &Paykit, key: &[u8; 32]) -> Option<(String, String)> {
    let one = wallet.allowance(key).await.unwrap().totals;
    let listed = wallet.allowances().await.unwrap();
    let listed = listed.into_iter().find(|view| view.record == *key).unwrap();
    assert_eq!(listed.totals, one);
    one.map(|totals| {
        assert_eq!(totals.paid.asset.as_str(), "btc");
        assert_eq!(totals.reserved.asset.as_str(), "btc");
        (
            totals.paid.value.as_str().to_owned(),
            totals.reserved.value.as_str().to_owned(),
        )
    })
}

#[tokio::test]
async fn test_payments_name_the_allowance_each_was_made_under() {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
    world.rail.set_history_payer(payer.identity());
    assert_eq!(totals(&payer, &key).await, Some(("0".into(), "0".into())));

    let paid = Box::pin(pays_under(&world, &mut shop, &mut payer, &key, "2")).await;
    let paid = paid.outcome.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    let request = Box::pin(request_from(
        &mut shop,
        payer.identity(),
        draft("3", world.clock.now_ms()),
    ))
    .await;
    Box::pin(payer.receive(None)).await.unwrap();
    let by_hand = Box::pin(payer.pay_request(&request, PayOptions::default())).await;
    let by_hand = by_hand.outcome.unwrap();
    assert!(matches!(by_hand, PayOutcome::Paid { .. }), "{by_hand:?}");
    world.rail.next(Behaviour::Refuse);
    let failed = Box::pin(pays_under(&world, &mut shop, &mut payer, &key, "4")).await;
    let failed = failed.outcome.unwrap();
    assert!(matches!(failed, PayOutcome::Failed { .. }), "{failed:?}");
    world.rail.next(Behaviour::Hang);
    let pending = Box::pin(pays_under(&world, &mut shop, &mut payer, &key, "5")).await;
    let pending = pending.outcome.unwrap();
    assert!(matches!(pending, PayOutcome::Pending { .. }), "{pending:?}");

    let entries = payer.payments().await.unwrap();
    assert_eq!(entries.len(), 4);
    for (outcome, allowance) in [
        (&paid, Some(key)),
        (&by_hand, None),
        (&failed, Some(key)),
        (&pending, Some(key)),
    ] {
        let entry = entries
            .iter()
            .find(|entry| entry.attempt_id == outcome.attempt_id())
            .unwrap();
        assert_eq!(entry.allowance, allowance, "{outcome:?}");
    }
    // The payment by hand and the failed one count in neither amount.
    assert_eq!(totals(&payer, &key).await, Some(("2".into(), "5".into())));
}

/// Payments settled since the backup a restore came from: the journal doesn't bring them
/// back, and each request and Billing Period shows the Allowance its stored proof names.
#[tokio::test]
async fn test_payments_settled_since_the_backup_show_their_allowance_on_the_request() {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
    world.rail.set_history_payer(payer.identity());
    let start = world.clock.now_ms() / 1_000 * 1_000;
    let schedule = Recurrence::new(
        AnchoredRule::new(start, 1, Unit::Hour).unwrap(),
        start,
        None,
    )
    .unwrap();
    let period = PeriodRef::from(schedule.periods(1).unwrap()[0]);
    let subscription = Box::pin(request_from(
        &mut shop,
        payer.identity(),
        draft("7", start).with_recurrence(schedule),
    ))
    .await;
    Box::pin(payer.receive(None)).await.unwrap();
    Box::pin(payer.accept_subscription_under_allowance(&subscription, &key))
        .await
        .unwrap();
    let mut requests = Vec::new();
    for value in ["2", "3"] {
        requests.push(
            Box::pin(request_from(
                &mut shop,
                payer.identity(),
                draft(value, world.clock.now_ms()),
            ))
            .await,
        );
    }
    Box::pin(payer.receive(None)).await.unwrap();
    let backup = Box::pin(payer.backup()).await.unwrap();

    let [automatic, by_hand] = requests.as_slice() else {
        panic!("two requests");
    };
    let results = [
        Box::pin(payer.pay_period_under_allowance(&subscription, &period)).await,
        Box::pin(payer.pay_under_allowance(automatic, &key)).await,
        Box::pin(payer.pay_request(by_hand, PayOptions::default())).await,
    ];
    for result in results {
        assert!(
            matches!(result.outcome, Ok(PayOutcome::Paid { .. })),
            "{result:?}"
        );
    }
    drop(payer);

    let restored = Box::pin(restored_on_a_new_device(&world, &backup)).await;
    assert!(restored.payments().await.unwrap().is_empty());
    for (request, allowance) in [(automatic, Some(key)), (by_hand, None)] {
        let view = restored.request(request).await.unwrap();
        assert_eq!(view.status, RequestStatus::Paid);
        assert_eq!(view.allowance, allowance);
    }
    let view = restored.request(&subscription).await.unwrap();
    assert_eq!(view.allowance, None);
    let [occurrence] = view.periods.as_slice() else {
        panic!("{view:?}");
    };
    assert!(occurrence.paid);
    assert_eq!(occurrence.allowance, Some(key));
    // The ledger is a shared record, so the amounts are complete too.
    assert_eq!(
        totals(&restored, &key).await,
        Some(("9".into(), "0".into()))
    );
}

/// No amount is shown where the ledger states none this app can take: never a smaller one.
#[tokio::test]
async fn test_allowance_totals_are_unknown_without_a_ledger_that_reads() {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
    world.rail.set_history_payer(payer.identity());
    let paid = Box::pin(pays_under(&world, &mut shop, &mut payer, &key, "2")).await;
    assert!(paid.outcome.is_ok(), "{paid:?}");
    assert_eq!(totals(&payer, &key).await, Some(("2".into(), "0".into())));
    // The seller holds no ledger.
    let theirs = shop.allowances().await.unwrap().pop().unwrap().record;
    assert_eq!(totals(&shop, &theirs).await, None);
    // Nor does a proposal not answered yet.
    let to = payer.identity();
    let proposed = Box::pin(shop.propose_allowance(to, AllowanceRole::Allowee, terms()))
        .await
        .unwrap();
    Box::pin(payer.receive(None)).await.unwrap();
    let pending = payer.allowances().await.unwrap();
    let pending = pending
        .iter()
        .find(|view| view.allowance_id == proposed.allowance_id)
        .unwrap();
    assert_eq!(pending.role, Some(AllowanceRole::Allower));
    assert_eq!(pending.totals, None);

    // One that names another acceptance, then one no reader reads.
    let mut ledger = only_ledger(&payer).await.0;
    ledger.acceptance = [8; 32];
    let id = payer.allowance(&key).await.unwrap().allowance_id;
    let family = Collection::AllowanceLedgers;
    let target = RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(family.name(), family.fixed_policy()),
        &paykit_lib::derive::natural_key::allowance(&shop.identity(), &id),
    );
    let scopes = AppScopes::new().allowance_execute().build().unwrap();
    let mut phone = Box::pin(world.join(&world.alice, "phone", scopes)).await;
    let unread = serde_json::to_vec(&json!({ "v": 99 })).unwrap();
    for value in [ledger.to_json().unwrap(), unread] {
        Box::pin(phone.receive(None)).await.unwrap();
        Box::pin(crate::periods::writes_value(&mut phone, &target, &value)).await;
        Box::pin(payer.receive(None)).await.unwrap();
        let held = payer.app().record_key(&target).unwrap();
        let held = payer.app().shared_record(&held).await.unwrap().unwrap();
        assert_eq!(held.content.value(), Some(value.as_slice()));
        assert_eq!(totals(&payer, &key).await, None);
    }
}
