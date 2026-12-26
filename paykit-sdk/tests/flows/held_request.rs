//! A one-time request paid by hand is judged on its record as the app holds it: the attempt's
//! batch is conditioned on the version judged, and no read of the record follows it (Paykit
//! spec 7.2 step 1; 14, "Payment checks"). What another own app wrote before the attempt stops
//! the payment, and what the copy held can't show pays nothing.

use std::sync::Arc;

use paykit_lib::collections::Collection;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AttemptId, PayOptions, PayOutcome, Paykit, PaykitError, Refusal, RequestRef, RequestStatus,
    Stage,
};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_core::enc::b64;

use crate::common::{draft, request_from, store, World};
use crate::divergent::edit_held;
use crate::period_payments::StageStore;
use crate::provider_loss::activity_target;

/// Alice's wallet on `disk` and her phone, both holding bob's one-time request, and bob's shop.
async fn two_wallets(w: &World, disk: Arc<dyn StateStore>) -> (Paykit, Paykit, Paykit, RequestRef) {
    let mut wallet = w.wallet_on("wallet", disk).await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    (wallet, phone, shop, request)
}

/// `app` pays `request` by hand.
async fn pay(app: &mut Paykit, request: &RequestRef) -> paykit_sdk::Result<PayOutcome> {
    Box::pin(app.pay_request(request, PayOptions::default()))
        .await
        .outcome
}

/// The value of `request`'s record that `app` holds.
async fn held_value(app: &Paykit, request: &RequestRef) -> serde_json::Value {
    let key = record_key(app, request);
    let held = app.app().shared_record(&key).await.unwrap().unwrap();
    serde_json::from_slice(held.content.value().unwrap()).unwrap()
}

/// The key of `request`'s record at alice's apps.
fn record_key(app: &Paykit, request: &RequestRef) -> [u8; 32] {
    app.app()
        .record_key(&activity_target(request, Collection::PayerActivity))
        .unwrap()
}

/// `app` writes `value` to `request`'s record as it is.
async fn put_value(app: &mut Paykit, request: &RequestRef, value: &serde_json::Value) {
    let target = activity_target(request, Collection::PayerActivity);
    app.app_mut()
        .put_record(&target, &serde_json::to_vec(value).unwrap(), Vec::new())
        .await
        .unwrap();
}

/// `app` marks `request`'s record `manual_only`.
async fn mark_manual_only(app: &mut Paykit, request: &RequestRef) {
    let mut value = held_value(app, request).await;
    value["manual_only"] = true.into();
    put_value(app, request, &value).await;
}

/// Run `flow` to its end on a thread of its own, as another process does, inside a store hook.
pub(crate) fn meanwhile(flow: impl std::future::Future<Output = ()> + Send + 'static) {
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(flow)
    })
    .join()
    .unwrap();
}

/// The reads of a record in `log` from line `from` on.
fn record_reads(w: &World, from: usize) -> usize {
    w.router.log()[from..]
        .iter()
        .filter(|line| line.starts_with("GET") && line.contains("/records/"))
        .count()
}

/// Whether `app` has no payment left open: its journal holds only ended ones, and a resume
/// takes up none.
async fn none_open(app: &mut Paykit) -> bool {
    let ended = app
        .payments()
        .await
        .unwrap()
        .iter()
        .all(|payment| matches!(payment.stage, Stage::Finished | Stage::Abandoned));
    ended && app.resume_payments().await.unwrap().is_empty()
}

#[tokio::test]
async fn test_held_request_paid_by_hand_with_no_read_of_its_record() {
    let w = World::new();
    let (mut wallet, _phone, _shop, request) = two_wallets(&w, store()).await;
    let before = w.router.log().len();
    let paid = pay(&mut wallet, &request).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(record_reads(&w, before), 0);
}

#[tokio::test]
async fn test_held_request_another_own_app_ended_before_the_attempt_not_paid() {
    // The phone rejects or cancels the request, and the wallet, which hasn't received that,
    // pays it. The attempt's batch is refused on the record's version; the record read again
    // names what ended the request. Nothing is paid and no attempt stays open. The second try
    // is refused for the same reason, on the copy the first one left. The attempt on a request
    // marked `manual_only` already writes nothing to the record: its condition alone stops it.
    for (ended, marked) in [
        (Refusal::Rejected, false),
        (Refusal::Cancelled, false),
        (Refusal::Rejected, true),
        (Refusal::Cancelled, true),
    ] {
        let w = World::new();
        let (mut wallet, mut phone, _shop, request) = two_wallets(&w, store()).await;
        if marked {
            mark_manual_only(&mut wallet, &request).await;
            phone.receive(None).await.unwrap();
        }
        let status = if ended == Refusal::Rejected {
            phone.reject_request(&request, None).await.unwrap();
            RequestStatus::Rejected
        } else {
            phone.cancel_request(&request, None).await.unwrap();
            RequestStatus::Cancelled
        };
        assert_eq!(
            wallet.request(&request).await.unwrap().status,
            RequestStatus::Open
        );
        for attempt in 0..2 {
            let before = w.router.log().len();
            let refused = pay(&mut wallet, &request).await.unwrap_err();
            assert_eq!(
                refused.refusal(),
                Some(&ended),
                "marked {marked}, try {attempt}"
            );
            assert_eq!(record_reads(&w, before), usize::from(attempt == 0));
            assert_eq!(wallet.request(&request).await.unwrap().status, status);
            assert!(none_open(&mut wallet).await);
        }
        assert!(w.rail.all_pay_calls().is_empty());
    }
}

#[tokio::test]
async fn test_held_request_the_payee_cancelled_before_the_attempt_not_paid() {
    // The phone recorded the payee's cancellation, which the wallet hasn't received.
    let w = World::new();
    let (mut wallet, mut phone, mut shop, request) = two_wallets(&w, store()).await;
    let record = shop.payee_activity().await.unwrap()[0].record;
    shop.cancel_sent_request(&record, None).await.unwrap();
    phone.receive(None).await.unwrap();
    for _ in 0..2 {
        let refused = pay(&mut wallet, &request).await.unwrap_err();
        assert_eq!(refused.refusal(), Some(&Refusal::Cancelled));
        assert!(none_open(&mut wallet).await);
    }
    assert!(w.rail.all_pay_calls().is_empty());
}

#[tokio::test]
async fn test_held_request_marked_manual_only_before_the_attempt_paid_at_the_next_try() {
    // The mark doesn't end the request: the first try is a conflict, and the second, planned
    // on the record as it is now, pays once.
    let w = World::new();
    let (mut wallet, mut phone, _shop, request) = two_wallets(&w, store()).await;
    mark_manual_only(&mut phone, &request).await;
    let refused = pay(&mut wallet, &request).await.unwrap_err();
    assert!(matches!(refused, PaykitError::Conflict(_)), "{refused:?}");
    assert!(w.rail.all_pay_calls().is_empty());
    assert!(none_open(&mut wallet).await);
    assert_eq!(held_value(&wallet, &request).await["manual_only"], true);
    let paid = pay(&mut wallet, &request).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_pay_calls().values().sum::<u64>(), 1);
}

#[tokio::test]
async fn test_held_request_reread_failing_after_a_conflict_leaves_nothing_open() {
    // The read that would name what stopped the payment fails: its error is the call's, never
    // the record taken as unchanged. The next try says what the record holds.
    use pubky_dispatch_client::testing::Fault;
    let w = World::new();
    let (mut wallet, mut phone, _shop, request) = two_wallets(&w, store()).await;
    phone.reject_request(&request, None).await.unwrap();
    w.alice.dispatch().fail_next(Fault::Unreachable {
        path: "/records/".into(),
        after: 0,
    });
    let refused = pay(&mut wallet, &request).await.unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::DispatchUnavailable(_))),
        "{refused:?}"
    );
    assert!(none_open(&mut wallet).await);
    let refused = pay(&mut wallet, &request).await.unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Rejected));
    assert!(w.rail.all_pay_calls().is_empty());
}

#[tokio::test]
async fn test_held_request_own_apps_answer_during_the_attempt_refused_and_the_payment_goes() {
    // Between the attempt and the payment method's call, the phone rejects, cancels and marks
    // the request. A one-time request's answers are conditioned on its claim (Paykit spec
    // 8.1), so the open attempt refuses them; the mark goes, and doesn't stop the payment.
    let w = World::new();
    let disk = Arc::new(StageStore::default());
    let (mut wallet, mut phone, _shop, request) = two_wallets(&w, disk.clone()).await;
    let (answers, answered) = std::sync::mpsc::channel();
    let paid_for = request;
    disk.on_stage("attempted", move || {
        meanwhile(async move {
            phone.receive(None).await.unwrap();
            let rejected = phone.reject_request(&paid_for, None).await.unwrap_err();
            let cancelled = phone.cancel_request(&paid_for, None).await.unwrap_err();
            mark_manual_only(&mut phone, &paid_for).await;
            answers.send([rejected, cancelled]).unwrap();
        });
    });
    let paid = pay(&mut wallet, &request).await.unwrap();
    let PayOutcome::Paid { attempt_id, .. } = paid else {
        panic!("{paid:?}");
    };
    for refused in answered.try_recv().unwrap() {
        assert_eq!(refused.refusal(), Some(&Refusal::PaymentInProgress));
    }
    assert_eq!(w.rail.all_pay_calls(), [(attempt_id, 1)].into());
    wallet.receive(None).await.unwrap();
    let held = wallet.request(&request).await.unwrap();
    assert_eq!(held.status, RequestStatus::Paid);
    assert_eq!(held_value(&wallet, &request).await["manual_only"], true);
}

#[tokio::test]
async fn test_held_request_payees_cancellation_recorded_during_the_attempt_crosses_it() {
    // The phone records the payee's cancellation after the attempt: it crosses the payment,
    // which goes (Paykit spec 8.1, "Messages that cross").
    let w = World::new();
    let disk = Arc::new(StageStore::default());
    let (mut wallet, mut phone, mut shop, request) = two_wallets(&w, disk.clone()).await;
    let record = shop.payee_activity().await.unwrap()[0].record;
    let (recorded, on_phone) = std::sync::mpsc::channel();
    let paid_for = request;
    disk.on_stage("attempted", move || {
        meanwhile(async move {
            shop.cancel_sent_request(&record, None).await.unwrap();
            phone.receive(None).await.unwrap();
            let value = held_value(&phone, &paid_for).await;
            recorded.send(!value["cancellation"].is_null()).unwrap();
        });
    });
    let paid = pay(&mut wallet, &request).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert!(on_phone.try_recv().unwrap());
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Paid
    );
}

/// What the wallet's copy of the request record turns into before the payment method's call.
#[derive(Clone, Copy, Debug)]
enum Turns {
    /// It holds the payee's cancellation, which crosses the attempt.
    PayeeCancelled,
    /// It holds the user's own cancellation.
    OwnCancelled,
    /// Its value doesn't open.
    Unopened,
    /// The Dispatch's current write is a later one, which the app didn't take.
    NotTaken,
    /// The Dispatch was found to hold no record.
    Gone,
}

/// Alice pays bob's request, and the wallet's copy of its record turns into `turns` once the
/// journal write at `stage` is made, as a receive in between would leave it. Returns the
/// outcome and the payment method's calls.
async fn copy_turning(turns: Turns, stage: &'static str) -> (PayOutcome, Vec<AttemptId>) {
    let w = World::new();
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    phone.receive(None).await.unwrap();
    // The phone's cancelled record is kept for the wallet's copy to turn into, and the open
    // one written over it before the wallet joins, which so never sees the cancellation.
    let open = held_value(&phone, &request).await;
    if matches!(turns, Turns::PayeeCancelled) {
        let record = shop.payee_activity().await.unwrap()[0].record;
        shop.cancel_sent_request(&record, None).await.unwrap();
        phone.receive(None).await.unwrap();
    } else {
        phone.cancel_request(&request, None).await.unwrap();
    }
    let cancelled = held_value(&phone, &request).await;
    assert!(open["cancellation"].is_null() && !cancelled["cancellation"].is_null());
    put_value(&mut phone, &request, &open).await;
    let disk = Arc::new(StageStore::default());
    let mut wallet = w.wallet_on("wallet", disk.clone()).await;
    wallet.receive(None).await.unwrap();
    crate::common::finish_listing(&mut wallet).await;
    assert_eq!(held_value(&wallet, &request).await, open);

    let key = record_key(&wallet, &request);
    let app_id = wallet.app_id();
    let kept: Arc<dyn StateStore> = disk.clone();
    disk.on_stage(stage, move || {
        edit_held(&kept, &app_id, &key, |row| match turns {
            Turns::PayeeCancelled | Turns::OwnCancelled => {
                let value = serde_json::to_vec(&cancelled).unwrap();
                row["content"] = serde_json::json!({ "Value": b64(&value) });
            }
            Turns::Unopened => row["content"] = "DoesNotOpen".into(),
            Turns::NotTaken => {
                let mut version = row["version"].clone();
                version[1] = (version[1].as_u64().unwrap() + 1).into();
                let mut applied = row["applied"].clone();
                applied[2] = b64(&[7; 32]).into();
                row["follow"] = serde_json::json!({
                    "version": {
                        "version": version,
                        "authenticated": false,
                        "expected": row["expected"],
                    },
                    "applied": applied,
                    "proof": null,
                    "written_at_ms": null,
                    "deleted": false,
                    "named": false,
                });
            }
            Turns::Gone => row["gone"] = true.into(),
        });
    });
    w.rail.next(Behaviour::Succeed);
    let outcome = pay(&mut wallet, &request).await.unwrap();
    assert!(disk.fired());
    (outcome, w.rail.all_pay_calls().into_keys().collect())
}

#[tokio::test]
async fn test_held_request_copy_that_stops_or_shows_nothing_before_the_call_not_paid() {
    // At the final check and at the last one after `Paying`, a copy that holds the user's own
    // cancellation, or that shows nothing of the request now, holds the payment: the method
    // isn't called (Paykit spec 6, 7.2 step 1, 8.1).
    for stage in ["attempted", "paying"] {
        for turns in [
            Turns::OwnCancelled,
            Turns::Unopened,
            Turns::NotTaken,
            Turns::Gone,
        ] {
            let (outcome, calls) = Box::pin(copy_turning(turns, stage)).await;
            assert!(
                matches!(outcome, PayOutcome::Pending { .. }),
                "{stage}, {turns:?}: {outcome:?}"
            );
            assert!(calls.is_empty(), "{stage}, {turns:?}");
        }
        let (outcome, calls) = Box::pin(copy_turning(Turns::PayeeCancelled, stage)).await;
        assert!(
            matches!(outcome, PayOutcome::Paid { .. }),
            "{stage}: {outcome:?}"
        );
        assert_eq!(calls, [outcome.attempt_id()]);
    }
}

#[tokio::test]
async fn test_held_request_record_found_gone_read_before_an_attempt_over_the_doubt() {
    // The Dispatch lost the record, and the wallet found it gone: its copy's value is no
    // version's now. Nothing is paid on the copy, since a payment may have been moved with the
    // record (Paykit spec 6.1, "A copy over a delete"). Over that doubt the record is read before
    // the attempt, which writes the copy back.
    let w = World::new();
    let disk = store();
    let (mut wallet, _phone, _shop, request) = two_wallets(&w, Arc::clone(&disk)).await;
    let key = record_key(&wallet, &request);
    w.alice.dispatch().drop_record(&key).unwrap();
    edit_held(&disk, &wallet.app_id(), &key, |row| {
        row["gone"] = true.into();
    });
    let before = w.router.log().len();
    let refused = pay(&mut wallet, &request).await;
    let over_the_doubt = crate::not_here::moved_doubt(&refused);
    assert_eq!(record_reads(&w, before), 0);
    assert!(w.rail.all_pay_calls().is_empty());
    assert!(none_open(&mut wallet).await);
    let paid = crate::not_here::pay(&mut wallet, &request, over_the_doubt).await;
    assert!(crate::not_here::is_paid(&paid), "{paid:?}");
    assert_eq!(record_reads(&w, before), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
    assert_eq!(held_value(&wallet, &request).await["manual_only"], true);
}

#[tokio::test]
async fn test_held_request_after_a_provider_loss_read_before_and_after_the_attempt() {
    // A recovery upload can conflict with the record and leave its version as it is (Dispatch
    // spec 12.6), so only a read shows it divergent: once the identity has lost a provider,
    // the record is read before the attempt and once after it, before the payment starts.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    // An earlier request of bob's, which the loss's steps carry to the new service.
    request_from(&mut shop, w.alice_id(), draft("3", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(60_000);
    let next = crate::provider_loss::declare_loss(&w);
    // Past the time a request may have been paid at the lost service.
    let uncertain_until_ms = crate::provider_loss::follow_loss(&mut wallet).await;
    let certain = uncertain_until_ms + crate::common::HOUR_MS;
    w.clock.advance_ms(certain.saturating_sub(w.clock.now_ms()));
    let [paid, divergent] = [
        request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await,
        request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await,
    ];
    wallet.receive(None).await.unwrap();
    let before = w.router.log().len();
    let outcome = pay(&mut wallet, &paid).await.unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(record_reads(&w, before), 2);
    let calls = w.rail.all_pay_calls();
    // The other request's record, marked already so the attempt writes nothing over it, turned
    // divergent since the wallet's last read: the read after the attempt shows it.
    mark_manual_only(&mut wallet, &divergent).await;
    let key = record_key(&wallet, &divergent);
    next.make_divergent(wallet.app_id(), key, [7; 32]).unwrap();
    let held = pay(&mut wallet, &divergent).await;
    assert!(matches!(held, Ok(PayOutcome::Pending { .. })), "{held:?}");
    assert_eq!(w.rail.all_pay_calls(), calls);
}
