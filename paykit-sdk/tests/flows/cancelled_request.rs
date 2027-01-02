//! A request its payee cancelled while it still waited to be delivered: it never goes, on any
//! path, and the host is told nothing of its delivery (Paykit spec 8.1, "Cancelled before
//! delivery"). And a subscription whose payer never got the cancellation: it goes again once
//! the payer acts on the subscription (8.1, "Messages that cross").

use std::sync::Arc;

use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::history::MOVED_AFTER_MS;
use paykit_lib::periods::PeriodRef;
use paykit_sdk::{
    MessageDelivery, PayOptions, PayOutcome, PayeeStatus, Paykit, PaykitConfig, Refusal,
    RequestDraft, RequestRef, RequestStatus, SentRequest, KEPT_MESSAGE_MS,
};
use pubky_dispatch_client::app::{AppEvent, UNDELIVERABLE_TRY_SPACING_MS};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_client::testing::{Fault, START_MS};
use pubky_dispatch_core::enc::b64;
use pubky_dispatch_core::http::ErrorCode;
use pubky_dispatch_core::records::AppCert;
use serde_json::{json, Value};

use crate::common::{
    draft, inject_raw_value, refuse_writes, request_from, store, FailingRecordReads, FinishRestore,
    World, ALICE_ORIGIN, HOUR_MS,
};
use crate::message_size::Recording;
use crate::not_here::moved_some;
use crate::outcome_record::NoSeenMarks;
use crate::over_a_delete::moved_away;
use crate::paid_periods::{notes, Side};
use crate::period_payments::{
    by_policy, february, january, march, monthly, period_natural, requested,
};
use crate::periods::{payee_period_at, payee_request_at, period_proof};
use crate::protected_records::inject_proved_delete;
use crate::removed_app::remove;
use crate::stored::kept;
use crate::unrequested::store_bundle_at;

/// Alice's wallet, which hasn't invited bob: her Dispatch admits none of his messages.
pub(crate) async fn uninviting_wallet(w: &World) -> Paykit {
    w.alice.dispatch().keep_passed_entries();
    let scopes = paykit_sdk::AppScopes::new().pay().build().unwrap();
    w.join(&w.alice, "wallet", scopes).await
}

/// Bob's selling app `name` on `store`, holding `paykit_request`.
async fn seller(w: &World, name: &str, store: Arc<dyn StateStore>) -> Paykit {
    let scopes = paykit_sdk::AppScopes::new().request().build().unwrap();
    w.join_with(&w.bob, name, scopes, PaykitConfig::default(), store)
        .await
}

/// `shop`'s request to alice, which waits for her to admit bob.
async fn waiting(w: &World, shop: &mut Paykit, draft: RequestDraft) -> SentRequest {
    let sent = shop.send_request(w.alice_id(), draft).await.unwrap();
    assert!(
        matches!(sent.delivery, MessageDelivery::WaitingForAdmission { .. }),
        "{:?}",
        sent.delivery
    );
    sent
}

/// The payee record of the only request `app` holds, and its status.
async fn only(app: &Paykit) -> ([u8; 32], PayeeStatus) {
    let activity = app.payee_activity().await.unwrap();
    assert_eq!(activity.len(), 1, "{activity:?}");
    (activity[0].record, activity[0].status.clone())
}

/// The kinds of the messages `app` still owes a delivery of.
async fn owed(app: &Paykit) -> Vec<String> {
    app.queued_in_delivery()
        .await
        .unwrap()
        .into_iter()
        .map(|queued| queued.kind)
        .collect()
}

/// Alice invites bob; `shop` then flushes and receives, as a running host does, telling its
/// host nothing of a delivery, and the wallet reads what came.
async fn admitted_late(w: &World, wallet: &mut Paykit, shop: &mut Paykit) {
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    for _ in 0..2 {
        shop.flush().await.unwrap();
        let summary = shop.receive(None).await.unwrap();
        assert!(untold(&summary.report.events), "{:?}", summary.report);
    }
    assert!(owed(shop).await.is_empty(), "{:?}", owed(shop).await);
    let notices = shop.notices().await.unwrap();
    assert!(notices.is_empty(), "{notices:?}");
    let duties = shop.app_mut().unacknowledged_events().await.unwrap();
    assert!(untold(&duties), "{duties:?}");
    wallet.receive(None).await.unwrap();
}

/// How many requests `app` still marks as cancelled in its `store`.
fn marks(store: &Arc<dyn StateStore>, app: &Paykit) -> usize {
    let ns = pubky_dispatch_client::store::client_namespace(&app.app_id());
    store.scan(&ns, b"p/paykit/cr/", None, 10).unwrap().len()
}

/// Whether `events` tell of no message undelivered or possibly delivered.
fn untold(events: &[AppEvent]) -> bool {
    !events.iter().any(|event| {
        matches!(
            event,
            AppEvent::MessageUndelivered { .. } | AppEvent::DeliveryUnknown { .. }
        )
    })
}

#[tokio::test]
async fn test_cancelled_request_waiting_for_admission_sends_nothing_once_admitted() {
    for recurring in [false, true] {
        let w = World::new();
        let mut wallet = uninviting_wallet(&w).await;
        let mut shop = w.shop().await;
        let now = w.clock.now_ms();
        let draft = if recurring {
            crate::periods::monthly(now, None)
        } else {
            draft("1", now)
        };
        let sent = waiting(&w, &mut shop, draft).await;
        let (record, _) = only(&shop).await;
        let cancellation = shop.cancel_sent_request(&record, None).await.unwrap();
        assert_eq!(only(&shop).await.1, PayeeStatus::Cancelled);
        // No try of the request can have reached her Dispatch: neither message is owed.
        assert!(owed(&shop).await.is_empty(), "{:?}", owed(&shop).await);
        let duties = shop.unacknowledged_events().await.unwrap();
        assert!(duties.is_empty(), "{duties:?}");
        for msg_id in [&sent.msg_id, &cancellation] {
            assert_eq!(shop.message_delivery(msg_id).await.unwrap(), None);
        }
        admitted_late(&w, &mut wallet, &mut shop).await;
        assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), 0);
        assert!(wallet.requests().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn test_cancelled_request_never_goes_when_the_flush_settles_its_cancellation() {
    // The cancellation's batch can't connect and is kept. The flush that sends it again tries
    // the waiting request next, before any receive: the request doesn't go, also after a
    // crash that left the settled batch to a reload.
    for reload in [false, true] {
        let w = World::new();
        let mut wallet = uninviting_wallet(&w).await;
        let kept = store();
        let mut shop = seller(&w, "shop", Arc::clone(&kept)).await;
        waiting(&w, &mut shop, draft("1", w.clock.now_ms())).await;
        let (record, _) = only(&shop).await;
        w.bob.dispatch().fail_next(Fault::Unreachable {
            path: "/ops".into(),
            after: 0,
        });
        let error = shop.cancel_sent_request(&record, None).await.unwrap_err();
        assert!(error.kept_batch().is_some(), "{error:?}");
        assert_eq!(only(&shop).await.1, PayeeStatus::Requested);
        if reload {
            shop.app_mut().flush_outbox().await.unwrap();
            let app_id = shop.app_id();
            drop(shop);
            shop = w
                .load_on_clock(&w.bob, kept, app_id, Arc::clone(&w.clock))
                .await;
        }
        admitted_late(&w, &mut wallet, &mut shop).await;
        assert_eq!(only(&shop).await.1, PayeeStatus::Cancelled);
        assert!(wallet.requests().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn test_cancelled_request_never_goes_once_another_own_apps_cancellation_is_read() {
    // The till cancels the request the shop still owes. The shop reads the record, by a
    // receive or through the client alone, and doesn't send the request.
    for through_client in [false, true] {
        let w = World::new();
        let mut wallet = uninviting_wallet(&w).await;
        let mut shop = w.shop().await;
        let mut till = seller(&w, "till", store()).await;
        waiting(&w, &mut shop, draft("1", w.clock.now_ms())).await;
        till.receive(None).await.unwrap();
        let (record, _) = only(&till).await;
        till.cancel_sent_request(&record, None).await.unwrap();
        if through_client {
            shop.app_mut().receive_and_look_up(None).await.unwrap();
            assert_eq!(owed(&shop).await, ["paykit.payment_request"]);
        } else {
            shop.receive(None).await.unwrap();
            assert!(owed(&shop).await.is_empty(), "{:?}", owed(&shop).await);
        }
        admitted_late(&w, &mut wallet, &mut shop).await;
        assert_eq!(only(&shop).await.1, PayeeStatus::Cancelled);
        // The till can't tell whether the shop's request went: its cancellation goes, and the
        // wallet keeps it with no request to show.
        assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), 0);
        till.flush().await.unwrap();
        wallet.receive(None).await.unwrap();
        assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), 1);
        assert!(wallet.requests().await.unwrap().is_empty());
    }
}

/// `stored`, a message of bob's `app` as a record holds it, signed again by that app with
/// `msg_id`.
fn signed_again(w: &World, app: &str, stored: &Value, msg_id: &str) -> Value {
    let read = paykit_lib::records::StoredMessage::read(stored, &w.alice_id()).unwrap();
    let keys = w.bob.identity().app_keys(app);
    let mut message = read.message().clone();
    message.msg_id = msg_id.into();
    let signed = message.sign(&keys).unwrap();
    let mut again = stored.clone();
    again["plaintext"]["signature"] = json!(b64(&signed.signature()));
    again["plaintext"]["json"] = json!(b64(signed.json()));
    again
}

#[tokio::test]
async fn test_cancelled_request_ends_no_message_another_apps_cancellation_names() {
    // The till cancels the shop's first request with a message that carries the ID of the
    // shop's second, which waits too. The shop gives up the first and still sends the second.
    let w = World::new();
    let mut wallet = uninviting_wallet(&w).await;
    let mut shop = w.shop().await;
    let mut till = seller(&w, "till", store()).await;
    let now = w.clock.now_ms();
    let first = waiting(&w, &mut shop, draft("1", now)).await;
    let second = waiting(&w, &mut shop, draft("2", now)).await;
    till.receive(None).await.unwrap();
    let target = crate::periods::payee_request_at(first.request.as_ref().unwrap());
    let record = till.app().record_key(&target).unwrap();
    till.cancel_sent_request(&record, None).await.unwrap();
    let held = till.app_mut().read_record(&target).await.unwrap().unwrap();
    let mut value: Value = serde_json::from_slice(held.content.value().unwrap()).unwrap();
    value["cancellation"] = signed_again(&w, "till", &value["cancellation"], &second.msg_id);
    let value = serde_json::to_vec(&value).unwrap();
    crate::common::inject_raw_value(&w.bob, "till", &mut till, &target, &value).await;

    let summary = shop.receive(None).await.unwrap();
    assert!(untold(&summary.report.events), "{:?}", summary.report);
    assert_eq!(owed(&shop).await, ["paykit.payment_request"]);
    assert!(matches!(
        shop.message_delivery(&second.msg_id).await.unwrap(),
        Some(MessageDelivery::WaitingForAdmission { .. })
    ));
    admitted_late(&w, &mut wallet, &mut shop).await;
    let requests = wallet.requests().await.unwrap();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(Some(&requests[0].request), second.request.as_ref());
}

#[tokio::test]
async fn test_cancelled_request_never_goes_from_its_own_kept_batch() {
    // The batch that records and queues the request applied, its answer lost, so the shop
    // keeps it. The till cancels the request; the shop reads that, by a receive or through
    // the client alone, while its batch still can't be sent again. The flush that settles
    // the batch queues the request and doesn't send it, also when alice admits bob by then.
    for through_client in [false, true] {
        let w = World::new();
        let mut wallet = uninviting_wallet(&w).await;
        let kept = store();
        let mut shop = seller(&w, "shop", Arc::clone(&kept)).await;
        let mut till = seller(&w, "till", store()).await;
        w.bob.dispatch().fail_next(Fault::LoseAnswer {
            path: "/ops".into(),
        });
        let sent = shop
            .send_request(w.alice_id(), draft("1", w.clock.now_ms()))
            .await
            .unwrap();
        assert!(
            matches!(sent.delivery, MessageDelivery::Kept { .. }),
            "{:?}",
            sent.delivery
        );
        till.receive(None).await.unwrap();
        let (record, _) = only(&till).await;
        till.cancel_sent_request(&record, None).await.unwrap();
        w.bob.dispatch().fail_next(Fault::Unreachable {
            path: "/ops".into(),
            after: 0,
        });
        if through_client {
            shop.app_mut().receive_and_look_up(None).await.unwrap();
        } else {
            shop.receive(None).await.unwrap();
        }
        assert_eq!(only(&shop).await.1, PayeeStatus::Cancelled);
        // The batch can still queue the request, so its mark stays.
        assert_eq!(owed(&shop).await, ["paykit.payment_request"]);
        assert_eq!(marks(&kept, &shop), 1);
        admitted_late(&w, &mut wallet, &mut shop).await;
        assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), 0);
        assert!(wallet.requests().await.unwrap().is_empty());
        // Nothing of the request can be sent any more.
        shop.receive(None).await.unwrap();
        assert_eq!(marks(&kept, &shop), 0);
    }
}

#[tokio::test]
async fn test_cancelled_request_never_sends_its_period_details_from_a_kept_batch() {
    // The batch that records and queues the period details applied, its answer lost, so the
    // shop keeps it. The till cancels the request; the shop reads that while its batch can't
    // be sent again. The flush that settles the batch sends no details.
    for through_client in [false, true] {
        let w = World::new();
        w.alice.dispatch().keep_passed_entries();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let mut till = seller(&w, "till", store()).await;
        let now = w.clock.now_ms();
        let request =
            request_from(&mut shop, w.alice_id(), crate::periods::monthly(now, None)).await;
        wallet.receive(None).await.unwrap();
        wallet.accept_subscription(&request).await.unwrap();
        shop.receive(None).await.unwrap();
        till.receive(None).await.unwrap();
        let (record, _) = only(&shop).await;
        w.bob.dispatch().fail_next(Fault::LoseAnswer {
            path: "/ops".into(),
        });
        let details = crate::periods::january_details(now + 24 * HOUR_MS);
        let sent = shop.send_period_details(&record, details).await.unwrap();
        assert!(
            matches!(sent.delivery, MessageDelivery::Kept { .. }),
            "{:?}",
            sent.delivery
        );
        till.cancel_sent_request(&record, None).await.unwrap();
        till.flush().await.unwrap();
        let before = w.alice.dispatch().entries_from(&w.bob_id());
        w.bob.dispatch().fail_next(Fault::Unreachable {
            path: "/ops".into(),
            after: 0,
        });
        if through_client {
            shop.app_mut().receive_and_look_up(None).await.unwrap();
        } else {
            shop.receive(None).await.unwrap();
        }
        assert_eq!(owed(&shop).await, ["paykit.payment_period_details"]);
        for _ in 0..2 {
            shop.flush().await.unwrap();
            let summary = shop.receive(None).await.unwrap();
            assert!(untold(&summary.report.events), "{:?}", summary.report);
        }
        assert!(owed(&shop).await.is_empty(), "{:?}", owed(&shop).await);
        assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), before);
        wallet.receive(None).await.unwrap();
        let held = wallet.request(&request).await.unwrap();
        assert_eq!(held.status, RequestStatus::Cancelled);
        assert!(held.periods.is_empty(), "{:?}", held.periods);
    }
}

#[tokio::test]
async fn test_cancelled_request_tried_with_no_answer_goes_no_more_and_its_cancellation_does() {
    // The append of the request is answered to no one: whether it was applied can't be told.
    // The cancellation goes, the request isn't tried again, and nothing is told of it.
    for applied in [false, true] {
        let w = World::new();
        w.alice.dispatch().keep_passed_entries();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let path = "/inbox".to_owned();
        w.alice.dispatch().fail_next(if applied {
            Fault::LoseAnswer { path }
        } else {
            Fault::Unanswered { path, after: 0 }
        });
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        assert_eq!(owed(&shop).await, ["paykit.payment_request"]);
        let (record, _) = only(&shop).await;
        shop.cancel_sent_request(&record, None).await.unwrap();
        admitted_late(&w, &mut wallet, &mut shop).await;
        assert_eq!(
            w.alice.dispatch().entries_from(&w.bob_id()),
            1 + usize::from(applied)
        );
        if applied {
            assert_eq!(
                wallet.request(&request).await.unwrap().status,
                RequestStatus::Cancelled
            );
        } else {
            assert!(wallet.requests().await.unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn test_cancelled_request_tried_with_no_answer_still_takes_a_crossing_proof() {
    // The request arrived, its answer lost, and alice paid before the cancellation came: the
    // proof that crosses it still counts (Paykit spec 8.1, "Messages that cross").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.alice.dispatch().fail_next(Fault::LoseAnswer {
        path: "/inbox".into(),
    });
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    let (record, _) = only(&shop).await;
    shop.cancel_sent_request(&record, None).await.unwrap();
    // The request isn't tried again, and the host is told nothing of it.
    assert!(owed(&shop).await.is_empty(), "{:?}", owed(&shop).await);
    let summary = shop.receive(None).await.unwrap();
    assert!(untold(&summary.report.events), "{:?}", summary.report);
    assert_eq!(only(&shop).await.1, PayeeStatus::ProofReceived);
    shop.confirm_payment(&record).await.unwrap();
    assert_eq!(only(&shop).await.1, PayeeStatus::Receipted);
}

#[tokio::test]
async fn test_cancelled_request_ends_its_waiting_period_details() {
    // The subscription was delivered and accepted; its period's details still wait when the
    // payee cancels it. The cancellation goes and the details don't.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let now = w.clock.now_ms();
    let request = request_from(&mut shop, w.alice_id(), crate::periods::monthly(now, None)).await;
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&request).await.unwrap();
    shop.receive(None).await.unwrap();
    let (record, _) = only(&shop).await;
    shop.app_mut().hold_queued(&w.alice_id()).await.unwrap();
    let details = crate::periods::january_details(now + 24 * HOUR_MS);
    shop.send_period_details(&record, details).await.unwrap();
    assert_eq!(owed(&shop).await, ["paykit.payment_period_details"]);
    let cancellation = shop.cancel_sent_request(&record, None).await.unwrap();
    assert_eq!(owed(&shop).await, ["paykit.payment_request_cancellation"]);
    shop.app_mut().release_queued(&w.alice_id()).await.unwrap();
    admitted_late(&w, &mut wallet, &mut shop).await;
    assert!(matches!(
        shop.message_delivery(&cancellation).await.unwrap(),
        Some(MessageDelivery::Accepted { .. })
    ));
    let held = wallet.request(&request).await.unwrap();
    assert_eq!(held.status, RequestStatus::Cancelled);
    assert!(held.periods.is_empty(), "{:?}", held.periods);
}

/// Whether `events` tell of the end of the delivery of `sent`.
fn ends(events: &[AppEvent], sent: &SentRequest) -> bool {
    events.iter().any(|event| {
        matches!(event,
            AppEvent::MessageUndelivered { msg_id, .. } | AppEvent::DeliveryUnknown { msg_id, .. }
                if *msg_id == sent.msg_id)
    })
}

/// `backup` restored on `store`, with nothing read yet.
async fn restored(
    w: &World,
    store: Arc<dyn StateStore>,
    backup: &paykit_sdk::PaykitBackup,
) -> Paykit {
    Paykit::restore(
        w.env(&w.bob, store),
        PaykitConfig::default(),
        backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn test_cancelled_request_never_goes_from_an_earlier_backup() {
    // The backup still owes the request the shop cancelled after it. Restored over the same
    // store, before or after the shop's next receive, or into a fresh one, the shop reads the
    // cancelled record and sends no request, telling its host nothing of it.
    for (in_place, received) in [(false, true), (true, false), (true, true)] {
        let w = World::new();
        let mut wallet = uninviting_wallet(&w).await;
        let kept = store();
        let mut shop = seller(&w, "shop", Arc::clone(&kept)).await;
        let sent = waiting(&w, &mut shop, draft("1", w.clock.now_ms())).await;
        let backup = shop.backup().await.unwrap();
        let (record, _) = only(&shop).await;
        shop.cancel_sent_request(&record, None).await.unwrap();
        if received {
            shop.receive(None).await.unwrap();
        }
        drop(shop);
        let mut shop = restored(&w, if in_place { kept } else { store() }, &backup).await;
        let summary = shop.receive(None).await.unwrap();
        assert!(!ends(&summary.report.events, &sent), "{:?}", summary.report);
        shop.reconcile().await.unwrap();
        shop.finish_restore().await.unwrap();
        wallet.app_mut().invite(&w.bob_id()).await.unwrap();
        shop.flush().await.unwrap();
        let summary = shop.receive(None).await.unwrap();
        assert!(!ends(&summary.report.events, &sent), "{:?}", summary.report);
        let duties = shop.unacknowledged_events().await.unwrap();
        assert!(!ends(&duties, &sent), "{duties:?}");
        wallet.receive(None).await.unwrap();
        assert_eq!(only(&shop).await.1, PayeeStatus::Cancelled);
        assert!(wallet.requests().await.unwrap().is_empty());
        let notices = shop.notices().await.unwrap();
        assert!(
            notices
                .iter()
                .all(|notice| notice.msg_id.as_deref() != Some(sent.msg_id.as_str())),
            "{notices:?}"
        );
    }
}

#[tokio::test]
async fn test_cancelled_request_restored_after_it_tells_nothing_of_either_message() {
    // Neither the request nor its cancellation went. A backup taken then, or before the
    // report of their ends is acknowledged, says so: the restored shop tells its host of no
    // possible delivery of either, also when the backup is restored past their 30 days.
    for (received, late) in [(false, false), (true, false), (false, true), (true, true)] {
        let w = World::new();
        let _wallet = uninviting_wallet(&w).await;
        let mut shop = seller(&w, "shop", store()).await;
        waiting(&w, &mut shop, draft("1", w.clock.now_ms())).await;
        let (record, _) = only(&shop).await;
        shop.cancel_sent_request(&record, None).await.unwrap();
        if received {
            shop.receive(None).await.unwrap();
        }
        let backup = shop.backup().await.unwrap();
        drop(shop);
        if late {
            w.clock.advance_ms(31 * 24 * HOUR_MS);
        }
        let mut shop = restored(&w, store(), &backup).await;
        let summary = shop.receive(None).await.unwrap();
        assert!(untold(&summary.report.events), "{:?}", summary.report);
        shop.reconcile().await.unwrap();
        shop.finish_restore().await.unwrap();
        let summary = shop.receive(None).await.unwrap();
        assert!(untold(&summary.report.events), "{:?}", summary.report);
        assert_eq!(only(&shop).await.1, PayeeStatus::Cancelled);
        assert!(owed(&shop).await.is_empty(), "{:?}", owed(&shop).await);
        let notices = shop.notices().await.unwrap();
        assert!(notices.is_empty(), "{notices:?}");
    }
}

#[tokio::test]
async fn test_cancelled_request_restored_with_its_end_not_acknowledged_tells_nothing() {
    // The shop reads the till's cancellation and ends its waiting request; the report of that
    // end is acknowledged only at its next receive. A backup taken before that carries the
    // report, and a restore over the same store, also from a backup older than the
    // cancellation, keeps the store's: the restored shop tells its host nothing of it, before
    // it lists the records again and after.
    for (in_place, older) in [(false, false), (true, false), (true, true)] {
        let w = World::new();
        let _wallet = uninviting_wallet(&w).await;
        let kept = store();
        let mut shop = seller(&w, "shop", Arc::clone(&kept)).await;
        let mut till = seller(&w, "till", store()).await;
        let sent = waiting(&w, &mut shop, draft("1", w.clock.now_ms())).await;
        let mut backup = shop.backup().await.unwrap();
        till.receive(None).await.unwrap();
        let (record, _) = only(&till).await;
        till.cancel_sent_request(&record, None).await.unwrap();
        shop.receive(None).await.unwrap();
        assert!(owed(&shop).await.is_empty(), "{:?}", owed(&shop).await);
        if !older {
            backup = shop.backup().await.unwrap();
        }
        drop(shop);
        let mut shop = restored(&w, if in_place { kept } else { store() }, &backup).await;
        let duties = shop.unacknowledged_events().await.unwrap();
        assert!(!ends(&duties, &sent), "{duties:?}");
        let summary = shop.receive(None).await.unwrap();
        assert!(!ends(&summary.report.events, &sent), "{:?}", summary.report);
        let duties = shop.unacknowledged_events().await.unwrap();
        assert!(!ends(&duties, &sent), "{duties:?}");
        let notices = shop.notices().await.unwrap();
        assert!(
            notices
                .iter()
                .all(|notice| notice.msg_id.as_deref() != Some(sent.msg_id.as_str())),
            "{notices:?}"
        );
    }
}

#[tokio::test]
async fn test_cancelled_request_told_given_up_before_it_stays_told_after_a_restore() {
    // The request waits past its 30 days and the host is told it was given up; then the user
    // cancels it. A restore takes the report of its end again, and still shows it.
    let w = World::new();
    let _wallet = uninviting_wallet(&w).await;
    let mut shop = seller(&w, "shop", store()).await;
    let sent = waiting(&w, &mut shop, draft("1", w.clock.now_ms())).await;
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    shop.receive(None).await.unwrap();
    assert!(ends(&shop.unacknowledged_events().await.unwrap(), &sent));
    let (record, _) = only(&shop).await;
    shop.cancel_sent_request(&record, None).await.unwrap();
    assert!(ends(&shop.unacknowledged_events().await.unwrap(), &sent));
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let mut shop = restored(&w, store(), &backup).await;
    let summary = shop.receive(None).await.unwrap();
    assert!(ends(&summary.report.events, &sent), "{:?}", summary.report);
}

#[tokio::test]
async fn test_cancelled_request_of_a_labelled_app_never_goes() {
    let w = World::new();
    let mut wallet = uninviting_wallet(&w).await;
    let mut shop = w.labelled_shop("shop", "shop1").await;
    waiting(&w, &mut shop, draft("1", w.clock.now_ms())).await;
    let (record, _) = only(&shop).await;
    shop.cancel_sent_request(&record, None).await.unwrap();
    assert_eq!(only(&shop).await.1, PayeeStatus::Cancelled);
    admitted_late(&w, &mut wallet, &mut shop).await;
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), 0);
}

#[tokio::test]
async fn test_cancelled_request_never_goes_once_the_answer_to_its_cancellation_is_lost() {
    // The batch that records and queues the cancellation applied, its answer lost, so the
    // shop keeps it. The flush that settles it tries the waiting request next: it doesn't go.
    let w = World::new();
    let mut wallet = uninviting_wallet(&w).await;
    let mut shop = seller(&w, "shop", store()).await;
    waiting(&w, &mut shop, draft("1", w.clock.now_ms())).await;
    let (record, _) = only(&shop).await;
    w.bob.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    let cancelled = shop.cancel_sent_request(&record, None).await;
    let error = cancelled.unwrap_err();
    assert!(error.kept_batch().is_some(), "{error:?}");
    admitted_late(&w, &mut wallet, &mut shop).await;
    assert_eq!(only(&shop).await.1, PayeeStatus::Cancelled);
    assert!(wallet.requests().await.unwrap().is_empty());
}

/// Alice's wallet, which invites bob and may block him: it holds `paykit_manage_contacts` too.
async fn blocking_wallet(w: &World) -> Paykit {
    let scopes = paykit_sdk::AppScopes::new().pay().manage_contacts();
    let mut wallet = w.join(&w.alice, "wallet", scopes.build().unwrap()).await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    wallet
}

/// Alice blocks bob, whose `shop` then cancels the only request it sent her. Her Dispatch
/// refuses the cancellation for 31 days, so the shop's app gives it up; then she unblocks him.
/// Returns the shop's record of the request.
async fn cancelled_while_blocked(w: &World, shop: &mut Paykit, wallet: &mut Paykit) -> [u8; 32] {
    let (record, _) = only(shop).await;
    wallet.block(&w.bob_id()).await.unwrap();
    let cancellation = shop.cancel_sent_request(&record, None).await.unwrap();
    for _ in 0..4 {
        let delivery = shop.message_delivery(&cancellation).await.unwrap();
        assert!(
            matches!(delivery, Some(MessageDelivery::WaitingForAdmission { .. })),
            "{delivery:?}"
        );
        w.clock
            .advance_ms(UNDELIVERABLE_TRY_SPACING_MS + 6 * HOUR_MS);
        shop.flush().await.unwrap();
    }
    assert_eq!(shop.message_delivery(&cancellation).await.unwrap(), None);
    wallet.unblock(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    record
}

/// How many messages alice's Dispatch took from bob.
fn from_bob(w: &World) -> usize {
    w.alice.dispatch().entries_from(&w.bob_id())
}

/// The status of `request` at `wallet` once it read what came.
async fn status(wallet: &mut Paykit, request: &RequestRef) -> RequestStatus {
    wallet.receive(None).await.unwrap();
    wallet.request(request).await.unwrap().status
}

/// The cancellations `app` still marks to go again.
async fn to_go_again(app: &Paykit) -> usize {
    let marks = app.app().protocol_scan("paykit", b"cg/").await.unwrap();
    let owed = |(_, value): &(Vec<u8>, Vec<u8>)| {
        let row: Value = serde_json::from_slice(value).unwrap();
        row["d"]["owed"] == json!(true)
    };
    marks.iter().filter(|mark| owed(mark)).count()
}

#[tokio::test]
async fn test_cancelled_request_given_up_while_blocked_goes_again_with_the_next_proof() {
    // Alice pays bob's shop each month. While she has him blocked he cancels, and his app gives
    // the cancellation up. After she unblocks him the subscription goes on, so February is paid.
    // Its proof is credited as any, and shows the shop's app that she never got the
    // cancellation: it goes again, and March isn't paid.
    let w = World::new();
    let mut wallet = blocking_wallet(&w).await;
    let mut shop = w.shop().await;
    let request = requested(&w, &mut shop, &mut wallet, monthly()).await;
    wallet.accept_subscription(&request).await.unwrap();
    shop.receive(None).await.unwrap();
    let sale = cancelled_while_blocked(&w, &mut shop, &mut wallet).await;
    assert_ne!(
        status(&mut wallet, &request).await,
        RequestStatus::Cancelled
    );
    w.clock.advance_ms(HOUR_MS);

    let paid = by_policy(&mut wallet, &request, february()).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    let before = from_bob(&w);
    shop.receive(None).await.unwrap();
    assert_eq!(from_bob(&w), before + 1);
    assert_eq!(to_go_again(&shop).await, 0);
    let entry = shop.payee_activity().await.unwrap()[0].clone();
    assert_eq!((entry.record, entry.status), (sale, PayeeStatus::Cancelled));
    let period = entry.periods[0].record;
    assert!(shop.confirm_payment(&period).await.unwrap().is_some());
    assert_eq!(
        status(&mut wallet, &request).await,
        RequestStatus::Cancelled
    );

    let next = march().starts_at + HOUR_MS - w.clock.now_ms();
    w.clock.advance_ms(next);
    let refused = by_policy(&mut wallet, &request, march()).await.unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Cancelled), "{refused:?}");
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_cancelled_request_given_up_while_blocked_goes_again_with_the_acceptance() {
    // The labelled shop cancels a subscription alice hasn't answered, and gives the
    // cancellation up. She accepts it after she unblocks bob: the cancellation goes again
    // before anything is paid.
    let w = World::new();
    let mut wallet = blocking_wallet(&w).await;
    let mut shop = w.labelled_shop("shop", "shop1").await;
    let open = monthly().with_proposal_expires_at_ms(w.clock.now_ms() + 60 * 24 * HOUR_MS);
    let request = requested(&w, &mut shop, &mut wallet, open).await;
    cancelled_while_blocked(&w, &mut shop, &mut wallet).await;
    wallet.accept_subscription(&request).await.unwrap();
    let before = from_bob(&w);
    // Once for the acceptance: the next read sends nothing more.
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
        assert_eq!(from_bob(&w), before + 1);
    }
    assert_eq!(
        status(&mut wallet, &request).await,
        RequestStatus::Cancelled
    );
    assert!(w.rail.all_executions().is_empty());
}

/// Bob's `shop` cancels the only request it sent alice, and her Dispatch takes the cancellation.
async fn cancelled_and_taken(w: &World, shop: &mut Paykit) {
    let (record, _) = only(shop).await;
    let before = from_bob(w);
    let cancellation = shop.cancel_sent_request(&record, None).await.unwrap();
    assert_eq!(from_bob(w), before + 1);
    let delivery = shop.message_delivery(&cancellation).await.unwrap();
    assert!(
        matches!(delivery, Some(MessageDelivery::Accepted { .. })),
        "{delivery:?}"
    );
}

/// The approval of a new wallet of alice's.
fn approval(w: &World) -> pubky_dispatch_client::app::JoinRequest {
    w.approve(
        &w.alice,
        "anew",
        &paykit_sdk::AppScopes::new().pay().build().unwrap(),
    )
}

/// Alice's signer removes `wallet`, and a new one joins, with an approval it gave `early` or
/// gives now. It has read what came: nothing tells it of what the removed one hadn't read.
async fn replaced(
    w: &World,
    wallet: Paykit,
    early: Option<pubky_dispatch_client::app::JoinRequest>,
) -> Paykit {
    remove(w, wallet.app_id());
    drop(wallet);
    let approved_before = early.is_some();
    let approval = early.unwrap_or_else(|| approval(w));
    let env = w.env(&w.alice, store());
    let rail = Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>;
    let joined = Paykit::join(env, PaykitConfig::default(), approval, rail, w.timer()).await;
    let mut anew = joined.unwrap();
    if approved_before {
        // The signer hands on the keys it made for the removal.
        let (app_id, cert) = (anew.app_id(), anew.app().cert());
        store_bundle_at(&w.alice, w.alice.dispatch(), app_id, cert, 1);
    }
    anew.receive(None).await.unwrap();
    anew
}

#[tokio::test]
async fn test_cancelled_request_unread_by_a_removed_app_goes_again_with_the_acceptance() {
    // Alice's wallet has shown the subscription, and is removed before it reads that bob
    // cancelled it. The new one still offers it. Once she accepts it there the cancellation goes
    // again, before anything is paid, and only once. So it does when the new one was approved
    // well before the cancellation, and joined only after it.
    for approved_before in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let open = monthly().with_proposal_expires_at_ms(w.clock.now_ms() + 60 * 24 * HOUR_MS);
        let request = requested(&w, &mut shop, &mut wallet, open).await;
        let early = approved_before.then(|| approval(&w));
        w.clock.advance_ms(HOUR_MS / 4);
        cancelled_and_taken(&w, &mut shop).await;
        w.clock.advance_ms(HOUR_MS / 4);
        let mut anew = replaced(&w, wallet, early).await;
        assert_eq!(status(&mut anew, &request).await, RequestStatus::Open);
        anew.accept_subscription(&request).await.unwrap();
        let before = from_bob(&w);
        for _ in 0..2 {
            shop.receive(None).await.unwrap();
            shop.flush().await.unwrap();
            assert_eq!((from_bob(&w), to_go_again(&shop).await), (before + 1, 0));
        }
        assert_eq!(status(&mut anew, &request).await, RequestStatus::Cancelled);
        assert_eq!(only(&shop).await.1, PayeeStatus::Cancelled);
        assert!(w.rail.all_executions().is_empty());
    }
}

#[tokio::test]
async fn test_cancelled_request_unread_by_a_removed_app_goes_again_after_a_lost_answer() {
    // Alice's Dispatch took the cancellation, but its answer is lost, so bob's app still tries
    // it, and her wallet is removed before it reads it. The new wallet's acceptance comes while
    // that is open. A later try tells when the first one arrived: only then the cancellation
    // goes again. The same holds for one sent again already.
    for sent_before in [false, true] {
        let w = World::new();
        let mut wallet = blocking_wallet(&w).await;
        let mut shop = w.shop().await;
        let request = requested(&w, &mut shop, &mut wallet, monthly()).await;
        let lost = |after| Fault::LoseAnswerAfter {
            path: "/inbox".into(),
            after,
        };
        let before;
        if sent_before {
            wallet.accept_subscription(&request).await.unwrap();
            shop.receive(None).await.unwrap();
            cancelled_while_blocked(&w, &mut shop, &mut wallet).await;
            paid_unread(&w, &shop, &request, january()).await;
            before = from_bob(&w);
            // The first try only tells of the receive key her wallet took meanwhile.
            w.alice.dispatch().fail_next(lost(1));
            shop.receive(None).await.unwrap();
        } else {
            let (record, _) = only(&shop).await;
            before = from_bob(&w);
            w.alice.dispatch().fail_next(lost(0));
            shop.cancel_sent_request(&record, None).await.unwrap();
        }
        assert_eq!(from_bob(&w), before + 1);
        assert_eq!(owed(&shop).await, ["paykit.payment_request_cancellation"]);
        let mut anew = replaced(&w, wallet, None).await;
        if sent_before {
            let paid = by_policy(&mut anew, &request, february()).await.unwrap();
            assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
        } else {
            anew.accept_subscription(&request).await.unwrap();
        }
        let before = from_bob(&w);
        shop.receive(None).await.unwrap();
        assert_eq!((from_bob(&w), to_go_again(&shop).await), (before, 1));
        w.clock.advance_ms(HOUR_MS);
        shop.flush().await.unwrap();
        assert!(owed(&shop).await.is_empty());
        assert_ne!(status(&mut anew, &request).await, RequestStatus::Cancelled);
        for _ in 0..2 {
            shop.receive(None).await.unwrap();
            shop.flush().await.unwrap();
            assert_eq!((from_bob(&w), to_go_again(&shop).await), (before + 1, 0));
        }
        assert_eq!(status(&mut anew, &request).await, RequestStatus::Cancelled);
    }
}

#[tokio::test]
async fn test_cancelled_request_unread_by_a_removed_app_goes_again_with_the_next_proof() {
    // The same after alice accepted it: the new wallet pays January, whose proof makes the
    // cancellation go again, and February isn't paid.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = requested(&w, &mut shop, &mut wallet, monthly()).await;
    wallet.accept_subscription(&request).await.unwrap();
    shop.receive(None).await.unwrap();
    cancelled_and_taken(&w, &mut shop).await;
    let mut anew = replaced(&w, wallet, None).await;
    let paid = by_policy(&mut anew, &request, january()).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    let before = from_bob(&w);
    shop.receive(None).await.unwrap();
    assert_eq!((from_bob(&w), to_go_again(&shop).await), (before + 1, 0));
    assert_eq!(status(&mut anew, &request).await, RequestStatus::Cancelled);
    let next = february().starts_at + HOUR_MS - w.clock.now_ms();
    w.clock.advance_ms(next);
    let before = w.rail.all_executions().len();
    let refused = by_policy(&mut anew, &request, february())
        .await
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Cancelled), "{refused:?}");
    assert_eq!(w.rail.all_executions().len(), before);
}

/// The proof of a payment of `period`, from alice's wallet, which hasn't read the cancellation.
async fn paid_unread(w: &World, shop: &Paykit, request: &RequestRef, period: PeriodRef) {
    let body = period_proof(w, shop.app_id(), period).await;
    let refs = vec![request.request_hash];
    let kind = "paykit.payment_proof";
    w.inject(
        &w.alice,
        "wallet",
        &w.bob,
        &[shop.app_id()],
        kind,
        refs,
        body,
    );
}

#[tokio::test]
async fn test_cancelled_request_sent_again_waits_until_the_last_one_is_settled() {
    // The cancellation signed anew is queued while alice's service can't be reached. Her next
    // proof sends no further one meanwhile. Once her service took that one, one more goes for
    // that proof, and then none without another message of hers, also not after a restore.
    let w = World::new();
    let mut wallet = blocking_wallet(&w).await;
    let mut shop = w.shop().await;
    let request = requested(&w, &mut shop, &mut wallet, monthly()).await;
    wallet.accept_subscription(&request).await.unwrap();
    shop.receive(None).await.unwrap();
    cancelled_while_blocked(&w, &mut shop, &mut wallet).await;
    let before = from_bob(&w);
    w.router.remove(ALICE_ORIGIN);
    for (period, waits) in [(january(), 0), (february(), 1)] {
        paid_unread(&w, &shop, &request, period).await;
        shop.receive(None).await.unwrap();
        assert_eq!(owed(&shop).await, ["paykit.payment_request_cancellation"]);
        assert_eq!(to_go_again(&shop).await, waits);
    }
    w.router.add_dispatch(ALICE_ORIGIN, w.alice.dispatch());
    w.clock.advance_ms(HOUR_MS);
    shop.flush().await.unwrap();
    assert_eq!(from_bob(&w), before + 1);
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
        assert_eq!((from_bob(&w), to_go_again(&shop).await), (before + 2, 0));
    }
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let mut shop = restored(&w, store(), &backup).await;
    shop.receive(None).await.unwrap();
    shop.flush().await.unwrap();
    assert_eq!((from_bob(&w), to_go_again(&shop).await), (before + 2, 0));
    paid_unread(&w, &shop, &request, march()).await;
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
        assert_eq!((from_bob(&w), to_go_again(&shop).await), (before + 3, 0));
    }
}

/// A subscription alice accepted, whose cancellation bob's `shop` gave up while she had him
/// blocked. Returns it and the shop's record of it.
async fn lost_cancellation(
    w: &World,
    shop: &mut Paykit,
    wallet: &mut Paykit,
) -> (RequestRef, [u8; 32]) {
    let request = requested(w, shop, wallet, monthly()).await;
    wallet.accept_subscription(&request).await.unwrap();
    shop.receive(None).await.unwrap();
    let sale = cancelled_while_blocked(w, shop, wallet).await;
    (request, sale)
}

#[tokio::test]
async fn test_cancelled_request_sent_again_still_goes_after_a_restore() {
    // The cancellation signed anew for alice's proof of February still waits for her service
    // when the shop is backed up. The record holds the first one, which says the same, so the
    // restored shop sends the new one as it was signed, once, and tells its host nothing:
    // March isn't paid.
    for in_place in [false, true] {
        let w = World::new();
        let mut wallet = blocking_wallet(&w).await;
        let kept = store();
        let mut shop = seller(&w, "shop", Arc::clone(&kept)).await;
        let (request, _) = lost_cancellation(&w, &mut shop, &mut wallet).await;
        shop.receive(None).await.unwrap();
        w.clock.advance_ms(HOUR_MS);
        let paid = by_policy(&mut wallet, &request, february()).await.unwrap();
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
        let before = from_bob(&w);
        w.router.remove(ALICE_ORIGIN);
        shop.receive(None).await.unwrap();
        let queued = shop.queued_in_delivery().await.unwrap();
        assert_eq!(queued.len(), 1, "{queued:?}");
        let anew = queued[0].msg_id.clone();
        let backup = shop.backup().await.unwrap();
        drop(shop);
        w.router.add_dispatch(ALICE_ORIGIN, w.alice.dispatch());

        let mut shop = restored(&w, if in_place { kept } else { store() }, &backup).await;
        shop.finish_restore().await.unwrap();
        for _ in 0..2 {
            let summary = shop.receive(None).await.unwrap();
            assert!(untold(&summary.report.events), "{:?}", summary.report);
            shop.flush().await.unwrap();
        }
        assert_eq!((from_bob(&w), to_go_again(&shop).await), (before + 1, 0));
        assert!(owed(&shop).await.is_empty());
        let read = wallet.receive(None).await.unwrap();
        assert!(read.applied.contains(&anew), "{:?}", read.applied);
        let shown = wallet.request(&request).await.unwrap().status;
        assert_eq!(shown, RequestStatus::Cancelled);

        let next = march().starts_at + HOUR_MS - w.clock.now_ms();
        w.clock.advance_ms(next);
        let refused = by_policy(&mut wallet, &request, march()).await.unwrap_err();
        assert_eq!(refused.refusal(), Some(&Refusal::Cancelled), "{refused:?}");
        assert_eq!(w.rail.all_executions().len(), 1);
    }
}

#[tokio::test]
async fn test_cancelled_request_goes_again_for_a_proof_placed_later() {
    // The shop can't place alice's proof when it reads it: its writes are refused, or its
    // record of the request doesn't read for now. Once the proof is placed, the lost
    // cancellation has gone again, once, as for a proof placed at once.
    for unread in [false, true] {
        let w = World::new();
        let mut wallet = blocking_wallet(&w).await;
        let seen = Arc::new(NoSeenMarks::default());
        let mut shop = seller(&w, "shop", Arc::clone(&seen) as Arc<dyn StateStore>).await;
        let mut till = seller(&w, "till", store()).await;
        let (request, sale) = lost_cancellation(&w, &mut shop, &mut wallet).await;
        till.receive(None).await.unwrap();
        let held = till.app().shared_record(&sale).await.unwrap().unwrap();
        let value = held.content.value().unwrap().to_vec();
        let target = payee_request_at(&request);
        if unread {
            // The shop has no mark of a value it read, so it holds the one that doesn't read.
            seen.armed.store(true, std::sync::atomic::Ordering::SeqCst);
            inject_raw_value(&w.bob, "till", &mut till, &target, b"{}").await;
        }
        paid_unread(&w, &shop, &request, january()).await;
        let before = from_bob(&w);
        if !unread {
            // The step's own write: the client stores the proof, and the shop places it later.
            refuse_writes(&w.bob, 1);
        }
        shop.receive(None).await.unwrap();
        if unread {
            assert_eq!(kept(&shop, "pr/").await.len(), 1);
            till.receive(None).await.unwrap();
            inject_raw_value(&w.bob, "till", &mut till, &target, &value).await;
        }
        for _ in 0..2 {
            shop.receive(None).await.unwrap();
        }
        for family in ["pr/", "se/"] {
            assert!(kept(&shop, family).await.is_empty(), "{unread}");
        }
        assert_eq!(from_bob(&w), before + 1, "{unread}");
        assert_eq!(to_go_again(&shop).await, 0);
        assert!(shop.payee_activity().await.unwrap()[0].periods[0].paid);
    }
}

/// Alice's service refuses the next `count` messages for good.
fn refuse_messages(w: &World, count: usize) {
    for _ in 0..count {
        w.alice.dispatch().fail_next(Fault::Error {
            path: "/inbox".into(),
            code: ErrorCode::PermissionMissing,
            current: Value::Null,
        });
    }
}

/// How many messages went to alice's service since `from`, whatever it answered.
fn sent_since(w: &World, from: usize) -> usize {
    let to_alice = |line: &&String| line.contains(ALICE_ORIGIN) && line.contains("/inbox");
    w.router.log()[from..].iter().filter(to_alice).count()
}

#[tokio::test]
async fn test_cancelled_request_goes_again_once_for_a_reply_that_waits() {
    // Alice's proof waits over several receives, since the shop's writes of it are refused:
    // as a stored entry from its first read, or as a reply kept until the shop's record of the
    // request reads. The cancellation goes again once for the one proof: for the kept reply at
    // the first of them, for the stored entry when it is placed. Her service refuses it for
    // good, and no other goes, also where the answer to the write that places it is lost
    // (Paykit spec 8.1, "Messages that cross").
    for (unread, lost) in [(false, false), (false, true), (true, false), (true, true)] {
        let w = World::new();
        let mut wallet = blocking_wallet(&w).await;
        let seen = Arc::new(NoSeenMarks::default());
        let written = Arc::new(Recording::default());
        let kept_by: Arc<dyn StateStore> = if unread {
            seen.clone()
        } else {
            written.clone()
        };
        let mut shop = seller(&w, "shop", kept_by).await;
        let mut till = seller(&w, "till", store()).await;
        let (request, sale) = lost_cancellation(&w, &mut shop, &mut wallet).await;
        till.receive(None).await.unwrap();
        // Whatever else the shop's app owes its service goes first.
        shop.receive(None).await.unwrap();
        let from = w.router.log().len();
        let family = if unread { "pr/" } else { "se/" };
        if unread {
            let held = till.app().shared_record(&sale).await.unwrap().unwrap();
            let value = held.content.value().unwrap().to_vec();
            let target = payee_request_at(&request);
            seen.armed.store(true, std::sync::atomic::Ordering::SeqCst);
            inject_raw_value(&w.bob, "till", &mut till, &target, b"{}").await;
            paid_unread(&w, &shop, &request, january()).await;
            shop.receive(None).await.unwrap();
            assert_eq!(kept(&shop, family).await.len(), 1);
            assert_eq!(sent_since(&w, from), 0);
            till.receive(None).await.unwrap();
            inject_raw_value(&w.bob, "till", &mut till, &target, &value).await;
        } else {
            paid_unread(&w, &shop, &request, january()).await;
            // The step's own write is refused too.
            refuse_writes(&w.bob, 1);
        }
        refuse_messages(&w, 5);
        for _ in 0..4 {
            written.keys.lock().unwrap().clear();
            refuse_writes(&w.bob, 1);
            shop.receive(None).await.unwrap();
            assert_eq!(kept(&shop, family).await.len(), 1, "{unread}");
            let state = (sent_since(&w, from), to_go_again(&shop).await);
            assert_eq!(state, (usize::from(unread), 0), "{unread}");
        }
        let marked = |key: &String| key.contains("cg/");
        assert!(!written.keys.lock().unwrap().iter().any(marked));

        if lost {
            let path = "/ops".into();
            w.bob.dispatch().fail_next(Fault::LoseAnswer { path });
            assert!(shop.receive(None).await.is_err());
            w.clock.advance_ms(HOUR_MS);
        }
        for _ in 0..3 {
            shop.receive(None).await.unwrap();
        }
        assert!(kept(&shop, family).await.is_empty(), "{unread} {lost}");
        let state = (sent_since(&w, from), to_go_again(&shop).await);
        assert_eq!(state, (1, 0), "{unread} {lost}");
        assert!(shop.payee_activity().await.unwrap()[0].periods[0].paid);
    }
}

#[tokio::test]
async fn test_cancelled_request_goes_again_once_for_a_proof_kept_for_its_details() {
    // Alice's proof names period details the shop doesn't hold, so it is kept until they come.
    // It shows at its first read that she hasn't the cancellation, which goes again at once.
    // Her service refuses it for good: the proof sends no other while it waits, nor when it is
    // placed beside a proof the till stored. Her next proof does, and she reads that one
    // (Paykit spec 8.1, "Messages that cross").
    let w = World::new();
    let mut wallet = blocking_wallet(&w).await;
    let mut shop = seller(&w, "shop", store()).await;
    let mut till = seller(&w, "till", store()).await;
    let (request, _) = lost_cancellation(&w, &mut shop, &mut wallet).await;
    let body = period_proof(&w, shop.app_id(), january()).await;
    let refs = vec![request.request_hash, [5; 32]];
    let kind = "paykit.payment_proof";
    let shops = [shop.app_id()];
    w.inject(&w.alice, "wallet", &w.bob, &shops, kind, refs, body);
    let from = w.router.log().len();
    refuse_messages(&w, 1);
    for _ in 0..3 {
        shop.receive(None).await.unwrap();
        assert_eq!(kept(&shop, "pr/").await.len(), 1);
        assert_eq!((sent_since(&w, from), to_go_again(&shop).await), (1, 0));
    }

    paid_unread(&w, &till, &request, january()).await;
    till.receive(None).await.unwrap();
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
        assert!(kept(&shop, "pr/").await.is_empty());
        assert_eq!((sent_since(&w, from), to_go_again(&shop).await), (1, 0));
    }
    assert_eq!(from_bob(&w), 0);

    // It is sealed again on the way, to the key alice's app has changed to since.
    paid_unread(&w, &shop, &request, february()).await;
    shop.receive(None).await.unwrap();
    assert_eq!(from_bob(&w), 1);
    assert_eq!(
        status(&mut wallet, &request).await,
        RequestStatus::Cancelled
    );
}

#[tokio::test]
async fn test_cancelled_request_goes_again_once_for_a_stored_reply_a_restore_tells_of_again() {
    // Alice's proof is a stored entry not placed yet when the shop is backed up. The restored
    // shop is told of the entry again and places it: the cancellation goes again once.
    let w = World::new();
    let mut wallet = blocking_wallet(&w).await;
    let mut shop = seller(&w, "shop", store()).await;
    let (request, _) = lost_cancellation(&w, &mut shop, &mut wallet).await;
    shop.receive(None).await.unwrap();
    let from = w.router.log().len();
    refuse_messages(&w, 5);
    paid_unread(&w, &shop, &request, january()).await;
    refuse_writes(&w.bob, 2);
    shop.receive(None).await.unwrap();
    assert_eq!(kept(&shop, "se/").await.len(), 1);
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let mut shop = restored(&w, store(), &backup).await;
    for _ in 0..3 {
        shop.receive(None).await.unwrap();
    }
    assert!(kept(&shop, "se/").await.is_empty());
    assert!(shop.payee_activity().await.unwrap()[0].periods[0].paid);
    assert_eq!((sent_since(&w, from), to_go_again(&shop).await), (1, 0));
}

#[tokio::test]
async fn test_cancelled_request_goes_again_once_for_a_proof_of_a_noted_period() {
    // Another own app credited January and moved its record, so the shop takes alice's proof of it
    // with no effect: as a reply it kept, or as an entry stored before it read the note. She paid
    // all the same, so the cancellation goes again, once.
    for stored in [false, true] {
        let w = World::new();
        let mut wallet = blocking_wallet(&w).await;
        let mut shop = seller(&w, "shop", store()).await;
        let mut till = seller(&w, "till", store()).await;
        let (request, _) = lost_cancellation(&w, &mut shop, &mut wallet).await;
        till.receive(None).await.unwrap();
        shop.receive(None).await.unwrap();
        let from = w.router.log().len();
        // Her service refuses it for good, so one more would go for one more count.
        refuse_messages(&w, 5);
        if stored {
            paid_unread(&w, &shop, &request, january()).await;
            refuse_writes(&w.bob, 2);
            shop.receive(None).await.unwrap();
            assert_eq!(kept(&shop, "se/").await.len(), 1);
            assert_eq!(sent_since(&w, from), 0);
        }
        notes(&mut till, Side::Payee, &request, &[january()]).await;
        if !stored {
            paid_unread(&w, &shop, &request, january()).await;
        }
        for _ in 0..3 {
            shop.receive(None).await.unwrap();
        }
        for family in ["pr/", "se/"] {
            assert!(kept(&shop, family).await.is_empty(), "{stored} {family}");
        }
        let state = (sent_since(&w, from), to_go_again(&shop).await);
        assert_eq!(state, (1, 0), "{stored}");
        let shown = &shop.payee_activity().await.unwrap()[0].periods;
        assert!(shown[0].credited && shown[0].record_unread, "{shown:?}");
    }
}

#[tokio::test]
async fn test_cancelled_request_goes_again_once_for_a_stored_proof_of_a_moved_period() {
    // The shop couldn't write alice's proof of January, and another own app then credited that
    // payment and moved its record. The proof ends by that credit. She paid without having read
    // the cancellation all the same, so it goes again, once.
    let w = World::new();
    let mut wallet = blocking_wallet(&w).await;
    let mut shop = seller(&w, "shop", store()).await;
    let mut till = seller(&w, "till", store()).await;
    let (request, _) = lost_cancellation(&w, &mut shop, &mut wallet).await;
    till.receive(None).await.unwrap();
    shop.receive(None).await.unwrap();
    let body = period_proof(&w, shop.app_id(), january()).await;
    let (kind, refs) = ("paykit.payment_proof", vec![request.request_hash]);
    let proof = w.sign_as(&w.alice, "wallet", &w.bob, kind, refs, body);
    w.deliver(&w.alice, "wallet", &w.bob, &[shop.app_id()], &proof);
    refuse_writes(&w.bob, 2);
    shop.receive(None).await.unwrap();
    assert_eq!(kept(&shop, "se/").await.len(), 1);

    w.deliver(&w.alice, "wallet", &w.bob, &[till.app_id()], &proof);
    till.receive(None).await.unwrap();
    let record = till.payee_activity().await.unwrap()[0].periods[0].record;
    assert!(till.confirm_payment(&record).await.unwrap().is_some());
    notes(&mut till, Side::Payee, &request, &[january()]).await;
    let natural = period_natural(&request, january());
    let target = payee_period_at(&request, january());
    inject_proved_delete(&w.bob, &till, &target, &natural, "mover").await;
    let from = w.router.log().len();
    // Her service refuses it for good, so one more would go for one more count.
    refuse_messages(&w, 5);
    for _ in 0..3 {
        shop.receive(None).await.unwrap();
    }
    for family in ["pr/", "se/"] {
        assert!(kept(&shop, family).await.is_empty(), "{family}");
    }
    let state = (sent_since(&w, from), to_go_again(&shop).await);
    assert_eq!(state, (1, 0));
    let shown = &shop.payee_activity().await.unwrap()[0].periods;
    assert!(shown[0].credited, "{shown:?}");
}

/// What the shop did with an entry of unknown fate before its host releases it.
#[derive(Clone, Copy, Debug)]
enum Released {
    /// Its later write is under way, unanswered.
    WriteKept,
    /// Its later write is refused in the last hour of its 30 days, so it still waits.
    WriteRefused,
    /// Nothing yet: the released run places it.
    NotPlaced,
    /// Nothing yet, and the period's record doesn't read: the released run keeps it as a reply.
    MovesToKept,
}

#[tokio::test]
async fn test_cancelled_request_goes_again_once_for_a_stored_reply_the_host_releases() {
    // The write of the step that read alice's proof stays unanswered, until no answer can tell
    // its fate: the entry is stored. The host releases it before its later write is done, so
    // it is read again. However it goes on, the cancellation goes again once.
    for case in [
        Released::WriteKept,
        Released::WriteRefused,
        Released::NotPlaced,
        Released::MovesToKept,
    ] {
        let w = World::new();
        let mut wallet = blocking_wallet(&w).await;
        let base = Arc::new(FailingRecordReads::default());
        let mut shop = seller(&w, "shop", Arc::clone(&base) as Arc<dyn StateStore>).await;
        let mut till = seller(&w, "till", store()).await;
        let (request, _) = lost_cancellation(&w, &mut shop, &mut wallet).await;
        shop.receive(None).await.unwrap();
        let from = w.router.log().len();
        refuse_messages(&w, 5);
        paid_unread(&w, &shop, &request, january()).await;
        let unanswered = || Fault::Unanswered {
            path: "/ops".into(),
            after: 0,
        };
        w.bob.dispatch().fail_next(unanswered());
        assert!(shop.receive(None).await.is_err(), "{case:?}");
        // No answer tells it from an hour before the write's 30 days end (Dispatch spec 12.5).
        w.clock.advance_ms(KEPT_MESSAGE_MS - HOUR_MS / 2);
        base.fail_next_scan(b"se/");
        assert!(shop.receive(None).await.is_err(), "{case:?}");
        match case {
            Released::WriteKept => {
                w.bob.dispatch().fail_next(unanswered());
                let error = shop.receive(None).await.unwrap_err();
                assert!(error.kept_batch().is_some(), "{error:?}");
            }
            Released::WriteRefused => {
                refuse_writes(&w.bob, 1);
                shop.receive(None).await.unwrap();
            }
            Released::NotPlaced | Released::MovesToKept => {}
        }
        assert_eq!(kept(&shop, "se/").await.len(), 1, "{case:?}");
        assert_eq!(sent_since(&w, from), 0, "{case:?}");
        let entry = shop.app_mut().parked_entries().await.unwrap().remove(0);
        let released = shop.app_mut().release_parked(entry.stored_id, &entry.hash);
        released.await.unwrap();
        if matches!(case, Released::MovesToKept) {
            till.receive(None).await.unwrap();
            let target = payee_period_at(&request, january());
            inject_raw_value(&w.bob, "till", &mut till, &target, b"{}").await;
        }
        w.clock.advance_ms(HOUR_MS);
        for _ in 0..3 {
            shop.receive(None).await.unwrap();
            let state = (sent_since(&w, from), to_go_again(&shop).await);
            assert_eq!(state, (1, 0), "{case:?}");
        }
        for family in ["se/", "pr/"] {
            assert!(kept(&shop, family).await.is_empty(), "{case:?}");
        }
        assert!(shop.app_mut().parked_entries().await.unwrap().is_empty());
    }
}

/// What alice's wallet sends about a subscription that it doesn't know is cancelled.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Late {
    Acceptance,
    /// The proof of January, a period old enough for its own record to have been moved.
    Proof,
}

/// A subscription bob's `shop` cancelled while alice had him blocked, and whose record another
/// own app then moved to the Homeserver. She accepted it before unless she does so `late`.
async fn cancelled_and_moved(
    w: &World,
    shop: &mut Paykit,
    wallet: &mut Paykit,
    late: Late,
) -> RequestRef {
    let open = monthly().with_proposal_expires_at_ms(w.clock.now_ms() + 4 * MOVED_AFTER_MS);
    let request = requested(w, shop, wallet, open).await;
    if late == Late::Proof {
        wallet.accept_subscription(&request).await.unwrap();
        shop.receive(None).await.unwrap();
    }
    cancelled_while_blocked(w, shop, wallet).await;
    w.clock.advance_ms(MOVED_AFTER_MS + 24 * HOUR_MS);
    moved_some(shop, Collection::PayeeHistory).await;
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    moved_away(&w.bob, shop, Collection::PayeeActivity, &natural).await;
    request
}

#[tokio::test]
async fn test_cancelled_request_goes_again_once_from_a_copy_over_a_delete() {
    // Alice's late acceptance or proof is kept, since the record it goes into was moved. The
    // shop sends the lost cancellation again from its copy of that record. Her service refuses
    // it for good, and no other goes for the same reply however often it is read; her next
    // proof sends one, which she reads (Paykit spec 6.1, "A copy over a delete"; 8.1,
    // "Messages that cross").
    for late in [Late::Acceptance, Late::Proof] {
        let w = World::new();
        let mut wallet = blocking_wallet(&w).await;
        let mut shop = seller(&w, "shop", store()).await;
        let request = cancelled_and_moved(&w, &mut shop, &mut wallet, late).await;
        match late {
            Late::Acceptance => {
                wallet.accept_subscription(&request).await.unwrap();
            }
            Late::Proof => paid_unread(&w, &shop, &request, january()).await,
        }
        let from = w.router.log().len();
        refuse_messages(&w, 1);
        for _ in 0..3 {
            shop.receive(None).await.unwrap();
            assert_eq!(kept(&shop, "pr/").await.len(), 1, "{late:?}");
            let state = (sent_since(&w, from), to_go_again(&shop).await);
            assert_eq!(state, (1, 0), "{late:?}");
        }
        let key = shop.app().record_key(&payee_request_at(&request)).unwrap();
        let copy = shop.app().shared_record(&key).await.unwrap().unwrap();
        assert!(copy.deleted, "{late:?}: {copy:?}");

        let before = from_bob(&w);
        paid_unread(&w, &shop, &request, february()).await;
        shop.receive(None).await.unwrap();
        assert_eq!(from_bob(&w), before + 1, "{late:?}");
        assert_eq!(
            status(&mut wallet, &request).await,
            RequestStatus::Cancelled
        );
    }
}

#[tokio::test]
async fn test_cancelled_request_doesnt_go_again_without_a_copy_of_its_record() {
    // The restored shop has no copy of the record that was moved, so it knows no cancellation
    // of its own to send again: alice's proof is kept, and nothing goes.
    let w = World::new();
    let mut wallet = blocking_wallet(&w).await;
    let mut shop = seller(&w, "shop", store()).await;
    let request = cancelled_and_moved(&w, &mut shop, &mut wallet, Late::Proof).await;
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let mut shop = restored(&w, store(), &backup).await;
    shop.receive(None).await.unwrap();
    paid_unread(&w, &shop, &request, january()).await;
    let from = w.router.log().len();
    for _ in 0..3 {
        shop.receive(None).await.unwrap();
        assert_eq!(kept(&shop, "pr/").await.len(), 1);
        assert_eq!((sent_since(&w, from), to_go_again(&shop).await), (0, 0));
    }
    let key = shop.app().record_key(&payee_request_at(&request)).unwrap();
    let held = shop.app().shared_record(&key).await.unwrap();
    assert!(held.is_none_or(|held| held.content.value().is_none()));
}

/// Bob's shop, which read alice's proof of January and whose store then failed before the lost
/// cancellation went again: it is still owed. Returns the shop, the subscription and the
/// shop's record of it.
async fn owing_again(w: &World, wallet: &mut Paykit) -> (Paykit, RequestRef, [u8; 32]) {
    let base = Arc::new(FailingRecordReads::default());
    let kept = Arc::clone(&base) as Arc<dyn StateStore>;
    let mut shop = seller(w, "shop", kept).await;
    let (request, sale) = lost_cancellation(w, &mut shop, wallet).await;
    paid_unread(w, &shop, &request, january()).await;
    let before = from_bob(w);
    base.fail_next_scan(b"cg/");
    assert!(shop.receive(None).await.is_err());
    assert_eq!((from_bob(w), to_go_again(&shop).await), (before, 1));
    (shop, request, sale)
}

#[tokio::test]
async fn test_cancelled_request_owed_again_waits_for_a_sealed_records_key() {
    // A backup still owes the lost cancellation, and the till wrote the record of the request
    // again under a key the shop never got. The restored shop can't read what it recorded, and
    // sends the cancellation once the key comes.
    let w = World::new();
    let mut wallet = blocking_wallet(&w).await;
    let mut till = seller(&w, "till", store()).await;
    let (mut shop, request, sale) = owing_again(&w, &mut wallet).await;
    till.receive(None).await.unwrap();
    let held = till.app().shared_record(&sale).await.unwrap().unwrap();
    let value = held.content.value().unwrap().to_vec();
    let next_epoch = |app: [u8; 16], cert: &AppCert, first: u64| {
        w.bob.next_doc(|body| body.data_epoch += 1).unwrap();
        store_bundle_at(&w.bob, w.bob.dispatch(), app, cert, first);
    };
    next_epoch(till.app_id(), &till.app().cert().clone(), 1);
    for _ in 0..2 {
        till.receive(None).await.unwrap();
    }
    let target = payee_request_at(&request);
    inject_raw_value(&w.bob, "till", &mut till, &target, &value).await;
    let (app_id, cert) = (shop.app_id(), shop.app().cert().clone());
    let newest = w.bob.dispatch().identity_doc().unwrap().data_epoch() + 1;
    next_epoch(app_id, &cert, newest);
    let before = from_bob(&w);
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let mut shop = restored(&w, store(), &backup).await;
    for _ in 0..3 {
        shop.receive(None).await.unwrap();
    }
    let held = shop.app().shared_record(&sale).await.unwrap().unwrap();
    assert!(held.content.value().is_none(), "{:?}", held.content);
    assert_eq!((from_bob(&w), to_go_again(&shop).await), (before, 1));
    store_bundle_at(&w.bob, w.bob.dispatch(), app_id, &cert, 1);
    for _ in 0..3 {
        shop.receive(None).await.unwrap();
    }
    assert_eq!((from_bob(&w), to_go_again(&shop).await), (before + 1, 0));
}

#[tokio::test]
async fn test_cancelled_request_crossed_by_a_proof_goes_again_once() {
    // Alice's proof of January crosses the cancellation, which her Dispatch took. Bob's app can't
    // tell whether her wallet has it, so it sends it again, once, and his other till doesn't. Her
    // wallet has read the first one by then: the second changes nothing there.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut till = seller(&w, "till", store()).await;
    let request = requested(&w, &mut shop, &mut wallet, monthly()).await;
    wallet.accept_subscription(&request).await.unwrap();
    shop.receive(None).await.unwrap();
    cancelled_and_taken(&w, &mut shop).await;
    till.receive(None).await.unwrap();
    let body = period_proof(&w, shop.app_id(), january()).await;
    w.inject(
        &w.alice,
        "wallet",
        &w.bob,
        &[shop.app_id(), till.app_id()],
        "paykit.payment_proof",
        vec![request.request_hash],
        body,
    );
    assert_eq!(
        status(&mut wallet, &request).await,
        RequestStatus::Cancelled
    );
    wallet.receive(None).await.unwrap();
    let shown = wallet.request(&request).await.unwrap();
    let before = from_bob(&w);
    for app in [&mut till, &mut shop] {
        assert_eq!(from_bob(&w), before);
        for _ in 0..2 {
            app.receive(None).await.unwrap();
            app.flush().await.unwrap();
        }
        assert_eq!(only(app).await.1, PayeeStatus::Cancelled);
        assert_eq!(to_go_again(app).await, 0);
    }
    assert_eq!(from_bob(&w), before + 1);
    for _ in 0..2 {
        let events = wallet.receive(None).await.unwrap().report.events;
        let changed = |event: &AppEvent| matches!(event, AppEvent::RecordChanged { .. });
        assert!(!events.iter().any(changed), "{events:?}");
    }
    let after = wallet.request(&request).await.unwrap();
    assert_eq!(format!("{after:?}"), format!("{shown:?}"));

    // What the shop keeps for the second one goes once alice can't ask for it any more.
    for (days, rows) in [(29, (2, 1)), (2, (1, 0))] {
        w.clock.advance_ms(days * 24 * HOUR_MS);
        shop.flush().await.unwrap();
        shop.receive(None).await.unwrap();
        let sides = kept(&shop, "side/").await.len();
        assert_eq!((sides, kept(&shop, "cg/").await.len()), rows);
    }
}

#[tokio::test]
async fn test_cancelled_request_paid_once_doesnt_go_again() {
    // The proof and the acceptance of a one-time request come with its only payment: nothing is
    // left for the lost cancellation to stop.
    let w = World::new();
    let mut wallet = blocking_wallet(&w).await;
    let mut shop = w.shop().await;
    let now = w.clock.now_ms();
    let once = draft("1", now).with_proposal_expires_at_ms(now + 60 * 24 * HOUR_MS);
    let request = requested(&w, &mut shop, &mut wallet, once).await;
    cancelled_while_blocked(&w, &mut shop, &mut wallet).await;
    let paid = wallet.pay_request(&request, PayOptions::default()).await;
    let paid = paid.outcome.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    let before = from_bob(&w);
    shop.receive(None).await.unwrap();
    shop.flush().await.unwrap();
    assert_eq!(only(&shop).await.1, PayeeStatus::ProofReceived);
    assert_eq!(from_bob(&w), before);
}

#[tokio::test]
async fn test_sent_request_is_recurring_tells_what_a_cancellation_would_end() {
    for (terms, recurring) in [(draft("1", START_MS), false), (monthly(), true)] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let request = requested(&w, &mut shop, &mut wallet, terms).await;
        let (record, _) = only(&shop).await;
        let asked = shop.sent_request_is_recurring(&record).await.unwrap();
        assert_eq!(asked, recurring);
        // It cancels nothing by itself.
        assert!(owed(&shop).await.is_empty());
        assert_eq!(only(&shop).await.1, PayeeStatus::Requested);
        assert_eq!(status(&mut wallet, &request).await, RequestStatus::Open);
    }
}

#[tokio::test]
async fn test_sent_request_is_recurring_is_told_of_no_other_record() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = requested(&w, &mut shop, &mut wallet, monthly()).await;
    wallet.accept_subscription(&request).await.unwrap();
    by_policy(&mut wallet, &request, january()).await.unwrap();
    shop.receive(None).await.unwrap();
    let period = shop.payee_activity().await.unwrap()[0].periods[0].record;
    for record in [period, [0; 32]] {
        let asked = shop.sent_request_is_recurring(&record).await.unwrap_err();
        assert_eq!(asked.refusal(), Some(&Refusal::NotFound));
    }
    // Nor is an app that couldn't cancel it.
    let (record, _) = only(&shop).await;
    let asked = wallet.sent_request_is_recurring(&record).await.unwrap_err();
    let refused = wallet.cancel_sent_request(&record, None).await.unwrap_err();
    assert!(matches!(asked.refusal(), Some(Refusal::ScopeMissing(_))));
    assert_eq!(asked.refusal(), refused.refusal());
}

#[tokio::test]
async fn test_sent_request_is_recurring_lists_the_records_as_a_cancellation_does() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    requested(&w, &mut shop, &mut wallet, draft("1", START_MS)).await;
    let (record, _) = only(&shop).await;
    let now = w.clock.now_ms();
    w.bob.dispatch().push_missed(1, now - 1_000, now);
    let lose_a_listing = |after| {
        let path = "records?collection".into();
        w.bob
            .dispatch()
            .fail_next(Fault::Unreachable { path, after });
    };
    // The client's own listing goes through, and Paykit's gets no answer.
    lose_a_listing(4);
    let read = shop.receive(None).await.unwrap();
    assert!(read.records_unlisted.is_some());
    lose_a_listing(0);
    let unlisted = shop.sent_request_is_recurring(&record).await.unwrap_err();
    let waits = Refusal::NotNow(paykit_sdk::NotNowReason::RecordsNotListed);
    assert_eq!(unlisted.refusal(), Some(&waits));
    assert!(!shop.sent_request_is_recurring(&record).await.unwrap());
    assert!(shop.payee_activity().await.unwrap().complete);
}

#[tokio::test]
async fn test_sent_request_is_recurring_makes_the_first_read_a_restore_owes() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = seller(&w, "shop", store()).await;
    requested(&w, &mut shop, &mut wallet, draft("1", START_MS)).await;
    let (record, _) = only(&shop).await;
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let mut shop = restored(&w, store(), &backup).await;
    w.bob.dispatch().fail_next(Fault::Unreachable {
        path: "/feed".into(),
        after: 0,
    });
    shop.sent_request_is_recurring(&record).await.unwrap_err();
    assert!(!shop.sent_request_is_recurring(&record).await.unwrap());
}
