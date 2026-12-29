//! What the views say of automatic payments: the Allowance each was made under and the method's
//! proof of it, from the journal or the stored proof (Paykit wire 4.10), and the amounts its
//! ledger states (Paykit wire 5.5).

use paykit_lib::periods::{AnchoredRule, PeriodRef, Recurrence, Unit};
use paykit_lib::{AttemptId, Collection};
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AllowanceRole, AppScopes, PayOptions, PayOutcome, Paykit, RequestStatus, ShownProof, Stage,
};
use pubky_dispatch_client::app::{OpBatch, RecordTarget};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::WriteBatch;
use pubky_dispatch_core::ops::Condition;
use serde_json::{json, Map, Value};

use super::{
    first_grant, first_grant_in, only_ledger, pays_under, restored_on_a_new_device, terms,
};
use crate::common::{draft, request_from, store};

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

/// A proof of the payment method's that names `tx`.
fn proof(tx: &str) -> Map<String, Value> {
    let proof = json!({ "rail": "fake", "tx": tx, "of": [tx] });
    proof.as_object().unwrap().clone()
}

/// The members of the proof that a view shows.
fn members(shown: &Option<ShownProof>) -> Option<Map<String, Value>> {
    shown.as_ref().map(|proof| proof.members().clone())
}

#[tokio::test]
async fn test_payments_name_the_allowance_each_was_made_under() {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
    world.rail.set_history_payer(payer.identity());
    assert_eq!(totals(&payer, &key).await, Some(("0".into(), "0".into())));

    world.rail.set_next_proof(proof("automatic"));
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
    world.rail.set_next_proof(proof("by hand"));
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
    for (outcome, allowance, proven) in [
        (&paid, Some(key), Some(proof("automatic"))),
        (&by_hand, None, Some(proof("by hand"))),
        (&failed, Some(key), None),
        (&pending, Some(key), None),
    ] {
        let entry = entries
            .iter()
            .find(|entry| entry.attempt_id == outcome.attempt_id())
            .unwrap();
        assert_eq!(entry.allowance, allowance, "{outcome:?}");
        assert_eq!(members(&entry.proof), proven, "{outcome:?}");
    }
    // The payment by hand and the failed one count in neither amount.
    assert_eq!(totals(&payer, &key).await, Some(("2".into(), "5".into())));
}

#[tokio::test]
async fn test_payment_of_an_attempt_is_shown_as_in_the_list() {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
    world.rail.set_history_payer(payer.identity());
    let receipted = Box::pin(pays_under(&world, &mut shop, &mut payer, &key, "2")).await;
    let receipted = receipted.outcome.unwrap().attempt_id();
    Box::pin(shop.receive(None)).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    let mut sales = sales.iter();
    let sale = sales.find(|sale| sale.attempt_id == Some(receipted));
    let receipt = Box::pin(shop.confirm_payment(&sale.unwrap().record)).await;
    assert!(receipt.unwrap().is_some());
    for (value, behaviour) in [("3", Behaviour::Refuse), ("4", Behaviour::Hang)] {
        let request = draft(value, world.clock.now_ms());
        let request = Box::pin(request_from(&mut shop, payer.identity(), request)).await;
        Box::pin(payer.receive(None)).await.unwrap();
        world.rail.next(behaviour);
        let by_hand = Box::pin(payer.pay_request(&request, PayOptions::default())).await;
        by_hand.outcome.unwrap();
    }

    let listed = payer.payments().await.unwrap();
    let mut cases = Vec::new();
    for payment in &listed {
        let found = payer.payment(&payment.attempt_id).await.unwrap();
        assert_eq!(found.as_ref(), Some(payment));
        let (allowance, receipt) = (payment.allowance, payment.receipt.is_some());
        cases.push((allowance, receipt, payment.stage == Stage::Finished));
    }
    cases.sort();
    let expected = [
        (None, false, false),
        (None, false, true),
        (Some(key), true, true),
    ];
    assert_eq!(cases, expected);
    let unknown = AttemptId::generate().unwrap();
    assert_eq!(payer.payment(&unknown).await.unwrap(), None);
}

/// Payments settled since the backup a restore came from: the journal doesn't bring them
/// back, and each request and Billing Period shows its stored proof and the Allowance that names.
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
    world.rail.set_next_proof(proof("period"));
    let of_period = Box::pin(payer.pay_period_under_allowance(&subscription, &period)).await;
    world.rail.set_next_proof(proof("automatic"));
    let of_request = Box::pin(payer.pay_under_allowance(automatic, &key)).await;
    world.rail.set_next_proof(proof("by hand"));
    let of_hand = Box::pin(payer.pay_request(by_hand, PayOptions::default())).await;
    for result in [of_period, of_request, of_hand] {
        assert!(
            matches!(result.outcome, Ok(PayOutcome::Paid { .. })),
            "{result:?}"
        );
    }
    drop(payer);

    let restored = Box::pin(restored_on_a_new_device(&world, &backup)).await;
    assert!(restored.payments().await.unwrap().is_empty());
    for (request, allowance, proven) in [
        (automatic, Some(key), "automatic"),
        (by_hand, None, "by hand"),
    ] {
        let view = restored.request(request).await.unwrap();
        assert_eq!(view.status, RequestStatus::Paid);
        assert_eq!(view.allowance, allowance);
        assert_eq!(members(&view.proof), Some(proof(proven)));
    }
    let view = restored.request(&subscription).await.unwrap();
    assert_eq!((view.allowance, &view.proof), (None, &None));
    let [occurrence] = view.periods.as_slice() else {
        panic!("{view:?}");
    };
    assert!(occurrence.paid);
    assert_eq!(occurrence.allowance, Some(key));
    assert_eq!(members(&occurrence.proof), Some(proof("period")));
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
    let theirs = shop
        .allowances()
        .await
        .unwrap()
        .entries
        .pop()
        .unwrap()
        .record;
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

    // The executor's own write is shown; one that names another acceptance, one no reader
    // reads and one not conditioned on its grant aren't.
    let ledger = only_ledger(&payer).await.0;
    let allowance = allowance_target(&payer, &key).await;
    let target = ledger_target(&payer, &key).await;
    let mut other = ledger.clone();
    other.acceptance = [8; 32];
    let good = ledger.to_json().unwrap();
    let unread = serde_json::to_vec(&json!({ "v": 99 })).unwrap();
    for (value, shown) in [
        (&good, Some(("2".into(), "0".into()))),
        (&other.to_json().unwrap(), None),
        (&unread, None),
    ] {
        Box::pin(writes_under(&mut payer, &allowance, &target, value)).await;
        assert_eq!(held_value(&payer, &target).await, *value);
        assert_eq!(totals(&payer, &key).await, shown);
    }
    Box::pin(crate::periods::writes_value(&mut payer, &target, &good)).await;
    assert_eq!(held_value(&payer, &target).await, good);
    assert_eq!(totals(&payer, &key).await, None);
}

/// The target of the Allowance at `key`, or of its ledger, in `collection`.
async fn target_in(wallet: &Paykit, key: &[u8; 32], collection: Collection) -> RecordTarget {
    let view = wallet.allowance(key).await.unwrap();
    RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(collection.name(), collection.fixed_policy()),
        &paykit_lib::derive::natural_key::allowance(&view.counterparty, &view.allowance_id),
    )
}

pub(super) async fn allowance_target(wallet: &Paykit, key: &[u8; 32]) -> RecordTarget {
    target_in(wallet, key, Collection::Allowances).await
}

pub(super) async fn ledger_target(wallet: &Paykit, key: &[u8; 32]) -> RecordTarget {
    target_in(wallet, key, Collection::AllowanceLedgers).await
}

/// The value `wallet` holds of the record at `target`.
pub(super) async fn held_value(wallet: &Paykit, target: &RecordTarget) -> Vec<u8> {
    let key = wallet.app().record_key(target).unwrap();
    let held = wallet.app().shared_record(&key).await.unwrap().unwrap();
    held.content.value().unwrap().to_vec()
}

/// `app` writes `value` as the ledger at `ledger`, conditioned on the Allowance record at
/// `allowance` as its executor's writes are (Paykit spec 8.3, Who wrote it).
pub(super) async fn writes_under(
    app: &mut Paykit,
    allowance: &RecordTarget,
    ledger: &RecordTarget,
    value: &[u8],
) {
    let client = app.app_mut();
    let current = client.read_record_application(allowance).await.unwrap();
    let granted = Condition::RecordCurrent {
        key: client.record_key(allowance).unwrap(),
        revision: current.unwrap().application,
        deleted: false,
    };
    let write = client.record_op(ledger, Some(value), vec![granted]).await;
    client
        .submit_batch(OpBatch::for_protocol("paykit").entry(write.unwrap()))
        .await
        .unwrap();
}

/// Another own app that isn't the executor writes the ledger, stating less paid: its amounts
/// are shown nowhere (Paykit spec 8.3, Who wrote it).
#[tokio::test]
async fn test_allowance_totals_are_unknown_for_a_ledger_another_app_wrote() {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
    world.rail.set_history_payer(payer.identity());
    let allowance = allowance_target(&payer, &key).await;
    let target = ledger_target(&payer, &key).await;
    let first = held_value(&payer, &target).await;
    let paid = Box::pin(pays_under(&world, &mut shop, &mut payer, &key, "2")).await;
    assert!(paid.outcome.is_ok(), "{paid:?}");
    let mut fewer = only_ledger(&payer).await.0;
    fewer.entries.clear();
    let scopes = AppScopes::new().allowance_execute().build().unwrap();
    let mut phone = Box::pin(world.join(&world.alice, "phone", scopes)).await;
    Box::pin(phone.receive(None)).await.unwrap();
    // The first ledger too, which only the acceptance writes.
    for value in [fewer.to_json().unwrap(), first] {
        Box::pin(writes_under(&mut phone, &allowance, &target, &value)).await;
        Box::pin(payer.receive(None)).await.unwrap();
        for wallet in [&payer, &phone] {
            assert_eq!(held_value(wallet, &target).await, value);
            assert_eq!(totals(wallet, &key).await, None);
        }
    }
}

/// An app's copy of the Allowance record is older than the one the ledger was built on: it
/// can't say who the executor was there, so no amount is shown until the copy catches up.
#[tokio::test]
async fn test_allowance_totals_are_unknown_on_an_older_copy_of_the_allowance() {
    let (world, mut payer, _shop, key) = Box::pin(first_grant()).await;
    let scopes = AppScopes::new().allowance().build().unwrap();
    let mut tablet = Box::pin(world.join(&world.alice, "tablet", scopes)).await;
    Box::pin(tablet.receive(None)).await.unwrap();
    let nothing = Some(("0".to_owned(), "0".to_owned()));
    assert_eq!(totals(&tablet, &key).await, nothing);
    let allowance = allowance_target(&payer, &key).await;
    let target = ledger_target(&payer, &key).await;
    let value = held_value(&payer, &allowance).await;
    Box::pin(crate::periods::writes_value(&mut payer, &allowance, &value)).await;
    let ledger = held_value(&payer, &target).await;
    Box::pin(writes_under(&mut payer, &allowance, &target, &ledger)).await;
    tablet.app_mut().read_record(&target).await.unwrap();
    assert_eq!(totals(&tablet, &key).await, None);
    Box::pin(tablet.receive(None)).await.unwrap();
    assert_eq!(totals(&tablet, &key).await, nothing);
}

/// Every own app that reads the ledger shows its amounts, one that joined after the payments
/// too.
#[tokio::test]
async fn test_allowance_totals_show_in_an_app_that_joined_later() {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
    world.rail.set_history_payer(payer.identity());
    let scopes = || AppScopes::new().allowance().build().unwrap();
    let mut phone = Box::pin(world.join(&world.alice, "phone", scopes())).await;
    Box::pin(phone.receive(None)).await.unwrap();
    assert_eq!(totals(&phone, &key).await, Some(("0".into(), "0".into())));
    let paid = Box::pin(pays_under(&world, &mut shop, &mut payer, &key, "2")).await;
    assert!(paid.outcome.is_ok(), "{paid:?}");
    Box::pin(phone.receive(None)).await.unwrap();
    let mut later = Box::pin(world.join(&world.alice, "tablet", scopes())).await;
    Box::pin(later.receive(None)).await.unwrap();
    for wallet in [&phone, &later] {
        assert_eq!(totals(wallet, &key).await, Some(("2".into(), "0".into())));
    }
}

/// The executor holds an earlier ledger again than the one it last accepted: it shows no
/// amount, never the smaller one (Paykit spec 8.3, Last ledger version).
#[tokio::test]
async fn test_allowance_totals_are_unknown_behind_the_ledger_last_accepted() {
    let storage = store();
    let (world, mut payer, mut shop, key) =
        Box::pin(first_grant_in(storage.clone(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    let ledger = ledger_target(&payer, &key).await;
    let ledger = payer.app().record_key(&ledger).unwrap();
    let ns = pubky_dispatch_client::store::client_namespace(&payer.app_id());
    let at = format!("rec/{}", pubky_dispatch_core::enc::b64(&ledger)).into_bytes();
    let mut kept = Vec::new();
    for value in ["2", "3"] {
        kept.push(storage.get(&ns, &at).unwrap().unwrap());
        let paid = Box::pin(pays_under(&world, &mut shop, &mut payer, &key, value)).await;
        assert!(paid.outcome.is_ok(), "{paid:?}");
    }
    kept.push(storage.get(&ns, &at).unwrap().unwrap());
    for (held, shown) in kept.into_iter().zip([None, None, Some("5")]) {
        let mut batch = WriteBatch::new();
        batch.put(&ns, at.clone(), held).unwrap();
        storage.commit(batch).unwrap();
        let shown = shown.map(|paid: &str| (paid.to_owned(), "0".to_owned()));
        assert_eq!(totals(&payer, &key).await, shown);
    }
}

/// While the Allowance's record or its ledger is seen divergent, and then until the user
/// confirms it, no amount is shown (Paykit spec 6).
#[tokio::test]
async fn test_allowance_totals_are_unknown_while_a_record_is_paused() {
    let storage = store();
    let (world, mut payer, mut shop, key) =
        Box::pin(first_grant_in(storage.clone(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    let paid = Box::pin(pays_under(&world, &mut shop, &mut payer, &key, "2")).await;
    assert!(paid.outcome.is_ok(), "{paid:?}");
    let ledger = ledger_target(&payer, &key).await;
    let ledger = payer.app().record_key(&ledger).unwrap();
    for record in [key, ledger] {
        assert_eq!(totals(&payer, &key).await, Some(("2".into(), "0".into())));
        crate::divergent::set_divergent(&storage, &payer, &record, true);
        assert_eq!(totals(&payer, &key).await, None);
        // A payment tried takes the view, and its pause outlasts it.
        let held = Box::pin(pays_under(&world, &mut shop, &mut payer, &key, "1")).await;
        assert!(held.outcome.is_err(), "{held:?}");
        crate::divergent::set_divergent(&storage, &payer, &record, false);
        assert_eq!(totals(&payer, &key).await, None);
        crate::divergent::confirm(&mut payer, &record)
            .await
            .unwrap();
    }
    assert_eq!(totals(&payer, &key).await, Some(("2".into(), "0".into())));
}
