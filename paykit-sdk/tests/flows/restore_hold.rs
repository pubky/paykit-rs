//! The hold after a restore (Paykit spec 7.2, "What a restore loses"), one-time branch of
//! the conformance case `restore_stale_backup_cancellation_stop`: a backup can predate the
//! payee's cancellation of an open request. A restore with a clean held cursor resumes.
//! Otherwise the request waits for the payee's cancellation or the user's confirmation. How
//! far that hold reaches is in [`bound`], and what a restore over an installation keeps of its
//! holds in [`in_place`].

mod bound;
mod in_place;

use std::sync::Arc;

use paykit_sdk::{
    PayOptions, PayOutcome, Paykit, PaykitBackup, PaykitConfig, Rail, Refusal, RequestRef,
    RequestStatus,
};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_client::clock::Clock;

use crate::common::{
    as_listed, draft, list_version, pay_hanging, received_request, request_from, store,
    FinishRestore, World, HOUR_MS,
};
use crate::one_time::{is_cancelled_in_its_record, refuse_batches};
use pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;

/// Restore with an unknown held cursor to exercise the confirmation paths.
async fn restored(w: &World, backup: &PaykitBackup) -> Paykit {
    let mut app = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::restore_with_unknown_cursor(&mut app).await;
    app.reconcile().await.unwrap();
    app.finish_restore().await.unwrap();
    app
}

/// The record of bob's shop app the wallet holds for `paykit_request`.
async fn cancel(shop: &mut Paykit, request: &RequestRef) {
    let record = shop
        .payee_activity()
        .await
        .unwrap()
        .into_iter()
        .find(|a| a.request_hash == Some(request.request_hash))
        .unwrap()
        .record;
    shop.cancel_sent_request(&record, None).await.unwrap();
}

#[tokio::test]
async fn test_restore_hold_cancellation_resent_after_the_restore_stops_for_good() {
    let w = World::new();
    let (mut wallet, mut shop, request) = received_request(&w, "1").await;
    let backup = wallet.backup().await.unwrap();
    let backup = PaykitBackup::from_bytes(&backup.to_bytes().unwrap()).unwrap();
    // The restored copy has read and asked for re-sends before the later cancellation.
    // Otherwise its first read may take the cancellation directly and need no re-send.
    let mut app = restored(&w, &backup).await;
    // The payee cancels after the backup; the device that got it is lost before it could
    // write it into the record: its placement is refused, the one write its read makes, so
    // no refusal is left for the restored app's writes.
    cancel(&mut shop, &request).await;
    for _ in 0..1 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
                current: serde_json::Value::Null,
            });
    }
    let _ = wallet.receive(None).await;
    drop(wallet);
    // The restore asked bob to re-send from its backup's cursor time, and bob answers;
    // the cancellation stops the request for good (Paykit spec 7.2, 8.1).
    let answered = shop.receive(None).await.unwrap();
    assert!(answered.resends >= 1, "no re-send request reached bob");
    app.receive(None).await.unwrap();
    assert_eq!(
        app.request(&request).await.unwrap().status,
        RequestStatus::Cancelled
    );
    let refused = app
        .pay_request(&request, crate::common::over_hold(&app, &request).await)
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Cancelled));
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_restore_hold_asks_sent_once_when_the_finish_ends_reconcile_mode() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut app = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::restore_with_unknown_cursor(&mut app).await;
    // The finish asks the counterparty to re-send, once (Paykit spec 7.2).
    app.finish_restore().await.unwrap();
    let answered = shop.receive(None).await.unwrap();
    assert!(answered.resends >= 1, "no re-send request reached bob");
    app.receive(None).await.unwrap();
    assert_eq!(shop.receive(None).await.unwrap().resends, 0);
    assert_eq!(asks_to(&app, &w.bob_id()).await, 1);
}

#[tokio::test]
async fn test_restore_hold_kept_when_the_confirmed_payment_is_refused() {
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut app = restored(&w, &backup).await;
    // The user confirms, but the payment is refused before any attempt: the request has no
    // such endpoint. The confirmation ends nothing.
    let refused = app
        .pay_request(
            &request,
            crate::common::over_hold(&app, &request)
                .await
                .with_endpoint(crate::common::endpoint("btc-no-such-endpoint")),
        )
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::NoDestination(_))),
        "{refused:?}"
    );
    let refused = app
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(matches!(
        refused.refusal(),
        Some(Refusal::HeldAfterRestore { .. })
    ));
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_restore_hold_payee_silent_held_until_the_user_confirms() {
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    // Bob never answers the re-send request.
    let mut app = restored(&w, &backup).await;
    assert_eq!(
        app.request(&request).await.unwrap().status,
        RequestStatus::Held
    );
    let refused = app
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(matches!(
        refused.refusal(),
        Some(Refusal::HeldAfterRestore { .. })
    ));
    assert!(w.rail.all_executions().is_empty());
    // Once the user has seen the payee may have cancelled it, a manual payment goes on.
    let paid = app
        .pay_request(&request, crate::common::over_hold(&app, &request).await)
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
}

#[tokio::test]
async fn test_restore_hold_backup_after_the_stop_keeps_it_and_holds_the_rest() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let r1 = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let mut r3_draft = draft("3", w.clock.now_ms());
    r3_draft.payment_reference = paykit_lib::PaymentReference::new("order-3").unwrap();
    let r3 = request_from(&mut shop, w.alice_id(), r3_draft).await;
    wallet.receive(None).await.unwrap();
    // R1 is cancelled before the backup: the backup holds the stop.
    cancel(&mut shop, &r1).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut app = restored(&w, &backup).await;
    // R1 stays stopped, whatever the user confirms.
    let refused = app
        .pay_request(&r1, crate::common::over_hold(&app, &r1).await)
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Cancelled));
    // R3 is held until the user confirms it.
    let refused = app
        .pay_request(&r3, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(matches!(
        refused.refusal(),
        Some(Refusal::HeldAfterRestore { .. })
    ));
    let paid = app
        .pay_request(&r3, crate::common::over_hold(&app, &r3).await)
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_restore_hold_another_apps_record_write_stops_it() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let mut other_draft = draft("2", w.clock.now_ms());
    other_draft.payment_reference = paykit_lib::PaymentReference::new("order-2").unwrap();
    let other = request_from(&mut shop, w.alice_id(), other_draft).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    // The phone gets bob's cancellation of the first and writes it into its record.
    cancel(&mut shop, &request).await;
    phone.receive(None).await.unwrap();
    let mut app = restored(&w, &backup).await;
    // The record the phone wrote stops it: no confirmation overrides it.
    assert_eq!(
        app.request(&request).await.unwrap().status,
        RequestStatus::Cancelled
    );
    let refused = app
        .pay_request(&request, crate::common::over_hold(&app, &request).await)
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Cancelled));
    // The other is held, as every request open at the restore.
    assert_eq!(
        app.request(&other).await.unwrap().status,
        RequestStatus::Held
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_restore_hold_holds_a_request_first_seen_after_the_restore_until_confirmed() {
    // One bob makes a minute after the restore is within the clock tolerance of the hold's
    // bound: his clock may run ahead, so it is held like the others, and a manual payment
    // needs the user's confirmation (Paykit spec 7.2).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut app = restored(&w, &backup).await;
    w.clock.advance_ms(60_000);
    let after = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    app.receive(None).await.unwrap();
    assert_eq!(
        app.request(&after).await.unwrap().status,
        RequestStatus::Held
    );
    let refused = app
        .pay_request(&after, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(matches!(
        refused.refusal(),
        Some(Refusal::HeldAfterRestore { .. })
    ));
    let paid = app
        .pay_request(&after, crate::common::over_hold(&app, &after).await)
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
}

/// The next `n` batches at alice's Dispatch are refused for good.
fn refuse_writes(w: &World, n: usize) {
    for _ in 0..n {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
                current: serde_json::Value::Null,
            });
    }
}

/// `app` backed up, dropped and restored, as [`restored`] restores.
async fn restored_from(w: &World, mut app: Paykit) -> Paykit {
    let backup = app.backup().await.unwrap();
    let backup = PaykitBackup::from_bytes(&backup.to_bytes().unwrap()).unwrap();
    drop(app);
    restored(w, &backup).await
}

#[tokio::test]
async fn test_restore_hold_stop_kept_before_the_backup_stops_after_it() {
    // The payee's cancellation is kept, its placement refused, when the backup is taken:
    // the restore carries the stop, which refuses the request for good, confirmed or not.
    let w = World::new();
    let (mut wallet, mut shop, request) = received_request(&w, "1").await;
    cancel(&mut shop, &request).await;
    refuse_writes(&w, 1);
    let _ = wallet.receive(None).await;
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"kc/")
            .await
            .unwrap()
            .len(),
        1
    );
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    // The restored app's placement is refused too, so only the carried stop refuses.
    let mut app = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::first_client_read(&mut app).await;
    refuse_writes(&w, 3);
    app.receive(None).await.unwrap();
    reconciled(&mut app).await;
    let refused = app
        .pay_request(&request, crate::common::over_hold(&app, &request).await)
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Cancelled));
    app.receive(None).await.unwrap();
    assert_eq!(
        app.request(&request).await.unwrap().status,
        RequestStatus::Cancelled
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_restore_hold_stop_placed_before_the_backup_survives_the_request_sent_again() {
    // The cancellation is placed before the backup. After the restore the payee sends the
    // request again: the record keeps the stop.
    let w = World::new();
    let (mut wallet, mut shop, request) = received_request(&w, "1").await;
    cancel(&mut shop, &request).await;
    wallet.receive(None).await.unwrap();
    let mut app = restored_from(&w, wallet).await;
    crate::common::send_request_again(&w, &mut shop, &request).await;
    app.receive(None).await.unwrap();
    assert_eq!(
        app.request(&request).await.unwrap().status,
        RequestStatus::Cancelled
    );
    let refused = app
        .pay_request(&request, crate::common::over_hold(&app, &request).await)
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Cancelled));
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_restore_hold_rejected_request_stays_rejected_after_it_is_sent_again() {
    // The user rejected the request before the backup; re-sent after the restore, it stays
    // rejected and is never paid.
    let w = World::new();
    let (mut wallet, mut shop, request) = received_request(&w, "1").await;
    wallet.reject_request(&request, None).await.unwrap();
    let mut app = restored_from(&w, wallet).await;
    crate::common::send_request_again(&w, &mut shop, &request).await;
    app.receive(None).await.unwrap();
    assert_eq!(
        app.request(&request).await.unwrap().status,
        RequestStatus::Rejected
    );
    let refused = app
        .pay_request(&request, crate::common::over_hold(&app, &request).await)
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Rejected));
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_restore_hold_resolved_attempt_never_dispatched_again() {
    // The user resolved the attempt `failed` before the backup: a resume after the restore
    // hands off nothing again, and the claim keeps the resolution.
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    let attempt_id = pay_hanging(&w, &mut wallet, &request).await;
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            paykit_sdk::Resolution::Failed,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    let mut app = restored_from(&w, wallet).await;
    assert!(app.resume_payments().await.unwrap().is_empty());
    assert_eq!(w.rail.executions(&attempt_id), 1);
    assert_eq!(
        app.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Finished
    );
    let read = app
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        read.view.attempt(&attempt_id.to_bytes()).unwrap().outcome,
        pubky_dispatch_core::claims::Outcome::Failed
    );
}

#[tokio::test]
async fn test_restore_hold_confirmation_is_asked_again_after_another_restore() {
    // A user's confirmation of a held request belongs to the restore it answered (`hc/` is
    // never backed up): each restore holds the open requests again until the payee re-sends
    // or the user confirms (Paykit spec 7.2, "What a restore loses").
    let w = World::new();
    let (wallet, _shop, request) = received_request(&w, "1").await;
    let mut app = restored_from(&w, wallet).await;
    w.rail.next(paykit_sdk::rail::Behaviour::Refuse);
    let failed = app
        .pay_request(&request, crate::common::over_hold(&app, &request).await)
        .await
        .outcome
        .unwrap();
    assert!(matches!(failed, PayOutcome::Failed { .. }), "{failed:?}");
    assert_eq!(
        app.request(&request).await.unwrap().status,
        RequestStatus::Open
    );
    let app = restored_from(&w, app).await;
    assert_eq!(
        app.request(&request).await.unwrap().status,
        RequestStatus::Held
    );
}

/// A `missed` item at alice's dispatch: entries accepted in the last second were deleted before
/// the wallet read them (Dispatch spec 8.2).
pub(crate) fn missed(w: &World) {
    let now = w.clock.now_ms();
    w.alice.dispatch().push_missed(1, now - 1_000, now);
}

/// Fail Paykit's own listing at the end of the next receive, after a `missed` item: the
/// client's listing after the item, of the wallet's four collections, goes through first. A
/// listing that fails inside the client's read fails the read.
fn fail_paykit_listing(w: &World) {
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "records?collection".into(),
            after: 4,
        });
}

#[tokio::test]
async fn test_request_to_answer_lists_the_records_that_a_read_waits_for() {
    // The listing after a `missed` item gets no answer. A mere read of the request waits for it,
    // and the call before an answer makes it, as the answer would.
    let w = World::new();
    let (mut wallet, mut shop, request) = received_request(&w, "1").await;
    missed(&w);
    fail_paykit_listing(&w);
    let read = wallet.receive(None).await.unwrap();
    assert!(read.records_unlisted.is_some());
    let waits = Some(Refusal::NotNow(paykit_sdk::NotNowReason::RecordsNotListed));
    let unread = wallet.request(&request).await.unwrap_err();
    assert_eq!(unread.refusal(), waits.as_ref());

    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "records?collection".into(),
            after: 0,
        });
    let unlisted = wallet.request_to_answer(&request).await.unwrap_err();
    assert_eq!(unlisted.refusal(), waits.as_ref());

    let asked = wallet.request_to_answer(&request).await.unwrap();
    assert_eq!(asked.request, request);
    assert!(!asked.recurring);
    assert!(wallet.request(&request).await.unwrap() == asked);
    // It answers nothing by itself.
    wallet.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    let sent = shop.payee_activity().await.unwrap();
    assert!(sent[0].stopped_by.is_none());
}

#[tokio::test]
async fn test_request_to_answer_makes_the_first_read_a_restore_owes() {
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let rail = Arc::clone(&w.rail) as Arc<dyn Rail>;
    let env = w.env(&w.alice, store());
    let restored = Paykit::restore(env, PaykitConfig::default(), &backup, rail, w.timer());
    let mut restored = restored.await.unwrap();
    assert!(restored.request(&request).await.is_err());
    // A first read that fails is the call's error, as it is the answer's.
    let lose_the_read = || {
        let path = "/feed".into();
        let fault = pubky_dispatch_client::testing::Fault::Unreachable { path, after: 0 };
        w.alice.dispatch().fail_next(fault);
    };
    lose_the_read();
    let of_the_answer = restored.reject_request(&request, None).await.unwrap_err();
    lose_the_read();
    let error = restored.request_to_answer(&request).await.unwrap_err();
    assert_eq!(error.to_string(), of_the_answer.to_string());

    let asked = restored.request_to_answer(&request).await.unwrap();
    assert_eq!(asked.request, request);
}

#[tokio::test]
async fn test_restore_hold_missed_item_holds_an_open_request_until_the_user_confirms() {
    // A payee's cancellation may be among the entries a `missed` item tells of: every open
    // request is held as after a restore (Paykit spec 7.2).
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Open
    );
    missed(&w);
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Held
    );
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(matches!(
        refused.refusal(),
        Some(Refusal::HeldAfterRestore { .. })
    ));
    assert!(w.rail.all_executions().is_empty());
    let paid = wallet
        .pay_request(&request, crate::common::over_hold(&wallet, &request).await)
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
}

#[tokio::test]
async fn test_restore_hold_missed_item_holds_a_repeat_until_the_user_confirms() {
    // A payment is in flight on a method that is idempotent and keeps no history, so a
    // resume repeats it. The user confirmed the request before; then a `missed` item comes:
    // that confirmation releases nothing, and the repeat is withheld, the attempt left open,
    // until the user confirms again.
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    missed(&w);
    wallet.receive(None).await.unwrap();
    let earlier = crate::common::held(&wallet, &request).await;
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(
            &request,
            PayOptions::default().with_possibly_cancelled_confirmed(earlier.clone()),
        )
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true),
    );
    wallet
        .confirm_possibly_cancelled(&request, &earlier, UserConfirmed::new())
        .await
        .unwrap();
    missed(&w);
    wallet.receive(None).await.unwrap();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
        "{resumed:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Paying
    );
    wallet
        .confirm_possibly_cancelled(
            &request,
            &crate::common::held(&wallet, &request).await,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    // Repeated: the method is called again for the same attempt.
    wallet.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&attempt_id), 2);
}

#[tokio::test]
async fn test_restore_hold_confirming_a_request_not_held_refused_as_not_found() {
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    missed(&w);
    wallet.receive(None).await.unwrap();
    let held = crate::common::held(&wallet, &request).await;
    let unknown = RequestRef {
        payee: w.bob_id(),
        request_hash: [9; 32],
    };
    let refused = wallet
        .confirm_possibly_cancelled(&unknown, &held, UserConfirmed::new())
        .await
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::NotFound));
}

#[tokio::test]
async fn test_restore_hold_confirming_a_request_missing_from_a_copy_not_listed_refused_as_not_now()
{
    // After a `missed` item whose listing fails, bob's request is missing from the copy,
    // which may lack records: the confirmation is refused as not now, not as no request.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let known = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    missed(&w);
    wallet.receive(None).await.unwrap();
    let held = crate::common::held(&wallet, &known).await;
    missed(&w);
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    fail_paykit_listing(&w);
    let got = wallet.receive(None).await.unwrap();
    assert!(got.records_unlisted.is_some(), "{got:?}");
    let refused = wallet
        .confirm_possibly_cancelled(&request, &held, UserConfirmed::new())
        .await
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::NotNow(_))),
        "{refused:?}"
    );
}

/// Whether `wallet` keeps the mark of records not listed since a `missed` item.
async fn missed_unlisted(wallet: &Paykit) -> bool {
    wallet
        .app()
        .protocol_scan("paykit", b"ml")
        .await
        .unwrap()
        .iter()
        .any(|(key, _)| key == b"ml")
}

#[tokio::test]
async fn test_restore_hold_missed_item_absence_decides_nothing_until_the_listing() {
    // A request comes after a `missed` item in one read: its record's absence from the copy
    // decides nothing, since the client lists again only at its next read. The entry is held;
    // Paykit's own listing at the end of the receive ends the mark, and the next read takes
    // the request (Paykit spec 8.1, "Records not listed yet").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    wallet.receive(None).await.unwrap();
    missed(&w);
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let got = wallet.receive(None).await.unwrap();
    assert!(got.applied.is_empty(), "{got:?}");
    assert!(wallet.requests().await.unwrap().is_empty());
    assert!(!missed_unlisted(&wallet).await);
    let got = wallet.receive(None).await.unwrap();
    assert_eq!(got.applied.len(), 1, "{got:?}");
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Held
    );
}

#[tokio::test]
async fn test_restore_hold_missed_item_mark_stays_until_paykit_lists() {
    // Paykit's listing at the end of the receive fails: the mark stays past the client's own
    // listing at the next read's start, and no list is complete until a listing of Paykit's own
    // ends it.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    wallet.receive(None).await.unwrap();
    missed(&w);
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    fail_paykit_listing(&w);
    let got = wallet.receive(None).await.unwrap();
    assert!(got.applied.is_empty(), "{got:?}");
    assert!(got.records_unlisted.is_some(), "{got:?}");
    assert!(missed_unlisted(&wallet).await);
    assert!(!wallet.requests().await.unwrap().complete);
    wallet.receive(None).await.unwrap();
    assert!(!missed_unlisted(&wallet).await);
    assert!(wallet.requests().await.unwrap().complete);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_restore_hold_missed_item_keeps_a_stop_past_30_days_until_paykit_lists() {
    // A stop kept for a request the wallet holds no record of is past its 30 days when a
    // `missed` item comes, and Paykit's listing fails: the absence decides nothing, so the
    // stop stays until a listing of Paykit's own, and goes then (Paykit spec 8.1).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let stops = async |wallet: &Paykit| {
        wallet
            .app()
            .protocol_scan("paykit", b"kc/")
            .await
            .unwrap()
            .len()
    };
    let body = paykit_lib::bodies::RequestReply {
        reason: None,
        label: None,
    }
    .to_body()
    .unwrap();
    w.inject(
        &w.bob,
        "shop",
        &w.alice,
        &[wallet.app_id()],
        "paykit.payment_request_cancellation",
        vec![[7; 32]],
        body,
    );
    wallet.receive(None).await.unwrap();
    assert_eq!(stops(&wallet).await, 1);
    w.clock
        .advance_ms(paykit_sdk::KEPT_MESSAGE_MS + pubky_dispatch_core::records::DAY_MS);
    missed(&w);
    fail_paykit_listing(&w);
    let got = wallet.receive(None).await.unwrap();
    assert!(got.records_unlisted.is_some(), "{got:?}");
    assert_eq!(stops(&wallet).await, 1);
    wallet.receive(None).await.unwrap();
    assert_eq!(stops(&wallet).await, 0);
}

/// Bob's request of `reference`, signed now by his shop for alice, not sent yet.
fn signed_request(w: &World, reference: &str) -> pubky_dispatch_core::message::MessagePlaintext {
    signed_until(w, reference, None)
}

/// [`signed_request`], expiring at `expires_at`, a timestamp as the wire writes it.
fn signed_until(
    w: &World,
    reference: &str,
    expires_at: Option<&str>,
) -> pubky_dispatch_core::message::MessagePlaintext {
    let body = serde_json::json!({
        "amount": { "asset": "btc", "value": "1" },
        "payment_reference": reference,
        "proposal_expires_at": expires_at,
        "payment_endpoints": { "btc-lightning-bolt11": "lnbc1invoice" }
    });
    let serde_json::Value::Object(body) = body else {
        unreachable!()
    };
    w.sign_as(
        &w.bob,
        "shop",
        &w.alice,
        "paykit.payment_request",
        vec![],
        body,
    )
}

/// The status the wallet shows for bob's request `plaintext`.
async fn status_of(
    w: &World,
    wallet: &Paykit,
    plaintext: &pubky_dispatch_core::message::MessagePlaintext,
) -> RequestStatus {
    let request = RequestRef {
        payee: w.bob_id(),
        request_hash: plaintext.hash(),
    };
    wallet.request(&request).await.unwrap().status
}

#[tokio::test]
async fn test_restore_hold_missed_item_holds_a_request_created_before_it_seen_after() {
    // A request bob created before a `missed` item reaches the wallet only after it: its
    // cancellation may have been among the entries missed, so it is held (Paykit spec 9).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let request = signed_request(&w, "order-1");
    missed(&w);
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(HOUR_MS);
    w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &request);
    wallet.receive(None).await.unwrap();
    assert_eq!(status_of(&w, &wallet, &request).await, RequestStatus::Held);
}

#[tokio::test]
async fn test_restore_hold_missed_item_holds_no_request_created_after_it() {
    // A request bob created past the item's last acceptance time plus the clock tolerance
    // can't have had its cancellation among the entries missed: it isn't held. One created
    // within the tolerance is.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    missed(&w);
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(CLOCK_TOLERANCE_MS - 1_000);
    let within = signed_request(&w, "order-1");
    w.clock.advance_ms(2_000);
    let after = signed_request(&w, "order-2");
    for request in [&within, &after] {
        w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], request);
    }
    wallet.receive(None).await.unwrap();
    assert_eq!(status_of(&w, &wallet, &within).await, RequestStatus::Held);
    assert_eq!(status_of(&w, &wallet, &after).await, RequestStatus::Open);
}

#[tokio::test]
async fn test_restore_hold_missed_item_pays_a_request_created_after_it_without_a_confirmation() {
    // On the pay path: a request bob creates and sends within the clock tolerance of the
    // item's last acceptance time still needs the user's confirmation, by hand and as a
    // payment started automatically. One created at that time plus the tolerance, or later,
    // isn't earlier than it, and is paid with no confirmation (Paykit spec 7.2, "What a
    // `missed` item loses").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    missed(&w);
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(CLOCK_TOLERANCE_MS - 1_000);
    let within = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    w.clock.advance_ms(1_000);
    let at_bound = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    w.clock.advance_ms(1_000);
    let after = request_from(&mut shop, w.alice_id(), draft("3", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    for automatic in [false, true] {
        let refused = if automatic {
            wallet
                .pay_request_automatically(&within, PayOptions::default())
                .await
        } else {
            wallet.pay_request(&within, PayOptions::default()).await
        }
        .outcome
        .unwrap_err();
        assert!(
            matches!(refused.refusal(), Some(Refusal::HeldAfterRestore { .. })),
            "{automatic}: {refused:?}"
        );
    }
    let paid = wallet
        .pay_request(&at_bound, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    let paid = wallet
        .pay_request_automatically(&after, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_executions().len(), 2);
}

#[tokio::test]
async fn test_restore_hold_missed_item_holds_a_request_held_at_it_whatever_its_creation_time() {
    // A request the wallet held when the item came stays held, even one whose payee's clock
    // ran ahead, its creation time later than the item's.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let now = w.clock.now_ms();
    w.clock.set_ms(now + pubky_dispatch_core::records::DAY_MS);
    let ahead = signed_request(&w, "order-1");
    w.clock.set_ms(now);
    w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &ahead);
    wallet.receive(None).await.unwrap();
    assert_eq!(status_of(&w, &wallet, &ahead).await, RequestStatus::Open);
    missed(&w);
    wallet.receive(None).await.unwrap();
    assert_eq!(status_of(&w, &wallet, &ahead).await, RequestStatus::Held);
}

/// How many `resend_request`s `app` sent `to`.
async fn asks_to(app: &Paykit, to: &[u8; 32]) -> usize {
    crate::common::asked(app, to).await.len()
}

#[tokio::test]
async fn test_restore_hold_missed_item_asks_the_payee_of_an_open_request_another_app_recorded() {
    // Bob's request reaches only alice's phone, which records it; the wallet holds the
    // record but never received the request itself. After a `missed` item the wallet asks
    // bob to send again: he is the counterparty of an open request it holds (Paykit spec 9).
    // Bob shares his list with the phone first, so his Dispatch admits alice's messages.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[phone.app_id()], list_version(1, 1))
        .await;
    let request = signed_request(&w, "order-1");
    w.deliver(&w.bob, "shop", &w.alice, &[phone.app_id()], &request);
    phone.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(status_of(&w, &wallet, &request).await, RequestStatus::Open);
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"peer/")
        .await
        .unwrap()
        .is_empty());
    missed(&w);
    wallet.receive(None).await.unwrap();
    let asked = crate::common::asked(&wallet, &w.bob_id()).await;
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(asked[0].0.is_some(), "{asked:?}");
}

#[tokio::test]
async fn test_restore_hold_missed_item_asks_the_payee_of_a_cancelled_request_being_paid() {
    // The phone's payment of bob's request is open when his cancellation comes, and the wallet
    // can't record that yet. It shows the request cancelled, but the payment isn't over: after
    // a `missed` item it asks bob to send again all the same (Paykit spec 7.2).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    pay_hanging(&w, &mut phone, &request).await;
    wallet.receive(None).await.unwrap();
    let shown = as_listed(&wallet, &request).await.status;
    assert_eq!(shown, RequestStatus::BeingHandledByOtherWallet);
    let record = shop.payee_activity().await.unwrap()[0].record;
    shop.cancel_sent_request(&record, None).await.unwrap();
    missed(&w);
    refuse_batches(&w, 1);
    wallet.receive(None).await.unwrap();
    assert!(!is_cancelled_in_its_record(&wallet, &request).await);
    let shown = as_listed(&wallet, &request).await.status;
    assert_eq!(shown, RequestStatus::Cancelled);
    assert_eq!(asks_to(&wallet, &w.bob_id()).await, 1);
}

#[tokio::test]
async fn test_restore_hold_missed_item_asks_no_counterparty_of_a_closed_request() {
    // The wallet rejected bob's only request: nothing of his is open, so a `missed` item asks
    // him nothing, though he has Paykit activity with the wallet.
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    wallet.reject_request(&request, None).await.unwrap();
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"peer/")
            .await
            .unwrap()
            .len(),
        1
    );
    missed(&w);
    wallet.receive(None).await.unwrap();
    assert_eq!(asks_to(&wallet, &w.bob_id()).await, 0);
    // The mark is spent: a later receive asks nothing either.
    wallet.receive(None).await.unwrap();
    assert_eq!(asks_to(&wallet, &w.bob_id()).await, 0);
}

#[tokio::test]
async fn test_restore_hold_missed_item_at_the_payee_asks_the_payer_of_an_open_request() {
    // The wallet paid bob's request; his shop holds its record, the proof received and no
    // receipt sent. A `missed` item at bob's Dispatch asks alice to send again.
    let w = World::new();
    let (mut wallet, mut shop, request) = received_request(&w, "1").await;
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    shop.receive(None).await.unwrap();
    let now = w.clock.now_ms();
    w.bob.dispatch().push_missed(1, now - 1_000, now);
    shop.receive(None).await.unwrap();
    assert_eq!(asks_to(&shop, &w.alice_id()).await, 1);
}

#[tokio::test]
async fn test_restore_hold_missed_item_asks_wait_while_the_records_are_not_listed() {
    // Paykit's listing after the item fails: the copy may lack records, so the asks wait,
    // and go once a later receive lists them.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    missed(&w);
    fail_paykit_listing(&w);
    let got = wallet.receive(None).await.unwrap();
    assert!(got.records_unlisted.is_some(), "{got:?}");
    assert_eq!(asks_to(&wallet, &w.bob_id()).await, 0);
    wallet.receive(None).await.unwrap();
    assert_eq!(asks_to(&wallet, &w.bob_id()).await, 1);
}

#[tokio::test]
async fn test_restore_hold_missed_item_mark_naming_another_time_refused_as_corrupt() {
    // A `missed` item's mark whose value isn't the time its key names is a corrupt store:
    // the receive fails rather than ask from the wrong time and drop the mark (Paykit spec 9).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let key = format!("mi/{:020}", 5);
    let value = serde_json::to_vec(&serde_json::json!({ "v": 11, "d": 0 })).unwrap();
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: key.clone().into_bytes(),
                value,
            }],
        )
        .await
        .unwrap();
    let failed = wallet.receive(None).await.unwrap_err();
    assert!(crate::common::is_corrupt(&failed), "{failed:?}");
    assert!(crate::common::asked(&wallet, &w.bob_id()).await.is_empty());
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"mi/")
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn test_restore_hold_missed_item_confirmed_is_held_again_by_a_restore() {
    // The user confirmed a request a `missed` item held. A restore from a backup taken then
    // holds it again, as such a restore holds every request open at it (Paykit spec 7.2): a
    // confirmation belongs to the hold it ended, and a backup carries none.
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    missed(&w);
    wallet.receive(None).await.unwrap();
    wallet
        .confirm_possibly_cancelled(
            &request,
            &crate::common::held(&wallet, &request).await,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Open
    );
    let mut wallet = restored_from(&w, wallet).await;
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Held
    );
}

#[tokio::test]
async fn test_restore_hold_missed_item_asks_sent_not_sent_again_by_a_restore() {
    // A `missed` item's ask to bob went, and its mark with it. A restore from a backup taken
    // then asks bob from the restore's own time as its reconcile ends, and never the item's
    // ask again.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    missed(&w);
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(asks_to(&wallet, &w.bob_id()).await, 1);
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"mi/")
        .await
        .unwrap()
        .is_empty());
    // The restore's own ask goes as its reconcile ends.
    let mut wallet = restored_from(&w, wallet).await;
    let before = asks_to(&wallet, &w.bob_id()).await;
    // The restore's own ask alone: the store is new, and holds none sent before it.
    assert_eq!(before, 1);
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(asks_to(&wallet, &w.bob_id()).await, before);
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"mi/")
        .await
        .unwrap()
        .is_empty());
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"ask/")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn test_restore_hold_missed_item_listing_failing_in_the_read_fails_the_receive() {
    // The client lists right after a `missed` item, inside its read, before it hands over
    // any later entry (Dispatch spec 8.2): a listing that fails there fails the read, and the
    // receive returns its error, the request after the item not taken. The next receive
    // lists first and takes it.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    wallet.receive(None).await.unwrap();
    missed(&w);
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "records?collection".into(),
            after: 0,
        });
    assert!(wallet.receive(None).await.is_err());
    // The item was passed: the records count as not listed by Paykit since.
    assert!(wallet
        .app()
        .protocol_get("paykit", b"ml")
        .await
        .unwrap()
        .is_some());
    let mut applied = Vec::new();
    for _ in 0..2 {
        applied.extend(wallet.receive(None).await.unwrap().applied);
    }
    assert_eq!(applied.len(), 1, "{applied:?}");
    assert!(wallet
        .app()
        .protocol_get("paykit", b"ml")
        .await
        .unwrap()
        .is_none());
    assert!(wallet.request(&request).await.is_ok());
}

#[tokio::test]
async fn test_restore_hold_missed_item_bounded_by_its_last_acceptance_time() {
    // The item's last acceptance time is an hour before the read: a request bob created
    // since, past that time plus the clock tolerance, can't have had its cancellation among
    // the entries missed and isn't held, though the read's service time is later. One
    // created at the item's last time is held.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let now = w.clock.now_ms();
    w.alice
        .dispatch()
        .push_missed(1, now - 2 * HOUR_MS, now - HOUR_MS);
    wallet.receive(None).await.unwrap();
    let after = signed_request(&w, "order-1");
    w.clock.set_ms(now - HOUR_MS);
    let within = signed_request(&w, "order-2");
    w.clock.set_ms(now);
    for request in [&within, &after] {
        w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], request);
    }
    wallet.receive(None).await.unwrap();
    assert_eq!(status_of(&w, &wallet, &within).await, RequestStatus::Held);
    assert_eq!(status_of(&w, &wallet, &after).await, RequestStatus::Open);
}

/// The hold a `missed` item left, as the wallet keeps it: its bound, and whether its end
/// is still not known.
async fn missed_hold(wallet: &Paykit) -> (Option<u64>, bool) {
    let bound = wallet
        .app()
        .protocol_get("paykit", b"mh")
        .await
        .unwrap()
        .map(|bytes| {
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            value["d"]["bound_ms"].as_u64().unwrap()
        });
    let unknown = wallet
        .app()
        .protocol_get("paykit", b"mu")
        .await
        .unwrap()
        .is_some();
    (bound, unknown)
}

/// Bob's requests created at the read's time and an hour later, both first seen after it:
/// the first is held, the second, created past the read's service time plus the clock
/// tolerance, isn't.
async fn assert_bounded_by_the_read(w: &World, wallet: &mut Paykit, read_ms: u64) {
    w.clock.set_ms(read_ms);
    let within = signed_request(w, "order-1");
    w.clock.set_ms(read_ms + HOUR_MS);
    let after = signed_request(w, "order-2");
    for request in [&within, &after] {
        w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], request);
    }
    wallet.receive(None).await.unwrap();
    assert_eq!(status_of(w, wallet, &within).await, RequestStatus::Held);
    assert_eq!(status_of(w, wallet, &after).await, RequestStatus::Open);
}

#[tokio::test]
async fn test_restore_hold_held_cursor_gap_bounded_by_the_verified_service_time() {
    // The cursor the Dispatch holds is ahead of the wallet's position: the client hands the
    // gap as a `missed` item with no end, `u64::MAX` (Dispatch spec 8.3 "Ahead"). That is no
    // time: the hold's end is set as not known, and the receive bounds it by the service
    // time verified once its read completed, so a request created an hour later isn't held.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    wallet.receive(None).await.unwrap();
    let position = wallet.app().cursor().seq;
    // Four actual feed positions exist before another instance advances its cursor.
    let mut ahead = position;
    for _ in 0..4 {
        ahead = w
            .alice
            .dispatch()
            .push_missed(1, w.clock.now_ms(), w.clock.now_ms());
    }
    w.alice.dispatch().set_held_cursor(&wallet.app_id(), ahead);
    let read_ms = w.clock.now_ms();
    let report = wallet.receive(None).await.unwrap();
    assert!(
        matches!(
            report.report.held_cursor,
            Some(pubky_dispatch_client::app::HeldCursor::Ahead { .. })
        ),
        "{:?}",
        report.report.held_cursor
    );
    let verified = wallet.app().highest_service_time().unwrap();
    assert_eq!(missed_hold(&wallet).await, (Some(verified), false));
    // New entries follow the cursor the client adopted from the other instance.
    assert_bounded_by_the_read(&w, &mut wallet, read_ms).await;
}

#[tokio::test]
async fn test_restore_hold_owed_missed_call_with_no_end_bounded_by_the_verified_service_time() {
    // A gap's `missed` call the client kept owed, as it keeps one the protocol couldn't
    // answer, with no end, `u64::MAX`: the client makes it again at the next read with that
    // end. The hold's end is set as not known, and bounded by the service time verified at
    // that read.
    let w = World::new();
    let target = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&target)).await;
    let _shop = w.shop().await;
    wallet.receive(None).await.unwrap();
    let cursor = wallet.app().cursor();
    let owed = serde_json::json!({
        "v": pubky_dispatch_client::app::SCHEMA_VERSION,
        "d": { "to": ["paykit"], "call": { "Missed": {
            "read_at_ms": w.clock.now_ms(),
            "seq": cursor.seq,
            "entries": 0,
            "accepted_from_ms": w.clock.now_ms() - 1_000,
            "accepted_until_ms": u64::MAX,
        } } },
    });
    let mut batch = pubky_dispatch_client::store::WriteBatch::new();
    batch
        .put(
            &pubky_dispatch_client::store::client_namespace(&wallet.app_id()),
            format!("owed/{:020}/{:020}", cursor.generation, cursor.seq),
            serde_json::to_vec(&owed).unwrap(),
        )
        .unwrap();
    target.commit(batch).unwrap();
    let read_ms = w.clock.now_ms();
    wallet.receive(None).await.unwrap();
    let verified = wallet.app().highest_service_time().unwrap();
    assert_eq!(missed_hold(&wallet).await, (Some(verified), false));
    assert_bounded_by_the_read(&w, &mut wallet, read_ms).await;
}

#[tokio::test]
async fn test_restore_hold_held_cursor_gap_and_a_bounded_item_hold_to_the_later_bound() {
    // A gap with no end and a `missed` item whose end is an hour before the read, in one
    // read: the item's bound doesn't replace the gap's end not known, and the hold is bounded
    // by the later of the two, the read's service time. A request created half an hour
    // before the read, past the item's end plus the clock tolerance, is held.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    wallet.receive(None).await.unwrap();
    let position = wallet.app().cursor().seq;
    let now = w.clock.now_ms();
    // Four actual feed positions exist before another instance advances its cursor.
    let mut ahead = position;
    for _ in 0..4 {
        ahead = w
            .alice
            .dispatch()
            .push_missed(1, w.clock.now_ms(), w.clock.now_ms());
    }
    w.alice.dispatch().set_held_cursor(&wallet.app_id(), ahead);
    w.alice
        .dispatch()
        .push_missed(1, now - 2 * HOUR_MS, now - HOUR_MS);
    wallet.receive(None).await.unwrap();
    let verified = wallet.app().highest_service_time().unwrap();
    assert!(verified >= now, "{verified} {now}");
    assert_eq!(missed_hold(&wallet).await, (Some(verified), false));
    w.clock.set_ms(now - HOUR_MS / 2);
    let between = signed_request(&w, "order-1");
    w.clock.set_ms(now);
    w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &between);
    wallet.receive(None).await.unwrap();
    assert_eq!(status_of(&w, &wallet, &between).await, RequestStatus::Held);
}

/// Two `missed` items, the later one ending two hours before the first, handed in one read or
/// each in a read of its own after a reload: the hold keeps the first item's bound (Paykit
/// spec 7.2, "What a `missed` item loses"). A request created and accepted between the two
/// ends, whose cancellation may be among the entries the first item tells of, is held.
async fn assert_bound_not_lowered(one_read: bool) {
    let w = World::new();
    let target = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&target)).await;
    let _shop = w.shop().await;
    let now = w.clock.now_ms();
    w.alice
        .dispatch()
        .push_missed(1, now - 2 * HOUR_MS, now - HOUR_MS);
    if !one_read {
        wallet.receive(None).await.unwrap();
        assert_eq!(missed_hold(&wallet).await, (Some(now - HOUR_MS), false));
        let id = wallet.app_id();
        drop(wallet);
        wallet = w
            .load_on_clock(&w.alice, target, id, Arc::clone(&w.clock))
            .await;
    }
    w.alice
        .dispatch()
        .push_missed(1, now - 4 * HOUR_MS, now - 3 * HOUR_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(missed_hold(&wallet).await, (Some(now - HOUR_MS), false));
    w.clock.set_ms(now - 2 * HOUR_MS);
    let between = signed_request(&w, "order-1");
    w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &between);
    w.clock.set_ms(now);
    wallet.receive(None).await.unwrap();
    assert_eq!(status_of(&w, &wallet, &between).await, RequestStatus::Held);
}

#[tokio::test]
async fn test_restore_hold_missed_item_bound_not_lowered_by_a_later_item_in_one_read() {
    assert_bound_not_lowered(true).await;
}

#[tokio::test]
async fn test_restore_hold_missed_item_bound_not_lowered_by_a_later_item_after_a_reload() {
    assert_bound_not_lowered(false).await;
}

#[tokio::test]
async fn test_restore_hold_missed_item_bound_not_lowered_after_an_unknown_end_was_bounded() {
    // A gap with no end, bounded at its receive by the service time verified then, and a
    // `missed` item of a later read on the same handle that ends three hours earlier: the
    // hold keeps the bound the receive set (Paykit spec 7.2, "What a `missed` item loses").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    wallet.receive(None).await.unwrap();
    let position = wallet.app().cursor().seq;
    let now = w.clock.now_ms();
    // Four actual feed positions exist before another instance advances its cursor. Their
    // items end hours before the read, so only the bound the receive sets reaches it.
    let mut ahead = position;
    for _ in 0..4 {
        ahead = w
            .alice
            .dispatch()
            .push_missed(1, now - 5 * HOUR_MS, now - 4 * HOUR_MS);
    }
    w.alice.dispatch().set_held_cursor(&wallet.app_id(), ahead);
    wallet.receive(None).await.unwrap();
    let verified = wallet.app().highest_service_time().unwrap();
    assert!(verified >= now, "{verified} {now}");
    assert_eq!(missed_hold(&wallet).await, (Some(verified), false));
    w.alice
        .dispatch()
        .push_missed(1, now - 4 * HOUR_MS, now - 3 * HOUR_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(missed_hold(&wallet).await, (Some(verified), false));
    w.clock.set_ms(now - HOUR_MS);
    let between = signed_request(&w, "order-1");
    w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &between);
    w.clock.set_ms(now);
    wallet.receive(None).await.unwrap();
    assert_eq!(status_of(&w, &wallet, &between).await, RequestStatus::Held);
}

#[tokio::test]
async fn test_restore_hold_missed_end_not_known_holds_every_open_request_until_bounded() {
    // The hold of an earlier item bounded at the start of time, and the end of a later one
    // not known, as a crash right after the commit that passed it leaves them: bob's open
    // request, created and accepted after that bound, is held until a read completes, and
    // stays held after it, accepted before the service time that read verified. The answer
    // the user gives to what they saw before that read counts: it is still the same hold.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    w.clock.advance_ms(HOUR_MS);
    let request = signed_request(&w, "order-1");
    w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &request);
    wallet.receive(None).await.unwrap();
    assert_eq!(status_of(&w, &wallet, &request).await, RequestStatus::Open);
    let kept = |value: serde_json::Value| {
        serde_json::to_vec(&serde_json::json!({ "v": 11, "d": value })).unwrap()
    };
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[
                pubky_dispatch_client::app::LocalWrite::Put {
                    key: b"he".to_vec(),
                    value: kept(serde_json::json!(pubky_dispatch_core::enc::b64(
                        &pubky_dispatch_core::enc::random_bytes::<16>().unwrap()
                    ))),
                },
                pubky_dispatch_client::app::LocalWrite::Put {
                    key: b"mh".to_vec(),
                    value: kept(serde_json::json!({ "bound_ms": 0 })),
                },
                pubky_dispatch_client::app::LocalWrite::Put {
                    key: b"mu".to_vec(),
                    value: kept(serde_json::json!(true)),
                },
            ],
        )
        .await
        .unwrap();
    assert_eq!(status_of(&w, &wallet, &request).await, RequestStatus::Held);
    let named = RequestRef {
        payee: w.bob_id(),
        request_hash: request.hash(),
    };
    let shown = crate::common::held(&wallet, &named).await;
    wallet.receive(None).await.unwrap();
    let verified = wallet.app().highest_service_time().unwrap();
    assert_eq!(missed_hold(&wallet).await, (Some(verified), false));
    assert_eq!(status_of(&w, &wallet, &request).await, RequestStatus::Held);
    wallet
        .confirm_possibly_cancelled(&named, &shown, UserConfirmed::new())
        .await
        .unwrap();
    assert_eq!(status_of(&w, &wallet, &request).await, RequestStatus::Open);
}

use pubky_dispatch_client::app::HeldCursor;

/// `backup` restored on `store`, as a host lets the held cursor judge the restore: the
/// newest identity.json confirmed and a first feed page read before anything else.
async fn restored_read_first(
    w: &World,
    backup: &PaykitBackup,
    store: Arc<dyn pubky_dispatch_client::store::StateStore>,
) -> Paykit {
    let mut app = Paykit::restore(
        w.env(&w.alice, store),
        PaykitConfig::default(),
        backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    app.receive(None).await.unwrap();
    app
}

/// Reconcile `app` and end reconcile mode.
async fn reconciled(app: &mut Paykit) {
    app.reconcile().await.unwrap();
    app.finish_restore().await.unwrap();
}

/// The restore's hold as Paykit keeps it (`p/rh`).
pub(crate) async fn restore_verdict(app: &Paykit) -> serde_json::Value {
    let raw = app
        .app()
        .protocol_get("paykit", b"rh")
        .await
        .unwrap()
        .unwrap();
    serde_json::from_slice::<serde_json::Value>(&raw).unwrap()["d"]["verdict"].clone()
}

/// Two requests from bob open in alice's wallet, and a backup taken with both, the wallet
/// dropped. Returns the shop, the requests, the backup, the wallet's App ID and its cursor's
/// `seq` at the backup.
pub(crate) async fn backed_up_with_requests(
    w: &World,
) -> (Paykit, [RequestRef; 2], PaykitBackup, [u8; 16], u64) {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let first = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let second = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    let id = wallet.app_id();
    let position = wallet.app().cursor().seq;
    drop(wallet);
    (shop, [first, second], backup, id, position)
}

/// The `manual_only` mark of each payer record `app` holds a value of (Paykit wire 5.3).
async fn manual_only_marks(app: &Paykit) -> Vec<bool> {
    let records = app.app().records_of("paykit.payer_activity").await.unwrap();
    records
        .iter()
        .filter_map(|record| record.content.value())
        .map(|value| {
            let value: serde_json::Value = serde_json::from_slice(value).unwrap();
            value["manual_only"] == serde_json::Value::Bool(true)
        })
        .collect()
}

#[tokio::test]
async fn test_restore_clean_resumes_without_a_hold() {
    // Nothing after the backup's position was passed: the held cursor shows the restore
    // clean, so the app holds nothing for it, asks nothing of the user, and asks bob to
    // re-send nothing.
    let w = World::new();
    let (mut shop, [first, second], backup, ..) = backed_up_with_requests(&w).await;
    let mut app = restored_read_first(&w, &backup, store()).await;
    assert_eq!(app.app().restore_held_cursor(), Some(HeldCursor::Clean));
    reconciled(&mut app).await;
    assert!(app
        .app()
        .records_of("paykit.block_floor")
        .await
        .unwrap()
        .is_empty());
    // Neither request is held or paid only by hand, nor does its record carry the mark.
    for request in [&first, &second] {
        let view = app.request(request).await.unwrap();
        assert_eq!(view.status, RequestStatus::Open, "{view:?}");
        assert!(!view.manual_only, "{view:?}");
    }
    let marks = manual_only_marks(&app).await;
    assert_eq!(marks.len(), 2, "{marks:?}");
    assert!(marks.iter().all(|marked| !marked), "{marks:?}");
    assert_eq!(shop.receive(None).await.unwrap().resends, 0);
    let paid = app
        .pay_request_automatically(&first, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(
        matches!(paid, PayOutcome::Paid { .. } | PayOutcome::Pending { .. }),
        "{paid:?}"
    );
    let paid = app
        .pay_request(&second, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    app.receive(None).await.unwrap();
    assert_eq!(shop.receive(None).await.unwrap().resends, 0);
}

/// The hold after a restore that isn't clean, as before: `request` held, by hand and
/// automatically, and bob asked to re-send.
async fn assert_held_as_before(app: &mut Paykit, shop: &mut Paykit, request: &RequestRef) {
    assert_eq!(
        app.request(request).await.unwrap().status,
        RequestStatus::Held
    );
    for automatic in [false, true] {
        let refused = if automatic {
            app.pay_request_automatically(request, PayOptions::default())
                .await
        } else {
            app.pay_request(request, PayOptions::default()).await
        }
        .outcome
        .unwrap_err();
        assert!(
            matches!(refused.refusal(), Some(Refusal::HeldAfterRestore { .. })),
            "{refused:?}"
        );
    }
    let answered = shop.receive(None).await.unwrap();
    assert!(answered.resends >= 1, "no re-send request reached bob");
}

#[tokio::test]
async fn test_restore_held_cursor_ahead_holds_as_before() {
    // Another instance passed entries after the backup's position: the held cursor is
    // ahead, and the restore holds as one that isn't clean.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let first = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    let position = wallet.app().cursor().seq;
    request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert!(wallet.app().cursor().seq > position);
    drop(wallet);
    let mut app = restored_read_first(&w, &backup, store()).await;
    assert!(matches!(
        app.app().restore_held_cursor(),
        Some(HeldCursor::Ahead { .. })
    ));
    reconciled(&mut app).await;
    assert_eq!(restore_verdict(&app).await, "not_clean");
    assert_held_as_before(&mut app, &mut shop, &first).await;
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_restore_held_cursor_unknown_holds_as_before() {
    // No page read yet: the verdict isn't known, and the hold is in force. Then the
    // restored app moves its cursor before its first page: the verdict is unknown, and the
    // restore holds as one that isn't clean.
    let w = World::new();
    let (mut shop, [first, _], backup, ..) = backed_up_with_requests(&w).await;
    let mut app = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_eq!(app.app().restore_held_cursor(), None);
    assert_eq!(restore_verdict(&app).await, "open");
    crate::common::restore_with_unknown_cursor(&mut app).await;
    app.app_mut().refresh_identity().await.unwrap();
    app.receive(None).await.unwrap();
    assert_eq!(app.app().restore_held_cursor(), Some(HeldCursor::Unknown));
    reconciled(&mut app).await;
    assert_eq!(restore_verdict(&app).await, "not_clean");
    assert_held_as_before(&mut app, &mut shop, &first).await;
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_restore_clean_verdict_ended_by_a_later_report_holds_again() {
    // A clean restore resumes; a later page, while the client still keeps the restore's
    // verdict, reports the cursor ahead of the app's own position, which ends the clean
    // verdict for an app whose devices don't share its cursor: the hold comes back as
    // after a restore that isn't clean.
    let w = World::new();
    let (mut shop, [first, _], backup, id, _) = backed_up_with_requests(&w).await;
    let mut app = restored_read_first(&w, &backup, store()).await;
    assert_eq!(restore_verdict(&app).await, "clean");
    let view = app.request(&first).await.unwrap();
    assert_eq!(view.status, RequestStatus::Open);
    assert!(!view.manual_only, "{view:?}");
    assert_eq!(shop.receive(None).await.unwrap().resends, 0);
    let position = app.app().cursor().seq;
    w.alice.dispatch().set_held_cursor(&id, position + 3);
    app.receive(None).await.unwrap();
    assert!(matches!(
        app.app().restore_held_cursor(),
        Some(HeldCursor::Ahead { .. })
    ));
    assert_eq!(restore_verdict(&app).await, "not_clean");
    // The restore's widening of the block marks comes back with the hold, its raise of the
    // block floor holding the request for payment by hand.
    assert!(app.request(&first).await.unwrap().manual_only);
    reconciled(&mut app).await;
    assert_held_as_before(&mut app, &mut shop, &first).await;
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_restore_clean_lift_lost_to_a_crash_leaves_the_hold() {
    // The client commits the clean verdict with the page; Paykit's lift is a commit of its
    // own after it, which fails here, as a crash between the two would leave it: the hold
    // stays in force, and the next load takes the verdict.
    let w = World::new();
    let (_shop, [first, _], backup, id, _) = backed_up_with_requests(&w).await;
    let base = store();
    let faulty = Arc::new(pubky_dispatch_client::store::FaultStore::new(
        Arc::clone(&base),
        pubky_dispatch_client::store::Fault::None,
    ));
    let mut app = Paykit::restore(
        w.env(
            &w.alice,
            Arc::clone(&faulty) as Arc<dyn pubky_dispatch_client::store::StateStore>,
        ),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    app.app_mut().refresh_identity().await.unwrap();
    app.app_mut().receive_and_look_up(None).await.unwrap();
    faulty.fail_put_once(b"p/paykit/rh");
    assert!(app.receive(None).await.is_err());
    assert_eq!(app.app().restore_held_cursor(), Some(HeldCursor::Clean));
    // The hold is in force: Paykit's verdict is still open.
    assert_eq!(restore_verdict(&app).await, "open");
    drop(app);
    let mut app = Paykit::load(
        w.env(&w.alice, base),
        PaykitConfig::default(),
        id,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    app.receive(None).await.unwrap();
    assert_eq!(restore_verdict(&app).await, "clean");
    reconciled(&mut app).await;
    assert_eq!(
        app.request(&first).await.unwrap().status,
        RequestStatus::Open
    );
}

#[tokio::test]
async fn test_restore_clean_keeps_the_hold_its_backup_held() {
    // A first restore isn't judged clean: it holds both requests, and the user confirms
    // the second. A backup of that state, restored clean, lifts nothing the backup held:
    // the first stays held, and the user's confirmation still releases the second.
    let w = World::new();
    let (_shop, [first, second], backup, ..) = backed_up_with_requests(&w).await;
    let mut app = restored(&w, &backup).await;
    assert_eq!(
        app.request(&first).await.unwrap().status,
        RequestStatus::Held
    );
    app.confirm_possibly_cancelled(
        &second,
        &crate::common::held(&app, &second).await,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    app.receive(None).await.unwrap();
    let backup = app.backup().await.unwrap();
    drop(app);
    let mut app = restored_read_first(&w, &backup, store()).await;
    assert_eq!(app.app().restore_held_cursor(), Some(HeldCursor::Clean));
    reconciled(&mut app).await;
    assert_eq!(restore_verdict(&app).await, "clean");
    assert_eq!(
        app.request(&first).await.unwrap().status,
        RequestStatus::Held
    );
    assert_eq!(
        app.request(&second).await.unwrap().status,
        RequestStatus::Open
    );
}

#[tokio::test]
async fn test_restore_hold_missed_item_holds_a_waiting_attempt_until_the_user_confirms() {
    // (i) of the handoff window: a `missed` item passes while the attempt waits before its
    // handoff, the payee's cancellation possibly among the entries lost. Told to go on, the
    // wallet submits nothing and keeps the attempt waiting until its user, shown that the
    // payee may have cancelled, confirms after the item; then the handoff goes once.
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request_staged(
            &request,
            PayOptions::default().with_orphan_after_s(2 * 86_400),
            |_staged| async { paykit_sdk::CommitOutcome::Pending },
        )
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    missed(&w);
    wallet.receive(None).await.unwrap();
    let held = wallet.fund_staged_attempt(attempt_id).await.unwrap_err();
    let Some(Refusal::HeldAfterRestore { held }) = held.refusal() else {
        panic!("{held:?}");
    };
    let held = (**held).clone();
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Pending { attempt_id: id, .. }] if *id == attempt_id),
        "{resumed:?}"
    );
    wallet
        .confirm_possibly_cancelled(&request, &held, UserConfirmed::new())
        .await
        .unwrap();
    let paid = wallet.fund_staged_attempt(attempt_id).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

/// A payment by hand waiting on a staged commit with the shortest `orphan_after`, held by a
/// `missed` item when `hold`, resumed once the method's longest time no longer fits before
/// its orphan age.
async fn resumed_past_the_window(hold: bool) {
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    let floor = paykit_sdk::orphan_floor_s(&w.rail.declaration());
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request_staged(
            &request,
            PayOptions::default().with_orphan_after_s(floor),
            |_staged| async { paykit_sdk::CommitOutcome::Pending },
        )
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    if hold {
        missed(&w);
        wallet.receive(None).await.unwrap();
    }
    w.clock.advance_ms(floor * 1000 - 1000);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Failed { attempt_id: id, .. }] if *id == attempt_id),
        "{resumed:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
}

#[tokio::test]
async fn test_restore_hold_waiting_attempt_past_its_window_written_failed_at_the_resume() {
    resumed_past_the_window(false).await;
}

#[tokio::test]
async fn test_restore_hold_held_waiting_attempt_past_its_window_written_failed_at_the_resume() {
    // A stop that ends the wait is judged before the hold.
    resumed_past_the_window(true).await;
}

#[tokio::test]
async fn test_restore_hold_staged_calls_refuse_a_restored_attempt_that_ended_unfunded() {
    // A staged attempt ended before its handoff, then the wallet is restored from a backup:
    // the entry came from the backup, so it is refused as a usage error, never answered
    // resolved (Paykit spec 7.2).
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request_staged(
            &request,
            PayOptions::default().with_orphan_after_s(2 * 86_400),
            |_staged| async { paykit_sdk::CommitOutcome::Pending },
        )
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    wallet
        .fail_staged_attempt(attempt_id, "not_found".into())
        .await
        .unwrap();
    let mut app = restored_from(&w, wallet).await;
    let usage = |error: &paykit_sdk::PaykitError| {
        matches!(error.refusal(), Some(paykit_sdk::Refusal::Usage(_)))
    };
    let funded = app.fund_staged_attempt(attempt_id).await.unwrap_err();
    assert!(usage(&funded), "{funded:?}");
    let failed = app
        .fail_staged_attempt(attempt_id, "again".into())
        .await
        .unwrap_err();
    assert!(usage(&failed), "{failed:?}");
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
}

#[tokio::test]
async fn test_restore_hold_restored_wait_stays_on_history_after_a_refused_resolution() {
    // A staged wait is backed up, then funded on the original wallet while the method keeps
    // the payment pending. The backup is restored, and the user's resolution of the
    // restored attempt is refused by the service. The restored entry came from the backup,
    // so it never ends unfunded: the resume asks the method, and once the payment settles
    // the claim is done, not failed (Paykit spec 7.2, "Starting to pay").
    for resolution in [
        paykit_sdk::Resolution::Failed,
        paykit_sdk::Resolution::Unknown,
        paykit_sdk::Resolution::Done,
    ] {
        let w = World::new();
        let (mut wallet, _shop, request) = received_request(&w, "1").await;
        let PayOutcome::Pending { attempt_id, .. } = wallet
            .pay_request_staged(
                &request,
                PayOptions::default().with_orphan_after_s(2 * 86_400),
                |_staged| async { paykit_sdk::CommitOutcome::Pending },
            )
            .await
            .outcome
            .unwrap()
        else {
            panic!("pending");
        };
        let obligation = wallet.payments().await.unwrap().remove(0).obligation;
        let backup = wallet.backup().await.unwrap();
        let backup = PaykitBackup::from_bytes(&backup.to_bytes().unwrap()).unwrap();
        w.rail.next(paykit_sdk::rail::Behaviour::Hang);
        let funded = wallet.fund_staged_attempt(attempt_id).await.unwrap();
        assert!(
            matches!(funded, PayOutcome::Pending { .. }),
            "{resolution:?}: {funded:?}"
        );
        assert_eq!(w.rail.pay_calls(&attempt_id), 1, "{resolution:?}");
        drop(wallet);
        let mut app = restored_read_first(&w, &backup, store()).await;
        // Neither staged call takes the restored wait, which may have been funded: both are
        // turned away, and nothing is paid again.
        let turned_away = |error: &paykit_sdk::PaykitError| {
            matches!(
                error.refusal(),
                Some(Refusal::Usage(_) | Refusal::RecoveryNeeded(_))
            )
        };
        let funded = app.fund_staged_attempt(attempt_id).await.unwrap_err();
        assert!(turned_away(&funded), "{resolution:?}: {funded:?}");
        let failed = app
            .fail_staged_attempt(attempt_id, "again".into())
            .await
            .unwrap_err();
        assert!(turned_away(&failed), "{resolution:?}: {failed:?}");
        assert_eq!(w.rail.pay_calls(&attempt_id), 1, "{resolution:?}");
        // The service refuses the batch, as it does an `unknown` before the orphan time.
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::Conflict,
                current: serde_json::Value::Null,
            });
        let refused = app
            .resolve_attempt(&obligation, attempt_id, resolution, UserConfirmed::new())
            .await;
        assert_eq!(
            refused
                .as_ref()
                .err()
                .and_then(paykit_sdk::PaykitError::code),
            Some(pubky_dispatch_core::http::ErrorCode::Conflict),
            "{resolution:?}: {refused:?}"
        );
        let asked = w.rail.lookups_asked(&attempt_id);
        let _ = app.resume_payments().await;
        assert!(
            w.rail.lookups_asked(&attempt_id) > asked,
            "{resolution:?}: the resume asks the method"
        );
        assert_ne!(
            app.request(&request).await.unwrap().status,
            RequestStatus::Paid,
            "{resolution:?}"
        );
        w.rail.settle(&attempt_id, true);
        let _ = app.resume_payments().await;
        assert_eq!(
            app.request(&request).await.unwrap().status,
            RequestStatus::Paid,
            "{resolution:?}"
        );
        assert_eq!(w.rail.pay_calls(&attempt_id), 1, "{resolution:?}");
    }
}

#[tokio::test]
async fn test_restore_hold_user_resolves_a_restored_wait() {
    // As above with nothing refused: the user's resolution of the restored wait, `done`
    // included, reaches the service and is written. The restored copy's staged flags are
    // settled before its acceptance is released (Paykit spec 7.2, 7.3).
    for resolution in [
        paykit_sdk::Resolution::Failed,
        paykit_sdk::Resolution::Unknown,
        paykit_sdk::Resolution::Done,
    ] {
        let w = World::new();
        let (mut wallet, _shop, request) = received_request(&w, "1").await;
        let PayOutcome::Pending { attempt_id, .. } = wallet
            .pay_request_staged(
                &request,
                PayOptions::default().with_orphan_after_s(2 * 86_400),
                |_staged| async { paykit_sdk::CommitOutcome::Pending },
            )
            .await
            .outcome
            .unwrap()
        else {
            panic!("pending");
        };
        let obligation = wallet.payments().await.unwrap().remove(0).obligation;
        let backup = wallet.backup().await.unwrap();
        let backup = PaykitBackup::from_bytes(&backup.to_bytes().unwrap()).unwrap();
        w.rail.next(paykit_sdk::rail::Behaviour::Hang);
        wallet.fund_staged_attempt(attempt_id).await.unwrap();
        drop(wallet);
        // `unknown` goes only once the attempt is orphaned.
        if resolution == paykit_sdk::Resolution::Unknown {
            w.clock.advance_ms(2 * 86_400_000 + 60_000);
        }
        let mut app = restored_read_first(&w, &backup, store()).await;
        app.resolve_attempt(&obligation, attempt_id, resolution, UserConfirmed::new())
            .await
            .unwrap_or_else(|error| panic!("{resolution:?}: {error:?}"));
        let entry = app
            .payments()
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.attempt_id == attempt_id)
            .unwrap();
        assert!(!entry.commit_pending, "{resolution:?}");
        assert_eq!(entry.stage, paykit_sdk::Stage::Finished, "{resolution:?}");
        assert_eq!(w.rail.pay_calls(&attempt_id), 1, "{resolution:?}");
        let read = app
            .app_mut()
            .read_claim(&obligation)
            .await
            .unwrap()
            .unwrap();
        let written = match resolution {
            paykit_sdk::Resolution::Done => pubky_dispatch_core::claims::Outcome::Done,
            paykit_sdk::Resolution::Failed => pubky_dispatch_core::claims::Outcome::Failed,
            _ => pubky_dispatch_core::claims::Outcome::Unknown,
        };
        assert_eq!(
            read.view.attempt(&attempt_id.to_bytes()).unwrap().outcome,
            written,
            "{resolution:?}"
        );
    }
}

/// `backup` restored over `storage`, in place when it holds an installation, out of reconcile.
async fn restored_on(
    w: &World,
    backup: &PaykitBackup,
    storage: Arc<dyn pubky_dispatch_client::store::StateStore>,
) -> Paykit {
    let mut app = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap_or_else(|error| panic!("the restore: {error:?}"));
    app.receive(None).await.unwrap();
    reconciled(&mut app).await;
    app
}

#[tokio::test]
async fn test_restore_hold_in_place_over_a_restored_copy_of_a_wait_another_app_resolved() {
    // A waiting payment is backed up; another own app marks it done once it is orphaned;
    // the wallet's resume ends the wait unfunded, and a second backup is taken. One backup is
    // restored and resumed, which keeps asking the method about the attempt its copy can't
    // tell was handed off; then the other is restored in place over it, in both orders. The
    // entry that ended unfunded was handed off by no copy, so the end stands beside those
    // facts, and the restore goes through (Paykit spec 7.2).
    for waiting_first in [true, false] {
        let w = World::new();
        let (mut wallet, _shop, request) = received_request(&w, "1").await;
        let PayOutcome::Pending { attempt_id, .. } = wallet
            .pay_request_staged(
                &request,
                PayOptions::default().with_orphan_after_s(2 * 86_400),
                |_staged| async { paykit_sdk::CommitOutcome::Pending },
            )
            .await
            .outcome
            .unwrap()
        else {
            panic!("pending");
        };
        let obligation = wallet.payments().await.unwrap().remove(0).obligation;
        let backed_up =
            |backup: PaykitBackup| PaykitBackup::from_bytes(&backup.to_bytes().unwrap()).unwrap();
        let waiting = backed_up(wallet.backup().await.unwrap());
        let mut phone = w.wallet("phone").await;
        phone.receive(None).await.unwrap();
        w.clock.advance_ms(2 * 86_400_000 + 60_000);
        phone
            .resolve_attempt(
                &obligation,
                attempt_id,
                paykit_sdk::Resolution::Done,
                UserConfirmed::new(),
            )
            .await
            .unwrap();
        wallet.resume_payments().await.unwrap();
        let ended = backed_up(wallet.backup().await.unwrap());
        drop(wallet);
        let (earlier, later) = if waiting_first {
            (&waiting, &ended)
        } else {
            (&ended, &waiting)
        };
        let storage: Arc<dyn pubky_dispatch_client::store::StateStore> = store();
        let mut app = restored_on(&w, earlier, Arc::clone(&storage)).await;
        app.resume_payments().await.unwrap();
        drop(app);
        let again = restored_on(&w, later, storage).await;
        let entry = again
            .payments()
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.attempt_id == attempt_id)
            .unwrap();
        assert!(!entry.commit_pending, "{waiting_first}");
        assert_eq!(entry.stage, paykit_sdk::Stage::Finished, "{waiting_first}");
        assert_eq!(w.rail.pay_calls(&attempt_id), 0, "{waiting_first}");
    }
}
