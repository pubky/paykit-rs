//! How far the hold after a restore reaches (Paykit spec 7.2, "What a restore loses"): up to
//! the service time verified at the first read that completes once the restore is known not
//! to be clean. A request made later is paid as any other; one the payee may have cancelled
//! unseen is held, whenever it comes.

use paykit_lib::allowances::TermsTime;
use paykit_lib::periods::{AnchoredRule, Recurrence, Unit};
use paykit_sdk::RequestView;
use pubky_dispatch_client::app::LocalWrite;
use pubky_dispatch_client::store::{Fault as StoreFault, FaultStore, StateStore};
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_core::message::MessagePlaintext;
use pubky_dispatch_core::records::{Inbox, DAY_MS};
use serde_json::{json, Value};

use super::*;

/// The restore's hold as `app` keeps it (`p/rh`), its envelope included.
async fn kept_hold(app: &Paykit) -> Value {
    let raw = app.app().protocol_get("paykit", b"rh").await.unwrap();
    serde_json::from_slice(&raw.unwrap()).unwrap()
}

/// The bounds `app` keeps: of its own restore's hold, and of an earlier one its backup held.
/// Both members are there, whether set or not.
async fn bounds(app: &Paykit) -> (Option<u64>, Option<u64>) {
    let hold = kept_hold(app).await;
    let bound = |name: &str| {
        let value = hold["d"].get(name).expect(name);
        assert!(value.is_null() || value.is_u64(), "{name}: {value}");
        value.as_u64()
    };
    (bound("bound_ms"), bound("earlier_bound_ms"))
}

/// Take the bound of `app`'s own hold away, as a crash after the commit that took the
/// restore's verdict, and before the one that bounds the hold, leaves it.
async fn unbound(app: &mut Paykit) {
    let mut hold = kept_hold(app).await;
    assert_eq!(hold["d"]["verdict"], "not_clean");
    hold["d"]["bound_ms"] = Value::Null;
    put_hold(app, &hold).await;
}

async fn put_hold(app: &mut Paykit, hold: &Value) {
    app.app_mut()
        .protocol_commit(
            "paykit",
            &[LocalWrite::Put {
                key: b"rh".to_vec(),
                value: serde_json::to_vec(hold).unwrap(),
            }],
        )
        .await
        .unwrap();
}

/// `app` stopped, and loaded again from `storage`, as after the process ended.
async fn reloaded(w: &World, app: Paykit, storage: Arc<dyn StateStore>) -> Paykit {
    let id = app.app_id();
    drop(app);
    w.load_on_clock(&w.alice, storage, id, Arc::clone(&w.clock))
        .await
}

/// [`restored`], on `storage`.
async fn restored_into(w: &World, backup: &PaykitBackup, storage: Arc<dyn StateStore>) -> Paykit {
    let mut app = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::restore_with_unknown_cursor(&mut app).await;
    reconciled(&mut app).await;
    app
}

/// Bob's request of `reference`, signed at `created_ms`, whatever the time is now.
fn signed_at(w: &World, reference: &str, created_ms: u64) -> MessagePlaintext {
    let now = w.clock.now_ms();
    w.clock.set_ms(created_ms);
    let request = signed_request(w, reference);
    w.clock.set_ms(now);
    request
}

/// Bob's hourly request of `reference`, signed at `created_ms`, whatever the time is now.
fn recurring_at(w: &World, reference: &str, created_ms: u64) -> MessagePlaintext {
    let start = created_ms / 1_000 * 1_000;
    let rule = AnchoredRule::new(start, 1, Unit::Hour).unwrap();
    let body = json!({
        "amount": { "asset": "btc", "value": "1" },
        "payment_reference": reference,
        "proposal_expires_at": null,
        "payment_endpoints": { "btc-lightning-bolt11": "lnbc1invoice" },
        "recurrence": Recurrence::new(rule, start, None).unwrap().to_json(),
    });
    let now = w.clock.now_ms();
    w.clock.set_ms(created_ms);
    let request = w.sign_as(
        &w.bob,
        "shop",
        &w.alice,
        "paykit.payment_request",
        vec![],
        body.as_object().cloned().unwrap(),
    );
    w.clock.set_ms(now);
    request
}

/// `request` accepted by the inbox of `app` now, and read.
async fn delivered(w: &World, app: &mut Paykit, request: &MessagePlaintext) {
    w.deliver(&w.bob, "shop", &w.alice, &[app.app_id()], request);
    app.receive(None).await.unwrap();
}

/// A payment of `request`, by hand or automatic, is refused for the hold.
async fn refused_as_held(app: &mut Paykit, request: &RequestRef) {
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
            "automatic {automatic}: {refused:?}"
        );
    }
}

#[tokio::test]
async fn test_restore_hold_bound_leaves_a_request_created_after_it_payable() {
    // Bob's requests after a restore that isn't clean: one created just before the bound
    // plus the clock tolerance is held, by hand and automatically. One created at that time
    // or later can't have been cancelled before the restore: it shows no hold, and is paid
    // with no confirmation, automatically too. What the backup held stays held.
    let w = World::new();
    let (mut shop, [first, second], backup, ..) = backed_up_with_requests(&w).await;
    let mut app = restored(&w, &backup).await;
    let read_ms = w.clock.now_ms();
    w.clock.set_ms(read_ms + CLOCK_TOLERANCE_MS - 1);
    let within = request_from(&mut shop, w.alice_id(), draft("3", w.clock.now_ms())).await;
    w.clock.advance_ms(1);
    let at_bound = request_from(&mut shop, w.alice_id(), draft("4", w.clock.now_ms())).await;
    w.clock.advance_ms(HOUR_MS);
    let after = request_from(&mut shop, w.alice_id(), draft("5", w.clock.now_ms())).await;
    app.receive(None).await.unwrap();
    for request in [&first, &second, &within] {
        assert_eq!(
            app.request(request).await.unwrap().status,
            RequestStatus::Held
        );
        refused_as_held(&mut app, request).await;
    }
    assert!(w.rail.all_executions().is_empty());
    for request in [&at_bound, &after] {
        let view = app.request(request).await.unwrap();
        assert_eq!(view.status, RequestStatus::Open, "{view:?}");
        assert!(view.held.is_none(), "{view:?}");
    }
    let paid = app
        .pay_request(&at_bound, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    let paid = app
        .pay_request_automatically(&after, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_executions().len(), 2);
}

#[tokio::test]
async fn test_restore_hold_bound_covers_what_the_lost_installation_may_have_seen_cancelled() {
    // Whatever date bob gives a request, one the inbox accepted before the bound is held:
    // one in the backup, and one accepted after the backup and before the restore, both
    // dated a day ahead. So is one he made before the restore and sends again an hour after
    // it. A new one isn't.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let ahead = w.clock.now_ms() + DAY_MS;
    let known = signed_at(&w, "order-1", ahead);
    let between = signed_at(&w, "order-2", ahead);
    let old = signed_request(&w, "order-3");
    delivered(&w, &mut wallet, &known).await;
    let backup = wallet.backup().await.unwrap();
    w.clock.advance_ms(HOUR_MS);
    w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &between);
    drop(wallet);
    let mut app = restored(&w, &backup).await;
    w.clock.advance_ms(HOUR_MS);
    delivered(&w, &mut app, &old).await;
    let new = signed_request(&w, "order-4");
    delivered(&w, &mut app, &new).await;
    for request in [&known, &between, &old] {
        assert_eq!(status_of(&w, &app, request).await, RequestStatus::Held);
    }
    assert_eq!(status_of(&w, &app, &new).await, RequestStatus::Open);
}

#[tokio::test]
async fn test_restore_hold_bound_is_never_a_time_kept_from_before_the_restore() {
    // The backup's installation verified a service time, and the wallet is restored a day
    // later. The restore sets no bound by itself. The first read does, and to a time that
    // read verified: a request created and accepted between the two is held.
    let w = World::new();
    let (_shop, _, backup, id, _) = backed_up_with_requests(&w).await;
    let before = w.clock.now_ms();
    let between = signed_at(&w, "order-7", before + DAY_MS / 2);
    w.clock.advance_ms(DAY_MS);
    w.deliver(&w.bob, "shop", &w.alice, &[id], &between);
    let mut app = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_eq!(bounds(&app).await, (None, None));
    crate::common::restore_with_unknown_cursor(&mut app).await;
    assert_eq!(bounds(&app).await, (None, None));
    reconciled(&mut app).await;
    let (bound, _) = bounds(&app).await;
    assert!(bound.unwrap() >= before + DAY_MS, "{bound:?} {before}");
    crate::common::finish_listing(&mut app).await;
    assert_eq!(bounds(&app).await.0, bound);
    assert_eq!(status_of(&w, &app, &between).await, RequestStatus::Held);
}

#[tokio::test]
async fn test_restore_hold_bound_after_a_reload_is_the_time_of_the_next_read() {
    // The hold has no bound yet and the app stops. Another process opens the same store a
    // day later, which still holds the service time verified before: that time sets no
    // bound, nor does a read whose feed doesn't answer. Every request stays held meanwhile.
    // The next read that completes sets the bound to its own time.
    let w = World::new();
    let (_shop, [first, _], backup, id, _) = backed_up_with_requests(&w).await;
    let storage = store();
    let mut app = restored_into(&w, &backup, Arc::clone(&storage)).await;
    unbound(&mut app).await;
    drop(app);
    let kept = w.clock.now_ms();
    w.clock.advance_ms(DAY_MS);
    let mut app = w
        .load_on_clock(&w.alice, storage, id, Arc::clone(&w.clock))
        .await;
    let verified = app.app().highest_service_time().unwrap();
    assert!(verified < kept + DAY_MS, "{verified} {kept}");
    w.alice.dispatch().fail_next(Fault::Unreachable {
        path: "/feed".into(),
        after: 0,
    });
    if let Ok(read) = app.receive(None).await {
        assert!(read.report.stopped, "{read:?}");
    }
    assert_eq!(bounds(&app).await, (None, None));
    let meanwhile = signed_at(&w, "order-7", kept + DAY_MS / 2);
    delivered(&w, &mut app, &meanwhile).await;
    let (bound, _) = bounds(&app).await;
    assert!(bound.unwrap() >= kept + DAY_MS, "{bound:?} {kept}");
    assert_eq!(
        app.request(&first).await.unwrap().status,
        RequestStatus::Held
    );
    assert_eq!(status_of(&w, &app, &meanwhile).await, RequestStatus::Held);
    w.clock.advance_ms(HOUR_MS);
    let new = signed_request(&w, "order-8");
    delivered(&w, &mut app, &new).await;
    assert_eq!(status_of(&w, &app, &new).await, RequestStatus::Open);
}

#[tokio::test]
async fn test_restore_hold_bound_waits_for_a_read_that_reaches_the_feed() {
    // A listing of many collections takes the whole of a restore's first reads: they end
    // well, and verify a service time, but read no feed page. The user has ended reconcile
    // mode, so no first read is waited for any more. They still set no bound for the hold the
    // backup carries; the first read with a page does.
    let w = World::new();
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            paykit_sdk::AppScopes::new()
                .allowance_execute()
                .request()
                .manage_contacts()
                .build()
                .unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let storage = store();
    let mut app = Paykit::restore(
        w.env(&w.alice, Arc::clone(&storage)),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let mut hold = kept_hold(&app).await;
    hold["d"]["earlier"] = json!(true);
    put_hold(&mut app, &hold).await;
    let mut app = reloaded(&w, app, storage).await;
    app.end_reconcile_every_protocol(UserConfirmed::new())
        .await
        .unwrap();
    assert!(!app.app().reconcile_mode());
    let mut listing_only = 0;
    for _ in 0..8 {
        w.clock.advance_ms(HOUR_MS);
        let now = w.clock.now_ms();
        let read = app.receive(None).await.unwrap().report;
        assert!(!read.stopped, "{read:?}");
        let (_, earlier) = bounds(&app).await;
        if read.held_cursor.is_none() {
            assert!(app.app().highest_service_time().is_some());
            assert_eq!(earlier, None);
            listing_only += 1;
            continue;
        }
        assert!(earlier.unwrap() >= now, "{earlier:?} {now}");
        assert!(listing_only > 0, "no read ended without a page");
        return;
    }
    panic!("no read reached the feed");
}

/// Alice's wallet with a hold in force that has no bound yet, first loaded again: after a
/// restore that isn't clean, or after a `missed` item whose end isn't known.
async fn with_an_unbounded_hold(w: &World, after_restore: bool) -> Paykit {
    if after_restore {
        let (_shop, _, backup, ..) = backed_up_with_requests(w).await;
        let storage = store();
        let mut app = restored_into(w, &backup, Arc::clone(&storage)).await;
        unbound(&mut app).await;
        return reloaded(w, app, storage).await;
    }
    let _shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    missed(w);
    wallet.receive(None).await.unwrap();
    let raw = wallet.app().protocol_get("paykit", b"mh").await.unwrap();
    let mut value: Value = serde_json::from_slice(&raw.unwrap()).unwrap();
    value["d"] = json!(true);
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[LocalWrite::Put {
                key: b"mu".to_vec(),
                value: serde_json::to_vec(&value).unwrap(),
            }],
        )
        .await
        .unwrap();
    wallet
}

/// The bound of the hold [`with_an_unbounded_hold`] left, once it has one.
async fn bound_of(app: &Paykit, after_restore: bool) -> Option<u64> {
    if after_restore {
        return bounds(app).await.0;
    }
    match missed_hold(app).await {
        (bound, false) => bound,
        (_, true) => None,
    }
}

/// The origin of the service alice's account moves to.
const NEXT_ORIGIN: &str = "https://alice-next.example";

#[tokio::test]
async fn test_restore_hold_bound_waits_for_a_page_of_the_service_the_identity_uses() {
    // Alice's account moved to another service, which only her Homeserver names yet: the one
    // the wallet knows still answers its read. That page sets no bound, since nothing says
    // what the new service accepted by then: a request made an hour later is still held. The
    // next read is of the new service, and sets the bound to its own time.
    for after_restore in [true, false] {
        let w = World::new();
        let mut app = with_an_unbounded_hold(&w, after_restore).await;
        w.clock.advance_ms(HOUR_MS);
        let next = w.alice.dispatch().import_into_at([74; 32], NEXT_ORIGIN);
        w.router.add_dispatch(NEXT_ORIGIN, &next);
        let moved = w
            .alice
            .sign_next(|body| {
                body.generation = 2;
                body.inbox = Inbox::new(NEXT_ORIGIN, next.service_key());
            })
            .unwrap();
        next.deliver_identity(&moved).unwrap();
        let read = app.receive(None).await.unwrap().report;
        assert!(!read.stopped && read.held_cursor.is_some(), "{read:?}");
        assert_eq!(read.cursor.generation, 1);
        assert_eq!(bound_of(&app, after_restore).await, None);
        w.clock.advance_ms(HOUR_MS);
        let now = w.clock.now_ms();
        let mut bound = None;
        for _ in 0..4 {
            let read = app.receive(None).await.unwrap().report;
            assert_eq!(read.cursor.generation, 2, "{read:?}");
            bound = bound_of(&app, after_restore).await;
            assert_eq!(bound.is_some(), read.held_cursor.is_some(), "{read:?}");
            if bound.is_some() {
                break;
            }
        }
        assert!(bound.unwrap() >= now, "{after_restore}: {bound:?} {now}");
    }
}

#[tokio::test]
async fn test_restore_hold_bound_waits_for_the_own_identity_to_be_read() {
    // The wallet's service answers, but alice's Homeserver doesn't, so nothing shows that the
    // account is still there: the read sets no bound. The first read once the Homeserver
    // answers sets it to its own time, so a request made between the two is held.
    for after_restore in [true, false] {
        let w = World::new();
        let mut app = with_an_unbounded_hold(&w, after_restore).await;
        w.clock.advance_ms(HOUR_MS);
        w.homeserver.set_down(true);
        let read = app.receive(None).await.unwrap().report;
        assert!(!read.stopped && read.held_cursor.is_some(), "{read:?}");
        assert_eq!(bound_of(&app, after_restore).await, None);
        let request = signed_request(&w, "order-7");
        w.homeserver.set_down(false);
        w.clock.advance_ms(HOUR_MS);
        let now = w.clock.now_ms();
        delivered(&w, &mut app, &request).await;
        let bound = bound_of(&app, after_restore).await;
        assert!(bound.unwrap() >= now, "{after_restore}: {bound:?} {now}");
        assert_eq!(status_of(&w, &app, &request).await, RequestStatus::Held);
        w.clock.advance_ms(HOUR_MS);
        let new = signed_request(&w, "order-8");
        delivered(&w, &mut app, &new).await;
        assert_eq!(status_of(&w, &app, &new).await, RequestStatus::Open);
    }
}

#[tokio::test]
async fn test_restore_hold_bound_lost_to_a_crash_leaves_every_request_held() {
    // The commit that bounds the hold fails: the receive fails with it, and every open
    // request stays held. The next load's read, an hour later, sets the bound to its time.
    let w = World::new();
    let (_shop, _, backup, id, _) = backed_up_with_requests(&w).await;
    let base = store();
    let faulty = Arc::new(FaultStore::new(Arc::clone(&base), StoreFault::None));
    let storage = Arc::clone(&faulty) as Arc<dyn StateStore>;
    let mut app = restored_into(&w, &backup, Arc::clone(&storage)).await;
    unbound(&mut app).await;
    let mut app = reloaded(&w, app, storage).await;
    w.clock.advance_ms(HOUR_MS);
    let request = signed_request(&w, "order-7");
    w.deliver(&w.bob, "shop", &w.alice, &[app.app_id()], &request);
    faulty.fail_put_once(b"p/paykit/rh");
    assert!(app.receive(None).await.is_err());
    assert_eq!(bounds(&app).await, (None, None));
    assert_eq!(status_of(&w, &app, &request).await, RequestStatus::Held);
    drop(app);
    w.clock.advance_ms(HOUR_MS);
    let now = w.clock.now_ms();
    let mut app = w
        .load_on_clock(&w.alice, base, id, Arc::clone(&w.clock))
        .await;
    app.receive(None).await.unwrap();
    let (bound, _) = bounds(&app).await;
    assert!(bound.unwrap() >= now, "{bound:?} {now}");
    assert_eq!(status_of(&w, &app, &request).await, RequestStatus::Held);
}

#[tokio::test]
async fn test_restore_hold_bound_of_an_ended_clean_verdict_is_taken_at_the_report() {
    // A clean restore holds nothing. An hour later a report ends that verdict: another
    // instance read entries this app didn't, a cancellation possibly among them. The bound
    // is that read's time, not the restore's: a request that came between the two is held,
    // and one created an hour after the report isn't.
    let w = World::new();
    let (_shop, [first, _], backup, id, _) = backed_up_with_requests(&w).await;
    let mut app = restored_read_first(&w, &backup, store()).await;
    assert_eq!(restore_verdict(&app).await, "clean");
    assert_eq!(bounds(&app).await, (None, None));
    w.clock.advance_ms(HOUR_MS / 2);
    let between = signed_request(&w, "order-7");
    delivered(&w, &mut app, &between).await;
    w.clock.advance_ms(HOUR_MS / 2);
    let now = w.clock.now_ms();
    // Entries stand behind the cursor the other instance moved.
    let mut ahead = 0;
    for _ in 0..4 {
        ahead = w.alice.dispatch().push_missed(1, now, now);
    }
    w.alice.dispatch().set_held_cursor(&id, ahead);
    app.receive(None).await.unwrap();
    assert_eq!(restore_verdict(&app).await, "not_clean");
    let (bound, _) = bounds(&app).await;
    assert!(bound.unwrap() >= now, "{bound:?} {now}");
    crate::common::finish_listing(&mut app).await;
    reconciled(&mut app).await;
    crate::common::finish_listing(&mut app).await;
    assert_eq!(bounds(&app).await.0, bound);
    assert_eq!(
        app.request(&first).await.unwrap().status,
        RequestStatus::Held
    );
    assert_eq!(status_of(&w, &app, &between).await, RequestStatus::Held);
    w.clock.advance_ms(HOUR_MS);
    let new = signed_request(&w, "order-8");
    delivered(&w, &mut app, &new).await;
    assert_eq!(status_of(&w, &app, &new).await, RequestStatus::Open);
}

#[tokio::test]
async fn test_restore_hold_bound_of_an_earlier_restore_kept_by_the_next_one() {
    // A backup carries an earlier restore's hold and its bound. Restored an hour later, that
    // hold keeps its bound: after a clean restore a request created since the bound isn't
    // held. After one that isn't clean this restore's own hold holds it, with its own bound.
    for clean in [true, false] {
        let w = World::new();
        let (_shop, [first, _], backup, ..) = backed_up_with_requests(&w).await;
        let mut app = restored(&w, &backup).await;
        app.receive(None).await.unwrap();
        let (earlier, _) = bounds(&app).await;
        assert!(earlier.is_some());
        let backup = app.backup().await.unwrap();
        drop(app);
        w.clock.advance_ms(HOUR_MS / 2);
        let since = signed_request(&w, "order-7");
        w.clock.advance_ms(HOUR_MS / 2);
        let now = w.clock.now_ms();
        let mut app = if clean {
            let mut app = restored_read_first(&w, &backup, store()).await;
            reconciled(&mut app).await;
            app
        } else {
            restored(&w, &backup).await
        };
        let (own, kept) = bounds(&app).await;
        assert_eq!(kept, earlier, "clean {clean}");
        delivered(&w, &mut app, &since).await;
        assert_eq!(
            app.request(&first).await.unwrap().status,
            RequestStatus::Held
        );
        if clean {
            assert_eq!(restore_verdict(&app).await, "clean");
            assert_eq!(own, None);
            assert_eq!(status_of(&w, &app, &since).await, RequestStatus::Open);
        } else {
            assert_eq!(restore_verdict(&app).await, "not_clean");
            assert!(own.unwrap() >= now, "{own:?} {now}");
            assert_eq!(status_of(&w, &app, &since).await, RequestStatus::Held);
        }
    }
}

#[tokio::test]
async fn test_restore_hold_bound_missing_in_a_backup_is_set_after_the_next_restore() {
    // The backup was taken before the earlier restore's hold had its bound. The next
    // restore is clean, and its first read sets that bound: a request created before the
    // read is held, one created an hour after it isn't.
    let w = World::new();
    let (_shop, [first, _], backup, ..) = backed_up_with_requests(&w).await;
    let mut app = restored(&w, &backup).await;
    app.receive(None).await.unwrap();
    unbound(&mut app).await;
    let backup = app.backup().await.unwrap();
    drop(app);
    w.clock.advance_ms(HOUR_MS / 2);
    let since = signed_request(&w, "order-7");
    w.clock.advance_ms(HOUR_MS / 2);
    let now = w.clock.now_ms();
    let mut app = restored_read_first(&w, &backup, store()).await;
    reconciled(&mut app).await;
    assert_eq!(restore_verdict(&app).await, "clean");
    let (own, earlier) = bounds(&app).await;
    assert_eq!(own, None);
    assert!(earlier.unwrap() >= now, "{earlier:?} {now}");
    delivered(&w, &mut app, &since).await;
    w.clock.advance_ms(HOUR_MS);
    let new = signed_request(&w, "order-8");
    delivered(&w, &mut app, &new).await;
    assert_eq!(
        app.request(&first).await.unwrap().status,
        RequestStatus::Held
    );
    assert_eq!(status_of(&w, &app, &since).await, RequestStatus::Held);
    assert_eq!(status_of(&w, &app, &new).await, RequestStatus::Open);
}

#[tokio::test]
async fn test_restore_hold_bound_keeps_the_answer_the_user_was_giving() {
    // The user is shown a held request before the hold has its bound, and answers after:
    // the bound sets no new hold, so the answer counts, for that request only.
    let w = World::new();
    let (_shop, [first, second], backup, ..) = backed_up_with_requests(&w).await;
    let storage = store();
    let mut app = restored_into(&w, &backup, Arc::clone(&storage)).await;
    unbound(&mut app).await;
    let mut app = reloaded(&w, app, storage).await;
    let shown = crate::common::held(&app, &first).await;
    app.receive(None).await.unwrap();
    assert!(bounds(&app).await.0.is_some());
    app.confirm_possibly_cancelled(&first, &shown, UserConfirmed::new())
        .await
        .unwrap();
    assert_eq!(
        app.request(&first).await.unwrap().status,
        RequestStatus::Open
    );
    assert_eq!(
        app.request(&second).await.unwrap().status,
        RequestStatus::Held
    );
}

#[tokio::test]
async fn test_restore_hold_bound_not_lowered_by_a_missed_item_that_ended_earlier() {
    // After the restore's bound is set, a `missed` item tells of entries accepted an hour
    // before it. The item's hold ends there, the restore's doesn't: a request created half
    // an hour before the restore, past the item's end plus the tolerance, stays held. One
    // created an hour after the restore, past both, isn't.
    let w = World::new();
    let (_shop, _, backup, ..) = backed_up_with_requests(&w).await;
    w.clock.advance_ms(3 * HOUR_MS);
    let mut app = restored(&w, &backup).await;
    let restore_ms = w.clock.now_ms();
    let bound = bounds(&app).await;
    assert!(bound.0.unwrap() >= restore_ms, "{bound:?} {restore_ms}");
    w.alice
        .dispatch()
        .push_missed(1, restore_ms - 2 * HOUR_MS, restore_ms - HOUR_MS);
    app.receive(None).await.unwrap();
    assert_eq!(missed_hold(&app).await.0, Some(restore_ms - HOUR_MS));
    assert_eq!(bounds(&app).await, bound);
    let request = signed_at(&w, "order-7", restore_ms - HOUR_MS / 2);
    w.clock.advance_ms(HOUR_MS);
    delivered(&w, &mut app, &request).await;
    assert_eq!(status_of(&w, &app, &request).await, RequestStatus::Held);
    // The same for a recurring one, to which the block floor never applies: the restore's hold
    // covers it, so its date doesn't also leave it to the user past the item's.
    let recurring = recurring_at(&w, "order-9", restore_ms - HOUR_MS / 2);
    delivered(&w, &mut app, &recurring).await;
    let view = view_of(&w, &app, &recurring).await;
    assert_eq!(view.status, RequestStatus::Held, "{view:?}");
    assert!(view.held.is_some() && !view.manual_only, "{view:?}");
    let new = signed_request(&w, "order-8");
    delivered(&w, &mut app, &new).await;
    assert_eq!(status_of(&w, &app, &new).await, RequestStatus::Open);
}

/// What `app` shows of `request`, which bob's shop signed.
async fn view_of(w: &World, app: &Paykit, request: &MessagePlaintext) -> RequestView {
    app.request(&ref_of(w, request)).await.unwrap()
}

fn ref_of(w: &World, request: &MessagePlaintext) -> RequestRef {
    RequestRef {
        payee: w.bob_id(),
        request_hash: request.hash(),
    }
}

/// `request` isn't held, and only the user pays it: `app` refuses it as an automatic payment
/// and makes no call, then pays it by hand with no confirmation.
async fn paid_only_by_hand(w: &World, app: &mut Paykit, request: &MessagePlaintext) {
    let view = view_of(w, app, request).await;
    assert_eq!(view.status, RequestStatus::Open, "{view:?}");
    assert!(view.held.is_none() && view.manual_only, "{view:?}");
    let request = ref_of(w, request);
    let before = w.rail.all_executions().len();
    let refused = app
        .pay_request_automatically(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        refused
            .refusal()
            .is_some_and(crate::common::may_be_sent_again),
        "{refused:?}"
    );
    assert_eq!(w.rail.all_executions().len(), before);
    let paid = app
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_executions().len(), before + 1);
}

/// Alice's wallet once a hold with a bound is in force: after a restore that isn't clean, or
/// after a `missed` item.
async fn with_a_bounded_hold(w: &World, after_restore: bool) -> Paykit {
    let mut wallet = w.wallet("wallet").await;
    if !after_restore {
        missed(w);
        wallet.receive(None).await.unwrap();
        return wallet;
    }
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let app = restored(w, &backup).await;
    assert!(bounds(&app).await.0.is_some());
    app
}

#[tokio::test]
async fn test_restore_hold_bound_leaves_a_request_dated_ahead_to_the_user() {
    // Bob dated a request 5 days ahead and cancelled it, and the lost installation read
    // both. It comes again alone, well before its date, well after it, or 31 days after the
    // bound, sent past its replay deadline: neither its date nor its acceptance shows it is an
    // old one. It isn't held, no payment of it is made automatically, and the user pays it
    // by hand. The same goes for what a `missed` item may have hidden.
    for after_restore in [true, false] {
        for later in [HOUR_MS, 5 * DAY_MS + HOUR_MS, 31 * DAY_MS] {
            let w = World::new();
            let _shop = w.shop().await;
            let old = signed_at(&w, "order-1", w.clock.now_ms() + 5 * DAY_MS);
            let mut app = with_a_bounded_hold(&w, after_restore).await;
            w.clock.advance_ms(later);
            app.receive(None).await.unwrap();
            delivered(&w, &mut app, &old).await;
            paid_only_by_hand(&w, &mut app, &old).await;
        }
    }
}

#[tokio::test]
async fn test_restore_hold_bound_pays_a_request_accepted_close_to_its_date() {
    // A sender's clock may be off by the clock tolerance, and a message may take that long:
    // a request accepted 5 minutes before or after its date is taken as a new one and is paid
    // automatically. One accepted a millisecond further from it is left to the user.
    for after_restore in [true, false] {
        let w = World::new();
        let _shop = w.shop().await;
        let mut app = with_a_bounded_hold(&w, after_restore).await;
        w.clock.advance_ms(HOUR_MS);
        let now = w.clock.now_ms();
        for (reference, created_ms, left) in [
            ("order-1", now + CLOCK_TOLERANCE_MS, false),
            ("order-2", now - CLOCK_TOLERANCE_MS, false),
            ("order-3", now + CLOCK_TOLERANCE_MS + 1, true),
            ("order-4", now - CLOCK_TOLERANCE_MS - 1, true),
        ] {
            let request = signed_at(&w, reference, created_ms);
            w.deliver(&w.bob, "shop", &w.alice, &[app.app_id()], &request);
            // Accepted at this very time.
            assert_eq!(w.clock.now_ms(), now);
            app.receive(None).await.unwrap();
            w.clock.set_ms(now);
            if left {
                paid_only_by_hand(&w, &mut app, &request).await;
            } else {
                let view = view_of(&w, &app, &request).await;
                assert!(view.held.is_none() && !view.manual_only, "{view:?}");
                let paid = app
                    .pay_request_automatically(&ref_of(&w, &request), PayOptions::default())
                    .await
                    .outcome
                    .unwrap();
                assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
            }
            w.clock.set_ms(now);
        }
    }
}

#[tokio::test]
async fn test_restore_hold_bound_leaves_no_late_request_to_the_user_without_a_loss() {
    // With no restore and no `missed` item the app has read every cancellation there is: a
    // request accepted a day from its date is paid automatically. Once a `missed` item has
    // come, one accepted as far from its date is left to the user.
    let w = World::new();
    let _shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let request = signed_at(&w, "order-1", w.clock.now_ms() + DAY_MS);
    delivered(&w, &mut wallet, &request).await;
    let view = view_of(&w, &wallet, &request).await;
    assert!(view.held.is_none() && !view.manual_only, "{view:?}");
    let paid = wallet
        .pay_request_automatically(&ref_of(&w, &request), PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    missed(&w);
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(HOUR_MS);
    let request = signed_at(&w, "order-2", w.clock.now_ms() + DAY_MS);
    delivered(&w, &mut wallet, &request).await;
    paid_only_by_hand(&w, &mut wallet, &request).await;
}

#[tokio::test]
async fn test_restore_hold_bound_names_what_stops_a_request_before_its_date() {
    // Two requests that may be old ones, one past its proposal expiry and one another own
    // app has paid: an automatic payment is refused for that, not left to the user, who
    // couldn't pay it either.
    let w = World::new();
    let _shop = w.shop().await;
    let mut app = with_a_bounded_hold(&w, true).await;
    w.clock.advance_ms(HOUR_MS);
    let now = w.clock.now_ms();
    w.clock.set_ms(now + DAY_MS);
    let expires_ms = now + DAY_MS + HOUR_MS;
    let expires_at = TermsTime::new(expires_ms);
    let expired = signed_until(&w, "order-1", Some(expires_at.as_str()));
    let settled = signed_request(&w, "order-2");
    w.clock.set_ms(now);
    let mut phone = w.wallet("phone").await;
    for request in [&expired, &settled] {
        let targets = [app.app_id(), phone.app_id()];
        w.deliver(&w.bob, "shop", &w.alice, &targets, request);
    }
    app.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    for request in [&expired, &settled] {
        assert!(view_of(&w, &app, request).await.manual_only);
    }
    let paid = phone
        .pay_request(&ref_of(&w, &settled), PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    // The next answer shows the app that the expiry has passed.
    w.clock.set_ms(expires_ms + 1);
    app.receive(None).await.unwrap();
    for (request, why) in [
        (&expired, Refusal::DeadlinePassed),
        (&settled, Refusal::AlreadyPaid),
    ] {
        let refused = app
            .pay_request_automatically(&ref_of(&w, request), PayOptions::default())
            .await
            .outcome
            .unwrap_err();
        assert_eq!(refused.refusal(), Some(&why), "{refused:?}");
    }
}

#[tokio::test]
async fn test_restore_hold_bound_leaves_the_repeat_of_a_payment_by_hand_alone() {
    // The user pays by hand a request that may be an old one, and the payment is interrupted
    // on a method that is idempotent and keeps no history. The user's payment covers its
    // repeat: the next resume makes the same call again, though the app would make no payment
    // of the request by itself.
    for after_restore in [true, false] {
        let w = World::new();
        let _shop = w.shop().await;
        let old = signed_at(&w, "order-1", w.clock.now_ms() + 5 * DAY_MS);
        let mut app = with_a_bounded_hold(&w, after_restore).await;
        w.clock.advance_ms(HOUR_MS);
        delivered(&w, &mut app, &old).await;
        let view = view_of(&w, &app, &old).await;
        assert!(view.held.is_none() && view.manual_only, "{view:?}");
        w.rail.next(paykit_sdk::rail::Behaviour::Hang);
        let PayOutcome::Pending { attempt_id, .. } = app
            .pay_request(&ref_of(&w, &old), PayOptions::default())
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
        assert_eq!(w.rail.pay_calls(&attempt_id), 1);
        app.resume_payments().await.unwrap();
        assert_eq!(w.rail.pay_calls(&attempt_id), 2, "{after_restore}");
    }
}

#[tokio::test]
async fn test_restore_hold_bound_lets_a_waiting_payment_by_hand_go_on() {
    // The user's payment of a request that may be an old one waits before its handoff. The
    // user started it, so its date doesn't end the wait: it is handed off once.
    for after_restore in [true, false] {
        let w = World::new();
        let _shop = w.shop().await;
        let old = signed_at(&w, "order-1", w.clock.now_ms() + 5 * DAY_MS);
        let mut app = with_a_bounded_hold(&w, after_restore).await;
        w.clock.advance_ms(HOUR_MS);
        delivered(&w, &mut app, &old).await;
        assert!(view_of(&w, &app, &old).await.manual_only);
        let PayOutcome::Pending { attempt_id, .. } = app
            .pay_request_staged(
                &ref_of(&w, &old),
                PayOptions::default().with_orphan_after_s(2 * 86_400),
                |_staged| async { paykit_sdk::CommitOutcome::Pending },
            )
            .await
            .outcome
            .unwrap()
        else {
            panic!("pending");
        };
        let paid = app.fund_staged_attempt(attempt_id).await.unwrap();
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
        assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    }
}
