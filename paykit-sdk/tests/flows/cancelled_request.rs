//! A request its payee cancelled while it still waited to be delivered: it never goes, on any
//! path, and the host is told nothing of its delivery (Paykit spec 8.1, "Cancelled before
//! delivery").

use std::sync::Arc;

use paykit_sdk::{
    MessageDelivery, PayOptions, PayOutcome, PayeeStatus, Paykit, PaykitConfig, RequestDraft,
    RequestStatus, SentRequest,
};
use pubky_dispatch_client::app::{AppEvent, UserConfirmed};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_core::enc::b64;
use serde_json::{json, Value};

use crate::common::{draft, request_from, store, World, HOUR_MS};

/// Alice's wallet, which hasn't invited bob: her Dispatch admits none of his messages.
async fn uninviting_wallet(w: &World) -> Paykit {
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
            shop.app_mut().receive(None).await.unwrap();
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
            shop.app_mut().receive(None).await.unwrap();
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
            shop.app_mut().receive(None).await.unwrap();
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
        shop.end_reconcile(UserConfirmed::new()).await.unwrap();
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
        shop.end_reconcile(UserConfirmed::new()).await.unwrap();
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
    assert!(ends(&shop.unacknowledged_events().await.unwrap(), &sent));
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
    // shop keeps it. Neither message goes once it settles.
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
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), 0);
}
