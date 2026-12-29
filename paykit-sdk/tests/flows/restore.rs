//! Restore and reconcile (Paykit spec 7.2, 7.3; Dispatch spec 12.4): a restored app makes no
//! attempt until it has reconciled, resolves its open attempts from the payment method's
//! history, and never pays twice.

use std::sync::Arc;

use paykit_lib::allowances::AllowanceTerms;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AllowanceRole, AppScopes, NotNowReason, PayOptions, PayOutcome, Paykit, PaykitBackup,
    PaykitConfig, Rail, ReceiptsOf, Refusal, RequestRef, RequestStatus,
};
use pubky_dispatch_client::app::{AppEvent, UserConfirmed};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::{client_namespace, KeyValue, StateStore, WriteBatch};
use pubky_dispatch_client::testing::Fault;

use crate::common::{
    draft, finish_listing, list_version, request_from, store, FinishRestore, World,
};

pub(crate) async fn restored(w: &World, backup: &paykit_sdk::PaykitBackup) -> Paykit {
    let mut app = Paykit::restore(
        w.env(&w.alice, store()),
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

/// The error of a paused app's call (Dispatch spec 3.6).
fn refused_paused<T: std::fmt::Debug>(result: paykit_sdk::Result<T>) {
    use pubky_dispatch_client::app::{AppError, Refusal as ClientRefusal};
    assert!(
        matches!(
            result,
            Err(paykit_sdk::PaykitError::Client(AppError::Refused(
                ClientRefusal::Paused
            )))
        ),
        "{result:?}"
    );
}

/// `app` read the feed after another copy of it registered a receive key: it says so once and
/// is paused.
async fn pauses_at_its_read(app: &mut Paykit) {
    assert_eq!(app.paused(), None);
    let read = app.receive(None).await.unwrap();
    assert!(read.report.stopped, "{read:?}");
    let told = |event: &&AppEvent| matches!(event, AppEvent::RegisteredElsewhere { .. });
    assert_eq!(
        read.report.events.iter().filter(told).count(),
        1,
        "{read:?}"
    );
    assert!(app.paused().is_some());
}

#[tokio::test]
async fn test_restore_elsewhere_shows_the_report_of_the_read_that_pauses_the_old_copy() {
    // A restored shop still owes the listing of its Private Payment Lists when it is restored
    // again elsewhere: the read that finds the other copy returns its report, whatever Paykit
    // had left to do after it, and the listing stays owed (Dispatch spec 3.6, 12.4).
    let w = World::new();
    let mut shop = w.shop().await;
    shop.receive(None).await.unwrap();
    let copy = async |backup: &PaykitBackup| {
        Paykit::restore(
            w.env(&w.bob, store()),
            PaykitConfig::default(),
            backup,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        )
        .await
        .unwrap()
    };
    let mut old = copy(&shop.backup().await.unwrap()).await;
    w.bob.dispatch().fail_next(Fault::Unreachable {
        path: "records?collection=".into(),
        after: 0,
    });
    old.receive(None).await.unwrap_err();
    let owed = old.app().protocol_scan("paykit", b"ld").await.unwrap();
    assert_eq!(owed.len(), 1);
    let backup = old.backup().await.unwrap();
    // A key registered since the backup, so the other copy registers its own above it.
    assert!(old.app_mut().rotate().await.unwrap());
    copy(&backup).await.receive(None).await.unwrap();

    pauses_at_its_read(&mut old).await;
    assert_eq!(
        old.app().protocol_scan("paykit", b"ld").await.unwrap(),
        owed
    );
}

#[tokio::test]
async fn test_restore_elsewhere_pauses_the_old_copy_until_the_user_takes_it_back() {
    // The wallet is restored on another device while the old one still runs, with a payment
    // open there. The old copy pauses at the read that meets the restored one's key: it pays,
    // resumes, receives and backs up nothing, and says so right after a load, with no request.
    // What it held isn't lost: the other copy accounts for the open payment, and the user
    // takes the old device back with one restore, over which the other copy pauses in turn
    // (Dispatch spec 3.6, 12.4).
    let w = World::new();
    let storage = store();
    let mut old = w.wallet_on("wallet", Arc::clone(&storage)).await;
    let mut shop = w.shop().await;
    let open = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    old.receive(None).await.unwrap();
    let backup = old.backup().await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = old
        .pay_request(&open, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("the payment isn't open");
    };
    // The old copy registered a new receive key since the backup, so the restored one
    // registers its own above it.
    w.clock.advance_ms(25 * crate::common::HOUR_MS);
    old.receive(None).await.unwrap();
    let other = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    let mut new = restored(&w, &backup).await;
    pauses_at_its_read(&mut old).await;
    w.rail.settle(&attempt_id, true);

    let app_id = old.app_id();
    drop(old);
    let requests = w.router.log().len();
    let mut old = w
        .load_on_clock(&w.alice, Arc::clone(&storage), app_id, Arc::clone(&w.clock))
        .await;
    assert!(old.paused().is_some());
    assert_eq!(w.router.log().len(), requests);
    for request in [&open, &other] {
        refused_paused(
            old.pay_request(request, PayOptions::default())
                .await
                .outcome,
        );
    }
    refused_paused(old.resume_payments().await);
    refused_paused(old.receive(None).await);
    refused_paused(old.backup().await);
    assert_eq!(w.router.log().len(), requests);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
    assert_eq!(old.payments().await.unwrap().len(), 1);
    assert_eq!(old.requests().await.unwrap()[0].request, open);
    drop(old);

    // The restored copy goes on: it finds the payment by its claim and sends its proof.
    let report = crate::finish_reconcile::finished(&mut new).await;
    assert!(
        matches!(
            report.resolved.as_slice(),
            [PayOutcome::Paid { attempt_id: paid, .. }] if *paid == attempt_id
        ),
        "{report:?}"
    );
    // The second request was sealed to the old copy's key, so it asked the shop to send it
    // again (Paykit spec 9).
    shop.receive(None).await.unwrap();
    new.receive(None).await.unwrap();
    assert!(new.request(&other).await.is_ok());
    let newest = new.backup().await.unwrap();

    let mut back = crate::finish_reconcile::restore_on(&w, &newest, Arc::clone(&storage)).await;
    assert_eq!(back.paused(), None);
    crate::finish_reconcile::finished(&mut back).await;
    assert!(back.app_mut().rotate().await.unwrap());
    pauses_at_its_read(&mut new).await;
    refused_paused(new.pay_request(&other, PayOptions::default()).await.outcome);
    let options = crate::common::over_hold(&back, &other).await;
    let paid = back.pay_request(&other, options).await.outcome.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_pay_calls().len(), 2);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

/// Alice's app on `storage` that buys, sells and holds Allowances, with bob's shop.
async fn seller_and_buyer(w: &World, storage: &Arc<dyn StateStore>) -> (Paykit, Paykit) {
    let scopes = AppScopes::new().pay().request().allowance();
    let mut app = w
        .join_with(
            &w.alice,
            "wallet",
            scopes.build().unwrap(),
            PaykitConfig::default(),
            Arc::clone(storage),
        )
        .await;
    app.app_mut().invite(&w.bob_id()).await.unwrap();
    let scopes = AppScopes::new().request().allowance();
    let mut shop = w.join(&w.bob, "shop", scopes.build().unwrap()).await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    finish_listing(&mut app).await;
    finish_listing(&mut shop).await;
    (app, shop)
}

/// [`pauses_at_its_read`] for an `app` that lists its records first, over several reads.
pub(crate) async fn pauses_once_listed(app: &mut Paykit) {
    for _ in 0..8 {
        let read = app.receive(None).await.unwrap();
        if app.paused().is_some() {
            assert!(read.report.stopped, "{read:?}");
            return;
        }
        assert!(read.report.more, "{read:?}");
    }
    panic!("the old copy never paused");
}

/// Every call of `app` that only reads its shared records is refused as paused.
async fn reads_refused_paused(app: &Paykit, request: &RequestRef) {
    refused_paused(app.request(request).await);
    refused_paused(Box::pin(app.allowance(&[7; 32])).await);
    assert!(!app.requests().await.unwrap().complete);
    assert!(!app.receipts(ReceiptsOf::All).await.unwrap().complete);
    assert!(!Box::pin(app.allowances()).await.unwrap().complete);
    assert!(!app.payee_activity().await.unwrap().complete);
}

/// `app` pays `request` neither by hand nor to show where it would, and sends nothing.
async fn acts_refused_paused(w: &World, app: &mut Paykit, request: &RequestRef) {
    let paid = app.pay_request(request, PayOptions::default()).await;
    refused_paused(paid.outcome);
    refused_paused(
        app.request_destination_preview(request, PayOptions::default())
            .await,
    );
    refused_paused(app.reject_request(request, None).await);
    let sold = draft("3", w.clock.now_ms());
    refused_paused(app.send_request(w.bob_id(), sold).await);
}

#[tokio::test]
async fn test_restore_elsewhere_old_copy_still_shows_what_it_held() {
    // The read that pauses the old copy also finds the feed read past its own position, and
    // marks its records as unlisted, which only a listing ends. A paused copy lists nothing,
    // so its payer's and payee's records stay readable as it held them, before and after a
    // load, while it pays and sends nothing (Dispatch spec 3.6, 8.3). It never read the request
    // sent last, so its lists don't say that they are complete.
    let w = World::new();
    let storage = store();
    let (mut old, mut shop) = seller_and_buyer(&w, &storage).await;
    let bought = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    old.receive(None).await.unwrap();
    let paid = old.pay_request(&bought, PayOptions::default()).await;
    assert!(
        matches!(paid.outcome, Ok(PayOutcome::Paid { .. })),
        "{paid:?}"
    );
    shop.receive(None).await.unwrap();
    let sale = shop.payee_activity().await.unwrap()[0].record;
    shop.confirm_payment(&sale).await.unwrap().unwrap();
    let terms = AllowanceTerms::from_json(&serde_json::json!({
        "asset": "btc",
        "per_payment_amount": { "minimum": "0.0001", "maximum": "0.01" },
        "period_limits": [],
        "lifetime_amount_limit": "0.10",
        "active_from": null,
        "expires_at": null,
        "allowed_payment_endpoint_identifiers": null
    }))
    .unwrap();
    Box::pin(shop.propose_allowance(w.alice_id(), AllowanceRole::Allowee, terms))
        .await
        .unwrap();
    let open = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    old.receive(None).await.unwrap();
    let sold = request_from(&mut old, w.bob_id(), draft("3", w.clock.now_ms())).await;
    let backup = old.backup().await.unwrap();
    // A key registered since the backup, so the other copy registers its own above it.
    assert!(old.app_mut().rotate().await.unwrap());
    request_from(&mut shop, w.alice_id(), draft("4", w.clock.now_ms())).await;
    let allowance = Box::pin(old.allowances()).await.unwrap()[0].record;
    // The other copy lists its records over several reads, then reads the feed to its end.
    let mut new = restored(&w, &backup).await;
    while new.receive(None).await.unwrap().report.more {}
    pauses_once_listed(&mut old).await;
    let missed = old.app().protocol_get("paykit", b"ml").await.unwrap();
    assert!(missed.is_some());

    for load in [false, true] {
        if load {
            let (app_id, clock) = (old.app_id(), Arc::clone(&w.clock));
            drop(old);
            old = w
                .load_on_clock(&w.alice, Arc::clone(&storage), app_id, clock)
                .await;
        }
        assert!(old.paused().is_some());
        let requests = w.router.log().len();
        assert!(!old.requests().await.unwrap().complete);
        assert!(!old.receipts(ReceiptsOf::All).await.unwrap().complete);
        assert!(!Box::pin(old.allowances()).await.unwrap().complete);
        assert!(!old.payee_activity().await.unwrap().complete);
        let mut held: Vec<_> = old.requests().await.unwrap().entries;
        held.sort_by_key(|view| view.request != bought);
        assert_eq!(held.len(), 2);
        assert_eq!(held[0].request, bought);
        assert_eq!(held[0].status, RequestStatus::Paid);
        assert_eq!(held[1].request, open);
        assert_eq!(old.request(&open).await.unwrap().request, open);
        assert_eq!(old.receipts(ReceiptsOf::All).await.unwrap().len(), 1);
        assert_eq!(Box::pin(old.allowances()).await.unwrap().len(), 1);
        let shown = Box::pin(old.allowance(&allowance)).await.unwrap();
        assert_eq!(shown.record, allowance);
        let sales = old.payee_activity().await.unwrap();
        assert_eq!(sales.len(), 1);
        assert_eq!(sales[0].request_hash, Some(sold.request_hash));
        acts_refused_paused(&w, &mut old, &open).await;
        assert_eq!(w.router.log().len(), requests);
    }
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_restore_elsewhere_copy_paused_before_its_listing_reads_as_paused() {
    // A restored copy whose listing failed is restored again elsewhere and pauses. It may
    // lack records and never lists them, so its lists aren't complete and a read of one is
    // refused as paused, never as one to call again, before and after a load (Dispatch spec
    // 3.6, 12.4).
    let w = World::new();
    let (mut first, mut shop) = seller_and_buyer(&w, &store()).await;
    let open = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    first.receive(None).await.unwrap();
    let backup = first.backup().await.unwrap();
    drop(first);
    let storage = store();
    let mut old = crate::finish_reconcile::restore_on(&w, &backup, Arc::clone(&storage)).await;
    w.alice.dispatch().fail_next(Fault::Unreachable {
        path: "records?collection=".into(),
        after: 0,
    });
    old.receive(None).await.unwrap_err();
    assert!(!old.requests().await.unwrap().complete);
    let unlisted = old.request(&open).await.unwrap_err();
    assert_eq!(
        unlisted.refusal(),
        Some(&Refusal::NotNow(NotNowReason::RecordsNotListed))
    );
    let backup = old.backup().await.unwrap();
    assert!(old.app_mut().rotate().await.unwrap());
    let _new = restored(&w, &backup).await;
    pauses_once_listed(&mut old).await;

    reads_refused_paused(&old, &open).await;
    acts_refused_paused(&w, &mut old, &open).await;
    let app_id = old.app_id();
    drop(old);
    let mut old = w
        .load_on_clock(&w.alice, storage, app_id, Arc::clone(&w.clock))
        .await;
    reads_refused_paused(&old, &open).await;
    acts_refused_paused(&w, &mut old, &open).await;
    assert!(w.rail.all_pay_calls().is_empty());
}

#[tokio::test]
async fn test_restore_elsewhere_copy_paused_under_a_new_certificate_reads_as_paused() {
    // The old copy took a certificate that reads more and hadn't listed its records under it,
    // for want of its scope keys or of a read since, when another copy took over. It may lack
    // what that certificate reads, also with a `missed` item's mark beside it (Paykit spec
    // 8.1, "Records not listed yet"; Dispatch spec 3.6).
    for keys in [false, true] {
        let w = World::new();
        let storage = store();
        let mut old = w.wallet_on("wallet", Arc::clone(&storage)).await;
        let mut shop = w.shop().await;
        let open = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        old.receive(None).await.unwrap();
        let backup = old.backup().await.unwrap();
        let wider = AppScopes::new().pay().request().build().unwrap();
        let (app_id, before) = (old.app_id(), old.app().cert().clone());
        let renewed = crate::certificate::renew(&w, app_id, &wider, crate::common::HOUR_MS);
        crate::certificate::list(&w, app_id, &before, &renewed);
        if keys {
            crate::certificate::store_bundle(&w, app_id, &renewed);
        }
        old.receive(None).await.unwrap();
        assert_eq!(old.app().cert().hash(), renewed.hash());
        let reason = if keys {
            NotNowReason::RecordsNotListed
        } else {
            NotNowReason::ScopeKeysAwaited
        };
        assert!(!old.requests().await.unwrap().complete);
        let waits = old.request(&open).await.unwrap_err();
        assert_eq!(waits.refusal(), Some(&Refusal::NotNow(reason)));
        assert!(old.app_mut().rotate().await.unwrap());
        request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
        let mut new = restored(&w, &backup).await;
        while new.receive(None).await.unwrap().report.more {}
        if keys {
            pauses_once_listed(&mut old).await;
            let missed = old.app().protocol_get("paykit", b"ml").await.unwrap();
            assert!(missed.is_some());
        } else {
            // A read waits for the keys before it gets to the feed: the first backup after a
            // load looks for another copy.
            drop(old);
            old = w
                .load_on_clock(&w.alice, storage, app_id, Arc::clone(&w.clock))
                .await;
            refused_paused(old.backup().await);
        }

        reads_refused_paused(&old, &open).await;
        acts_refused_paused(&w, &mut old, &open).await;
        assert!(w.rail.all_pay_calls().is_empty());
    }
}

/// `store`'s state of `app_id` in a store of its own: an older database put back.
pub(crate) fn put_back(entries: Vec<KeyValue>, app_id: &[u8; 16]) -> Arc<dyn StateStore> {
    let (storage, ns) = (store(), client_namespace(app_id));
    let mut batch = WriteBatch::new();
    for (key, value) in entries {
        batch.put(&ns, key, value).unwrap();
    }
    storage.commit(batch).unwrap();
    storage
}

#[tokio::test]
async fn test_restore_from_store_goes_on_after_an_older_store_was_put_back() {
    // A payment made and a receive key registered since the older state look to a load like
    // another copy's work, and pause it. The restore from that store ends the pause: the app
    // goes on as itself, shows the payment as paid and pays nothing twice (Dispatch spec
    // 3.6, 12.4; Paykit spec 7.3).
    let w = World::new();
    let storage = store();
    let mut app = w.wallet_on("server", Arc::clone(&storage)).await;
    let app_id = app.app_id();
    let mut shop = w.shop().await;
    let first = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let other = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    app.receive(None).await.unwrap();
    let older = storage
        .scan(&client_namespace(&app_id), b"", None, u32::MAX)
        .unwrap();
    let paid = app.pay_request(&first, PayOptions::default()).await.outcome;
    let Ok(PayOutcome::Paid { attempt_id, .. }) = paid else {
        panic!("{paid:?}");
    };
    assert!(app.app_mut().rotate().await.unwrap());
    app.receive(None).await.unwrap();
    drop(app);

    let storage = put_back(older, &app_id);
    let env = || w.env(&w.alice, Arc::clone(&storage));
    let rail = || Arc::clone(&w.rail) as Arc<dyn Rail>;
    let config = PaykitConfig::default;
    let mut loaded = Paykit::load(env(), config(), app_id, rail(), w.timer())
        .await
        .unwrap();
    pauses_at_its_read(&mut loaded).await;
    drop(loaded);
    let mut app = Paykit::restore_from_store(env(), config(), app_id, rail(), w.timer())
        .await
        .unwrap();
    assert_eq!((app.app_id(), app.paused()), (app_id, None));
    assert!(app.app().reconcile_mode());
    let report = crate::finish_reconcile::finished(&mut app).await;
    // The payment's outcome is in its shared record, so nothing of it is left to settle.
    assert!(report.resolved.is_empty(), "{report:?}");
    assert!(report.doubtful.is_empty(), "{report:?}");
    let status = app.request(&first).await.unwrap().status;
    assert_eq!(status, RequestStatus::Paid);
    let options = crate::common::over_hold(&app, &other).await;
    let paid = app.pay_request(&other, options).await.outcome.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    app.receive(None).await.unwrap();
    assert_eq!(app.paused(), None);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 2);
}

#[tokio::test]
async fn test_restore_same_backup_again_keeps_the_payment_made_since() {
    // The host stops before it noted that its restore was done, and restores the same backup
    // again over the store. The wallet opens as it was (Dispatch spec 12.4): the payment made
    // in between is on record and never made again, the other request open at the backup is
    // paid with no confirmation, and nothing reconciles anew.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let first = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let second = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    drop(wallet);

    let storage = store();
    let restore = || {
        Paykit::restore(
            w.env(&w.alice, Arc::clone(&storage)),
            PaykitConfig::default(),
            &backup,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        )
    };
    let paid = |outcome: PayOutcome| {
        let PayOutcome::Paid { attempt_id, .. } = outcome else {
            panic!("{outcome:?}");
        };
        attempt_id
    };
    let mut app = restore().await.unwrap();
    app.receive(None).await.unwrap();
    app.finish_restore().await.unwrap();
    let told = app.pay_request(&first, PayOptions::default()).await;
    let attempt = paid(told.outcome.unwrap());
    let payments = app.payments().await.unwrap();
    drop(app);

    let mut again = restore().await.unwrap();
    assert!(again.app().already_restored());
    assert!(!again.app().reconcile_mode());
    assert_eq!(again.payments().await.unwrap(), payments);
    let status = again.request(&first).await.unwrap().status;
    assert_eq!(status, RequestStatus::Paid);
    let refused = again.pay_request(&first, PayOptions::default()).await;
    assert_eq!(
        refused.outcome.unwrap_err().refusal(),
        Some(&Refusal::AlreadyPaid)
    );
    let told = again.pay_request(&second, PayOptions::default()).await;
    let other = paid(told.outcome.unwrap());
    assert_eq!(w.rail.executions(&attempt), 1);
    assert_eq!(w.rail.executions(&other), 1);
    assert_eq!(w.rail.all_executions().len(), 2);
}

#[tokio::test]
async fn test_restore_same_backup_twice_is_clean_when_nobody_else_acted() {
    // The host restores the same backup twice into one store, and stopped before or after the
    // first restore's read. Only this wallet acted, so it doesn't take its own key for another
    // copy's (Dispatch spec 3.6, 12.4): the restore is clean, the payee gets no message, and
    // the request open at the backup is paid with no confirmation.
    use pubky_dispatch_client::app::{AppEvent, HeldCursor};
    for read_between in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        let backup = wallet.backup().await.unwrap();
        drop(wallet);
        let sent = w.bob.dispatch().entries_from(&w.alice_id());

        let storage = store();
        let restore = || {
            Paykit::restore(
                w.env(&w.alice, Arc::clone(&storage)),
                PaykitConfig::default(),
                &backup,
                Arc::clone(&w.rail) as Arc<dyn Rail>,
                w.timer(),
            )
        };
        let mut first = restore().await.unwrap();
        if read_between {
            first.receive(None).await.unwrap();
        }
        drop(first);
        let mut again = restore().await.unwrap();
        let read = again.receive(None).await.unwrap();
        let elsewhere = |event: &AppEvent| matches!(event, AppEvent::RegisteredElsewhere { .. });
        assert!(!read.report.events.iter().any(elsewhere), "{read:?}");
        assert_eq!(again.paused(), None);
        assert_eq!(again.app().restore_held_cursor(), Some(HeldCursor::Clean));
        again.finish_restore().await.unwrap();
        again.flush().await.unwrap();
        assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), sent);
        let told = again.pay_request(&request, PayOptions::default()).await;
        assert!(
            matches!(told.outcome, Ok(PayOutcome::Paid { .. })),
            "{:?}",
            told.outcome
        );
        assert_eq!(w.rail.all_executions().len(), 1);
    }
}

#[tokio::test]
async fn test_restore_reconciles_a_payment_made_after_the_backup() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();

    // Paid after the backup, then the device is lost before the outcome is written.
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    w.rail.settle(&attempt_id, true);
    drop(wallet);

    let mut app = restored(
        &w,
        &PaykitBackup::from_bytes(&backup.to_bytes().unwrap()).unwrap(),
    )
    .await;
    // Reconcile mode: no attempt before the reconciliation, which the user may have to end,
    // so it is held for the user as at a first handoff.
    let refused = app
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(Refusal::HeldForUser(
                paykit_sdk::HeldForUserReason::DispatchClient(_)
            ))
        ),
        "{refused:?}"
    );

    let report = app.reconcile().await.unwrap();
    assert!(report.doubtful.is_empty(), "{report:?}");
    app.finish_restore().await.unwrap();
    assert_eq!(
        app.request(&request).await.unwrap().status,
        RequestStatus::Paid
    );
    let refused = app
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::AlreadyPaid));
    assert_eq!(w.rail.executions(&attempt_id), 1);
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_restore_resolves_a_restored_journal_entry_and_sends_its_proof() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    // The backup holds the journal with the payment in flight.
    let backup = wallet.backup().await.unwrap();
    w.rail.settle(&attempt_id, true);
    drop(wallet);

    let mut app = restored(&w, &backup).await;
    let report = app.reconcile().await.unwrap();
    assert!(
        matches!(report.resolved.as_slice(), [PayOutcome::Paid { .. }]),
        "{report:?}"
    );
    app.finish_restore().await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        paykit_sdk::PayeeStatus::ProofReceived
    );
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_restore_restored_entry_found_paid_stays_paid_once_the_history_forgets() {
    // The backup holds a payment in flight. The restored app's entry stays open while the
    // method still reports the payment pending; the first installation, still running,
    // then has its user confirm the failure, and the method answers that it was paid. The restored entry keeps
    // that answer, so once the method's history no longer lists the payment, the obligation
    // is still refused as paid, not shown as a doubt the user may pay over (Paykit spec 7.1,
    // No new attempt once paid).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    let backup = wallet.backup().await.unwrap();
    // The device is restored from the backup while the payment is still pending at the
    // method: the restored entry stays open as a doubt.
    let mut app = restored(&w, &backup).await;
    app.reconcile().await.unwrap();
    app.finish_restore().await.unwrap();
    // The first installation, still running, then has its user confirm the failure.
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
    w.rail.settle(&attempt_id, true);
    let claim = crate::paid_after_failure::claim_of(&mut app).await;
    let refused = app
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::AlreadyPaid),
        "{refused:?}"
    );
    w.rail.forget_history(&attempt_id);
    let refused = app
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::AlreadyPaid),
        "{refused:?}"
    );
    assert_eq!(crate::paid_after_failure::claim_of(&mut app).await, claim);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_restore_restored_failure_found_paid_stays_paid_once_the_history_forgets() {
    // The restored app keeps the method's failure of a payment from the backup but can't
    // write the outcome; the first installation, still running, then has its user confirm
    // the failure, and the method answers that the payment was made after all. The restored
    // entry keeps that answer: once the method's history no longer lists the payment, the
    // obligation is still refused as paid (Paykit spec 7.1, No new attempt once paid).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    let backup = wallet.backup().await.unwrap();
    let mut app = restored(&w, &backup).await;
    app.reconcile().await.unwrap();
    app.finish_restore().await.unwrap();
    w.rail.settle(&attempt_id, false);
    // The outcome's write and its retry don't go through.
    for _ in 0..2 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                path: "/ops".into(),
                after: 0,
            });
    }
    let _ = app.resume_payments().await;
    assert_eq!(
        app.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::RailFailed
    );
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
    w.rail.complete_after_failure(&attempt_id);
    let claim = crate::paid_after_failure::claim_of(&mut app).await;
    for forgotten in [false, true] {
        if forgotten {
            w.rail.forget_history(&attempt_id);
        }
        let refused = app
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap_err();
        assert_eq!(
            refused.refusal(),
            Some(&Refusal::AlreadyPaid),
            "forgotten {forgotten}: {refused:?}"
        );
    }
    assert_eq!(crate::paid_after_failure::claim_of(&mut app).await, claim);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_restore_restored_failure_found_paid_keeps_its_claim_failure_through_a_replayed_write()
{
    // The restored app's write of the method's failure reaches the Dispatch but its answer
    // is lost, so the batch stays kept with the entry as it was before the payment was found
    // made. The next payment call finds it made and keeps that answer; the resume then
    // sends the kept batch again, which writes that older copy back. The payment still
    // reads as made after `failed` was on its claim: a receipt that comes once the claim is
    // gone tells the user (Paykit spec 7.2, What a payment method declares).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut app = restored(&w, &backup).await;
    app.reconcile().await.unwrap();
    app.finish_restore().await.unwrap();
    w.rail.settle(&attempt_id, false);
    // The failure's write applies with its answer lost, and its retry doesn't go through.
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::LoseAnswer {
            path: "/ops".into(),
        });
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/ops".into(),
            after: 0,
        });
    let _ = app.resume_payments().await;
    w.rail.complete_after_failure(&attempt_id);
    let refused = app
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::AlreadyPaid),
        "{refused:?}"
    );
    let resumed = app.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Paid { .. }]),
        "{resumed:?}"
    );
    shop.receive(None).await.unwrap();
    w.clock
        .advance_ms(32 * pubky_dispatch_core::records::DAY_MS);
    app.receive(None).await.unwrap();
    app.app_mut().prune_claim_evidence().await.unwrap();
    app.resume_payments().await.unwrap();
    let record = shop.payee_activity().await.unwrap()[0].record;
    assert!(shop.confirm_payment(&record).await.unwrap().is_some());
    app.receive(None).await.unwrap();
    let notices: Vec<_> = app
        .notices()
        .await
        .unwrap()
        .into_iter()
        .filter(|notice| notice.kind == paykit_sdk::NoticeKind::PaidAfterFailed)
        .collect();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].attempt_id, Some(attempt_id));
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_restore_unresolvable_attempt_stays_doubtful() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    drop(wallet);
    // The method's history lost the handoff: nothing can tell whether it paid.
    w.rail.forget_history(&attempt_id);

    let mut app = restored(&w, &backup).await;
    let report = app.reconcile().await.unwrap();
    assert_eq!(report.doubtful.len(), 1, "{report:?}");
    assert_eq!(report.doubtful[0].attempts, vec![attempt_id]);
    // Nothing showed it paid: its obligation isn't named paid.
    let named = format!(
        "ps/{}",
        pubky_dispatch_core::enc::b64(&report.doubtful[0].obligation)
    );
    assert!(!crate::paid_after_failure::holds(&app, &named).await);
    // The user, who has seen "may already be paid", resolves it as paid.
    app.resolve_attempt(
        &report.doubtful[0].obligation,
        attempt_id,
        paykit_sdk::Resolution::Done,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    app.finish_restore().await.unwrap();
    assert_eq!(
        app.request(&request).await.unwrap().status,
        RequestStatus::Paid
    );
}

/// Whether the payer's request record of `request` holds a proof (Paykit wire 5.3).
async fn record_holds_proof(app: &Paykit, request: &paykit_sdk::RequestRef) -> bool {
    let key = app.request(request).await.unwrap().record;
    let held = app.app().shared_record(&key).await.unwrap().unwrap();
    let value: serde_json::Value = serde_json::from_slice(held.content.value().unwrap()).unwrap();
    !value["proof"].is_null()
}

/// A payment of `request` made after `backup`, paid by the rail while its outcome was never
/// written: the device is lost, and the app restored from the backup reconciles.
async fn paid_after_the_backup(
    w: &World,
    wallet: &mut Paykit,
    request: &paykit_sdk::RequestRef,
    options: PayOptions,
) -> (paykit_lib::AttemptId, PaykitBackup) {
    let backup = wallet.backup().await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } =
        wallet.pay_request(request, options).await.outcome.unwrap()
    else {
        panic!("pending");
    };
    w.rail.settle(&attempt_id, true);
    (attempt_id, backup)
}

#[tokio::test]
async fn test_restore_paid_attempt_after_the_backup_writes_and_sends_its_proof() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let (attempt_id, backup) =
        paid_after_the_backup(&w, &mut wallet, &request, PayOptions::default()).await;
    drop(wallet);

    let mut app = restored(&w, &backup).await;
    let report = app.reconcile().await.unwrap();
    assert!(report.doubtful.is_empty(), "{report:?}");
    assert!(
        matches!(
            report.resolved.as_slice(),
            [PayOutcome::Paid {
                proof_msg_id: Some(_),
                ..
            }]
        ),
        "{report:?}"
    );
    // The payer's record holds the proof, which stops a second payment once the claim is
    // gone (Paykit spec 7.2), and the payee gets it and verifies it.
    assert!(record_holds_proof(&app, &request).await);
    app.finish_restore().await.unwrap();
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales[0].status, paykit_sdk::PayeeStatus::ProofReceived);
    assert_eq!(sales[0].attempt_id, Some(attempt_id));
    assert!(shop
        .verify_payment(&sales[0].record)
        .await
        .unwrap()
        .is_some());
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_restore_rebuilt_payment_keeps_its_facts_no_longer_than_its_entry() {
    // Reconcile keeps the method's answer for the obligation before it rebuilds the entry,
    // which it then finishes. The attempt is under no Allowance, so no ledger lists it: once
    // the deadline and the 30 days after it are over, the facts go with the entry and the
    // record of the obligation seen paid (Paykit spec 7.1, No new attempt once paid).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let deadline = w.clock.now_ms() + 12 * crate::common::HOUR_MS;
    let sent = draft("1", w.clock.now_ms()).with_payment_deadline_ms(deadline);
    let request = request_from(&mut shop, w.alice_id(), sent).await;
    wallet.receive(None).await.unwrap();
    let (attempt_id, backup) =
        paid_after_the_backup(&w, &mut wallet, &request, PayOptions::default()).await;
    drop(wallet);

    let mut app = restored(&w, &backup).await;
    let report = app.reconcile().await.unwrap();
    assert!(report.doubtful.is_empty(), "{report:?}");
    app.finish_restore().await.unwrap();
    let obligation = app.payments().await.unwrap()[0].obligation;
    let keys = [
        crate::local_state::journal(&attempt_id),
        format!("jf/{}", attempt_id.to_text()),
        format!("ps/{}", pubky_dispatch_core::enc::b64(&obligation)),
    ];
    for key in &keys {
        assert!(crate::paid_after_failure::holds(&app, key).await, "{key}");
    }
    w.clock
        .set_ms(deadline + 30 * pubky_dispatch_core::records::DAY_MS + 60_000);
    app.receive(None).await.unwrap();
    app.resume_payments().await.unwrap();
    for key in &keys {
        assert!(!crate::paid_after_failure::holds(&app, key).await, "{key}");
    }
}

#[tokio::test]
async fn test_restore_paid_attempt_whose_outcome_write_fails_is_written_at_a_resume() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let (attempt_id, backup) =
        paid_after_the_backup(&w, &mut wallet, &request, PayOptions::default()).await;
    drop(wallet);
    let mut app = restored(&w, &backup).await;
    // The rebuilt payment's outcome batch can't connect.
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/ops".into(),
            after: 0,
        });
    let report = app.reconcile().await.unwrap();
    assert!(
        matches!(
            report.resolved.as_slice(),
            [PayOutcome::PaidOutcomeUnwritten { .. }]
        ),
        "{report:?}"
    );
    // The journal keeps it paid, with its proof, and a resume writes the outcome.
    let payments = app.payments().await.unwrap();
    assert_eq!(payments.len(), 1);
    assert_eq!(payments[0].stage, paykit_sdk::Stage::RailPaid);
    app.resume_payments().await.unwrap();
    assert_eq!(
        app.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Finished
    );
    assert!(record_holds_proof(&app, &request).await);
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_restore_paid_attempt_to_a_single_use_list_endpoint_sends_its_proof() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    let mut any = draft("1", w.clock.now_ms());
    any.destination = paykit_lib::bodies::RequestDestination::Any;
    let request = request_from(&mut shop, w.alice_id(), any).await;
    wallet.receive(None).await.unwrap();
    // Its single-use mark names the attempt: the destination paid is known.
    let options =
        PayOptions::default().with_endpoint(crate::common::endpoint("btc-bitcoin-p2wpkh"));
    let (attempt_id, backup) = paid_after_the_backup(&w, &mut wallet, &request, options).await;
    drop(wallet);

    let mut app = restored(&w, &backup).await;
    let report = app.reconcile().await.unwrap();
    assert!(report.doubtful.is_empty(), "{report:?}");
    assert!(record_holds_proof(&app, &request).await);
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales[0].attempt_id, Some(attempt_id));
    assert!(shop
        .verify_payment(&sales[0].record)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn test_restore_paid_attempt_to_an_unknown_destination_stays_doubtful() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    // The request offers two endpoints: the records can't tell which one was paid.
    let mut two = draft("1", w.clock.now_ms());
    if let paykit_lib::bodies::RequestDestination::Endpoints(endpoints) = &mut two.destination {
        endpoints.insert(
            crate::common::endpoint("btc-bitcoin-p2wpkh"),
            paykit_lib::PaymentEndpointPayload::new("bc1qrequest").unwrap(),
        );
    }
    let request = request_from(&mut shop, w.alice_id(), two).await;
    wallet.receive(None).await.unwrap();
    let (attempt_id, backup) =
        paid_after_the_backup(&w, &mut wallet, &request, PayOptions::default()).await;
    drop(wallet);

    let mut app = restored(&w, &backup).await;
    let report = app.reconcile().await.unwrap();
    // No proof can be written for it, so it isn't settled without one: it stays "may be
    // paid", for the user or a receipt.
    assert_eq!(report.doubtful.len(), 1, "{report:?}");
    assert_eq!(report.doubtful[0].attempts, vec![attempt_id]);
    assert!(!record_holds_proof(&app, &request).await);
    let claim = app
        .app_mut()
        .read_claim(&report.doubtful[0].obligation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        claim.view.status,
        pubky_dispatch_core::claims::ClaimStatus::Attempting
    );
}

#[tokio::test]
async fn test_restore_paid_attempt_to_an_unknown_destination_is_paid_whatever_its_claim_shows() {
    // The method's history shows the attempt paid, but the records can't tell which of two
    // endpoints was paid, so no entry is rebuilt and the attempt stays doubtful. That the
    // payment was made is kept for its obligation all the same: once the attempt is shown
    // `unknown`, a payment by hand is refused, whatever doubt the user confirms (Paykit spec
    // 7.1, No new attempt once paid).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut two = crate::paid_after_failure::undated();
    if let paykit_lib::bodies::RequestDestination::Endpoints(endpoints) = &mut two.destination {
        endpoints.insert(
            crate::common::endpoint("btc-bitcoin-p2wpkh"),
            paykit_lib::PaymentEndpointPayload::new("bc1qrequest").unwrap(),
        );
    }
    let request = request_from(&mut shop, w.alice_id(), two).await;
    wallet.receive(None).await.unwrap();
    let (attempt_id, backup) =
        paid_after_the_backup(&w, &mut wallet, &request, PayOptions::default()).await;
    drop(wallet);

    // Restored with its cursor unknown: the request is held after the restore, a warning
    // the user could confirm.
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
    let report = app.reconcile().await.unwrap();
    assert_eq!(report.doubtful.len(), 1, "{report:?}");
    let obligation = report.doubtful[0].obligation;
    app.finish_restore().await.unwrap();
    // Left open, the attempt is orphaned; the user resolves it `unknown`, which a
    // confirmation would pass.
    w.clock
        .set_ms(w.clock.now_ms() + 3 * pubky_dispatch_core::records::DAY_MS);
    app.resolve_attempt(
        &obligation,
        attempt_id,
        paykit_sdk::Resolution::Unknown,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    // Refused at once, before any warning the user could confirm, and whatever is confirmed.
    let first = app
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(first.refusal(), Some(&Refusal::AlreadyPaid), "{first:?}");
    refused_as_paid(&mut app, &request).await;
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_restore_reconcile_keeps_the_settled_mark_it_reads() {
    // The user's `done` settles the claim after the backup, its record holding no proof. A
    // wallet restored from that backup, its cursor unknown, reads the SETTLED claim in the
    // reconcile and keeps its mark there, as the feed's read would: once the claim is gone,
    // a payment by hand is still refused as paid (Paykit spec 7.2, Kept proofs; 7.1, No new
    // attempt once paid).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(
        &mut shop,
        w.alice_id(),
        crate::paid_after_failure::undated(),
    )
    .await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            paykit_sdk::Resolution::Done,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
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
    let mark = format!("so/{}", pubky_dispatch_core::enc::b64(&obligation));
    assert!(!crate::paid_after_failure::holds(&app, &mark).await);
    app.reconcile().await.unwrap();
    assert!(crate::paid_after_failure::holds(&app, &mark).await);
    app.finish_restore().await.unwrap();

    // The claim, pinned to no deadline, is deleted after 400 days; the certificates are
    // renewed halfway so all stay current.
    let start = w.clock.now_ms();
    w.clock
        .set_ms(start + 200 * pubky_dispatch_core::records::DAY_MS);
    crate::paid_after_failure::renew_all(&w, &mut [("wallet", &mut app)], &mut shop).await;
    w.clock.set_ms(
        start
            + pubky_dispatch_core::claims::MAX_CLAIM_AGE_MS
            + pubky_dispatch_core::records::DAY_MS,
    );
    app.receive(None).await.unwrap();
    assert!(app
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .is_none());
    let options = crate::common::over_hold(&app, &request).await;
    let refused = app
        .pay_request(&request, options)
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::AlreadyPaid),
        "{refused:?}"
    );
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// A payment of `request` by `app` is refused as paid, the doubt shown, if any, confirmed.
async fn refused_as_paid(app: &mut Paykit, request: &paykit_sdk::RequestRef) {
    let mut options = PayOptions::default();
    for _ in 0..2 {
        let refused = app
            .pay_request(request, options.clone())
            .await
            .outcome
            .unwrap_err();
        match refused.refusal() {
            Some(Refusal::AlreadyPaid) => return,
            Some(Refusal::MayBePaid {
                doubt: Some(doubt), ..
            }) => options = PayOptions::default().with_may_be_paid_confirmed((**doubt).clone()),
            _ => panic!("{refused:?}"),
        }
    }
    panic!("a confirmed doubt was refused again, not as paid");
}

/// A backup of a wallet with one payment in flight, as JSON, to damage, and the wallet's
/// App ID.
async fn backup_with_a_payment(w: &World) -> (serde_json::Value, [u8; 16]) {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.labelled_shop("shop1", "shop1").await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let bytes = wallet.backup().await.unwrap().to_bytes().unwrap();
    (serde_json::from_slice(&bytes).unwrap(), wallet.app_id())
}

/// Paykit's layer of a backup: its local state, each value as Paykit keeps it.
pub(crate) fn layer_of(backup: &serde_json::Value) -> Vec<(Vec<u8>, serde_json::Value)> {
    let data = backup["layers"][0]["data"].as_str().unwrap();
    let bytes = pubky_dispatch_core::enc::unb64(data).unwrap();
    paykit_sdk::read_backup_layer(&bytes)
        .unwrap()
        .into_iter()
        .map(|(k, v)| (k, serde_json::from_slice(&v).unwrap()))
        .collect()
}

/// `backup` with Paykit's layer replaced by `state`.
pub(crate) fn with_layer(
    backup: &serde_json::Value,
    state: Vec<(Vec<u8>, serde_json::Value)>,
) -> serde_json::Value {
    let state: Vec<(Vec<u8>, Vec<u8>)> = state
        .into_iter()
        .map(|(k, v)| (k, serde_json::to_vec(&v).unwrap()))
        .collect();
    let mut out = backup.clone();
    out["layers"][0]["data"] = serde_json::Value::String(pubky_dispatch_core::enc::b64(
        &paykit_sdk::write_backup_layer(&state),
    ));
    out
}

/// Restore from `backup` on `store`: the error, or a panic if it was taken.
pub(crate) async fn refused_restore(
    w: &World,
    backup: serde_json::Value,
    store: Arc<dyn pubky_dispatch_client::store::StateStore>,
) -> paykit_sdk::PaykitError {
    let backup = PaykitBackup::from_bytes(&serde_json::to_vec(&backup).unwrap()).unwrap();
    let restored = Paykit::restore(
        w.env(&w.alice, store),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await;
    match restored {
        Ok(_) => panic!("a refused backup was restored"),
        Err(error) => error,
    }
}

/// Nothing of the app is in `store`: it doesn't load.
pub(crate) async fn nothing_restored(
    w: &World,
    store: Arc<dyn pubky_dispatch_client::store::StateStore>,
    app_id: [u8; 16],
) {
    let loaded = Paykit::load(
        w.env(&w.alice, store),
        PaykitConfig::default(),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await;
    assert!(loaded.is_err(), "the app's state was written");
}

pub(crate) fn is_refused(error: &paykit_sdk::PaykitError) -> bool {
    matches!(
        error,
        paykit_sdk::PaykitError::Client(pubky_dispatch_client::app::AppError::InvalidData(_))
    )
}

/// `good`'s layer with a notice that a message from bob was given up, `notice` its value.
fn with_given_up_notice(
    w: &World,
    good: &serde_json::Value,
    notice: serde_json::Value,
) -> serde_json::Value {
    let mut state = layer_of(good);
    let key = format!(
        "nt/{}/123e4567-e89b-42d3-a456-426614174000",
        pubky_dispatch_core::enc::b64(&w.bob_id())
    );
    state.push((
        key.into_bytes(),
        serde_json::json!({ "v": 11, "d": notice }),
    ));
    with_layer(good, state)
}

/// A kept notice that a message from bob was given up, its stored entry at local ID 4.
fn given_up_notice(w: &World) -> serde_json::Value {
    serde_json::json!({
        "kind": "message_given_up",
        "attempt_id": null,
        "msg_id": "123e4567-e89b-42d3-a456-426614174000",
        "counterparty": pubky_dispatch_core::enc::b64(&w.bob_id()),
        "request_hash": null,
        "raised_at_ms": 3,
        "acknowledged": false,
        "stored": { "stored_id": 4, "hash": pubky_dispatch_core::enc::b64(&[5; 32]) }
    })
}

#[tokio::test]
async fn test_restore_given_up_notice_with_its_entry_restored() {
    let w = World::new();
    let (good, _) = backup_with_a_payment(&w).await;
    let backup = with_given_up_notice(&w, &good, given_up_notice(&w));
    let backup = PaykitBackup::from_bytes(&serde_json::to_vec(&backup).unwrap()).unwrap();
    let restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_eq!(restored.notices().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_restore_given_up_notice_without_its_entry_refused() {
    let w = World::new();
    let (good, app_id) = backup_with_a_payment(&w).await;
    let mut notice = given_up_notice(&w);
    notice.as_object_mut().unwrap().remove("stored");
    let target = store();
    let error = refused_restore(
        &w,
        with_given_up_notice(&w, &good, notice),
        Arc::clone(&target),
    )
    .await;
    assert!(is_refused(&error), "{error:?}");
    nothing_restored(&w, target, app_id).await;
}

/// A message given up with no entry stored, from `origin` (`key_wait` or `kept_reply`).
fn given_up_notice_from(w: &World, origin: &str) -> serde_json::Value {
    let mut notice = given_up_notice(w);
    let object = notice.as_object_mut().unwrap();
    object.remove("stored");
    object.insert("origin".into(), serde_json::json!(origin));
    notice
}

#[tokio::test]
async fn test_restore_given_up_notice_with_no_entry_from_its_origin_restored() {
    // A message whose entry the client dropped while it waited for a key, or a kept reply
    // given up, has no entry stored: its notice names where it came from, and restores with
    // no handle.
    for origin in ["key_wait", "kept_reply"] {
        let w = World::new();
        let (good, _) = backup_with_a_payment(&w).await;
        let backup = with_given_up_notice(&w, &good, given_up_notice_from(&w, origin));
        let backup = PaykitBackup::from_bytes(&serde_json::to_vec(&backup).unwrap()).unwrap();
        let restored = Paykit::restore(
            w.env(&w.alice, store()),
            PaykitConfig::default(),
            &backup,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        )
        .await
        .unwrap();
        let notices = restored.notices().await.unwrap();
        assert_eq!(notices.len(), 1, "{origin}: {notices:?}");
        assert_eq!(notices[0].kind, paykit_sdk::NoticeKind::MessageGivenUp);
    }
}

#[tokio::test]
async fn test_restore_given_up_notice_with_an_origin_and_a_handle_refused() {
    // A notice naming an origin has no entry stored: one that also holds a handle is a
    // state no run leaves.
    for origin in ["key_wait", "kept_reply"] {
        let w = World::new();
        let (good, app_id) = backup_with_a_payment(&w).await;
        let mut notice = given_up_notice(&w);
        notice["origin"] = serde_json::json!(origin);
        let target = store();
        let error = refused_restore(
            &w,
            with_given_up_notice(&w, &good, notice),
            Arc::clone(&target),
        )
        .await;
        assert!(is_refused(&error), "{origin}: {error:?}");
        nothing_restored(&w, target, app_id).await;
    }
}

#[tokio::test]
async fn test_restore_given_up_notice_acknowledged_refused() {
    let w = World::new();
    let (good, app_id) = backup_with_a_payment(&w).await;
    let mut notice = given_up_notice(&w);
    notice["acknowledged"] = serde_json::json!(true);
    let target = store();
    let error = refused_restore(
        &w,
        with_given_up_notice(&w, &good, notice),
        Arc::clone(&target),
    )
    .await;
    assert!(is_refused(&error), "{error:?}");
    nothing_restored(&w, target, app_id).await;
}

#[tokio::test]
async fn test_restore_acknowledged_notice_without_its_payment_refused() {
    // An acknowledged notice is kept only while the journal holds its payment.
    let w = World::new();
    let (good, app_id) = backup_with_a_payment(&w).await;
    let mut state = layer_of(&good);
    let attempt = paykit_lib::AttemptId::from_bytes([9; 16]).to_text();
    let notice = serde_json::json!({
        "kind": "paid_after_failed",
        "attempt_id": attempt,
        "msg_id": null,
        "counterparty": pubky_dispatch_core::enc::b64(&w.bob_id()),
        "request_hash": null,
        "raised_at_ms": 3,
        "acknowledged": true
    });
    state.push((
        format!("nt/{attempt}/paid_after_failed").into_bytes(),
        serde_json::json!({ "v": 11, "d": notice }),
    ));
    let target = store();
    let error = refused_restore(&w, with_layer(&good, state), Arc::clone(&target)).await;
    assert!(is_refused(&error), "{error:?}");
    nothing_restored(&w, target, app_id).await;
}

#[tokio::test]
async fn test_restore_corrupt_journal_refused_and_nothing_written() {
    let w = World::new();
    let (good, app_id) = backup_with_a_payment(&w).await;
    let layer = layer_of(&good);
    let journal = layer
        .iter()
        .position(|(k, _)| k.starts_with(b"j/"))
        .expect("the layer holds the journal");
    assert_eq!(layer[journal].1["d"]["label"], "shop1");
    // Each damage reads as JSON of the right shape, and is refused for its meaning: a label
    // that isn't one, a destination source that isn't one of the three, a list version on a
    // request's own endpoint, and a payment reference dropped from a request's payment.
    let damages: [(&str, serde_json::Value); 4] = [
        ("label", serde_json::json!("Not A Label!")),
        ("source", serde_json::json!("elsewhere")),
        (
            "list_version",
            serde_json::json!({"generation": 1, "counter": 7}),
        ),
        ("payment_reference", serde_json::Value::Null),
    ];
    for (member, value) in damages {
        let mut state = layer.clone();
        let entry = &mut state[journal].1["d"];
        match member {
            "source" | "list_version" => entry["destination"][member] = value,
            _ => entry[member] = value,
        }
        let target = store();
        let error = refused_restore(&w, with_layer(&good, state), Arc::clone(&target)).await;
        assert!(is_refused(&error), "{member}: {error:?}");
        // The journal is checked before anything is written: neither layer is.
        nothing_restored(&w, target, app_id).await;
    }
}

#[tokio::test]
async fn test_restore_journal_entry_without_ask_method_refused_and_nothing_written() {
    // Every journal entry this build writes holds `ask_method`: one without it is of another
    // format, which no restore reads or converts. The backup is refused as invalid data,
    // and neither layer is written.
    let w = World::new();
    let (good, app_id) = backup_with_a_payment(&w).await;
    let mut state = layer_of(&good);
    let journal = state
        .iter()
        .position(|(k, _)| k.starts_with(b"j/"))
        .expect("the layer holds the journal");
    state[journal].1["d"]
        .as_object_mut()
        .unwrap()
        .remove("ask_method")
        .expect("written by this build");
    let target = store();
    let error = refused_restore(&w, with_layer(&good, state), Arc::clone(&target)).await;
    assert!(is_refused(&error), "{error:?}");
    nothing_restored(&w, target, app_id).await;
}

/// A stale backup with open attempt A, and its installation with A failed and only retry B open.
async fn stale_open_backup_with_installation_only_retry(
    w: &World,
    storage: Arc<dyn pubky_dispatch_client::store::StateStore>,
) -> (
    Paykit,
    PaykitBackup,
    paykit_lib::AttemptId,
    paykit_lib::AttemptId,
) {
    let mut wallet = w.wallet_on("wallet", storage).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending {
        attempt_id: first, ..
    } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected attempt A in flight");
    };
    let backup = wallet.backup().await.unwrap();

    w.rail.settle(&first, false);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Failed { attempt_id, .. }] if *attempt_id == first
        ),
        "{outcomes:?}"
    );
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending {
        attempt_id: retry, ..
    } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected installation-only retry B in flight");
    };
    (wallet, backup, first, retry)
}

async fn clear_method_failure(wallet: &mut Paykit, attempt: &paykit_lib::AttemptId) {
    let mut facts = entry_of_facts(wallet, attempt).await;
    assert_eq!(facts["d"]["method_failed"], true);
    facts["d"]["method_failed"] = serde_json::json!(false);
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: format!("jf/{}", attempt.to_text()).into_bytes(),
                value: serde_json::to_vec(&facts).unwrap(),
            }],
        )
        .await
        .unwrap();
}

/// Put the journal entry of `attempt` in `wallet` back as `backup` holds it.
async fn put_entry_back(
    wallet: &mut Paykit,
    backup: &PaykitBackup,
    attempt: &paykit_lib::AttemptId,
) {
    let entry_key = format!("j/{}", attempt.to_text()).into_bytes();
    let backup = serde_json::from_slice(&backup.to_bytes().unwrap()).unwrap();
    let (key, entry) = layer_of(&backup)
        .into_iter()
        .find(|(key, _)| *key == entry_key)
        .unwrap();
    let value = serde_json::to_vec(&entry).unwrap();
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put { key, value }],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn test_restore_in_place_allows_failed_entry_beside_installation_only_retry() {
    let w = World::new();
    let storage = store();
    let (wallet, backup, first, retry) =
        stale_open_backup_with_installation_only_retry(&w, Arc::clone(&storage)).await;
    drop(wallet);
    let restored = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .expect("a definitive failure does not block its retry");
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 2, "{payments:?}");
    assert!(
        payments.iter().all(|payment| payment.restored),
        "{payments:?}"
    );
    let failed = payments
        .iter()
        .find(|payment| payment.attempt_id == first)
        .expect("failed attempt A is preserved");
    assert_eq!(failed.stage, paykit_sdk::Stage::RailFailed);
    let open = payments
        .iter()
        .find(|payment| payment.attempt_id == retry)
        .expect("open retry B is preserved");
    assert_eq!(open.stage, paykit_sdk::Stage::Paying);
    assert_eq!(w.rail.pay_calls(&first), 1);
    assert_eq!(w.rail.pay_calls(&retry), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 2);
}

#[tokio::test]
async fn test_restore_in_place_rejects_duplicate_unresolved_from_installation_only_entry() {
    use pubky_dispatch_client::store::{Fault, FaultStore, StateStore};

    let w = World::new();
    let storage = store();
    let (mut wallet, backup, first, retry) =
        stale_open_backup_with_installation_only_retry(&w, Arc::clone(&storage)).await;
    clear_method_failure(&mut wallet, &first).await;
    put_entry_back(&mut wallet, &backup, &first).await;
    let before = wallet.app().protocol_scan("paykit", b"").await.unwrap();
    let app_id = wallet.app_id();
    drop(wallet);
    let observed = Arc::new(FaultStore::new(Arc::clone(&storage), Fault::None));
    let error = match Paykit::restore(
        w.env(&w.alice, Arc::clone(&observed) as Arc<dyn StateStore>),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    {
        Ok(_) => panic!("unresolved A and installation-only open B were both restored"),
        Err(error) => error,
    };
    assert!(
        matches!(
            &error,
            paykit_sdk::PaykitError::Client(pubky_dispatch_client::app::AppError::InvalidData(_))
        ),
        "{error:?}"
    );
    assert_eq!(observed.commits(), 0);
    let reopened = Paykit::load(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_eq!(
        reopened.app().protocol_scan("paykit", b"").await.unwrap(),
        before
    );
    assert_eq!(w.rail.pay_calls(&first), 1);
    assert_eq!(w.rail.pay_calls(&retry), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 2);
}

#[tokio::test]
async fn test_restore_in_place_refuses_same_attempt_with_different_obligations() {
    use pubky_dispatch_client::store::{Fault, FaultStore, StateStore};

    let w = World::new();
    let storage = store();
    let (mut wallet, backup, first, retry) =
        stale_open_backup_with_installation_only_retry(&w, Arc::clone(&storage)).await;
    clear_method_failure(&mut wallet, &first).await;

    // Replace the installation's restored A with another valid request's entry under A's
    // attempt ID. The backup's A and installation-only B still pay the first request.
    let mut shop = w
        .join(
            &w.bob,
            "other-shop",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    let other_request = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending {
        attempt_id: other, ..
    } = wallet
        .pay_request(&other_request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an attempt for the other obligation");
    };
    let mut other_entry = entry_of(&wallet, &other).await.unwrap();
    other_entry["d"]["attempt_id"] = serde_json::json!(first.to_text());
    other_entry["d"]["restored"] = serde_json::json!(true);
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: format!("j/{}", first.to_text()).into_bytes(),
                value: serde_json::to_vec(&other_entry).unwrap(),
            }],
        )
        .await
        .unwrap();
    let before = wallet.app().protocol_scan("paykit", b"").await.unwrap();
    let app_id = wallet.app_id();
    drop(wallet);

    let observed = Arc::new(FaultStore::new(Arc::clone(&storage), Fault::None));
    let error = match Paykit::restore(
        w.env(&w.alice, Arc::clone(&observed) as Arc<dyn StateStore>),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    {
        Ok(_) => panic!("one attempt restored with two different obligations"),
        Err(error) => error,
    };
    assert!(
        matches!(
            &error,
            paykit_sdk::PaykitError::Client(pubky_dispatch_client::app::AppError::InvalidData(why))
                if why.contains("different obligations")
        ),
        "{error:?}"
    );
    assert_eq!(observed.commits(), 0);
    let reopened = Paykit::load(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_eq!(
        reopened.app().protocol_scan("paykit", b"").await.unwrap(),
        before
    );
    assert_eq!(w.rail.pay_calls(&first), 1);
    assert_eq!(w.rail.pay_calls(&retry), 1);
    assert_eq!(w.rail.pay_calls(&other), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 3);
}

#[tokio::test]
async fn test_restore_in_place_allows_installation_only_open_beside_earlier_restored_entry() {
    let w = World::new();
    let storage = store();
    let (mut wallet, backup, first, retry) =
        stale_open_backup_with_installation_only_retry(&w, Arc::clone(&storage)).await;
    clear_method_failure(&mut wallet, &first).await;
    let backup = serde_json::from_slice(&backup.to_bytes().unwrap()).unwrap();
    let backup = with_journal_member(&backup, "restored", serde_json::json!(true));
    let backup = PaykitBackup::from_bytes(&serde_json::to_vec(&backup).unwrap()).unwrap();
    drop(wallet);
    let restored = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .expect("an earlier-restored open entry is the permitted exception");
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 2, "{payments:?}");
    assert!(
        payments.iter().all(|payment| payment.restored),
        "{payments:?}"
    );
    assert_eq!(
        payments
            .iter()
            .find(|payment| payment.attempt_id == first)
            .map(|payment| payment.stage),
        Some(paykit_sdk::Stage::Paying),
        "{payments:?}"
    );
    assert_eq!(
        payments
            .iter()
            .find(|payment| payment.attempt_id == retry)
            .map(|payment| payment.stage),
        Some(paykit_sdk::Stage::Paying),
        "{payments:?}"
    );
    assert_eq!(w.rail.pay_calls(&first), 1);
    assert_eq!(w.rail.pay_calls(&retry), 1);
}

#[tokio::test]
async fn test_restore_in_place_allows_unrestored_backup_beside_restored_installation_only_entry() {
    // The other ordering of the permitted exception: the backup's A is unrestored, while the
    // installation-only B came back from an earlier restore. Both remain restored afterwards.
    let w = World::new();
    let storage = store();
    let (mut wallet, backup, first, retry) =
        stale_open_backup_with_installation_only_retry(&w, Arc::clone(&storage)).await;
    clear_method_failure(&mut wallet, &first).await;
    let mut entry = entry_of(&wallet, &retry).await.unwrap();
    assert_eq!(entry["d"]["restored"], false);
    entry["d"]["restored"] = serde_json::json!(true);
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: format!("j/{}", retry.to_text()).into_bytes(),
                value: serde_json::to_vec(&entry).unwrap(),
            }],
        )
        .await
        .unwrap();
    drop(wallet);

    let restored = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .expect("the installation-only entry was restored earlier");
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 2, "{payments:?}");
    assert!(payments.iter().all(|payment| payment.restored));
    assert_eq!(
        payments
            .iter()
            .find(|payment| payment.attempt_id == first)
            .map(|payment| payment.stage),
        Some(paykit_sdk::Stage::Paying),
        "{payments:?}"
    );
    assert_eq!(
        payments
            .iter()
            .find(|payment| payment.attempt_id == retry)
            .map(|payment| payment.stage),
        Some(paykit_sdk::Stage::Paying),
        "{payments:?}"
    );
    assert_eq!(w.rail.pay_calls(&first), 1);
    assert_eq!(w.rail.pay_calls(&retry), 1);
}

#[tokio::test]
async fn test_restore_in_place_merges_proof_into_installation_only_open_beside_stale_entry() {
    // The installation-only B is still open in its raw journal, while its facts hold the
    // method's proof. The merged proof exempts it from the open-payment check and survives
    // beside stale open A, with no further handoff (Paykit spec 7.2).
    let w = World::new();
    let storage = store();
    let (mut wallet, backup, first, retry) =
        stale_open_backup_with_installation_only_retry(&w, Arc::clone(&storage)).await;
    clear_method_failure(&mut wallet, &first).await;
    let open_retry = entry_of(&wallet, &retry).await.unwrap();
    assert!(open_retry["d"]["rail_proof"].is_null());
    w.rail.settle(&retry, true);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        outcomes.iter().any(|outcome| matches!(
            outcome,
            PayOutcome::Paid { attempt_id, .. } if *attempt_id == retry
        )),
        "{outcomes:?}"
    );
    let facts = entry_of_facts(&wallet, &retry).await;
    assert!(!facts["d"]["proof"].is_null(), "{facts}");
    // A replay of the older batch leaves the raw journal open without the proof its facts keep.
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: format!("j/{}", retry.to_text()).into_bytes(),
                value: serde_json::to_vec(&open_retry).unwrap(),
            }],
        )
        .await
        .unwrap();
    drop(wallet);

    let restored = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .expect("the merged proof resolves the installation-only entry");
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 2, "{payments:?}");
    assert_eq!(
        payments
            .iter()
            .find(|payment| payment.attempt_id == first)
            .map(|payment| payment.stage),
        Some(paykit_sdk::Stage::Paying),
        "{payments:?}"
    );
    assert_eq!(
        payments
            .iter()
            .find(|payment| payment.attempt_id == retry)
            .map(|payment| payment.stage),
        Some(paykit_sdk::Stage::Finished),
        "{payments:?}"
    );
    let merged = entry_of(&restored, &retry).await.unwrap();
    assert!(!merged["d"]["rail_proof"].is_null(), "{merged}");
    let retained_facts = entry_of_facts(&restored, &retry).await;
    assert_eq!(retained_facts, facts);
    assert_eq!(w.rail.pay_calls(&first), 1);
    assert_eq!(w.rail.pay_calls(&retry), 1);
}

/// A restore in place of a backup that shows attempt A open at `shown`, over an installation
/// where A is `ended` with nothing that says how, and retry B runs. Both are kept, marked
/// restored, and neither is handed off again. Returns A's stage as restored.
async fn ended_entry_beside_retry(ended: &str, shown: &str) -> serde_json::Value {
    let w = World::new();
    let storage = store();
    let (mut wallet, backup, first, retry) =
        stale_open_backup_with_installation_only_retry(&w, Arc::clone(&storage)).await;
    clear_method_failure(&mut wallet, &first).await;
    let facts = entry_of_facts(&wallet, &first).await;
    assert!(facts["d"]["proof"].is_null(), "{facts}");
    let mut entry = entry_of(&wallet, &first).await.unwrap();
    assert!(entry["d"]["rail_proof"].is_null(), "{entry}");
    entry["d"]["stage"] = serde_json::json!(ended);
    entry["d"]["failed_by_method"] = serde_json::json!(false);
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: format!("j/{}", first.to_text()).into_bytes(),
                value: serde_json::to_vec(&entry).unwrap(),
            }],
        )
        .await
        .unwrap();
    drop(wallet);

    let backup = serde_json::from_slice(&backup.to_bytes().unwrap()).unwrap();
    let backup = with_journal_member(&backup, "stage", serde_json::json!(shown));
    let backup = PaykitBackup::from_bytes(&serde_json::to_vec(&backup).unwrap()).unwrap();
    let mut app = restored_over(&w, &backup, storage).await.unwrap();
    let restored = entry_of(&app, &first).await.unwrap();
    let running = entry_of(&app, &retry).await.unwrap();
    assert_eq!(restored["d"]["restored"], true);
    assert_eq!(running["d"]["restored"], true);
    assert_eq!(running["d"]["stage"], "paying");
    crate::common::finish_listing(&mut app).await;
    app.reconcile().await.unwrap();
    app.finish_restore().await.unwrap();
    app.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&first), 1);
    assert_eq!(w.rail.pay_calls(&retry), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 2);
    restored["d"]["stage"].clone()
}

#[tokio::test]
async fn test_restore_in_place_keeps_an_end_that_isnt_sure_in_doubt_beside_its_retry() {
    // The installation's copy is finished, with neither the method's word, nor the user's, nor
    // a mark that no payment was started. The backup's open copy stays, in doubt.
    for shown in ["attempted", "paying"] {
        assert_eq!(ended_entry_beside_retry("finished", shown).await, shown);
    }
}

#[tokio::test]
async fn test_restore_in_place_keeps_an_abandoned_entry_unless_the_backup_shows_its_handoff() {
    // An abandoned attempt never reached the method. A backup from before its handoff agrees;
    // one that shows it handed off doesn't, so the payment stays in doubt.
    assert_eq!(
        ended_entry_beside_retry("abandoned", "attempted").await,
        "abandoned"
    );
    assert_eq!(
        ended_entry_beside_retry("abandoned", "paying").await,
        "paying"
    );
}

/// How an attempt ends in the installation, after a backup that shows it open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EndedHere {
    /// Its wait before the handoff was given up.
    Unfunded,
    /// The method refused the call.
    CallRefused,
    /// The Dispatch refused the batch that opened it.
    BatchRefused,
    /// The user said it failed.
    UserFailed,
    /// The user couldn't tell.
    UserUnknown,
    /// Another own app wrote it `failed` on the claim.
    OnTheClaim,
}

impl EndedHere {
    const ALL: [Self; 6] = [
        Self::Unfunded,
        Self::CallRefused,
        Self::BatchRefused,
        Self::UserFailed,
        Self::UserUnknown,
        Self::OnTheClaim,
    ];

    /// Whether the end says for sure what became of the attempt.
    fn sure(self) -> bool {
        self != Self::OnTheClaim
    }
}

/// Alice's wallet on `storage` with bob's request, a backup that shows its first attempt
/// open, and that attempt ended since as `end` says.
async fn ended_after_the_backup(
    w: &World,
    storage: Arc<dyn StateStore>,
    end: EndedHere,
) -> (Paykit, RequestRef, PaykitBackup, paykit_lib::AttemptId) {
    use paykit_sdk::Resolution;
    let mut wallet = w.wallet_on("wallet", storage).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let options = PayOptions::default();
    match end {
        EndedHere::Unfunded | EndedHere::CallRefused => {
            let staged = |_staged| async { paykit_sdk::CommitOutcome::Pending };
            let waiting = wallet.pay_request_staged(&request, options, staged).await;
            assert!(matches!(waiting.outcome, Ok(PayOutcome::Pending { .. })));
        }
        EndedHere::BatchRefused => {
            w.alice.dispatch().fail_next(Fault::Unreachable {
                path: "/ops".into(),
                after: 0,
            });
            let kept = wallet.pay_request(&request, options).await.outcome;
            assert!(kept.unwrap_err().kept_batch().is_some());
        }
        EndedHere::UserFailed | EndedHere::UserUnknown | EndedHere::OnTheClaim => {
            w.rail.next(Behaviour::Hang);
            let open = wallet.pay_request(&request, options).await.outcome;
            assert!(matches!(open, Ok(PayOutcome::Pending { .. })));
        }
    }
    let payment = wallet.payments().await.unwrap().remove(0);
    let (attempt, obligation) = (payment.attempt_id, payment.obligation);
    let backup = wallet.backup().await.unwrap();
    match end {
        EndedHere::Unfunded => {
            let reason = "funding failed".to_owned();
            wallet.fail_staged_attempt(attempt, reason).await.unwrap();
        }
        EndedHere::CallRefused => {
            w.rail.next(Behaviour::Refuse);
            let refused = wallet.fund_staged_attempt(attempt).await;
            assert!(
                matches!(refused, Ok(PayOutcome::Failed { .. })),
                "{refused:?}"
            );
        }
        EndedHere::BatchRefused => {
            w.alice.dispatch().fail_next(Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
                current: serde_json::Value::Null,
            });
            wallet.flush().await.unwrap();
            wallet.resume_payments().await.unwrap();
        }
        EndedHere::UserFailed | EndedHere::UserUnknown => {
            let word = if end == EndedHere::UserFailed {
                Resolution::Failed
            } else {
                crate::finish_reconcile::orphan_attempts(w);
                wallet.receive(None).await.unwrap();
                Resolution::Unknown
            };
            wallet
                .resolve_attempt(&obligation, attempt, word, UserConfirmed::new())
                .await
                .unwrap();
        }
        EndedHere::OnTheClaim => {
            // The method has no history to ask, so the claim ends the attempt here.
            w.rail.set_declaration(
                paykit_sdk::RailDeclaration::new(
                    paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
                    paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
                )
                .with_idempotent(true),
            );
            let claim = wallet.app_mut().read_claim(&obligation).await;
            let step = claim.unwrap().unwrap().view.step;
            let failed =
                pubky_dispatch_client::app::ClaimOp::failed(obligation, step, attempt.to_bytes());
            wallet
                .app_mut()
                .write_claim(
                    failed,
                    Vec::new(),
                    pubky_dispatch_client::app::ObligationDeadline::NotKnown,
                )
                .await
                .unwrap();
            wallet.resume_payments().await.unwrap();
        }
    }
    let ended = wallet.payments().await.unwrap().remove(0).stage;
    let expected = if end == EndedHere::BatchRefused {
        paykit_sdk::Stage::Abandoned
    } else {
        paykit_sdk::Stage::Finished
    };
    assert_eq!(ended, expected, "{end:?}");
    (wallet, request, backup, attempt)
}

/// A payment of `request` the method keeps running, over the doubt the user is shown, if any.
async fn pay_and_hang(
    w: &World,
    wallet: &mut Paykit,
    request: &RequestRef,
) -> paykit_lib::AttemptId {
    w.rail.next(Behaviour::Hang);
    let mut paid = wallet
        .pay_request(request, PayOptions::default())
        .await
        .outcome;
    if paid.is_err() {
        let options =
            PayOptions::default().with_may_be_paid_confirmed(crate::provider_loss::doubt_of(&paid));
        paid = wallet.pay_request(request, options).await.outcome;
    }
    crate::finish_reconcile::pending(paid)
}

/// Whether `attempt` is over in `payments`.
fn is_over(payments: &[paykit_sdk::PaymentView], attempt: paykit_lib::AttemptId) -> bool {
    let payment = payments.iter().find(|p| p.attempt_id == attempt).unwrap();
    matches!(
        payment.stage,
        paykit_sdk::Stage::Finished | paykit_sdk::Stage::Abandoned
    )
}

/// `backup` restored over the installation in `storage`.
pub(crate) async fn restored_over(
    w: &World,
    backup: &PaykitBackup,
    storage: Arc<dyn StateStore>,
) -> paykit_sdk::Result<Paykit> {
    Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
}

#[tokio::test]
async fn test_restore_in_place_over_an_ended_attempt_beside_its_retry() {
    // The backup shows an attempt open. It ended here since, and a second one of the same
    // request is running. The attempt is over, so it is no second payment in progress: the
    // backup is restored, the second attempt is kept, and neither is handed off again
    // (Paykit spec 7.2).
    for end in EndedHere::ALL {
        let w = World::new();
        let storage = store();
        let (mut wallet, request, backup, first) =
            ended_after_the_backup(&w, Arc::clone(&storage), end).await;
        let retry = pay_and_hang(&w, &mut wallet, &request).await;
        drop(wallet);
        let calls = w.rail.all_pay_calls().len();
        let mut app = restored_over(&w, &backup, storage)
            .await
            .unwrap_or_else(|error| panic!("{end:?}: {error:?}"));
        // An end only the claim shows is in doubt until the claim is read again.
        let restored = app.payments().await.unwrap();
        assert_eq!(is_over(&restored, first), end.sure(), "{end:?}");
        crate::common::finish_listing(&mut app).await;
        app.reconcile().await.unwrap();
        app.finish_restore().await.unwrap();
        let payments = app.payments().await.unwrap();
        assert!(is_over(&payments, first), "{end:?}: {payments:?}");
        assert!(!is_over(&payments, retry), "{end:?}: {payments:?}");
        assert_eq!(w.rail.all_pay_calls().len(), calls, "{end:?}");
        if end == EndedHere::OnTheClaim {
            continue; // Its method has no history to tell that the second one completed.
        }
        // The second one completes, and is the only payment.
        w.rail.settle(&retry, true);
        app.resume_payments().await.unwrap();
        assert_eq!(
            app.request(&request).await.unwrap().status,
            RequestStatus::Paid,
            "{end:?}"
        );
        assert_eq!(w.rail.all_pay_calls().len(), calls, "{end:?}");
    }
}

#[tokio::test]
async fn test_restore_in_place_brings_no_settled_doubt_back() {
    // As above with no second attempt: the end known here stands over the backup's open
    // copy, so the user isn't asked again about an attempt already settled.
    for end in EndedHere::ALL.into_iter().filter(|end| end.sure()) {
        let w = World::new();
        let storage = store();
        let (wallet, request, backup, attempt) =
            ended_after_the_backup(&w, Arc::clone(&storage), end).await;
        let before = entry_of(&wallet, &attempt).await.unwrap();
        drop(wallet);
        let mut app = restored_over(&w, &backup, storage).await.unwrap();
        let after = entry_of(&app, &attempt).await.unwrap();
        for member in [
            "stage",
            "user_resolved",
            "failed_before_call",
            "ended_unfunded",
        ] {
            assert_eq!(
                after["d"][member], before["d"][member],
                "{end:?} {member}: {after}"
            );
        }
        assert_eq!(after["d"]["restored"], true, "{end:?}");
        crate::common::finish_listing(&mut app).await;
        app.reconcile().await.unwrap();
        app.finish_restore().await.unwrap();
        w.rail.next(Behaviour::Hang);
        let options = crate::common::over_hold(&app, &request).await;
        let next = app.pay_request(&request, options).await.outcome;
        if next.is_err() {
            let doubt = crate::provider_loss::doubt_of(&next);
            assert!(doubt.restored.is_empty(), "{end:?}: {doubt:?}");
        }
    }
}

async fn restore_newer_open_backup_over_terminal(
    w: &World,
    storage: Arc<dyn pubky_dispatch_client::store::StateStore>,
    terminal: paykit_sdk::Stage,
) -> (Paykit, paykit_sdk::RequestRef, paykit_lib::AttemptId) {
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true),
    );
    let mut installed = w.wallet_on("wallet", Arc::clone(&storage)).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    installed.receive(None).await.unwrap();
    let attempt_id;
    let open = match terminal {
        paykit_sdk::Stage::Finished => {
            w.rail.next(Behaviour::Hang);
            let PayOutcome::Pending { attempt_id: id, .. } = installed
                .pay_request(&request, PayOptions::default())
                .await
                .outcome
                .unwrap()
            else {
                panic!("expected an open attempt");
            };
            attempt_id = id;
            let open = installed.backup().await.unwrap();
            let obligation = installed.payments().await.unwrap()[0].obligation;
            installed
                .resolve_attempt(
                    &obligation,
                    attempt_id,
                    paykit_sdk::Resolution::Failed,
                    UserConfirmed::new(),
                )
                .await
                .unwrap();
            open
        }
        paykit_sdk::Stage::Abandoned => {
            w.alice
                .dispatch()
                .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                    path: "/ops".into(),
                    after: 0,
                });
            let kept = installed
                .pay_request(&request, PayOptions::default())
                .await
                .outcome
                .unwrap_err();
            assert!(kept.kept_batch().is_some(), "{kept:?}");
            attempt_id = installed.payments().await.unwrap()[0].attempt_id;
            let open = installed.backup().await.unwrap();
            w.alice
                .dispatch()
                .fail_next(pubky_dispatch_client::testing::Fault::Error {
                    path: "/ops".into(),
                    code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
                    current: serde_json::Value::Null,
                });
            installed.flush().await.unwrap();
            installed.resume_payments().await.unwrap();
            open
        }
        other => panic!("unexpected terminal stage {other:?}"),
    };
    assert_eq!(
        installed.payments().await.unwrap()[0].stage,
        terminal,
        "the installation ended before the other store's backup"
    );

    let other_store = store();
    let mut other = Paykit::restore(
        w.env(&w.alice, other_store),
        PaykitConfig::default(),
        &open,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let newer_open = other.backup().await.unwrap();
    drop(other);
    drop(installed);
    let restored = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &newer_open,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .expect("the newer open backup survives the older terminal entry");
    assert_ne!(restored.payments().await.unwrap()[0].stage, terminal);
    (restored, request, attempt_id)
}

async fn assert_newer_open_backup_requires_doubt(w: &World, terminal: paykit_sdk::Stage) {
    let storage = store();
    let (mut restored, request, attempt_id) =
        restore_newer_open_backup_over_terminal(w, storage, terminal).await;
    restored.receive(None).await.unwrap();
    restored.reconcile().await.unwrap();
    restored.finish_restore().await.unwrap();
    let options = crate::common::over_hold(&restored, &request).await;
    let calls_before = w.rail.all_pay_calls().len();
    let refused = restored.pay_request(&request, options).await.outcome;
    let doubt = crate::provider_loss::doubt_of(&refused);
    assert!(
        doubt.restored.contains(&attempt_id) || doubt.pending_at_method.contains(&attempt_id),
        "{refused:?}"
    );
    assert_eq!(w.rail.all_pay_calls().len(), calls_before);
}

#[tokio::test]
async fn test_restore_newer_open_backup_over_finished_installation_requires_doubt() {
    let w = World::new();
    assert_newer_open_backup_requires_doubt(&w, paykit_sdk::Stage::Finished).await;
}

#[tokio::test]
async fn test_restore_newer_open_backup_over_abandoned_installation_requires_doubt() {
    let w = World::new();
    assert_newer_open_backup_requires_doubt(&w, paykit_sdk::Stage::Abandoned).await;
}

#[tokio::test]
async fn test_restore_two_open_entries_for_one_obligation_refused() {
    let w = World::new();
    let (good, app_id) = backup_with_a_payment(&w).await;
    let mut state = layer_of(&good);
    let (_, entry) = state
        .iter()
        .find(|(k, _)| k.starts_with(b"j/"))
        .cloned()
        .unwrap();
    let other = paykit_lib::AttemptId::generate().unwrap().to_text();
    let mut copy = entry;
    copy["d"]["attempt_id"] = serde_json::Value::String(other.clone());
    state.push((format!("j/{other}").into_bytes(), copy));
    let target = store();
    let error = refused_restore(&w, with_layer(&good, state), Arc::clone(&target)).await;
    assert!(is_refused(&error), "{error:?}");
    nothing_restored(&w, target, app_id).await;
}

#[tokio::test]
async fn test_restore_another_protocols_layer_refused() {
    let w = World::new();
    let (mut backup, app_id) = backup_with_a_payment(&w).await;
    backup["layers"][0]["name"] = serde_json::Value::String("chat".into());
    let target = store();
    let error = refused_restore(&w, backup, Arc::clone(&target)).await;
    assert!(is_refused(&error), "{error:?}");
    nothing_restored(&w, target, app_id).await;
}

/// `backup` with its certificate, and the app record carrying it, replaced by a new one of
/// the wallet's keys granting `scopes`, as the Dispatch takes it.
fn with_certificate(
    w: &World,
    backup: &serde_json::Value,
    scopes: &paykit_sdk::RequestedScopes,
) -> (serde_json::Value, pubky_dispatch_core::records::AppCert) {
    use pubky_dispatch_client::testing::{issue_cert, AppSpec};
    use pubky_dispatch_core::records::{AppRecord, AppRecordBody};
    let keys = w.alice.identity().app_keys("wallet");
    let names: Vec<&str> = scopes.scopes.iter().map(String::as_str).collect();
    let issued_at = w.clock.now_ms() - 1;
    let cert = issue_cert(
        w.alice.identity().key(),
        &keys,
        &AppSpec::new(&names).with_permissions(&scopes.permissions),
        issued_at,
    )
    .unwrap();
    let record = AppRecord::sign(&keys, AppRecordBody::new(&cert, vec![], issued_at)).unwrap();
    let mut out = backup.clone();
    out["cert"] = serde_json::to_value(cert.signed()).unwrap();
    out["record"] = serde_json::to_value(record.signed()).unwrap();
    (out, cert)
}

#[tokio::test]
async fn test_restore_certificate_paykit_refuses_writes_nothing() {
    use pubky_dispatch_client::store::{Fault, FaultStore, StateStore};
    let w = World::new();
    let (good, app_id) = backup_with_a_payment(&w).await;
    // `paykit_pay` without a Dispatch permission its scopes need: the Dispatch takes the
    // certificate, and its app refuses it (Paykit wire 3.1).
    let scopes = crate::certificate::refused(AppScopes::new().pay().build().unwrap());
    let (refused, cert) = with_certificate(&w, &good, &scopes);
    assert!(paykit_lib::scopes::check_own_certificate(&cert).is_err());
    let target = store();
    let fault = Arc::new(FaultStore::new(Arc::clone(&target), Fault::None));
    let error = refused_restore(&w, refused, Arc::clone(&fault) as Arc<dyn StateStore>).await;
    assert!(crate::certificate::is_cert_refused(&error), "{error:?}");
    // Refused before the restore's commit: nothing is written.
    assert_eq!(fault.commits(), 0);
    nothing_restored(&w, target, app_id).await;
    // The same backup with a certificate Paykit takes restores: the refusal is Paykit's.
    let (taken, _) = with_certificate(&w, &good, &AppScopes::new().pay().build().unwrap());
    let taken = PaykitBackup::from_bytes(&serde_json::to_vec(&taken).unwrap()).unwrap();
    restored(&w, &taken).await;
}

#[tokio::test]
async fn test_restore_failed_commit_leaves_neither_layer() {
    use pubky_dispatch_client::store::{Fault, FaultStore};
    let w = World::new();
    let (backup, app_id) = backup_with_a_payment(&w).await;
    let backup = PaykitBackup::from_bytes(&serde_json::to_vec(&backup).unwrap()).unwrap();
    // A commit fails at each point of the restore in turn: either the restore fails and
    // neither layer is in the store, or it succeeds with both, never the client's state
    // without the journal.
    for n in 1..=4 {
        let base = store();
        let faulty = Arc::new(FaultStore::new(Arc::clone(&base), Fault::FailBefore(n)));
        let restored = Paykit::restore(
            w.env(
                &w.alice,
                faulty as Arc<dyn pubky_dispatch_client::store::StateStore>,
            ),
            PaykitConfig::default(),
            &backup,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        )
        .await;
        let failed = restored.is_err();
        drop(restored);
        let loaded = Paykit::load(
            w.env(&w.alice, base),
            PaykitConfig::default(),
            app_id,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        )
        .await;
        match loaded {
            Err(_) => assert!(failed, "commit {n}: a restore that succeeded didn't load"),
            Ok(app) => assert_eq!(
                app.payments().await.unwrap().len(),
                1,
                "commit {n}: the app's state was written without its journal"
            ),
        }
    }
}

#[tokio::test]
async fn test_restore_installs_both_layers_loadable() {
    let w = World::new();
    let (backup, app_id) = backup_with_a_payment(&w).await;
    let backup = PaykitBackup::from_bytes(&serde_json::to_vec(&backup).unwrap()).unwrap();
    let base = store();
    let app = Paykit::restore(
        w.env(&w.alice, Arc::clone(&base)),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    drop(app);
    // Both layers are in the store: the app loads, with its journal, marked restored.
    let loaded = Paykit::load(
        w.env(&w.alice, base),
        PaykitConfig::default(),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let payments = loaded.payments().await.unwrap();
    assert_eq!(payments.len(), 1);
    assert!(payments[0].restored);
}

#[tokio::test]
async fn test_restore_failure_rebuilt_that_completed_after_all_sends_its_proof() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    // Paid after the backup; the method reports a failure, and the device is lost before
    // the outcome is written.
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    w.rail.settle(&attempt_id, false);
    drop(wallet);

    // The restored app rebuilds the payment from its records and writes it `failed`.
    let mut app = restored(&w, &backup).await;
    let report = app.reconcile().await.unwrap();
    assert!(
        matches!(report.resolved.as_slice(), [PayOutcome::Failed { .. }]),
        "{report:?}"
    );
    app.finish_restore().await.unwrap();
    // The payment completed after all: the owner finds it and sends its proof (Paykit spec
    // 7.2).
    w.rail.complete_after_failure(&attempt_id);
    let resumed = app.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [PayOutcome::Paid {
                proof_msg_id: Some(_),
                ..
            }]
        ),
        "{resumed:?}"
    );
    assert!(record_holds_proof(&app, &request).await);
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales[0].attempt_id, Some(attempt_id));
    assert!(shop
        .verify_payment(&sales[0].record)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn test_restore_journal_entry_naming_another_obligation_refused() {
    let w = World::new();
    let (good, app_id) = backup_with_a_payment(&w).await;
    let mut state = layer_of(&good);
    let journal = state
        .iter()
        .position(|(k, _)| k.starts_with(b"j/"))
        .unwrap();
    // The entry's claim key names another obligation than its request's (Paykit spec 7.1).
    state[journal].1["d"]["obligation"] =
        serde_json::Value::String(pubky_dispatch_core::enc::b64(&[7; 32]));
    let target = store();
    let backup =
        PaykitBackup::from_bytes(&serde_json::to_vec(&with_layer(&good, state)).unwrap()).unwrap();
    let restored = Paykit::restore(
        w.env(&w.alice, Arc::clone(&target)),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await;
    assert!(
        restored.is_err(),
        "a journal naming another obligation was restored"
    );
    // Refused before the restore's commit: nothing of either layer is in the store.
    nothing_restored(&w, target, app_id).await;
}

// ---------------------------------------------------------------------------------------
// Rebuilding a list destination from its single-use marks

/// Bob's app `app` sends alice's wallet a list with a single-use on-chain endpoint and a
/// reusable Lightning offer.
fn list_from(w: &World, app: &str, wallet: [u8; 16], version: paykit_lib::ListVersion) {
    let mut endpoints = std::collections::BTreeMap::new();
    endpoints.insert(
        crate::common::endpoint("btc-bitcoin-p2wpkh"),
        paykit_lib::bodies::ListEndpoint {
            payload: paykit_lib::PaymentEndpointPayload::new(&format!("bc1q{app}")).unwrap(),
            single_use: true,
        },
    );
    endpoints.insert(
        crate::common::endpoint("btc-lightning-bolt12"),
        paykit_lib::bodies::ListEndpoint {
            payload: paykit_lib::PaymentEndpointPayload::new(&format!("lno1{app}")).unwrap(),
            single_use: false,
        },
    );
    let body = paykit_lib::bodies::PrivatePaymentList {
        version,
        payment_endpoints: endpoints,
        expires_at: w.clock.now_ms() + 30 * 24 * crate::common::HOUR_MS,
    }
    .to_body()
    .unwrap();
    w.inject(
        &w.bob,
        app,
        &w.alice,
        &[wallet],
        "paykit.private_payment_list",
        Vec::new(),
        body,
    );
}

/// Rewrite, through `wallet`, its `payment_lists` record of bob's app `app_id`, its
/// single-use marks replaced by `used`: what a restore finds there.
async fn rewrite_marks(wallet: &mut Paykit, w: &World, app_id: [u8; 16], used: serde_json::Value) {
    use paykit_lib::collections::Collection;
    let target = pubky_dispatch_client::app::RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(
            Collection::PaymentLists.name(),
            Collection::PaymentLists.policy(None),
        ),
        &paykit_lib::derive::natural_key::payment_list(&w.bob_id(), &app_id),
    );
    let key = wallet.app().record_key(&target).unwrap();
    let held = wallet.app().shared_record(&key).await.unwrap().unwrap();
    let mut value: serde_json::Value =
        serde_json::from_slice(held.content.value().unwrap()).unwrap();
    value["used"] = used;
    let bytes = serde_json::to_vec(&value).unwrap();
    let entry = wallet
        .app_mut()
        .record_op(&target, Some(&bytes), Vec::new())
        .await
        .unwrap();
    wallet
        .app_mut()
        .submit_batch(pubky_dispatch_client::app::OpBatch::for_protocol("paykit").entry(entry))
        .await
        .unwrap();
}

fn mark(
    version: paykit_lib::ListVersion,
    endpoint: &str,
    attempt_id: paykit_lib::AttemptId,
) -> serde_json::Value {
    serde_json::json!({ "version": version, "endpoint": endpoint,
        "attempt_id": attempt_id.to_text() })
}

/// A wallet with lists from bob's `shop` and `other`, a backup taken before paying
/// `destination`'s request, which is paid after it through the shop's list endpoint `paid`,
/// and the marks then rewritten by `marks`. Returns the restored app's report and the
/// request.
async fn reconcile_with_marks(
    destination: impl Fn([u8; 16]) -> paykit_lib::bodies::RequestDestination,
    accepted: Option<Vec<&str>>,
    paid: &str,
    marks: impl Fn(
        [u8; 16],
        [u8; 16],
        paykit_lib::ListVersion,
        paykit_lib::AttemptId,
    ) -> Vec<([u8; 16], serde_json::Value)>,
) -> (World, paykit_sdk::ReconcileReport, paykit_sdk::RequestRef) {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let other = w
        .join(&w.bob, "other", AppScopes::new().request().build().unwrap())
        .await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let version = list_version(1, 3);
    list_from(&w, "shop", wallet.app_id(), version);
    list_from(&w, "other", wallet.app_id(), version);
    let mut any = draft("1", w.clock.now_ms());
    any.destination = destination(shop.app_id());
    any.accepted_endpoint_identifiers =
        accepted.map(|ids| ids.into_iter().map(crate::common::endpoint).collect());
    let request = request_from(&mut shop, w.alice_id(), any).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(
            &request,
            PayOptions::default()
                .with_endpoint(crate::common::endpoint(paid))
                .with_list_app(shop.app_id()),
        )
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    w.rail.settle(&attempt_id, true);
    for (app_id, used) in marks(shop.app_id(), other.app_id(), version, attempt_id) {
        rewrite_marks(&mut wallet, &w, app_id, used).await;
    }
    drop(wallet);
    let mut app = restored(&w, &backup).await;
    let report = app.reconcile().await.unwrap();
    (w, report, request)
}

fn stayed_doubtful(report: &paykit_sdk::ReconcileReport) {
    assert_eq!(report.doubtful.len(), 1, "{report:?}");
    assert!(report.resolved.is_empty(), "{report:?}");
}

#[tokio::test]
async fn test_restore_mark_in_another_app_than_the_required_one_stays_doubtful() {
    // The request requires the shop's list; the only mark naming the attempt is in another
    // app's: the destination can't be told (Paykit wire 4.5).
    let (_w, report, _) = reconcile_with_marks(
        paykit_lib::bodies::RequestDestination::RequiredApp,
        None,
        "btc-bitcoin-p2wpkh",
        |shop, other, version, attempt| {
            vec![
                (shop, serde_json::json!([])),
                (
                    other,
                    serde_json::json!([mark(version, "btc-bitcoin-p2wpkh", attempt)]),
                ),
            ]
        },
    )
    .await;
    stayed_doubtful(&report);
}

#[tokio::test]
async fn test_restore_mark_of_an_identifier_the_request_refuses_stays_doubtful() {
    // The request accepts Lightning only, and is paid through the reusable offer, which
    // leaves no mark; a mark naming the attempt names an on-chain endpoint it refuses.
    let (_w, report, _) = reconcile_with_marks(
        |_| paykit_lib::bodies::RequestDestination::Any,
        Some(vec!["btc-lightning-bolt12"]),
        "btc-lightning-bolt12",
        |shop, _, version, attempt| {
            vec![(
                shop,
                serde_json::json!([mark(version, "btc-bitcoin-p2wpkh", attempt)]),
            )]
        },
    )
    .await;
    stayed_doubtful(&report);
}

#[tokio::test]
async fn test_restore_several_marks_for_one_attempt_stay_doubtful() {
    // Two lists both mark an endpoint used by the attempt: which was paid can't be told.
    let (_w, report, _) = reconcile_with_marks(
        |_| paykit_lib::bodies::RequestDestination::Any,
        None,
        "btc-bitcoin-p2wpkh",
        |_, other, version, attempt| {
            vec![(
                other,
                serde_json::json!([mark(version, "btc-bitcoin-p2wpkh", attempt)]),
            )]
        },
    )
    .await;
    stayed_doubtful(&report);
}

#[tokio::test]
async fn test_restore_one_allowed_mark_rebuilds_the_payment() {
    let (_w, report, _) = reconcile_with_marks(
        paykit_lib::bodies::RequestDestination::RequiredApp,
        Some(vec!["btc-bitcoin-p2wpkh"]),
        "btc-bitcoin-p2wpkh",
        |_, _, _, _| Vec::new(),
    )
    .await;
    assert!(report.doubtful.is_empty(), "{report:?}");
    assert!(
        matches!(report.resolved.as_slice(), [PayOutcome::Paid { .. }]),
        "{report:?}"
    );
}

#[tokio::test]
async fn test_restore_unrebuildable_failure_stays_doubtful_then_paid_is_not_lost() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    // The request offers two endpoints: the records can't tell which one was paid, so no
    // journal entry can be rebuilt for the attempt.
    let mut two = draft("1", w.clock.now_ms());
    if let paykit_lib::bodies::RequestDestination::Endpoints(endpoints) = &mut two.destination {
        endpoints.insert(
            crate::common::endpoint("btc-bitcoin-p2wpkh"),
            paykit_lib::PaymentEndpointPayload::new("bc1qrequest").unwrap(),
        );
    }
    let request = request_from(&mut shop, w.alice_id(), two).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    // The method reports a failure, and the device is lost.
    w.rail.settle(&attempt_id, false);
    drop(wallet);

    let mut app = restored(&w, &backup).await;
    let report = app.reconcile().await.unwrap();
    // Written `failed`, the claim would be free for a second payment while a late success
    // could never be reported: it stays doubtful (Paykit spec 7.2).
    assert_eq!(report.doubtful.len(), 1, "{report:?}");
    assert_eq!(report.doubtful[0].attempts, vec![attempt_id]);
    let obligation = report.doubtful[0].obligation;
    // The payment completes after all: the attempt still blocks a second payment.
    w.rail.complete_after_failure(&attempt_id);
    let again = app.reconcile().await.unwrap();
    assert_eq!(again.doubtful.len(), 1, "{again:?}");
    let claim = app
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        claim.view.status,
        pubky_dispatch_core::claims::ClaimStatus::Attempting
    );
    app.finish_restore().await.unwrap();
    assert!(app
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .is_err());
    assert_eq!(w.rail.all_executions().len(), 1);
}

/// A message bob's app `app` signs for `to`, of `kind` with `body`, kept as a journal entry
/// keeps a request, with the certificate of bob's app `cert_app`.
pub(crate) fn kept_message(
    w: &World,
    app: &str,
    cert_app: &str,
    to: &pubky_dispatch_client::testing::TestSigner,
    kind: &str,
    body: serde_json::Value,
) -> serde_json::Value {
    let plaintext = w.sign_as(
        &w.bob,
        app,
        to,
        kind,
        Vec::new(),
        body.as_object().cloned().unwrap(),
    );
    let keys = w.bob.identity().app_keys(cert_app);
    let cert = w.bob.dispatch().app(&keys.app_id_bytes()).cert.unwrap();
    serde_json::json!({
        "sender": pubky_dispatch_core::enc::b64(&w.bob_id()),
        "cert": serde_json::to_value(cert.signed()).unwrap(),
        "plaintext": pubky_dispatch_core::enc::b64(&plaintext.encode()),
        "accepted_at": w.clock.now_ms(),
    })
}

fn another_request_body() -> serde_json::Value {
    serde_json::json!({
        "amount": { "asset": "btc", "value": "1" },
        "payment_reference": "order-2",
        "proposal_expires_at": null,
        "payment_endpoints": { "btc-lightning-bolt11": "lnbc1invoice" }
    })
}

/// `backup` refused onto an empty store, with no commit and nothing to load.
async fn refused_writing_nothing(
    w: &World,
    backup: serde_json::Value,
    app_id: [u8; 16],
    what: &str,
) {
    use pubky_dispatch_client::store::{Fault, FaultStore, StateStore};
    let target = store();
    let fault = Arc::new(FaultStore::new(Arc::clone(&target), Fault::None));
    let error = refused_restore(w, backup, Arc::clone(&fault) as Arc<dyn StateStore>).await;
    assert!(is_refused(&error), "{what}: {error:?}");
    assert_eq!(fault.commits(), 0, "{what}");
    nothing_restored(w, target, app_id).await;
}

#[tokio::test]
async fn test_restore_kept_request_that_doesnt_verify_writes_nothing() {
    let w = World::new();
    let (good, app_id) = backup_with_a_payment(&w).await;
    // Bob's plain shop, whose certificate another signature claims below.
    let _shop = w.shop().await;
    let layer = layer_of(&good);
    let journal = layer
        .iter()
        .position(|(k, _)| k.starts_with(b"j/"))
        .unwrap();
    let kept = layer[journal].1["d"]["request"].clone();
    let own_cert = good["cert"].clone();
    let another = |kind: &str, to: &pubky_dispatch_client::testing::TestSigner, cert_app: &str| {
        kept_message(&w, "shop1", cert_app, to, kind, another_request_body())
    };
    let mut sender = kept.clone();
    sender["sender"] = serde_json::Value::String(pubky_dispatch_core::enc::b64(&w.alice_id()));
    let mut certificate = kept.clone();
    certificate["cert"] = own_cert;
    // Each reads, and fails one check a use of the request would make: another request
    // than the one paid (its hash), one addressed to bob, a message of another kind, a
    // signature by another key than the certificate's, a sender the certificate isn't
    // for, and a certificate not the sender's.
    let rejection = kept_message(
        &w,
        "shop1",
        "shop1",
        &w.alice,
        "paykit.payment_request_rejection",
        serde_json::json!({ "reason": null, "label": "shop1" }),
    );
    let cases: [(&str, serde_json::Value); 6] = [
        (
            "another request",
            another("paykit.payment_request", &w.alice, "shop1"),
        ),
        (
            "addressed to bob",
            another("paykit.payment_request", &w.bob, "shop1"),
        ),
        ("another kind", rejection),
        (
            "another key",
            another("paykit.payment_request", &w.alice, "shop"),
        ),
        ("sender", sender),
        ("certificate", certificate),
    ];
    for (what, request) in cases {
        let mut state = layer.clone();
        state[journal].1["d"]["request"] = request;
        refused_writing_nothing(&w, with_layer(&good, state), app_id, what).await;
    }
    // The entry's own members against the request it keeps, which still verifies: another
    // amount, payment reference or label; a carrier addressed to bob; and an acceptance
    // that isn't one of the request, a message of another kind signed by bob.
    let to_bob = kept_message(
        &w,
        "shop1",
        "shop1",
        &w.bob,
        "paykit.payment_request",
        another_request_body(),
    );
    let members: [(&str, &str, serde_json::Value); 4] = [
        (
            "amount",
            "amount",
            serde_json::json!({ "value": "2", "asset": "btc" }),
        ),
        (
            "payment reference",
            "payment_reference",
            serde_json::json!("order-other"),
        ),
        ("label", "label", serde_json::json!("shop2")),
        ("carrier", "carrier", to_bob),
    ];
    for (what, member, value) in members {
        let mut state = layer.clone();
        let entry = &mut state[journal].1["d"];
        assert!(entry.get(member).is_some(), "{what}: no {member}");
        entry[member] = value;
        refused_writing_nothing(&w, with_layer(&good, state), app_id, what).await;
    }
    // An acceptance the wallet signed, with its `msg_id` kept, but of another kind: the
    // wallet's rejection of the request.
    let request_hash: [u8; 32] = pubky_dispatch_core::enc::unb64_array(
        layer[journal].1["d"]["request_hash"].as_str().unwrap(),
    )
    .unwrap();
    let wallet = w.alice.identity().app_keys("wallet");
    let rejection = pubky_dispatch_core::message::Message::new(
        "paykit.payment_request_rejection",
        pubky_dispatch_core::message::Sender::of_app(w.alice_id(), &wallet),
        w.bob_id(),
        w.clock.now_ms(),
        vec![request_hash],
        serde_json::json!({ "reason": null, "label": "shop1" })
            .as_object()
            .cloned()
            .unwrap(),
    )
    .unwrap();
    let mut state = layer.clone();
    let entry = &mut state[journal].1["d"];
    assert!(entry.get("acceptance_plaintext").is_some());
    entry["acceptance_plaintext"] = serde_json::Value::String(pubky_dispatch_core::enc::b64(
        &rejection.sign(&wallet).unwrap().encode(),
    ));
    entry["acceptance_msg_id"] = serde_json::Value::String(rejection.msg_id.clone());
    refused_writing_nothing(&w, with_layer(&good, state), app_id, "acceptance").await;
}

/// `value` as Paykit's local state keeps it.
pub(crate) fn kept(value: serde_json::Value) -> serde_json::Value {
    serde_json::json!({ "v": 11, "d": value })
}

/// The `msg_id` of the message a [`kept`] value holds.
pub(crate) fn kept_msg_id(kept: &serde_json::Value) -> String {
    let plaintext =
        pubky_dispatch_core::enc::unb64(kept["d"]["plaintext"].as_str().unwrap()).unwrap();
    let plaintext = pubky_dispatch_core::message::MessagePlaintext::decode(&plaintext).unwrap();
    let json: serde_json::Value = serde_json::from_slice(plaintext.json()).unwrap();
    json["msg_id"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn test_restore_kept_cancellation_binds_the_received_kind_and_request() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let (_, hash) = crate::periods::signed_request(&w);
    crate::periods::inject_details(&w, &[wallet.app_id()], hash, crate::periods::january());
    wallet.receive(None).await.unwrap();
    let replies = wallet.app().protocol_scan("paykit", b"pr/").await.unwrap();
    let [(_, details)] = replies.as_slice() else {
        panic!("expected the shop's kept period details");
    };
    let stop = crate::one_time::receive_stop(&w, &mut wallet, hash).await;
    let key = crate::one_time::stop_key(&w, &wallet, hash);
    let backup = wallet.backup().await.unwrap();
    let restored = restored_bare(&w, &backup).await;
    assert_eq!(
        restored
            .app()
            .protocol_get("paykit", &key)
            .await
            .unwrap()
            .as_deref(),
        Some(stop.as_slice())
    );

    let good = serde_json::from_slice(&backup.to_bytes().unwrap()).unwrap();
    let layer = layer_of(&good);
    let index = layer.iter().position(|(k, _)| *k == key).unwrap();
    let details: serde_json::Value = serde_json::from_slice(details).unwrap();
    for item in [&layer[index].1, &details] {
        assert!(item["d"]["accepted_at"].is_u64());
        assert!(item["d"]["seq"].is_u64());
    }
    let mut wrong_kind = layer.clone();
    wrong_kind[index].1 = details;
    refused_writing_nothing(
        &w,
        with_layer(&good, wrong_kind),
        wallet.app_id(),
        "period details at the cancellation key",
    )
    .await;
    let mut wrong_record = layer;
    wrong_record[index].0 = crate::one_time::stop_key(&w, &wallet, [7; 32]);
    refused_writing_nothing(
        &w,
        with_layer(&good, wrong_record),
        wallet.app_id(),
        "cancellation under another request key",
    )
    .await;
}

#[tokio::test]
async fn test_restore_layer_state_that_doesnt_verify_or_read_writes_nothing() {
    let w = World::new();
    let (good, app_id) = backup_with_a_payment(&w).await;
    let layer = layer_of(&good);
    let entry = layer
        .iter()
        .find(|(k, _)| k.starts_with(b"j/"))
        .map(|(_, v)| v["d"].clone())
        .unwrap();
    let request = entry["request"].clone();
    let key_of = |prefix: &str| format!("{prefix}{}", pubky_dispatch_core::enc::b64(&[7u8; 32]));
    // A verified list held under a different record key.
    let list = kept_message(
        &w,
        "shop1",
        "shop1",
        &w.alice,
        "paykit.private_payment_list",
        serde_json::Value::Object(
            paykit_lib::bodies::PrivatePaymentList {
                version: list_version(1, 1),
                payment_endpoints: std::collections::BTreeMap::new(),
                expires_at: w.clock.now_ms() + 86_400_000,
            }
            .to_body()
            .unwrap(),
        ),
    );
    let uuid = "123e4567-e89b-42d3-a456-426614174000";
    let other_uuid = "223e4567-e89b-42d3-a456-426614174000";
    let answer_key = format!("ans/00000000000000000001/{uuid}");
    let answer = |cert: serde_json::Value, body: serde_json::Value, msg_id: &str| {
        serde_json::json!({
            "seq": 1,
            "msg_id": msg_id,
            "requester": pubky_dispatch_core::enc::b64(&w.alice_id()),
            "cert": cert,
            "body": body,
        })
    };
    let good_body = serde_json::json!({ "msg_ids": [uuid] });
    let own_cert = good["cert"].clone();
    // A payee app's records seen: a certificate, not a record, and a record of bob's
    // under the key of another of his apps.
    let shop1 = w.bob.identity().app_keys("shop1");
    let shop1_cert = w.bob.dispatch().app(&shop1.app_id_bytes()).cert.unwrap();
    let record = pubky_dispatch_core::records::AppRecord::sign(
        &shop1,
        pubky_dispatch_core::records::AppRecordBody::new(&shop1_cert, vec![], w.clock.now_ms()),
    )
    .unwrap();
    let seen_key = |app: [u8; 16]| {
        format!(
            "ar/{}/{}",
            pubky_dispatch_core::enc::b64(&w.bob_id()),
            pubky_dispatch_core::enc::b64(&app)
        )
    };
    let record_json = serde_json::to_value(record.signed()).unwrap();
    let list_ask = |payee: [u8; 32]| {
        serde_json::json!({
            "payee": pubky_dispatch_core::enc::b64(&payee),
            "app_id": null,
            "held_version": null,
            "msg_id": uuid,
            "asked_at_ms": 1,
        })
    };
    // A mark of entries dropped while they waited for a scope key, of the sender its key
    // names, waiting for `epochs`.
    let key_waits = |sender: [u8; 32], epochs: serde_json::Value| {
        serde_json::json!({
            "sender": pubky_dispatch_core::enc::b64(&sender),
            "earliest_ms": 5, "latest_ms": 6, "due": false,
            "asked_at_ms": null, "queued": null, "epochs": epochs,
        })
    };
    let cases: [(&str, String, serde_json::Value); 22] = [
        (
            "held list of another kind",
            key_of("lh/"),
            kept(request.clone()),
        ),
        ("held list under another key", key_of("lh/"), kept(list)),
        (
            "queued answer of another's certificate",
            answer_key.clone(),
            kept(answer(request["cert"].clone(), good_body.clone(), uuid)),
        ),
        (
            "queued answer with a malformed body",
            answer_key.clone(),
            kept(answer(
                own_cert.clone(),
                serde_json::json!({ "bogus": 1 }),
                uuid,
            )),
        ),
        (
            "queued answer under another key",
            answer_key.clone(),
            kept(answer(own_cert.clone(), good_body.clone(), other_uuid)),
        ),
        (
            "malformed key",
            "peer/not-base64".into(),
            kept(serde_json::json!(1)),
        ),
        (
            "list record seen lost, not set",
            format!("lgone/{}", pubky_dispatch_core::enc::b64(&[3; 32])),
            kept(serde_json::json!(false)),
        ),
        (
            "list record seen lost under a malformed key",
            "lgone/not-base64".into(),
            kept(serde_json::json!(true)),
        ),
        ("unknown key", "zz/1".into(), kept(serde_json::json!(1))),
        (
            "journal entry under another attempt's key",
            format!("j/{}", paykit_lib::AttemptId::generate().unwrap().to_text()),
            kept(entry.clone()),
        ),
        (
            "queued ask under another sender's key",
            format!("{}/{:020}", key_of("ask/"), 5),
            kept(serde_json::json!({
                "sender": pubky_dispatch_core::enc::b64(&w.bob_id()),
                "from_ms": 5,
                "until_ms": null,
                "queued": null,
            })),
        ),
        (
            "list ask under another payee's key",
            key_of("lq/"),
            kept(list_ask(w.bob_id())),
        ),
        (
            "kept side under another message's key",
            format!("side/{other_uuid}"),
            kept(serde_json::json!({ "msg_id": uuid, "side": "payer", "label": null })),
        ),
        (
            "missed time other than its key's",
            format!("missed/{:020}", 5),
            kept(serde_json::json!(0)),
        ),
        (
            "seen records holding a certificate",
            seen_key(shop1.app_id_bytes()),
            kept(
                serde_json::json!({ "records": [request["cert"].clone()], "unkept_at": null, "dropped_at": null }),
            ),
        ),
        (
            "seen records of another app",
            seen_key([9; 16]),
            kept(
                serde_json::json!({ "records": [record_json.clone()], "unkept_at": null, "dropped_at": null }),
            ),
        ),
        (
            "missed item time other than its key's",
            format!("mi/{:020}", 5),
            kept(serde_json::json!({ "from_ms": 6, "asked": [] })),
        ),
        (
            "missed item asking a counterparty twice",
            format!("mi/{:020}", 5),
            kept(serde_json::json!({ "from_ms": 5, "asked": [vec![1u8; 32], vec![1u8; 32]] })),
        ),
        (
            "queued ask",
            key_of("ask/"),
            kept(serde_json::json!({ "sender": 1 })),
        ),
        (
            "key-wait mark under another sender's key",
            key_of("kw/"),
            kept(key_waits(w.bob_id(), serde_json::json!([2]))),
        ),
        (
            "key-wait mark naming no epoch",
            key_of("kw/"),
            kept(key_waits([7; 32], serde_json::json!([]))),
        ),
        (
            "key-wait mark without its epochs",
            key_of("kw/"),
            kept(serde_json::json!({
                "sender": pubky_dispatch_core::enc::b64(&[7u8; 32]),
                "earliest_ms": 5, "latest_ms": 6, "due": false,
                "asked_at_ms": null, "queued": null,
            })),
        ),
    ];
    for (what, key, value) in cases {
        let mut state = layer.clone();
        state.push((key.into_bytes(), value));
        refused_writing_nothing(&w, with_layer(&good, state), app_id, what).await;
    }
    // A record of bob's, under its own app's key, restores.
    let mut state = layer.clone();
    state.push((
        seen_key(shop1.app_id_bytes()).into_bytes(),
        kept(
            serde_json::json!({ "records": [record_json], "unkept_at": null, "dropped_at": null }),
        ),
    ));
    // A queued answer bound to its key restores too.
    state.push((
        answer_key.into_bytes(),
        kept(answer(own_cert, good_body, uuid)),
    ));
    // So do a list ask and a kept side under their own keys.
    state.push((
        format!("lq/{}", pubky_dispatch_core::enc::b64(&w.bob_id())).into_bytes(),
        kept(list_ask(w.bob_id())),
    ));
    state.push((
        format!("side/{uuid}").into_bytes(),
        kept(serde_json::json!({ "msg_id": uuid, "side": "payer", "label": null })),
    ));
    // A missed item holding the time its key names restores too.
    state.push((
        format!("missed/{:020}", 5).into_bytes(),
        kept(serde_json::json!(5)),
    ));
    // And a key-wait mark of the sender its key names, with its epochs.
    state.push((
        key_of("kw/").into_bytes(),
        kept(key_waits([7; 32], serde_json::json!([2, 3]))),
    ));
    let backup = with_layer(&good, state);
    let backup = PaykitBackup::from_bytes(&serde_json::to_vec(&backup).unwrap()).unwrap();
    restored(&w, &backup).await;
}

#[tokio::test]
async fn test_restore_cursor_time_ahead_of_the_backup_is_clamped() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let backup: serde_json::Value =
        serde_json::from_slice(&wallet.backup().await.unwrap().to_bytes().unwrap()).unwrap();
    drop(wallet);
    // The backup's cursor time is a year ahead of anything it verified.
    let mut state = layer_of(&backup);
    let cursor = state
        .iter_mut()
        .find(|(k, _)| k.as_slice() == b"ct")
        .expect("the backup keeps its cursor time");
    cursor.1 = kept(serde_json::json!(
        w.clock.now_ms() + 365 * 24 * crate::common::HOUR_MS
    ));
    let backup = paykit_sdk::PaykitBackup::from_bytes(
        &serde_json::to_vec(&with_layer(&backup, state)).unwrap(),
    )
    .unwrap();
    let app = restored(&w, &backup).await;
    // Clamped to the backup's verified time plus the clock tolerance, and the re-sends start
    // from there, not from the future.
    let bound = w.clock.now_ms() + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
    let read = |bytes: Vec<u8>| serde_json::from_slice::<serde_json::Value>(&bytes).unwrap();
    let cursor = read(
        app.app()
            .protocol_get("paykit", b"ct")
            .await
            .unwrap()
            .unwrap(),
    );
    assert!(cursor["d"].as_u64().unwrap() <= bound, "{cursor}");
    let hold = read(
        app.app()
            .protocol_get("paykit", b"rh")
            .await
            .unwrap()
            .unwrap(),
    );
    assert!(
        hold["d"]["resend_from_ms"].as_u64().unwrap() <= w.clock.now_ms(),
        "{hold}"
    );
}

/// Bob's shop's record of `request`.
pub(super) fn payee_record(
    request: &paykit_sdk::RequestRef,
) -> pubky_dispatch_client::app::RecordTarget {
    use paykit_lib::collections::Collection;
    let collection = Collection::PayeeActivity;
    pubky_dispatch_client::app::RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(collection.name(), collection.policy(None)),
        &paykit_lib::derive::natural_key::request_record(&request.payee, &request.request_hash),
    )
}

/// The value of the record at `target`, as `app` reads it.
async fn value_of(
    app: &mut Paykit,
    target: &pubky_dispatch_client::app::RecordTarget,
) -> serde_json::Value {
    let held = app.app_mut().read_record(target).await.unwrap().unwrap();
    serde_json::from_slice(held.content.value().unwrap()).unwrap()
}

/// How many acceptances `shop` takes at its next receive.
async fn acceptances_taken(shop: &mut Paykit) -> usize {
    let got = shop.receive(None).await.unwrap();
    got.report
        .events
        .iter()
        .filter(|e| {
            matches!(e, pubky_dispatch_client::app::AppEvent::MessageReceived { kind, .. }
                if kind == "paykit.payment_request_acceptance")
        })
        .count()
}

/// Alice's wallet pays bob's request, which stays in flight, its acceptance released; the
/// wallet's backup is taken then, the device is lost, and a restore reconciles.
/// `delivered` says whether the acceptance reached bob before the backup.
async fn restored_with_a_released_acceptance(
    delivered: bool,
) -> (World, Paykit, Paykit, paykit_sdk::RequestRef) {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    if !delivered {
        // Bob's Dispatch doesn't answer the delivery: the acceptance stays in the outbox.
        w.bob
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/inbox".into(),
                code: pubky_dispatch_core::http::ErrorCode::Unavailable,
                current: serde_json::Value::Null,
            });
    }
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Pending { .. }), "{outcome:?}");
    assert_eq!(
        acceptances_taken(&mut shop).await,
        usize::from(delivered),
        "before the backup"
    );
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut app = restored(&w, &backup).await;
    app.reconcile().await.unwrap();
    (w, app, shop, request)
}

// pay.rs keeps reconciliation and later resumes from replacing a withdrawn acceptance.
#[tokio::test]
async fn test_restore_released_acceptance_never_delivered_is_withdrawn_not_replaced() {
    use pubky_dispatch_client::app::AppEvent;
    use pubky_dispatch_client::testing::Fault;
    use pubky_dispatch_core::http::ErrorCode;

    let w = World::new();
    let (mut wallet, mut shop, _, original) =
        Box::pin(crate::restore_held::queued_acceptance(&w)).await;
    w.bob.dispatch().fail_next(Fault::Error {
        path: "/inbox".into(),
        code: ErrorCode::Unavailable,
        current: serde_json::Value::Null,
    });
    assert!(matches!(
        wallet.retry_delivery(&original).await.unwrap(),
        Some(paykit_sdk::MessageDelivery::Queued { tries, .. }) if tries > 0
    ));
    assert_eq!(acceptances_taken(&mut shop).await, 0);
    let backup = wallet.backup().await.unwrap();
    drop(wallet);

    let mut app = Box::pin(crate::restore_held::restore(&w, &w.alice, store(), &backup)).await;
    assert!(app
        .app()
        .restore_held_messages("paykit")
        .await
        .unwrap()
        .contains(&original));
    Box::pin(crate::common::finish_listing(&mut app)).await;
    Box::pin(app.reconcile()).await.unwrap();
    assert_eq!(acceptances_taken(&mut shop).await, 0);
    let duties = app.app_mut().pending_duty_events().await.unwrap();
    assert!(duties.iter().any(|d| {
        matches!(&d.event, AppEvent::DeliveryUnknown { msg_id, .. } if msg_id == &original)
    }));
    Box::pin(app.resume_payments()).await.unwrap();
    Box::pin(app.flush()).await.unwrap();
    assert_eq!(acceptances_taken(&mut shop).await, 0);
    assert!(!app
        .app()
        .queued_messages("paykit")
        .await
        .unwrap()
        .iter()
        .any(|m| m.kind == "paykit.payment_request_acceptance"));
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_restore_released_acceptance_delivered_before_the_backup_changes_only_msg_ids() {
    // The first acceptance reached bob before the backup: his record holds it.
    let (w, mut app, mut shop, request) = restored_with_a_released_acceptance(true).await;
    // The restored client can't tell, so a second acceptance went with a new `msg_id`.
    // Bob keeps his first acceptance and his status; his record notes the second `msg_id`:
    // one record write.
    let before = shop.payee_activity().await.unwrap()[0].status.clone();
    // The record as bob holds it before taking the second acceptance.
    let response_before = value_of(&mut shop, &payee_record(&request)).await;
    assert_eq!(acceptances_taken(&mut shop).await, 1);
    let after = value_of(&mut shop, &payee_record(&request)).await;
    assert_eq!(after["response"], response_before["response"], "{after}");
    let ids = |v: &serde_json::Value| v["msg_ids"].as_array().map_or(0, Vec::len);
    assert_eq!(ids(&after), ids(&response_before) + 1, "{after}");
    assert_eq!(shop.payee_activity().await.unwrap()[0].status, before);
    app.resume_payments().await.unwrap();
    assert_eq!(acceptances_taken(&mut shop).await, 0);
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_restore_records_listed_before_any_call_reads_them() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.requests().await.unwrap().len(), 1);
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
    // The client's copy is empty until the records are listed, and a list says so.
    let unlisted = app.requests().await.unwrap();
    assert!(unlisted.is_empty() && !unlisted.complete);
    // A resume lists them first.
    app.resume_payments().await.unwrap();
    let listed = app.requests().await.unwrap();
    assert!(listed.len() == 1 && listed.complete);
}

/// Alice's wallet restored bare from `backup`: nothing read or listed yet.
async fn restored_bare(w: &World, backup: &paykit_sdk::PaykitBackup) -> Paykit {
    Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn test_restore_bare_then_resume_sends_no_acceptance_the_record_holds() {
    // The backup is taken while the payment is in flight; the lost device then finishes it,
    // the record holding the acceptance and the proof. A bare restore that resumes first
    // lists the records, finds the acceptance placed, and sends no other.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("in flight");
    };
    assert_eq!(acceptances_taken(&mut shop).await, 1);
    let backup = wallet.backup().await.unwrap();
    w.rail.settle(&attempt_id, true);
    wallet.resume_payments().await.unwrap();
    assert!(record_holds_proof(&wallet, &request).await);
    drop(wallet);
    let mut app = restored_bare(&w, &backup).await;
    app.resume_payments().await.unwrap();
    assert_eq!(acceptances_taken(&mut shop).await, 0);
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_restore_cursor_time_left_unclamped_by_a_crash_is_clamped_at_load() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let base = store();
    let mut app = Paykit::restore(
        w.env(&w.alice, Arc::clone(&base)),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let app_id = app.app_id();
    // As a crash after the restore's commit and before its clamp would leave it: the cursor
    // time and the hold's re-send time a year ahead.
    let ahead = w.clock.now_ms() + 365 * 24 * crate::common::HOUR_MS;
    let hold = app
        .app()
        .protocol_get("paykit", b"rh")
        .await
        .unwrap()
        .unwrap();
    let mut hold: serde_json::Value = serde_json::from_slice(&hold).unwrap();
    hold["d"]["resend_from_ms"] = serde_json::json!(ahead);
    app.app_mut()
        .protocol_commit(
            "paykit",
            &[
                pubky_dispatch_client::app::LocalWrite::Put {
                    key: b"ct".to_vec(),
                    value: serde_json::to_vec(&kept(serde_json::json!(ahead))).unwrap(),
                },
                pubky_dispatch_client::app::LocalWrite::Put {
                    key: b"rh".to_vec(),
                    value: serde_json::to_vec(&hold).unwrap(),
                },
            ],
        )
        .await
        .unwrap();
    drop(app);
    let app = w
        .load_on_clock(&w.alice, Arc::clone(&base), app_id, Arc::clone(&w.clock))
        .await;
    let read = |bytes: Vec<u8>| serde_json::from_slice::<serde_json::Value>(&bytes).unwrap();
    let bound = w.clock.now_ms() + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
    let cursor = read(
        app.app()
            .protocol_get("paykit", b"ct")
            .await
            .unwrap()
            .unwrap(),
    );
    assert!(cursor["d"].as_u64().unwrap() <= bound, "{cursor}");
    let hold = read(
        app.app()
            .protocol_get("paykit", b"rh")
            .await
            .unwrap()
            .unwrap(),
    );
    assert!(
        hold["d"]["resend_from_ms"].as_u64().unwrap() <= w.clock.now_ms(),
        "{hold}"
    );
}

#[tokio::test]
async fn test_restore_records_mark_kept_by_a_stopped_read() {
    // The wallet is removed after its backup. Restored, its reads tell the removal (the client
    // returns before, or without finishing, its listing): the mark stays, and a call that
    // decides from a record lists first and fails rather than read the empty copy as "gone".
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let wallet_id = wallet.app_id();
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let now = w.clock.now_ms();
    w.alice
        .next_doc(|body| {
            body.apps.retain(|a| a.app_id != wallet_id);
            body.removed.push(pubky_dispatch_core::records::RemovedApp {
                app_id: wallet_id,
                distrust_from: now,
            });
        })
        .unwrap();
    w.clock.advance_ms(1000);
    let mut app = restored_bare(&w, &backup).await;
    for _ in 0..2 {
        let told = app.receive(None).await.unwrap_err();
        assert_eq!(told.refusal(), Some(&Refusal::AppRemoved), "{told:?}");
    }
    assert!(app
        .app()
        .protocol_get("paykit", b"nl")
        .await
        .unwrap()
        .is_some());
    assert!(app.resume_payments().await.is_err());
    assert!(!app.requests().await.unwrap().complete);
}

#[tokio::test]
async fn test_restore_asks_start_bounded_where_they_are_queued() {
    // The hold's re-send start is a year ahead, as a load under a refused certificate,
    // then a renewal, would leave it unclamped: the asks queued still start no later than
    // the verified time.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut app = restored_bare(&w, &backup).await;
    crate::common::restore_with_unknown_cursor(&mut app).await;
    let ahead = w.clock.now_ms() + 365 * 24 * crate::common::HOUR_MS;
    let hold = app
        .app()
        .protocol_get("paykit", b"rh")
        .await
        .unwrap()
        .unwrap();
    let mut hold: serde_json::Value = serde_json::from_slice(&hold).unwrap();
    hold["d"]["resend_from_ms"] = serde_json::json!(ahead);
    app.app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: b"rh".to_vec(),
                value: serde_json::to_vec(&hold).unwrap(),
            }],
        )
        .await
        .unwrap();
    // Queued, not yet sent: bob's Dispatch doesn't answer.
    for _ in 0..2 {
        w.bob
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/inbox".into(),
                code: pubky_dispatch_core::http::ErrorCode::Unavailable,
                current: serde_json::Value::Null,
            });
    }
    app.reconcile().await.unwrap();
    let hold = app
        .app()
        .protocol_get("paykit", b"rh")
        .await
        .unwrap()
        .unwrap();
    let hold: serde_json::Value = serde_json::from_slice(&hold).unwrap();
    assert!(
        hold["d"]["resend_from_ms"].as_u64().unwrap() <= w.clock.now_ms(),
        "{hold}"
    );
}

/// `good` with its journaled payment's kept acceptance certificate replaced by `cert`, or
/// removed with `None`.
fn with_acceptance_cert(
    good: &serde_json::Value,
    cert: Option<serde_json::Value>,
) -> serde_json::Value {
    let mut layer = layer_of(good);
    let entry = layer
        .iter_mut()
        .find(|(k, _)| k.starts_with(b"j/"))
        .map(|(_, v)| v)
        .unwrap();
    assert!(!entry["d"]["acceptance_plaintext"].is_null());
    assert!(!entry["d"]["acceptance_cert"].is_null());
    match cert {
        Some(c) => entry["d"]["acceptance_cert"] = c,
        None => {
            entry["d"]
                .as_object_mut()
                .unwrap()
                .remove("acceptance_cert");
        }
    }
    with_layer(good, layer)
}

#[tokio::test]
async fn test_restore_acceptance_without_its_kept_certificate_refused() {
    // The acceptance is placed only under the certificate it was signed under, kept beside
    // it: a backup whose entry keeps the acceptance without that certificate would have it
    // placed under another, so the restore refuses it, writing nothing.
    let w = World::new();
    let (good, app_id) = backup_with_a_payment(&w).await;
    refused_writing_nothing(
        &w,
        with_acceptance_cert(&good, None),
        app_id,
        "an acceptance without its certificate",
    )
    .await;
}

/// `good` with its journal entry's `member` set to `value`.
fn with_journal_member(
    good: &serde_json::Value,
    member: &str,
    value: serde_json::Value,
) -> serde_json::Value {
    let mut layer = layer_of(good);
    let entry = &mut layer
        .iter_mut()
        .find(|(k, _)| k.starts_with(b"j/"))
        .map(|(_, v)| v)
        .unwrap()["d"];
    assert!(entry.get(member).is_some(), "no {member}");
    entry[member] = value;
    with_layer(good, layer)
}

#[tokio::test]
async fn test_restore_journal_entry_breaking_its_payment_invariants_refused() {
    // Each would let a payment go on unchecked, so each is refused, writing nothing: no
    // carrier to check the destination against before a repeat; a payment of a request
    // keeping no request to rebuild its record, so `done` could go without it; and no
    // transfer bound on an entry a reconcile didn't rebuild, so a repeat would be held to
    // no bound it was planned under.
    let w = World::new();
    let (good, app_id) = backup_with_a_payment(&w).await;
    let cases = [
        ("no carrier", "carrier"),
        ("no request kept", "request"),
        ("no transfer bound", "transfer_bound"),
    ];
    for (what, member) in cases {
        let backup = with_journal_member(&good, member, serde_json::Value::Null);
        refused_writing_nothing(&w, backup, app_id, what).await;
    }
}

#[tokio::test]
async fn test_restore_entry_holding_the_users_resolution_before_it_finished_refused() {
    // The user's resolution is journaled only as it finishes the entry, or beside the proof
    // of a payment found made after it. An entry at `RailFailed` holding the user's `done`
    // beside the method's failure, with no proof, would finish reported resolved over what
    // the method said: refused, writing nothing. The same entry finished restores.
    let w = World::new();
    let (good, app_id) = backup_with_a_payment(&w).await;
    let resolved = with_journal_member(&good, "failed_by_method", serde_json::json!(true));
    let resolved = with_journal_member(&resolved, "user_resolved", serde_json::json!("done"));
    let open = with_journal_member(&resolved, "stage", serde_json::json!("rail_failed"));
    refused_writing_nothing(&w, open, app_id, "the user's resolution on an open entry").await;
    let finished = with_journal_member(&resolved, "stage", serde_json::json!("finished"));
    let backup = PaykitBackup::from_bytes(&serde_json::to_vec(&finished).unwrap()).unwrap();
    let wallet = restored(&w, &backup).await;
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Finished
    );
    drop(wallet);
    // The user's `done` off the claim, on a restored handoff, by the same rule.
    let paid = with_journal_member(&good, "failed_by_method", serde_json::json!(true));
    let paid = with_journal_member(&paid, "restored", serde_json::json!(true));
    let paid = with_journal_member(&paid, "user_paid", serde_json::json!(true));
    let open = with_journal_member(&paid, "stage", serde_json::json!("rail_failed"));
    refused_writing_nothing(
        &w,
        open,
        app_id,
        "the user's done off the claim on an open entry",
    )
    .await;
    let finished = with_journal_member(&paid, "stage", serde_json::json!("finished"));
    let backup = PaykitBackup::from_bytes(&serde_json::to_vec(&finished).unwrap()).unwrap();
    let wallet = restored(&w, &backup).await;
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Finished
    );
}

#[tokio::test]
async fn test_restore_keeps_a_sighting_of_a_payment_this_installation_did_not_journal() {
    // Facts go with their journal entry, but a sighting of a payment made goes without one:
    // an attempt another own app made under an Allowance is known here only from the ledger
    // and the claim. Facts with neither an entry nor a sighting are left out.
    let w = World::new();
    let (good, _) = backup_with_a_payment(&w).await;
    let mut layer = layer_of(&good);
    let entry = layer
        .iter()
        .find(|(k, _)| k.starts_with(b"j/"))
        .map(|(_, v)| v.clone())
        .unwrap();
    let orphan = |byte: u8, sighted: bool| {
        let mut value = entry.clone();
        let attempt = paykit_lib::AttemptId::from_bytes([byte; 16]).to_text();
        value["d"] = serde_json::json!({
            "attempt_id": attempt,
            "proof": null,
            "paid_at_ms": null,
            "proof_msg_id": null,
            "method_failed": false,
            "failed_on_claim": false,
            "ask_again": false,
            "paid_seen": sighted.then(|| serde_json::json!({
                "source": { "kind": "paid_history" },
                "obligation": entry["d"]["obligation"],
                "first_seen_ms": 1,
            })),
            "ledger_dropped": false,
        });
        let key = format!("jf/{attempt}");
        (key.into_bytes(), value)
    };
    layer.push(orphan(8, true));
    layer.push(orphan(9, false));
    let backup = with_layer(&good, layer);
    let backup = PaykitBackup::from_bytes(&serde_json::to_vec(&backup).unwrap()).unwrap();
    let wallet = restored(&w, &backup).await;
    let held = |byte: u8| {
        let key = format!(
            "jf/{}",
            paykit_lib::AttemptId::from_bytes([byte; 16]).to_text()
        );
        let app = wallet.app();
        async move { app.protocol_get("paykit", key.as_bytes()).await.unwrap() }
    };
    assert!(held(8).await.is_some());
    assert!(held(9).await.is_none());
}

#[tokio::test]
async fn test_restore_entry_paid_off_the_claim_and_resolved_otherwise_refused() {
    // The user's `done` off the claim goes with the user's resolution as done: a backup entry
    // paid off the claim but resolved failed or unknown is refused, writing nothing. Resolved
    // done, or with no resolution beside it, it restores.
    let w = World::new();
    let (good, app_id) = backup_with_a_payment(&w).await;
    let paid = with_journal_member(&good, "stage", serde_json::json!("finished"));
    let paid = with_journal_member(&paid, "restored", serde_json::json!(true));
    let paid = with_journal_member(&paid, "user_paid", serde_json::json!(true));
    for resolution in [serde_json::json!("failed"), serde_json::json!("unknown")] {
        let backup = with_journal_member(&paid, "user_resolved", resolution.clone());
        refused_writing_nothing(&w, backup, app_id, &format!("paid and {resolution}")).await;
    }
    for resolution in [serde_json::json!("done"), serde_json::Value::Null] {
        let held = with_journal_member(&paid, "user_resolved", resolution.clone());
        let backup = PaykitBackup::from_bytes(&serde_json::to_vec(&held).unwrap()).unwrap();
        let wallet = restored(&w, &backup).await;
        assert_eq!(
            wallet.payments().await.unwrap()[0].stage,
            paykit_sdk::Stage::Finished,
            "{resolution}"
        );
    }
}

#[tokio::test]
async fn test_restore_refuses_a_payments_facts_under_another_attempts_key() {
    // What the method said of a payment names its attempt, and is read only at that
    // attempt's key: a backup holding one payment's proof under another attempt's key would
    // make that attempt paid, so it is refused, writing nothing.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    let app_id = wallet.app_id();
    let bytes = wallet.backup().await.unwrap().to_bytes().unwrap();
    let good: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let mut layer = layer_of(&good);
    let (_, facts) = layer
        .iter()
        .find(|(k, _)| k.starts_with(b"jf/"))
        .cloned()
        .expect("the payment's facts are in the backup");
    assert!(!facts["d"]["proof"].is_null(), "{facts}");
    let other = paykit_lib::AttemptId::from_bytes([9; 16]).to_text();
    layer.push((format!("jf/{other}").into_bytes(), facts));
    refused_writing_nothing(
        &w,
        with_layer(&good, layer),
        app_id,
        "a payment's facts under another attempt's key",
    )
    .await;
}

#[tokio::test]
async fn test_restore_refuses_conflicting_attempt_facts_between_backup_and_installation() {
    // An in-place restore merges the backup's and the installation's facts for one attempt:
    // unequal present values for the proof or payment time are refused rather than choosing
    // one side, writing nothing and leaving the installation's facts intact (Paykit spec 7.2).
    use pubky_dispatch_client::store::{Fault, FaultStore, StateStore};
    let w = World::new();
    let storage = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&storage)).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let PayOutcome::Paid { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected paid");
    };
    let app_id = wallet.app_id();
    let bytes = wallet.backup().await.unwrap().to_bytes().unwrap();
    let good: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let facts_key = format!("jf/{}", attempt_id.to_text());
    let installed_before = wallet
        .app()
        .protocol_get("paykit", facts_key.as_bytes())
        .await
        .unwrap()
        .expect("installed facts present");
    let installed_json: serde_json::Value = serde_json::from_slice(&installed_before).unwrap();
    let paid_at_ms = installed_json["d"]["paid_at_ms"]
        .as_u64()
        .expect("paid_at_ms present");
    drop(wallet);

    let layer = layer_of(&good);
    let facts_pos = layer
        .iter()
        .position(|(k, _)| k == facts_key.as_bytes())
        .expect("facts in backup");
    for (what, mutate) in [
        (
            "different proof",
            Box::new(|d: &mut serde_json::Value| {
                d["proof"] = serde_json::json!({"ref": "conflicting-backup-proof"});
            }) as Box<dyn Fn(&mut serde_json::Value)>,
        ),
        (
            "different paid_at_ms",
            Box::new(move |d: &mut serde_json::Value| {
                d["paid_at_ms"] = serde_json::json!(paid_at_ms + 1);
            }),
        ),
    ] {
        let mut edited = layer.clone();
        mutate(&mut edited[facts_pos].1["d"]);
        let fault = Arc::new(FaultStore::new(Arc::clone(&storage), Fault::None));
        let error = refused_restore(
            &w,
            with_layer(&good, edited),
            Arc::clone(&fault) as Arc<dyn StateStore>,
        )
        .await;
        assert!(is_refused(&error), "{what}: {error:?}");
        assert_eq!(fault.commits(), 0, "{what}");
    }
    // The installation was left untouched and still loads with its original facts.
    let reopened = Paykit::load(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let installed_after = reopened
        .app()
        .protocol_get("paykit", facts_key.as_bytes())
        .await
        .unwrap()
        .expect("installed facts kept");
    assert_eq!(installed_after, installed_before);
}

#[tokio::test]
async fn test_restore_refuses_journal_and_facts_disagreement_and_fills_missing_metadata() {
    // Overlaying a payment's facts onto its journal entry refuses any disagreement on the
    // proof or payment time (writing nothing), while applying compatible missing metadata from
    // the facts (Paykit spec 7.2).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let PayOutcome::Paid { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected paid");
    };
    let app_id = wallet.app_id();
    let bytes = wallet.backup().await.unwrap().to_bytes().unwrap();
    let good: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let layer = layer_of(&good);
    let journal_key = format!("j/{}", attempt_id.to_text());
    let facts_key = format!("jf/{}", attempt_id.to_text());
    let journal_pos = layer
        .iter()
        .position(|(k, _)| k == journal_key.as_bytes())
        .expect("journal in backup");
    let facts_pos = layer
        .iter()
        .position(|(k, _)| k == facts_key.as_bytes())
        .expect("facts in backup");
    let expected_paid_at = layer[facts_pos].1["d"]["paid_at_ms"]
        .as_u64()
        .expect("paid_at_ms present");
    let expected_msg_id = layer[facts_pos].1["d"]["proof_msg_id"]
        .as_str()
        .expect("proof_msg_id present")
        .to_owned();

    for (what, mutate) in [
        (
            "different proof",
            Box::new(|d: &mut serde_json::Value| {
                d["proof"] = serde_json::json!({"ref": "conflicting-facts-proof"});
            }) as Box<dyn Fn(&mut serde_json::Value)>,
        ),
        (
            "different paid_at_ms",
            Box::new(move |d: &mut serde_json::Value| {
                d["paid_at_ms"] = serde_json::json!(expected_paid_at + 1);
            }),
        ),
    ] {
        let mut edited = layer.clone();
        mutate(&mut edited[facts_pos].1["d"]);
        refused_writing_nothing(&w, with_layer(&good, edited), app_id, what).await;
    }

    // Compatible missing metadata on the journal entry is filled from the facts during
    // restore.
    let mut missing_meta = layer;
    missing_meta[journal_pos].1["d"]["paid_at_ms"] = serde_json::Value::Null;
    missing_meta[journal_pos].1["d"]["proof_msg_id"] = serde_json::Value::Null;
    let backup =
        PaykitBackup::from_bytes(&serde_json::to_vec(&with_layer(&good, missing_meta)).unwrap())
            .unwrap();
    let app = restored(&w, &backup).await;
    let stored = app
        .app()
        .protocol_get("paykit", journal_key.as_bytes())
        .await
        .unwrap()
        .expect("restored journal present");
    let stored_json: serde_json::Value = serde_json::from_slice(&stored).unwrap();
    assert_eq!(stored_json["d"]["paid_at_ms"], expected_paid_at);
    assert_eq!(stored_json["d"]["proof_msg_id"], expected_msg_id);
}

#[tokio::test]
async fn test_restore_in_place_merges_differing_proof_msg_ids_from_two_healthy_stores() {
    // A non-billing-period attempt is reported failed, backed up, and restored into a second
    // store. The method later reports the payment made: both healthy stores recheck and each
    // signs and sends its own PaymentProof under a distinct `msg_id` (`M1` vs `M2`) for the
    // same proof and payment time. Restoring the first store's backup in place over the second
    // succeeds and keeps the installation's `proof_msg_id` (`M2`) in both `jf/` and `j/`
    // (Paykit spec 7.2; Dispatch spec 12.4).
    let w = World::new();
    let store_a = store();
    let mut wallet_a = w.wallet_on("wallet", Arc::clone(&store_a)).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet_a.receive(None).await.unwrap();
    w.rail.next(Behaviour::Fail);
    let PayOutcome::Failed { attempt_id, .. } = wallet_a
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected failed attempt");
    };
    let failed_backup = wallet_a.backup().await.unwrap();

    // Restore the failed backup into a second store (store B).
    let store_b = store();
    let mut wallet_b = Paykit::restore(
        w.env(&w.alice, Arc::clone(&store_b)),
        PaykitConfig::default(),
        &failed_backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    wallet_b.reconcile().await.unwrap();
    wallet_b.finish_restore().await.unwrap();

    // The method now reports the attempt paid; both stores recheck and each signs its own
    // PaymentProof with its own `msg_id`.
    w.rail.complete_after_failure(&attempt_id);
    wallet_a.resume_payments().await.unwrap();
    wallet_b.resume_payments().await.unwrap();

    let facts_key = format!("jf/{}", attempt_id.to_text());
    let journal_key = format!("j/{}", attempt_id.to_text());
    let read_msg_id = |bytes: Vec<u8>| {
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["d"]["proof_msg_id"]
            .as_str()
            .expect("proof_msg_id recorded")
            .to_owned()
    };
    let msg_a = read_msg_id(
        wallet_a
            .app()
            .protocol_get("paykit", facts_key.as_bytes())
            .await
            .unwrap()
            .expect("store A facts"),
    );
    let msg_b = read_msg_id(
        wallet_b
            .app()
            .protocol_get("paykit", facts_key.as_bytes())
            .await
            .unwrap()
            .expect("store B facts"),
    );
    assert_ne!(
        msg_a, msg_b,
        "two healthy stores signed distinct proof msg_ids"
    );

    let backup_a = wallet_a.backup().await.unwrap();
    drop(wallet_a);
    drop(wallet_b);

    // Restoring store A's backup in place over store B succeeds and keeps store B's
    // (the installation's) `proof_msg_id` in both `jf/` and `j/`.
    let restored_b = Paykit::restore(
        w.env(&w.alice, store_b),
        PaykitConfig::default(),
        &backup_a,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .expect("in-place restore across two healthy stores must succeed");
    let merged_facts_msg = read_msg_id(
        restored_b
            .app()
            .protocol_get("paykit", facts_key.as_bytes())
            .await
            .unwrap()
            .expect("merged facts"),
    );
    let merged_journal_msg = read_msg_id(
        restored_b
            .app()
            .protocol_get("paykit", journal_key.as_bytes())
            .await
            .unwrap()
            .expect("merged journal"),
    );
    assert_eq!(merged_facts_msg, msg_b);
    assert_eq!(merged_journal_msg, msg_b);
}

/// A backup of alice's wallet with a payment priced by a rate in flight, confirmed at the
/// amount the request's fixed rate gives its invoice, and the wallet's App ID.
async fn backup_with_a_priced_payment(w: &World) -> (serde_json::Value, [u8; 16]) {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let draft = crate::conversion::priced(
        w.clock.now_ms(),
        &[("btc-lightning-bolt11", "lnbc1invoice")],
        &[("btc", "0.0000123456")],
    );
    let request = request_from(&mut shop, w.alice_id(), draft).await;
    wallet.receive(None).await.unwrap();
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let shown = crate::conversion::priced_of(&refused);
    w.rail.next(Behaviour::Hang);
    wallet
        .pay_request(&request, PayOptions::default().with_rate_authorized(shown))
        .await
        .outcome
        .unwrap();
    let bytes = wallet.backup().await.unwrap().to_bytes().unwrap();
    (serde_json::from_slice(&bytes).unwrap(), wallet.app_id())
}

#[tokio::test]
async fn test_restore_priced_journal_entry_with_another_price_refused() {
    // A payment priced by a rate keeps the price its user confirmed. A rate the request's
    // terms don't give its endpoint, a rail-qualified rate of another rail, a price in
    // another asset than the endpoint's, or period details' rates on a one-time request,
    // would each pay what the user never confirmed: each is refused, writing nothing. The
    // entry as written restores.
    let w = World::new();
    let (good, app_id) = backup_with_a_priced_payment(&w).await;
    let entry = layer_of(&good)
        .into_iter()
        .find(|(k, _)| k.starts_with(b"j/"))
        .map(|(_, v)| v["d"].clone())
        .unwrap();
    assert_eq!(entry["payment_amount"]["value"], "0.00012346", "{entry}");
    let price = entry["price"].clone();
    let changed = |member: &str, value: serde_json::Value| {
        let mut price = price.clone();
        price[member] = value;
        price
    };
    let cases = [
        ("another rate", changed("rate_value", "0.00002".into())),
        (
            "another rail's rate",
            changed("rate_asset", "btc-bitcoin".into()),
        ),
        (
            "period details' rates",
            changed(
                "source",
                serde_json::json!({ "kind": "period_details", "msg_id": "details" }),
            ),
        ),
    ];
    for (what, price) in cases {
        let backup = with_journal_member(&good, "price", price);
        refused_writing_nothing(&w, backup, app_id, what).await;
    }
    // An amount paid in another asset than the endpoint's.
    let backup = with_journal_member(
        &good,
        "payment_amount",
        serde_json::json!({ "value": "0.00012346", "asset": "eth" }),
    );
    refused_writing_nothing(&w, backup, app_id, "another asset").await;
    let backup = PaykitBackup::from_bytes(&serde_json::to_vec(&good).unwrap()).unwrap();
    let restored = restored(&w, &backup).await;
    assert_eq!(
        restored.payments().await.unwrap()[0].paid,
        Some(crate::common::btc("0.00012346"))
    );
}

#[tokio::test]
async fn test_restore_journal_entry_paying_another_amount_refused() {
    // A payment no rate prices pays the amount asked, or it rounded up in its own asset:
    // less, or another asset, is no amount a rule gives, so each is refused, writing
    // nothing.
    let w = World::new();
    let (good, app_id) = backup_with_a_payment(&w).await;
    for (what, paid) in [
        (
            "less",
            serde_json::json!({ "value": "0.5", "asset": "btc" }),
        ),
        (
            "another asset",
            serde_json::json!({ "value": "1", "asset": "eth" }),
        ),
    ] {
        let backup = with_journal_member(&good, "payment_amount", paid);
        refused_writing_nothing(&w, backup, app_id, what).await;
    }
}

#[tokio::test]
async fn test_journal_entry_with_no_carrier_holds_its_payment() {
    // The live store holds a payment in flight whose entry keeps no carrier: the entry is a
    // corrupt store, so the resume errors and pays nothing, rather than repeating the
    // payment unchecked.
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true),
    );
    let mut wallet = w
        .wallet_with("wallet", store(), crate::common::day_window())
        .await;
    let mut shop = w.labelled_shop("shop1", "shop1").await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("in flight");
    };
    let held = wallet.app().protocol_scan("paykit", b"j/").await.unwrap();
    assert_eq!(held.len(), 1);
    let mut value: serde_json::Value = serde_json::from_slice(&held[0].1).unwrap();
    value["d"]["carrier"] = serde_json::Value::Null;
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: held[0].0.clone(),
                value: serde_json::to_vec(&value).unwrap(),
            }],
        )
        .await
        .unwrap();
    w.clock.advance_ms(60_000);
    assert!(wallet.resume_payments().await.is_err());
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_restore_acceptance_certificate_of_another_own_app_refused() {
    let w = World::new();
    let (good, app_id) = backup_with_a_payment(&w).await;
    let keys = w.alice.identity().app_keys("phone");
    let other = pubky_dispatch_client::testing::issue_cert(
        w.alice.identity().key(),
        &keys,
        &app_spec(&AppScopes::new().pay().build().unwrap()),
        w.clock.now_ms(),
    )
    .unwrap();
    refused_writing_nothing(
        &w,
        with_acceptance_cert(&good, Some(serde_json::to_value(other.signed()).unwrap())),
        app_id,
        "other own app",
    )
    .await;
}

#[tokio::test]
async fn test_restore_acceptance_certificate_of_another_identity_refused() {
    let w = World::new();
    let (good, app_id) = backup_with_a_payment(&w).await;
    let keys = w.bob.identity().app_keys("wallet");
    let other = pubky_dispatch_client::testing::issue_cert(
        w.bob.identity().key(),
        &keys,
        &app_spec(&AppScopes::new().pay().build().unwrap()),
        w.clock.now_ms(),
    )
    .unwrap();
    refused_writing_nothing(
        &w,
        with_acceptance_cert(&good, Some(serde_json::to_value(other.signed()).unwrap())),
        app_id,
        "other identity",
    )
    .await;
}

#[tokio::test]
async fn test_restore_kept_certificate_without_its_acceptance_refused() {
    // A kept certificate with the acceptance plaintext removed: check() refuses.
    let w = World::new();
    let (good, app_id) = backup_with_a_payment(&w).await;
    let mut layer = layer_of(&good);
    let entry = layer
        .iter_mut()
        .find(|(k, _)| k.starts_with(b"j/"))
        .map(|(_, v)| v)
        .unwrap();
    entry["d"]["acceptance_plaintext"] = serde_json::Value::Null;
    entry["d"]["acceptance_msg_id"] = serde_json::Value::Null;
    refused_writing_nothing(
        &w,
        with_layer(&good, layer),
        app_id,
        "cert without plaintext",
    )
    .await;
}

/// The app spec a certificate for `scopes` is issued with.
fn app_spec(scopes: &paykit_sdk::RequestedScopes) -> pubky_dispatch_client::testing::AppSpec {
    let names: Vec<&str> = scopes.scopes.iter().map(String::as_str).collect();
    pubky_dispatch_client::testing::AppSpec::new(&names).with_permissions(&scopes.permissions)
}

#[tokio::test]
async fn test_restore_acceptance_under_a_certificate_without_pay_refused() {
    // A certificate holding only `paykit_contacts`, with that scope's own permissions, so it
    // verifies and only the check of the sender's scopes can refuse it.
    let w = World::new();
    let (good, app_id) = backup_with_a_payment(&w).await;
    let keys = w.alice.identity().app_keys("wallet");
    let c = pubky_dispatch_client::testing::issue_cert(
        w.alice.identity().key(),
        &keys,
        &app_spec(&AppScopes::new().contacts().build().unwrap()),
        w.clock.now_ms(),
    )
    .unwrap();
    paykit_lib::scopes::verify_certificate(c.signed(), &w.alice_id()).expect("verifies");
    refused_writing_nothing(
        &w,
        with_acceptance_cert(&good, Some(serde_json::to_value(c.signed()).unwrap())),
        app_id,
        "contacts verified",
    )
    .await;
}

#[tokio::test]
async fn test_restore_acceptance_of_another_own_app_refused() {
    // Both the plaintext and the kept certificate replaced by another own app's ("phone",
    // `paykit_pay`): a genuine acceptance of the same request, signed by the phone. Only the
    // App ID check refuses it.
    use pubky_dispatch_core::message::{Message, MessagePlaintext, Sender};
    let w = World::new();
    let (good, app_id) = backup_with_a_payment(&w).await;
    let keys = w.alice.identity().app_keys("phone");
    let phone = pubky_dispatch_client::testing::issue_cert(
        w.alice.identity().key(),
        &keys,
        &app_spec(&AppScopes::new().pay().build().unwrap()),
        w.clock.now_ms(),
    )
    .unwrap();
    let mut layer = layer_of(&good);
    let entry = layer
        .iter_mut()
        .find(|(k, _)| k.starts_with(b"j/"))
        .map(|(_, v)| v)
        .unwrap();
    let pt = pubky_dispatch_core::enc::unb64(entry["d"]["acceptance_plaintext"].as_str().unwrap())
        .unwrap();
    let pt = MessagePlaintext::decode(&pt).unwrap();
    let json: serde_json::Value = serde_json::from_slice(pt.json()).unwrap();
    let refs = json["refs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            let b = pubky_dispatch_core::enc::unb64(r.as_str().unwrap()).unwrap();
            <[u8; 32]>::try_from(b.as_slice()).unwrap()
        })
        .collect();
    let payee: [u8; 32] = w.bob_id();
    let msg = Message {
        kind: json["kind"].as_str().unwrap().to_owned(),
        msg_id: entry["d"]["acceptance_msg_id"].as_str().unwrap().to_owned(),
        created_at_ms: w.clock.now_ms(),
        from: Sender {
            identity: w.alice_id(),
            app_id: keys.app_id_bytes(),
        },
        to: payee,
        refs,
        body: json["body"].as_object().cloned().unwrap(),
    };
    let signed = msg.sign(&keys).unwrap();
    entry["d"]["acceptance_plaintext"] =
        serde_json::Value::String(pubky_dispatch_core::enc::b64(&signed.encode()));
    entry["d"]["acceptance_cert"] = serde_json::to_value(phone.signed()).unwrap();
    refused_writing_nothing(
        &w,
        with_layer(&good, layer),
        app_id,
        "another own app's acceptance",
    )
    .await;
}

#[tokio::test]
async fn test_restore_unrequested_entry_naming_another_payments_record_refused() {
    // Two payments without a request; in the backup, the first's entry names the second's
    // record. A restore binds it as every runtime read does, and refuses it.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    for value in ["0.0015", "0.0025"] {
        let payment = paykit_sdk::UnrequestedPayment::new(w.bob_id(), crate::common::btc(value))
            .with_options(
                PayOptions::default()
                    .with_endpoint(crate::common::endpoint("btc-lightning-bolt12")),
            );
        let paid = wallet.pay_without_request(payment).await.outcome.unwrap();
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    }
    let bytes = wallet.backup().await.unwrap().to_bytes().unwrap();
    let good: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let mut state = layer_of(&good);
    let journal: Vec<usize> = (0..state.len())
        .filter(|i| state[*i].0.starts_with(b"j/"))
        .collect();
    assert_eq!(journal.len(), 2);
    let other = state[journal[1]].1["d"]["natural_key"].clone();
    assert_ne!(state[journal[0]].1["d"]["natural_key"], other);
    state[journal[0]].1["d"]["natural_key"] = other;
    refused_writing_nothing(&w, with_layer(&good, state), wallet.app_id(), "record").await;
}

/// Bob's shop sends alice a request whose batch the Dispatch applies and whose answer is lost:
/// the client keeps the batch unanswered, so its message is in no outbox, and the shop is
/// backed up then and restored onto a new store, which keeps no such batch. Returns the
/// restored shop.
async fn shop_restored_with_its_request_unqueued(w: &World, wallet: &mut Paykit) -> Paykit {
    let mut shop = w.shop().await;
    wallet.receive(None).await.unwrap();
    let mut unexpiring = crate::common::draft("1", w.clock.now_ms());
    unexpiring.proposal_expires_at_ms = None;
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::LoseAnswer {
            path: "/ops".into(),
        });
    let _ = shop.send_request(w.alice_id(), unexpiring).await;
    wallet.receive(None).await.unwrap();
    assert!(wallet.requests().await.unwrap().is_empty());
    let backup = shop.backup().await.unwrap();
    drop(shop);
    Paykit::restore(
        w.env(&w.bob, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn test_restore_unanswered_request_from_a_shared_record_is_possibly_delivered() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = shop_restored_with_its_request_unqueued(&w, &mut wallet).await;
    shop.receive(None).await.unwrap();
    let notices = shop.notices().await.unwrap();
    assert_eq!(notices.len(), 1);
    let notice = &notices[0];
    assert_eq!(notice.kind, paykit_sdk::NoticeKind::PossiblyDelivered);
    assert_eq!(notice.counterparty, Some(w.alice_id()));
    assert!(notice.msg_id.is_some() && notice.message_hash.is_some());
    assert!(shop
        .app()
        .queued_messages("paykit")
        .await
        .unwrap()
        .is_empty());
    shop.acknowledge_notice(&notice.id).await.unwrap();
    shop.receive(None).await.unwrap();
    assert!(shop.notices().await.unwrap().is_empty());
    wallet.receive(None).await.unwrap();
    assert!(wallet.requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_restore_late_first_read_keeps_an_original_delivery_with_its_wallet() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let original_store = store();
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            AppScopes::new().request().build().unwrap(),
            PaykitConfig::default(),
            Arc::clone(&original_store),
        )
        .await;
    let id = shop.app_id();
    let backup = shop.backup().await.unwrap();
    let restored_store = store();
    let open = || {
        Paykit::restore(
            w.env(&w.bob, Arc::clone(&restored_store)),
            PaykitConfig::default(),
            &backup,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        )
    };
    let mut restored = Box::pin(open()).await.unwrap();

    shop.app_mut().hold_queued(&w.alice_id()).await.unwrap();
    let sent = shop
        .send_request(w.alice_id(), draft("1", w.clock.now_ms()))
        .await
        .unwrap();
    let hash = sent.request.unwrap().request_hash;
    drop(shop);
    let mut shop = w
        .load_on_clock(&w.bob, original_store, id, Arc::clone(&w.clock))
        .await;
    shop.app_mut().release_queued(&w.alice_id()).await.unwrap();
    shop.flush().await.unwrap();
    assert!(matches!(
        shop.message_delivery(&sent.msg_id).await.unwrap(),
        Some(paykit_sdk::MessageDelivery::Accepted { .. })
    ));
    assert!(shop.notices().await.unwrap().is_empty());
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.requests().await.unwrap().len(), 1);

    let before = w.alice.dispatch().entries_from(&w.bob_id());
    restored.receive(None).await.unwrap();
    let notices = restored.notices().await.unwrap();
    assert_eq!(notices.len(), 1);
    let notice = &notices[0];
    assert_eq!(notice.kind, paykit_sdk::NoticeKind::PossiblyDelivered);
    assert_eq!(notice.counterparty, Some(w.alice_id()));
    assert_eq!(notice.msg_id.as_deref(), Some(sent.msg_id.as_str()));
    assert_eq!(notice.message_hash, Some(hash));
    assert!(restored
        .message_delivery(&sent.msg_id)
        .await
        .unwrap()
        .is_none());
    drop(restored);
    let mut restored = Box::pin(open()).await.unwrap();
    restored.receive(None).await.unwrap();
    assert_eq!(restored.notices().await.unwrap(), notices);
    restored.acknowledge_notice(&notice.id).await.unwrap();
    drop(restored);
    let mut restored = Box::pin(open()).await.unwrap();
    restored.receive(None).await.unwrap();
    restored.flush().await.unwrap();
    assert!(restored.notices().await.unwrap().is_empty());
    assert!(restored
        .message_delivery(&sent.msg_id)
        .await
        .unwrap()
        .is_none());
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), before);
}

#[tokio::test]
async fn test_restore_request_past_its_replay_window_stays_uncertain() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = shop_restored_with_its_request_unqueued(&w, &mut wallet).await;
    w.clock
        .advance_ms(31 * pubky_dispatch_core::records::DAY_MS);
    let before = w.alice.dispatch().entries_from(&w.bob_id());
    let summary = shop.receive(None).await.unwrap();
    assert!(
        !summary.report.events.iter().any(|e| matches!(
            e,
            pubky_dispatch_client::app::AppEvent::MessageUndelivered { .. }
        )),
        "{:?}",
        summary.report.events
    );
    assert!(shop
        .app()
        .protocol_get("paykit", b"ro")
        .await
        .unwrap()
        .is_none());
    let notices = shop.notices().await.unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].kind, paykit_sdk::NoticeKind::PossiblyDelivered);
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), before);
    wallet.receive(None).await.unwrap();
    assert!(wallet.requests().await.unwrap().is_empty());
}

/// Restore `backup` onto a new store as an app of `signer`'s identity, without a receive.
async fn restored_unreceived(
    w: &World,
    signer: &pubky_dispatch_client::testing::TestSigner,
    backup: &PaykitBackup,
) -> Paykit {
    Paykit::restore(
        w.env(signer, store()),
        PaykitConfig::default(),
        backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn test_restore_live_store_delivers_the_original_kept_receipt_once() {
    use pubky_dispatch_client::app::{Delivery, DeliveryOrigin, KeptBatchStatus};

    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let original = store();
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            AppScopes::new().request().build().unwrap(),
            PaykitConfig::default(),
            Arc::clone(&original),
        )
        .await;
    let app_id = shop.app_id();
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let PayOutcome::Paid { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("payment must finish");
    };
    shop.receive(None).await.unwrap();
    let record = shop.payee_activity().await.unwrap()[0].record;
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::LoseAnswer {
            path: "/ops".into(),
        });
    let batch_id = shop
        .confirm_payment(&record)
        .await
        .unwrap_err()
        .kept_batch()
        .expect("the original batch is still in this store");
    let receipts = shop.app().queued_messages("paykit").await.unwrap();
    let receipt = receipts
        .iter()
        .find(|r| r.kept_batch == Some(batch_id))
        .expect("receipt kept with the write");
    assert_eq!(receipt.kind, paykit_lib::Kind::PaymentReceipt.as_str());
    assert_eq!(receipt.to, w.alice_id());
    assert_eq!(receipt.origin, DeliveryOrigin::Original);
    let msg_id = receipt.msg_id.clone();
    drop(shop);
    let mut shop = w
        .load_on_clock(&w.bob, original, app_id, Arc::clone(&w.clock))
        .await;
    shop.receive(None).await.unwrap();
    shop.flush().await.unwrap();
    assert!(matches!(
        shop.app().kept_batch(batch_id).await.unwrap(),
        Some(KeptBatchStatus::Applied { .. })
    ));
    assert!(matches!(
        shop.app().delivery(&msg_id).await.unwrap(),
        Some(Delivery::Accepted { .. })
    ));
    wallet.receive(None).await.unwrap();
    let received = wallet.request(&request).await.unwrap().receipt.unwrap();
    assert_eq!(received.msg_id, msg_id);
    assert_eq!(received.attempt_id, attempt_id);
    let count = w.alice.dispatch().entries_from(&w.bob_id());
    assert_eq!(shop.confirm_payment(&record).await.unwrap(), Some(msg_id));
    shop.flush().await.unwrap();
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), count);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_restore_fresh_store_keeps_an_issued_receipt_without_assuming_delivery() {
    // The signed receipt proves credit. After the original batch loses its answer, a
    // fresh installation cannot tell whether another copy finished the delivery.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    shop.receive(None).await.unwrap();
    let record = shop.payee_activity().await.unwrap()[0].record;
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::LoseAnswer {
            path: "/ops".into(),
        });
    let kept = shop
        .confirm_payment_with(&record, paykit_sdk::ReceiptDetails::new())
        .await
        .unwrap_err()
        .kept_batch()
        .unwrap();
    let original = shop
        .app()
        .queued_messages("paykit")
        .await
        .unwrap()
        .into_iter()
        .find(|message| message.kept_batch == Some(kept))
        .unwrap();
    assert_eq!(original.kind, paykit_lib::Kind::PaymentReceipt.as_str());
    assert_eq!(original.to, w.alice_id());
    let kept_receipts = shop.app().protocol_scan("paykit", b"ri/").await.unwrap();
    assert_eq!(kept_receipts.len(), 1);
    assert!(std::str::from_utf8(&kept_receipts[0].0)
        .unwrap()
        .ends_with(&original.msg_id));
    assert!(matches!(
        shop.app().kept_batch(kept).await.unwrap(),
        Some(pubky_dispatch_client::app::KeptBatchStatus::Kept { .. })
    ));
    wallet.receive(None).await.unwrap();
    assert!(wallet.request(&request).await.unwrap().receipt.is_none());
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let mut shop = restored_unreceived(&w, &w.bob, &backup).await;
    shop.receive(None).await.unwrap();
    let notices = shop.notices().await.unwrap();
    let uncertain: Vec<_> = notices
        .iter()
        .filter(|notice| {
            notice.kind == paykit_sdk::NoticeKind::PossiblyDelivered
                && notice.msg_id.as_deref() == Some(original.msg_id.as_str())
        })
        .collect();
    let [notice] = uncertain.as_slice() else {
        panic!("expected one notice about the original receipt: {notices:?}");
    };
    assert_eq!(notice.counterparty, Some(w.alice_id()));
    assert_eq!(notice.message_hash, Some(original.hash));
    shop.acknowledge_notice(&notice.id).await.unwrap();
    assert!(shop
        .app()
        .protocol_get("paykit", b"ro")
        .await
        .unwrap()
        .is_none());
    wallet.receive(None).await.unwrap();
    assert!(wallet.request(&request).await.unwrap().receipt.is_none());
    assert_eq!(
        shop.confirm_payment(&record).await.unwrap(),
        Some(original.msg_id.clone())
    );
    assert!(shop
        .app()
        .delivery(&original.msg_id)
        .await
        .unwrap()
        .is_none());
    shop.receive(None).await.unwrap();
    shop.flush().await.unwrap();
    wallet.receive(None).await.unwrap();
    assert!(wallet.request(&request).await.unwrap().receipt.is_none());
    assert!(shop
        .notices()
        .await
        .unwrap()
        .iter()
        .all(|n| { n.msg_id.as_deref() != Some(original.msg_id.as_str()) }));
    assert!(shop
        .app()
        .delivery(&original.msg_id)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn test_restore_in_place_tells_of_a_receipt_whose_answer_was_lost() {
    // The shop credits a payment after its backup, and the answer to the batch with the
    // receipt is lost. The backup restored in place knows of no receipt, and the kept batch
    // goes with the installation: the host is told once that the receipt may have been
    // delivered, as where the backup holds the batch, and nothing sends it by itself
    // (Paykit spec 7.2).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let storage = store();
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            AppScopes::new().request().build().unwrap(),
            PaykitConfig::default(),
            Arc::clone(&storage),
        )
        .await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    shop.receive(None).await.unwrap();
    let record = shop.payee_activity().await.unwrap()[0].record;
    let backup = shop.backup().await.unwrap();
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::LoseAnswer {
            path: "/ops".into(),
        });
    let kept = shop
        .confirm_payment(&record)
        .await
        .unwrap_err()
        .kept_batch()
        .unwrap();
    let queued = shop.app().queued_messages("paykit").await.unwrap();
    let receipt = queued.iter().find(|m| m.kept_batch == Some(kept)).unwrap();
    drop(shop);
    let mut shop = Paykit::restore(
        w.env(&w.bob, storage),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
        shop.flush().await.unwrap();
    }
    let notices = shop.notices().await.unwrap();
    let told: Vec<_> = notices
        .iter()
        .filter(|notice| notice.msg_id.as_deref() == Some(receipt.msg_id.as_str()))
        .collect();
    let [notice] = told.as_slice() else {
        panic!("expected one notice about the receipt: {notices:?}");
    };
    assert_eq!(notice.kind, paykit_sdk::NoticeKind::PossiblyDelivered);
    assert_eq!(notice.message_hash, Some(receipt.hash));
    wallet.receive(None).await.unwrap();
    assert!(wallet.request(&request).await.unwrap().receipt.is_none());
}

#[tokio::test]
async fn test_an_unanswered_receipt_keeps_its_batch_id_when_saving_the_application_fails() {
    use pubky_dispatch_client::store::{Fault, FaultStore};

    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let store = Arc::new(FaultStore::new(store(), Fault::None));
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            AppScopes::new().request().build().unwrap(),
            PaykitConfig::default(),
            store.clone(),
        )
        .await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    buyer.receive(None).await.unwrap();
    buyer
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    shop.receive(None).await.unwrap();
    let record = shop.payee_activity().await.unwrap()[0].record;
    // The native first keep fits. The write preserving its signed application does not.
    store.refuse_puts_as_too_large_over(Some(b"p/paykit/ri/"), 16);
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::LoseAnswer {
            path: "/ops".into(),
        });
    let err = shop
        .confirm_payment_with(&record, paykit_sdk::ReceiptDetails::new())
        .await
        .unwrap_err();
    let batch = err
        .kept_batch()
        .expect("the unanswered submission names its original kept batch");
    let pending = shop.app().protocol_scan("paykit", b"ri/").await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].1, batch);
    let app_id = shop.app_id();
    drop(shop);
    store.refuse_puts_as_too_large_over(None, 0);
    let shop = Box::pin(Paykit::load(
        w.env(&w.bob, store),
        PaykitConfig::default(),
        app_id,
        w.rail.clone(),
        w.timer(),
    ))
    .await
    .unwrap();
    let queued = shop.app().queued_messages("paykit").await.unwrap();
    let receipt = queued.iter().find(|m| m.kept_batch == Some(batch)).unwrap();
    assert_eq!(receipt.kind, paykit_lib::Kind::PaymentReceipt.as_str());
    assert_eq!(receipt.to, w.alice_id());
    assert!(pending[0].0.ends_with(receipt.msg_id.as_bytes()));
    assert!(buyer.request(&request).await.unwrap().receipt.is_none());
    buyer.receive(None).await.unwrap();
    assert!(buyer.request(&request).await.unwrap().receipt.is_none());
}

#[tokio::test]
async fn test_restore_shared_receipt_alone_does_not_create_a_delivery() {
    // The shared receipt survives restore. Its presence alone cannot establish an original delivery.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    shop.receive(None).await.unwrap();
    let record = shop.payee_activity().await.unwrap()[0].record;
    let backup = shop.backup().await.unwrap();
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::LoseAnswer {
            path: "/ops".into(),
        });
    let _ = shop
        .confirm_payment_with(&record, paykit_sdk::ReceiptDetails::new())
        .await;
    wallet.receive(None).await.unwrap();
    assert!(wallet.request(&request).await.unwrap().receipt.is_none());
    drop(shop);
    let mut shop = restored_unreceived(&w, &w.bob, &backup).await;
    shop.receive(None).await.unwrap();
    assert!(shop
        .app()
        .protocol_get("paykit", b"ro")
        .await
        .unwrap()
        .is_none());
    wallet.receive(None).await.unwrap();
    assert!(wallet.request(&request).await.unwrap().receipt.is_none());
    let issued = shop.confirm_payment(&record).await.unwrap().unwrap();
    assert!(shop
        .notices()
        .await
        .unwrap()
        .iter()
        .all(|notice| { notice.msg_id.as_deref() != Some(issued.as_str()) }));
    let before = w.alice.dispatch().entries_from(&w.bob_id());
    shop.receive(None).await.unwrap();
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), before);
}

/// Bob's shop sends alice a request, and her wallet rejects it: the rejection's batch is
/// applied and its answer lost, so the rejection is in the wallet's record and in no outbox,
/// and the wallet is backed up then. Returns the request and the backup.
async fn wallet_backed_up_with_its_rejection_unqueued(
    w: &World,
    mut wallet: Paykit,
    shop: &mut Paykit,
) -> (paykit_sdk::RequestRef, PaykitBackup) {
    let mut unexpiring = draft("1", w.clock.now_ms());
    unexpiring.proposal_expires_at_ms = None;
    let request = request_from(shop, w.alice_id(), unexpiring).await;
    wallet.receive(None).await.unwrap();
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::LoseAnswer {
            path: "/ops".into(),
        });
    let _ = wallet.reject_request(&request, None).await;
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        paykit_sdk::PayeeStatus::Requested
    );
    (request, wallet.backup().await.unwrap())
}

#[tokio::test]
async fn test_restore_rejection_stays_uncertain_after_unblocking() {
    // The host can reconcile the original rejection once its record reads. Changing the block cannot authorize delivery.
    let w = World::new();
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let (_, backup) = wallet_backed_up_with_its_rejection_unqueued(&w, wallet, &mut shop).await;
    let mut wallet = restored_unreceived(&w, &w.alice, &backup).await;
    wallet.block(&w.bob_id()).await.unwrap();
    let before = w.bob.dispatch().entries_from(&w.alice_id());
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before);
    assert!(wallet
        .app()
        .protocol_get("paykit", b"ro")
        .await
        .unwrap()
        .is_none());
    wallet.unblock(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert!(crate::common::asked(&wallet, &w.bob_id()).await.is_empty());
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before);
    assert!(wallet
        .app()
        .protocol_get("paykit", b"ro")
        .await
        .unwrap()
        .is_none());
    wallet.receive(None).await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before);
    assert!(wallet
        .notices()
        .await
        .unwrap()
        .iter()
        .any(|notice| notice.kind == paykit_sdk::NoticeKind::PossiblyDelivered));
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        paykit_sdk::PayeeStatus::Requested
    );
}

#[tokio::test]
async fn test_restore_reading_the_deny_list_does_not_release_a_rejection() {
    // The host can reconcile the original rejection once its record reads. Changing the block cannot authorize delivery.
    let w = World::new();
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let (_, backup) = wallet_backed_up_with_its_rejection_unqueued(&w, wallet, &mut shop).await;
    let mut wallet = restored_unreceived(&w, &w.alice, &backup).await;
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/allow".into(),
            code: pubky_dispatch_core::http::ErrorCode::Unavailable,
            current: serde_json::Value::Null,
        });
    let before = w.bob.dispatch().entries_from(&w.alice_id());
    wallet.receive(None).await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before);
    assert!(wallet
        .app()
        .protocol_get("paykit", b"ro")
        .await
        .unwrap()
        .is_none());
    wallet.receive(None).await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before);
    assert!(wallet
        .app()
        .protocol_get("paykit", b"ro")
        .await
        .unwrap()
        .is_none());
    wallet.receive(None).await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before);
    assert!(wallet
        .notices()
        .await
        .unwrap()
        .iter()
        .any(|notice| notice.kind == paykit_sdk::NoticeKind::PossiblyDelivered));
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        paykit_sdk::PayeeStatus::Requested
    );
}

#[tokio::test]
async fn test_restore_opening_the_record_reports_an_uncertain_rejection() {
    // The host can reconcile the original rejection once its record reads. Changing the block cannot authorize delivery.
    let w = World::new();
    let wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let wallet_app = wallet.app_id();
    let cert = wallet.app().cert().clone();
    let (request, backup) =
        wallet_backed_up_with_its_rejection_unqueued(&w, wallet, &mut shop).await;
    phone.receive(None).await.unwrap();
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    crate::unrequested::store_bundle(&w, phone.app_id(), &phone.app().cert().clone());
    phone.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    let value = crate::outcome_record::record_value(&mut phone, &request)
        .await
        .unwrap();
    assert!(!value["response"].is_null(), "{value}");
    crate::outcome_record::phone_writes(
        &mut phone,
        &request,
        Some(&serde_json::to_vec(&value).unwrap()),
    )
    .await;
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    let newest = w.alice.dispatch().identity_doc().unwrap().data_epoch();
    crate::unrequested::store_bundle_from(&w, wallet_app, &cert, newest);
    let mut wallet = restored_unreceived(&w, &w.alice, &backup).await;
    let before = w.bob.dispatch().entries_from(&w.alice_id());
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    let key = wallet
        .app()
        .record_key(&crate::outcome_record::payer_record(&request))
        .unwrap();
    let held = wallet.app().shared_record(&key).await.unwrap().unwrap();
    assert!(
        matches!(
            held.content,
            pubky_dispatch_client::app::RecordContent::Unreadable(
                pubky_dispatch_client::app::Unopened::KeyNotHeld { .. }
            )
        ),
        "{:?}",
        held.content
    );
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before);
    assert!(wallet
        .app()
        .protocol_get("paykit", b"ro")
        .await
        .unwrap()
        .is_some());
    crate::unrequested::store_bundle(&w, wallet_app, &cert);
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), before);
    assert!(wallet
        .app()
        .protocol_get("paykit", b"ro")
        .await
        .unwrap()
        .is_none());
    assert!(wallet
        .notices()
        .await
        .unwrap()
        .iter()
        .any(|notice| notice.kind == paykit_sdk::NoticeKind::PossiblyDelivered));
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        paykit_sdk::PayeeStatus::Requested
    );
}

#[tokio::test]
async fn test_restore_own_unblock_mark_without_its_batch_refused() {
    // An unblock is marked only with the batch the client keeps it in: a backup holding one
    // without is no run's state, and is refused, writing nothing.
    let w = World::new();
    let (good, app_id) = backup_with_a_payment(&w).await;
    let mut layer = layer_of(&good);
    layer.push((
        format!("bk/{}", pubky_dispatch_core::enc::b64(&w.bob_id())).into_bytes(),
        serde_json::json!({ "v": 11, "d": { "blocked": false, "batch": null } }),
    ));
    layer.sort_by(|a, b| a.0.cmp(&b.0));
    refused_writing_nothing(
        &w,
        with_layer(&good, layer),
        app_id,
        "an unblock without its batch",
    )
    .await;
}

#[tokio::test]
async fn test_local_state_restore_still_discards_unread_transient_values() {
    let w = World::new();
    let (good, _) = backup_with_a_payment(&w).await;
    let mut layer = layer_of(&good);
    layer.retain(|(key, _)| key != b"lr");
    layer.push((
        b"lr".to_vec(),
        serde_json::json!({ "extra": {"not_read": true} }),
    ));
    layer.sort_by(|a, b| a.0.cmp(&b.0));
    let bytes = serde_json::to_vec(&with_layer(&good, layer)).unwrap();
    let backup = PaykitBackup::from_bytes(&bytes).unwrap();
    let wallet = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert!(wallet
        .app()
        .protocol_get("paykit", b"lr")
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"j/")
            .await
            .unwrap()
            .len(),
        1
    );
}

/// Bob's shop sends alice a request and cancels it, and is backed up then; after the backup
/// another own app of bob's, the seller wallet, writes the shop's request record as a value no reader
/// reads. Returns the request, the cancellation's `msg_id`, the record's value before, the
/// seller wallet, and the backup.
async fn cancellation_over_a_record_left_unreadable(
    w: &World,
    shop: &mut Paykit,
) -> (
    paykit_sdk::RequestRef,
    String,
    Vec<u8>,
    Paykit,
    PaykitBackup,
) {
    let mut seller_wallet = w
        .join(
            &w.bob,
            "seller-wallet",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    let mut wallet = w.wallet("wallet").await;
    let request = request_from(shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let record = shop
        .payee_activity()
        .await
        .unwrap()
        .into_iter()
        .find(|sale| sale.request_hash == Some(request.request_hash))
        .unwrap()
        .record;
    let cancellation = shop.cancel_sent_request(&record, None).await.unwrap();
    wallet.receive(None).await.unwrap();
    let backup = shop.backup().await.unwrap();
    seller_wallet.receive(None).await.unwrap();
    let target = crate::periods::payee_request_at(&request);
    let held = seller_wallet
        .app_mut()
        .read_record(&target)
        .await
        .unwrap()
        .unwrap();
    let good = held.content.value().unwrap().to_vec();
    let unreadable = serde_json::to_vec(&serde_json::json!({ "v": 99 })).unwrap();
    crate::periods::writes_value(&mut seller_wallet, &target, &unreadable).await;
    (request, cancellation, good, seller_wallet, backup)
}

#[tokio::test]
async fn test_restore_own_cancellation_in_a_record_left_unreadable_waits_until_it_reads() {
    // Open records identify possibly delivered messages. A counterparty block does not extend the record scan.
    let w = World::new();
    let mut shop = w.shop().await;
    let (request, cancellation, good, mut seller_wallet, backup) =
        cancellation_over_a_record_left_unreadable(&w, &mut shop).await;
    drop(shop);
    let mut shop = restored_unreceived(&w, &w.bob, &backup).await;
    let before = w.alice.dispatch().entries_from(&w.bob_id());
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    assert!(shop
        .app()
        .protocol_get("paykit", b"ro")
        .await
        .unwrap()
        .is_some());
    assert!(!crate::periods::queued(&shop, &cancellation).await);
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), before);
    crate::periods::writes_value(
        &mut seller_wallet,
        &crate::periods::payee_request_at(&request),
        &good,
    )
    .await;
    shop.receive(None).await.unwrap();
    assert!(crate::common::possibly_delivered(&shop, &cancellation).await);
    assert!(shop
        .app()
        .protocol_get("paykit", b"ro")
        .await
        .unwrap()
        .is_none());
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), before);
    shop.receive(None).await.unwrap();
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), before);
}

#[tokio::test]
async fn test_restore_own_cancellation_in_a_record_unreadable_for_31_days_never_sent() {
    // The record stays a value no reader reads: 30 days after the restore no message in it
    // could still go, so the re-send is owed no more, with nothing sent and nothing told
    // (Paykit spec 7.2, "What a restore loses").
    let w = World::new();
    let mut shop = w.shop().await;
    let (_, cancellation, _, _seller_wallet, backup) =
        cancellation_over_a_record_left_unreadable(&w, &mut shop).await;
    drop(shop);
    let mut shop = restored_unreceived(&w, &w.bob, &backup).await;
    let before = w.alice.dispatch().entries_from(&w.bob_id());
    shop.receive(None).await.unwrap();
    assert!(shop
        .app()
        .protocol_get("paykit", b"ro")
        .await
        .unwrap()
        .is_some());
    w.clock
        .advance_ms(31 * pubky_dispatch_core::records::DAY_MS);
    shop.receive(None).await.unwrap();
    assert!(shop
        .app()
        .protocol_get("paykit", b"ro")
        .await
        .unwrap()
        .is_none());
    assert!(!crate::periods::queued(&shop, &cancellation).await);
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), before);
    assert!(shop.notices().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_restore_own_unread_record_and_a_blocked_counterparty_both_wait() {
    // Open records identify possibly delivered messages. A counterparty block does not extend the record scan.
    let w = World::new();
    let mut shop = w
        .join(
            &w.bob,
            "shop",
            AppScopes::new()
                .request()
                .manage_contacts()
                .build()
                .unwrap(),
        )
        .await;
    let mut carols = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    carols.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut unexpiring = draft("1", w.clock.now_ms());
    unexpiring.proposal_expires_at_ms = None;
    let to_carol = shop.send_request(w.carol_id(), unexpiring).await.unwrap();
    carols.receive(None).await.unwrap();
    let (request, cancellation, good, mut seller_wallet, backup) =
        cancellation_over_a_record_left_unreadable(&w, &mut shop).await;
    drop(shop);
    let mut shop = restored_unreceived(&w, &w.bob, &backup).await;
    shop.block(&w.carol_id()).await.unwrap();
    let alices = w.alice.dispatch().entries_from(&w.bob_id());
    let carol_before = w.carol.dispatch().entries_from(&w.bob_id());
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    assert!(shop
        .app()
        .protocol_get("paykit", b"ro")
        .await
        .unwrap()
        .is_some());
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), alices);
    assert_eq!(w.carol.dispatch().entries_from(&w.bob_id()), carol_before);
    crate::periods::writes_value(
        &mut seller_wallet,
        &crate::periods::payee_request_at(&request),
        &good,
    )
    .await;
    shop.receive(None).await.unwrap();
    assert!(crate::common::possibly_delivered(&shop, &cancellation).await);
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), alices);
    assert!(!crate::periods::queued(&shop, &to_carol.msg_id).await);
    assert_eq!(w.carol.dispatch().entries_from(&w.bob_id()), carol_before);
    assert!(shop
        .app()
        .protocol_get("paykit", b"ro")
        .await
        .unwrap()
        .is_none());
    shop.unblock(&w.carol_id()).await.unwrap();
    shop.receive(None).await.unwrap();
    assert!(crate::common::possibly_delivered(&shop, &to_carol.msg_id).await);
    // The restore's block mark of carol asks too, once, when its read shows her unblocked.
    let asks = crate::common::asked(&shop, &w.carol_id()).await.len();
    assert_eq!(
        w.carol.dispatch().entries_from(&w.bob_id()),
        carol_before + asks
    );
    assert!(shop
        .app()
        .protocol_get("paykit", b"ro")
        .await
        .unwrap()
        .is_none());
    shop.receive(None).await.unwrap();
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), alices);
    assert_eq!(
        w.carol.dispatch().entries_from(&w.bob_id()),
        carol_before + asks
    );
}

#[tokio::test]
async fn test_restore_own_record_found_unreadable_25_days_after_the_restore_waited_for_5_more() {
    // Open records identify possibly delivered messages. A counterparty block does not extend the record scan.
    let w = World::new();
    let mut shop = w
        .join(
            &w.bob,
            "shop",
            AppScopes::new()
                .request()
                .manage_contacts()
                .build()
                .unwrap(),
        )
        .await;
    let mut seller_wallet = w
        .join(
            &w.bob,
            "seller-wallet",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    let mut carols = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    carols.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut unexpiring = draft("1", w.clock.now_ms());
    unexpiring.proposal_expires_at_ms = None;
    let to_carol = shop.send_request(w.carol_id(), unexpiring).await.unwrap();
    carols.receive(None).await.unwrap();
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let mut shop = restored_unreceived(&w, &w.bob, &backup).await;
    shop.block(&w.carol_id()).await.unwrap();
    shop.receive(None).await.unwrap();
    assert!(shop
        .app()
        .protocol_get("paykit", b"ro")
        .await
        .unwrap()
        .is_none());
    let before = w.carol.dispatch().entries_from(&w.bob_id());
    w.clock
        .advance_ms(25 * pubky_dispatch_core::records::DAY_MS);
    seller_wallet.receive(None).await.unwrap();
    let nowhere = paykit_sdk::RequestRef {
        payee: w.bob_id(),
        request_hash: [7; 32],
    };
    let unreadable = serde_json::to_vec(&serde_json::json!({ "v": 99 })).unwrap();
    crate::periods::writes_value(
        &mut seller_wallet,
        &crate::periods::payee_request_at(&nowhere),
        &unreadable,
    )
    .await;
    shop.unblock(&w.carol_id()).await.unwrap();
    shop.receive(None).await.unwrap();
    assert!(crate::common::possibly_delivered(&shop, &to_carol.msg_id).await);
    // The restore's block mark of carol asks too, once, when its read shows her unblocked.
    let asks = crate::common::asked(&shop, &w.carol_id()).await.len();
    assert_eq!(w.carol.dispatch().entries_from(&w.bob_id()), before + asks);
    assert!(shop
        .app()
        .protocol_get("paykit", b"ro")
        .await
        .unwrap()
        .is_none());
    w.clock.advance_ms(4 * pubky_dispatch_core::records::DAY_MS);
    shop.receive(None).await.unwrap();
    assert!(shop
        .app()
        .protocol_get("paykit", b"ro")
        .await
        .unwrap()
        .is_none());
    w.clock.advance_ms(2 * pubky_dispatch_core::records::DAY_MS);
    shop.receive(None).await.unwrap();
    assert!(shop
        .app()
        .protocol_get("paykit", b"ro")
        .await
        .unwrap()
        .is_none());
    // The block mark asks again at most once a day while it lives.
    let asks = crate::common::asked(&shop, &w.carol_id()).await.len();
    assert_eq!(w.carol.dispatch().entries_from(&w.bob_id()), before + asks);
}

/// `good` with its keys at `prefix` replaced by `count` others, the `i`th as `entry(i)` builds
/// it: its key, and its value as Paykit keeps it.
fn with_family(
    good: &serde_json::Value,
    prefix: &str,
    count: usize,
    entry: &dyn Fn(u8) -> (String, serde_json::Value),
) -> serde_json::Value {
    let mut state: Vec<(Vec<u8>, serde_json::Value)> = layer_of(good)
        .into_iter()
        .filter(|(key, _)| !key.starts_with(prefix.as_bytes()))
        .collect();
    for i in 0..count {
        let (key, value) = entry(u8::try_from(i).unwrap());
        state.push((key.into_bytes(), kept(value)));
    }
    with_layer(good, state)
}

/// A backup whose family at `prefix` holds one key past `bound` is refused, nothing written;
/// one holding `bound` is restored whole.
async fn family_bounded_at_restore(
    prefix: &str,
    bound: usize,
    entry: &dyn Fn(u8) -> (String, serde_json::Value),
) {
    let w = World::new();
    let (good, app_id) = backup_with_a_payment(&w).await;
    let over = with_family(&good, prefix, bound + 1, entry);
    refused_writing_nothing(&w, over, app_id, prefix).await;
    let at = with_family(&good, prefix, bound, entry);
    let backup = PaykitBackup::from_bytes(&serde_json::to_vec(&at).unwrap()).unwrap();
    let restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let held = restored
        .app()
        .protocol_scan("paykit", prefix.as_bytes())
        .await
        .unwrap();
    assert_eq!(held.len(), bound, "{prefix}");
}

/// A mark of dropped messages from the sender `[i; 32]`, at its family's key `prefix`.
fn drop_mark(prefix: &str, i: u8, due: bool) -> (String, serde_json::Value) {
    let sender = pubky_dispatch_core::enc::b64(&[i; 32]);
    (
        format!("{prefix}{sender}"),
        serde_json::json!({
            "sender": sender,
            "earliest_ms": 5, "latest_ms": 6, "due": due,
            "asked_at_ms": null, "queued": null,
        }),
    )
}

#[tokio::test]
async fn test_restore_layer_lost_owed_past_its_bound_refused_writing_nothing() {
    // The runtime holds the next entry rather than keep a 65th notice owed: a backup with
    // more is no run's.
    let entry = |i: u8| {
        let sender = pubky_dispatch_core::enc::b64(&[i; 32]);
        let msg_id = format!("{i:08x}-0000-4000-8000-000000000000");
        (
            format!("bl/{sender}/{msg_id}"),
            serde_json::json!({
                "sender": sender,
                "earliest_ms": 5, "latest_ms": 6, "raised_ms": 9,
                "msg_id": msg_id, "hash": pubky_dispatch_core::enc::b64(&[3; 32]),
            }),
        )
    };
    // The SDK's `MAX_LOST_OWED`.
    family_bounded_at_restore("bl/", 64, &entry).await;
}

#[tokio::test]
async fn test_restore_layer_dropped_reply_marks_past_their_bound_refused_writing_nothing() {
    let entry = |i: u8| drop_mark("pd/", i, true);
    family_bounded_at_restore("pd/", paykit_sdk::MAX_DROPPED_MARKS, &entry).await;
}

#[tokio::test]
async fn test_restore_layer_unverified_marks_past_their_bound_refused_writing_nothing() {
    let entry = |i: u8| drop_mark("ud/", i, true);
    family_bounded_at_restore("ud/", paykit_sdk::MAX_DROPPED_MARKS, &entry).await;
}

#[tokio::test]
async fn test_restore_layer_blocked_marks_past_their_bound_refused_writing_nothing() {
    let entry = |i: u8| drop_mark("bd/", i, true);
    family_bounded_at_restore("bd/", paykit_sdk::MAX_DROPPED_MARKS, &entry).await;
}

#[tokio::test]
async fn test_restore_layer_key_wait_marks_past_their_bound_refused_writing_nothing() {
    let entry = |i: u8| {
        let (key, mut value) = drop_mark("kw/", i, false);
        value["epochs"] = serde_json::json!([1]);
        (key, value)
    };
    family_bounded_at_restore("kw/", paykit_sdk::MAX_DROPPED_MARKS, &entry).await;
}

#[tokio::test]
async fn test_restore_rebuilds_a_priced_outcome_without_authorizing_another_handoff() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(
        &mut shop,
        w.alice_id(),
        crate::conversion::priced(
            w.clock.now_ms(),
            &[("btc-lightning-bolt11", "lnbc1invoice")],
            &[("btc", "0.0000123456")],
        ),
    )
    .await;
    wallet.receive(None).await.unwrap();
    let price = crate::conversion::priced_of(
        &wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap_err(),
    );
    let (attempt_id, backup) = paid_after_the_backup(
        &w,
        &mut wallet,
        &request,
        PayOptions::default().with_rate_authorized(price),
    )
    .await;
    drop(wallet);
    let mut app = restored(&w, &backup).await;
    let report = app.reconcile().await.unwrap();
    assert!(
        matches!(report.resolved.as_slice(), [PayOutcome::Paid { .. }]),
        "{report:?}"
    );
    assert_eq!(
        app.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Finished
    );
    assert_eq!(app.payments().await.unwrap()[0].paid, None);
    app.resume_payments().await.unwrap();
    assert_eq!(w.rail.executions(&attempt_id), 1);
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert!(shop
        .verify_payment(&sales[0].record)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn test_restore_attempt_whose_batch_never_reached_the_claim_is_judged_by_the_history() {
    // The backup holds a payment journaled before its attempt's batch reached the Dispatch,
    // and the restore finds no claim for it at the same service: the restored journal can't
    // tell whether a batch applied, so the claim's silence proves nothing (Paykit spec 8.4).
    // A history authoritative across a restore that shows nothing means it never started:
    // the entry finishes so, and the request may be paid. Under one that doesn't survive a
    // restore, the payment stays open as potentially paid, in the doubt (Paykit spec 7.2).
    for authoritative in [true, false] {
        let w = World::new();
        if !authoritative {
            w.rail.set_declaration(
                paykit_sdk::RailDeclaration::new(
                    paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
                    paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
                )
                .with_history(true),
            );
        }
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                path: "/ops".into(),
                after: 0,
            });
        let kept = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap_err();
        assert!(kept.kept_batch().is_some(), "{kept:?}");
        let attempt_id = wallet.payments().await.unwrap()[0].attempt_id;
        let backup = wallet.backup().await.unwrap();
        drop(wallet);
        let mut app = restored(&w, &backup).await;
        app.reconcile().await.unwrap();
        app.finish_restore().await.unwrap();
        let entry = app
            .payments()
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.attempt_id == attempt_id)
            .unwrap();
        let options = crate::common::over_hold(&app, &request).await;
        let again = app.pay_request(&request, options).await.outcome;
        if authoritative {
            assert_eq!(entry.stage, paykit_sdk::Stage::Finished);
            assert!(matches!(again, Ok(PayOutcome::Paid { .. })), "{again:?}");
        } else {
            assert_ne!(entry.stage, paykit_sdk::Stage::Finished);
            assert_eq!(
                crate::provider_loss::doubt_of(&again).restored,
                vec![attempt_id],
                "{again:?}"
            );
        }
        assert!(w.rail.executions(&attempt_id) == 0, "{authoritative}");
    }
}

#[tokio::test]
async fn test_restore_attempt_no_claim_shows_resolved_paid_by_the_user_is_never_paid_again() {
    // A payment journaled before its attempt's batch reached the Dispatch, restored at the same
    // service with no claim, the method's history not surviving a restore: the user resolves
    // it as paid. With no claim to settle, the journal keeps the user's word, and the request
    // is refused as already paid, by hand and automatically (Paykit spec 7.2, 8.4).
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/ops".into(),
            after: 0,
        });
    let _ = wallet.pay_request(&request, PayOptions::default()).await;
    let payment = wallet.payments().await.unwrap().remove(0);
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut app = restored(&w, &backup).await;
    app.reconcile().await.unwrap();
    app.finish_restore().await.unwrap();
    app.resolve_attempt(
        &payment.obligation,
        payment.attempt_id,
        paykit_sdk::Resolution::Done,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    let options = crate::common::over_hold(&app, &request).await;
    let by_hand = app.pay_request(&request, options.clone()).await.outcome;
    assert_eq!(
        by_hand
            .as_ref()
            .err()
            .and_then(paykit_sdk::PaykitError::refusal),
        Some(&Refusal::AlreadyPaid),
        "{by_hand:?}"
    );
    let automatic = app
        .pay_request_automatically(&request, options)
        .await
        .outcome;
    assert_eq!(
        automatic
            .as_ref()
            .err()
            .and_then(paykit_sdk::PaykitError::refusal),
        Some(&Refusal::AlreadyPaid),
        "{automatic:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

/// A wallet whose payment of `request` was journaled before its attempt's batch reached the
/// Dispatch, backed up, lost, and restored at the same service with no claim showing it; the
/// method's history doesn't survive a restore. `phone`, another own app, runs `meanwhile`
/// before the restore. Returns the restored wallet and the payment.
async fn restored_unrecorded(
    w: &World,
    draft: paykit_sdk::RequestDraft,
    meanwhile: impl AsyncFnOnce(&mut Paykit, &paykit_sdk::RequestRef),
) -> (Paykit, paykit_sdk::RequestRef, paykit_sdk::PaymentView) {
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/ops".into(),
            after: 0,
        });
    let _ = wallet.pay_request(&request, PayOptions::default()).await;
    let payment = wallet.payments().await.unwrap().remove(0);
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    meanwhile(&mut phone, &request).await;
    let mut app = restored(w, &backup).await;
    app.reconcile().await.unwrap();
    app.finish_restore().await.unwrap();
    (app, request, payment)
}

#[tokio::test]
async fn test_restore_user_paid_without_a_deadline_stays_refused_past_the_claim_age() {
    // The request names no deadline, and the user resolves the restored payment no claim
    // shows as paid. Past the 400 days after which a journal entry without a deadline is
    // dropped, the entry is kept: it is all that stops a second payment, which is refused
    // as already paid, by hand and automatically (Paykit spec 7.2, 8.4).
    let w = World::new();
    let mut open_ended = draft("1", w.clock.now_ms());
    open_ended.proposal_expires_at_ms = None;
    let (mut app, request, payment) = restored_unrecorded(&w, open_ended, async |_, _| {}).await;
    app.resolve_attempt(
        &payment.obligation,
        payment.attempt_id,
        paykit_sdk::Resolution::Done,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    // Past the 400 days, the wallet's certificate renewed on the way, as a live app's is.
    let day = 24 * crate::common::HOUR_MS;
    w.clock.advance_ms(300 * day);
    let earlier = app.app().cert().clone();
    let renewed = crate::certificate::renew(
        &w,
        app.app_id(),
        &AppScopes::new().pay().build().unwrap(),
        0,
    );
    crate::certificate::list(&w, app.app_id(), &earlier, &renewed);
    app.receive(None).await.unwrap();
    w.clock.advance_ms(101 * day);
    app.receive(None).await.unwrap();
    app.resume_payments().await.unwrap();
    assert!(app
        .payments()
        .await
        .unwrap()
        .iter()
        .any(|p| p.attempt_id == payment.attempt_id));
    let options = crate::common::over_hold(&app, &request).await;
    let by_hand = app.pay_request(&request, options.clone()).await.outcome;
    assert_eq!(
        by_hand
            .as_ref()
            .err()
            .and_then(paykit_sdk::PaykitError::refusal),
        Some(&Refusal::AlreadyPaid),
        "{by_hand:?}"
    );
    let automatic = app
        .pay_request_automatically(&request, options)
        .await
        .outcome;
    assert_eq!(
        automatic
            .as_ref()
            .err()
            .and_then(paykit_sdk::PaykitError::refusal),
        Some(&Refusal::AlreadyPaid),
        "{automatic:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_restore_user_failed_beside_another_apps_open_attempt_is_stopped_by_the_claim() {
    // While the wallet is lost, the phone, another own app, pays the request and the method
    // leaves it pending: its attempt is open on the claim, which doesn't show the restored
    // wallet's. The user resolves the wallet's restored payment as not paid; a new payment
    // by the wallet is then stopped at the claim by the phone's open attempt (Paykit spec
    // 7.1, 7.2).
    let w = World::new();
    let (mut app, request, payment) = restored_unrecorded(
        &w,
        draft("1", w.clock.now_ms()),
        async |phone: &mut Paykit, request: &paykit_sdk::RequestRef| {
            phone.receive(None).await.unwrap();
            w.rail.next(Behaviour::Hang);
            let pending = phone
                .pay_request(request, PayOptions::default())
                .await
                .outcome
                .unwrap();
            assert!(matches!(pending, PayOutcome::Pending { .. }), "{pending:?}");
        },
    )
    .await;
    app.resolve_attempt(
        &payment.obligation,
        payment.attempt_id,
        paykit_sdk::Resolution::Failed,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    let options = crate::common::over_hold(&app, &request).await;
    let again = app.pay_request(&request, options).await.outcome;
    assert_eq!(
        again
            .as_ref()
            .err()
            .and_then(paykit_sdk::PaykitError::refusal),
        Some(&Refusal::BeingHandledByOtherWallet),
        "{again:?}"
    );
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_restore_user_paid_kept_across_another_backup_and_restore() {
    // The user's `done` on a restored payment no claim shows is kept in the journal, and a
    // backup taken after it carries it: restored again, the request is still listed as paid,
    // and refused as already paid (Paykit spec 7.2, 8.4).
    let w = World::new();
    let (mut app, request, payment) =
        restored_unrecorded(&w, draft("1", w.clock.now_ms()), async |_, _| {}).await;
    app.resolve_attempt(
        &payment.obligation,
        payment.attempt_id,
        paykit_sdk::Resolution::Done,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    let backup = app.backup().await.unwrap();
    drop(app);
    let mut again = restored(&w, &backup).await;
    again.reconcile().await.unwrap();
    again.finish_restore().await.unwrap();
    let listed = again.request(&request).await.unwrap().status;
    assert_eq!(listed, RequestStatus::Paid);
    let options = crate::common::over_hold(&again, &request).await;
    let refused = again.pay_request(&request, options).await.outcome;
    assert_eq!(
        refused
            .as_ref()
            .err()
            .and_then(paykit_sdk::PaykitError::refusal),
        Some(&Refusal::AlreadyPaid),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_restore_in_place_keeps_the_users_done_given_after_the_backup() {
    // The user resolves as paid a restored payment no claim shows, after a backup was taken;
    // that backup is then restored in place over the same installation. Only the
    // installation's journal entry holds the user's `done`: no claim and no word of the
    // method carry it. The restore keeps it, and the request is still refused as already
    // paid, never left as a doubt to pay over (Paykit spec 7.2, 8.4).
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/ops".into(),
            after: 0,
        });
    let _ = wallet.pay_request(&request, PayOptions::default()).await;
    let payment = wallet.payments().await.unwrap().remove(0);
    let lost = wallet.backup().await.unwrap();
    drop(wallet);
    let storage = store();
    let restore = async |backup: &PaykitBackup| {
        let mut app = Paykit::restore(
            w.env(&w.alice, Arc::clone(&storage)),
            PaykitConfig::default(),
            backup,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        )
        .await
        .unwrap();
        app.receive(None).await.unwrap();
        app.reconcile().await.unwrap();
        app.finish_restore().await.unwrap();
        app
    };
    let mut app = restore(&lost).await;
    let before_done = app.backup().await.unwrap();
    app.resolve_attempt(
        &payment.obligation,
        payment.attempt_id,
        paykit_sdk::Resolution::Done,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    drop(app);
    let mut again = restore(&before_done).await;
    let options = crate::common::over_hold(&again, &request).await;
    let refused = again.pay_request(&request, options).await.outcome;
    assert_eq!(
        refused
            .as_ref()
            .err()
            .and_then(paykit_sdk::PaykitError::refusal),
        Some(&Refusal::AlreadyPaid),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_restore_in_place_keeps_the_users_done_the_backup_holds() {
    // The backup holds the user's `done`: a backup newer than an installation that lacks it,
    // and one taken after it over the installation that holds it too. The restore keeps it
    // either way, and the request is refused as already paid (Paykit spec 7.2, 8.4).
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/ops".into(),
            after: 0,
        });
    let _ = wallet.pay_request(&request, PayOptions::default()).await;
    let payment = wallet.payments().await.unwrap().remove(0);
    let lost = wallet.backup().await.unwrap();
    drop(wallet);
    let restore =
        async |backup: &PaykitBackup,
               storage: &Arc<dyn pubky_dispatch_client::store::StateStore>| {
            let mut app = Paykit::restore(
                w.env(&w.alice, Arc::clone(storage)),
                PaykitConfig::default(),
                backup,
                Arc::clone(&w.rail) as Arc<dyn Rail>,
                w.timer(),
            )
            .await
            .unwrap();
            app.receive(None).await.unwrap();
            app.reconcile().await.unwrap();
            app.finish_restore().await.unwrap();
            app
        };
    let refused_as_paid = async |app: &mut Paykit| {
        let options = crate::common::over_hold(app, &request).await;
        let refused = app.pay_request(&request, options).await.outcome;
        assert_eq!(
            refused
                .as_ref()
                .err()
                .and_then(paykit_sdk::PaykitError::refusal),
            Some(&Refusal::AlreadyPaid),
            "{refused:?}"
        );
    };
    let held = store();
    let mut app = restore(&lost, &held).await;
    let before_done = app.backup().await.unwrap();
    app.resolve_attempt(
        &payment.obligation,
        payment.attempt_id,
        paykit_sdk::Resolution::Done,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    let after_done = app.backup().await.unwrap();
    drop(app);
    // Both copies hold it.
    refused_as_paid(&mut restore(&after_done, &held).await).await;
    // Only the newer backup holds it.
    let lacking = store();
    drop(restore(&before_done, &lacking).await);
    refused_as_paid(&mut restore(&after_done, &lacking).await).await;
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_restore_in_place_keeps_a_sent_proof_over_the_users_done() {
    // The backup's entry holds the method's proof and the message that sent it, which the
    // method's word doesn't hold yet; the installation's entry of the same attempt holds
    // only the user's `done`. Restored in place, the payment stays finished with the proof
    // it sent: the user's `done` never displaces a proof, and no second proof is sent
    // (Paykit spec 7.2).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let PayOutcome::Paid {
        attempt_id,
        proof_msg_id: Some(sent),
        ..
    } = paid
    else {
        panic!("paid, its proof sent: {paid:?}");
    };
    let entry_key = format!("j/{}", attempt_id.to_text()).into_bytes();
    let facts_key = format!("jf/{}", attempt_id.to_text()).into_bytes();
    let without_sent = |facts: &mut serde_json::Value| {
        facts["d"].as_object_mut().unwrap().remove("proof_msg_id");
    };
    let taken: serde_json::Value =
        serde_json::from_slice(&wallet.backup().await.unwrap().to_bytes().unwrap()).unwrap();
    drop(wallet);
    let mut layer = layer_of(&taken);
    for (key, value) in &mut layer {
        if *key == entry_key {
            assert_eq!(value["d"]["proof_msg_id"], serde_json::json!(sent));
        }
        if *key == facts_key {
            without_sent(value);
        }
    }
    let backup =
        PaykitBackup::from_bytes(&serde_json::to_vec(&with_layer(&taken, layer)).unwrap()).unwrap();
    let storage = store();
    let restore = async |backup: &PaykitBackup| {
        let mut app = Paykit::restore(
            w.env(&w.alice, Arc::clone(&storage)),
            PaykitConfig::default(),
            backup,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        )
        .await
        .unwrap();
        app.receive(None).await.unwrap();
        app.reconcile().await.unwrap();
        app.finish_restore().await.unwrap();
        app
    };
    // The installation: the same attempt resolved by the user as paid, with no proof and no
    // message that sent one.
    let mut app = restore(&backup).await;
    let read = async |app: &Paykit, key: &[u8]| -> serde_json::Value {
        serde_json::from_slice(
            &app.app()
                .protocol_get("paykit", key)
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap()
    };
    let mut entry = read(&app, &entry_key).await;
    let d = &mut entry["d"];
    d["stage"] = serde_json::json!("finished");
    d["restored"] = serde_json::json!(true);
    d["user_paid"] = serde_json::json!(true);
    d["user_resolved"] = serde_json::json!("done");
    d["rail_proof"] = serde_json::Value::Null;
    d["paid_at_ms"] = serde_json::Value::Null;
    d["proof_msg_id"] = serde_json::Value::Null;
    let mut facts = read(&app, &facts_key).await;
    without_sent(&mut facts);
    app.app_mut()
        .protocol_commit(
            "paykit",
            &[
                pubky_dispatch_client::app::LocalWrite::Put {
                    key: entry_key.clone(),
                    value: serde_json::to_vec(&entry).unwrap(),
                },
                pubky_dispatch_client::app::LocalWrite::Put {
                    key: facts_key.clone(),
                    value: serde_json::to_vec(&facts).unwrap(),
                },
            ],
        )
        .await
        .unwrap();
    drop(app);
    let mut again = restore(&crate::common::taken_again(&backup)).await;
    let outcomes = again.resume_payments().await.unwrap();
    // Reported again at most with the proof it sent, never with another.
    assert!(
        outcomes.iter().all(|o| match o {
            PayOutcome::Paid { proof_msg_id, .. } => proof_msg_id.as_deref() == Some(&*sent),
            _ => true,
        }),
        "{outcomes:?}"
    );
    let payments = again.payments().await.unwrap();
    let payment = payments
        .iter()
        .find(|p| p.attempt_id == attempt_id)
        .unwrap();
    assert_eq!(payment.stage, paykit_sdk::Stage::Finished, "{payments:?}");
    assert!(payment.paid_by_method, "{payments:?}");
    let kept = read(&again, &entry_key).await;
    assert_eq!(kept["d"]["proof_msg_id"], serde_json::json!(sent), "{kept}");
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_restore_rail_paid_backup_keeps_entry_only_send_record() {
    // A crash after the outcome sends the proof but before `learn_sent` records its msg_id in
    // the facts leaves that send record only on the finished entry. Restoring a RailPaid backup
    // over it keeps the send record, so no second proof is signed (Paykit spec 7.2).
    let w = World::new();
    let store_a = store();
    let mut wallet_a = w.wallet_on("wallet", store_a).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet_a.receive(None).await.unwrap();
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/ops".into(),
            after: 1,
        });
    let PayOutcome::PaidOutcomeUnwritten { attempt_id, .. } = wallet_a
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("the payment is paid with its outcome unwritten");
    };
    let rail_paid_entry = entry_of(&wallet_a, &attempt_id).await.unwrap();
    assert_eq!(
        rail_paid_entry["d"]["stage"],
        serde_json::json!("rail_paid")
    );
    assert!(rail_paid_entry["d"]["proof_msg_id"].is_null());
    assert!(entry_of_facts(&wallet_a, &attempt_id).await["d"]["proof_msg_id"].is_null());
    let rail_paid = wallet_a.backup().await.unwrap();
    drop(wallet_a);

    let store_b = store();
    let mut installed = restored_in_place(&w, Arc::clone(&store_b), &rail_paid).await;
    let outcomes = installed.resume_payments().await.unwrap();
    assert_eq!(outcomes.len(), 1, "{outcomes:?}");
    assert!(
        outcomes.iter().all(|outcome| matches!(
            outcome,
            PayOutcome::Paid { attempt_id: paid, proof_msg_id: Some(_), .. } if *paid == attempt_id
        )),
        "{outcomes:?}"
    );
    let entry_key = format!("j/{}", attempt_id.to_text()).into_bytes();
    let facts_key = format!("jf/{}", attempt_id.to_text()).into_bytes();
    let finished = entry_of(&installed, &attempt_id).await.unwrap();
    assert_eq!(finished["d"]["stage"], serde_json::json!("finished"));
    let sent = finished["d"]["proof_msg_id"]
        .as_str()
        .expect("the outcome recorded the proof's send")
        .to_owned();
    let proof_messages = async |app: &Paykit| {
        app.app()
            .sent_to(&w.bob_id(), 0, u64::MAX)
            .await
            .unwrap()
            .iter()
            .filter(|message| message.kind == "paykit.payment_proof")
            .count()
    };
    let messages_before = proof_messages(&installed).await;
    let mut facts = entry_of_facts(&installed, &attempt_id).await;
    facts["d"]["proof_msg_id"] = serde_json::Value::Null;
    installed
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: facts_key,
                value: serde_json::to_vec(&facts).unwrap(),
            }],
        )
        .await
        .unwrap();
    drop(installed);

    let mut restored = Paykit::restore(
        w.env(&w.alice, store_b),
        PaykitConfig::default(),
        &rail_paid,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .expect("the compatible entry-only send record is retained");
    let kept = restored
        .app()
        .protocol_get("paykit", &entry_key)
        .await
        .unwrap()
        .expect("restored journal");
    let kept: serde_json::Value = serde_json::from_slice(&kept).unwrap();
    assert_eq!(kept["d"]["proof_msg_id"], serde_json::json!(sent));
    assert_eq!(kept["d"]["stage"], serde_json::json!("finished"));
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        outcomes.iter().all(|outcome| match outcome {
            PayOutcome::Paid { proof_msg_id, .. } => proof_msg_id.as_deref() == Some(&*sent),
            _ => true,
        }),
        "{outcomes:?}"
    );
    assert_eq!(proof_messages(&restored).await, messages_before);
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_restore_in_place_of_an_older_backup_keeps_the_installations_sent_proof() {
    // The backup holds the payment open. The installation then learned the method's proof
    // and sent it, its entry recording the message that sent it, which the method's word
    // doesn't hold yet, beside the user's `done`. Restored in place, the installation's entry
    // is kept: the method's proof the backup's entry takes from the facts doesn't show the
    // proof sent, and no second proof is signed (Paykit spec 7.2).
    let w = World::new();
    let storage = store();
    let mut wallet = w
        .wallet_with("wallet", Arc::clone(&storage), PaykitConfig::default())
        .await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("the payment is in flight");
    };
    let open = wallet.backup().await.unwrap();
    w.rail.settle(&attempt_id, true);
    let sent = wallet
        .resume_payments()
        .await
        .unwrap()
        .into_iter()
        .find_map(|o| match o {
            PayOutcome::Paid {
                attempt_id: paid,
                proof_msg_id: Some(sent),
                ..
            } if paid == attempt_id => Some(sent),
            _ => None,
        })
        .expect("paid, its proof sent");
    let entry_key = format!("j/{}", attempt_id.to_text()).into_bytes();
    let facts_key = format!("jf/{}", attempt_id.to_text()).into_bytes();
    let read = async |app: &Paykit, key: &[u8]| -> serde_json::Value {
        serde_json::from_slice(
            &app.app()
                .protocol_get("paykit", key)
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap()
    };
    let mut entry = read(&wallet, &entry_key).await;
    assert_eq!(entry["d"]["proof_msg_id"], serde_json::json!(sent));
    let d = &mut entry["d"];
    d["restored"] = serde_json::json!(true);
    d["user_paid"] = serde_json::json!(true);
    d["user_resolved"] = serde_json::json!("done");
    let mut facts = read(&wallet, &facts_key).await;
    facts["d"].as_object_mut().unwrap().remove("proof_msg_id");
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[
                pubky_dispatch_client::app::LocalWrite::Put {
                    key: entry_key.clone(),
                    value: serde_json::to_vec(&entry).unwrap(),
                },
                pubky_dispatch_client::app::LocalWrite::Put {
                    key: facts_key,
                    value: serde_json::to_vec(&facts).unwrap(),
                },
            ],
        )
        .await
        .unwrap();
    drop(wallet);
    let mut again = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &open,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    again.receive(None).await.unwrap();
    again.reconcile().await.unwrap();
    again.finish_restore().await.unwrap();
    let outcomes = again.resume_payments().await.unwrap();
    assert!(
        outcomes.iter().all(|o| match o {
            PayOutcome::Paid { proof_msg_id, .. } => proof_msg_id.as_deref() == Some(&*sent),
            _ => true,
        }),
        "{outcomes:?}"
    );
    let kept = read(&again, &entry_key).await;
    assert_eq!(kept["d"]["proof_msg_id"], serde_json::json!(sent), "{kept}");
    assert_eq!(kept["d"]["user_paid"], true, "{kept}");
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_restore_user_unknown_with_no_claim_refused() {
    // With no claim to mark it on, `unknown` is refused, and the payment stays open as
    // potentially paid (Paykit spec 7.3).
    let w = World::new();
    let (mut app, _request, payment) =
        restored_unrecorded(&w, draft("1", w.clock.now_ms()), async |_, _| {}).await;
    let refused = app
        .resolve_attempt(
            &payment.obligation,
            payment.attempt_id,
            paykit_sdk::Resolution::Unknown,
            UserConfirmed::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::NotFound), "{refused:?}");
    let stage = app.payments().await.unwrap()[0].stage;
    assert_ne!(stage, paykit_sdk::Stage::Finished);
}

#[tokio::test]
async fn test_restore_repeat_withheld_once_the_user_says_an_earlier_handoff_paid() {
    // The user pays over the doubt of a restored payment no claim shows, on an idempotent
    // method with no history, and the new attempt is left in flight; then the user resolves
    // the restored payment as paid. A resume never repeats the new attempt (Paykit spec 7.2,
    // 8.4).
    let w = World::new();
    let (mut app, request, payment) =
        restored_unrecorded(&w, draft("1", w.clock.now_ms()), async |_, _| {}).await;
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true),
    );
    let options = crate::common::over_hold(&app, &request).await;
    let refused = app.pay_request(&request, options.clone()).await.outcome;
    w.rail.next(Behaviour::Hang);
    let pending = app
        .pay_request(
            &request,
            options.with_may_be_paid_confirmed(crate::provider_loss::doubt_of(&refused)),
        )
        .await
        .outcome
        .unwrap();
    let PayOutcome::Pending {
        attempt_id: newer, ..
    } = pending
    else {
        panic!("pending: {pending:?}")
    };
    assert_eq!(w.rail.pay_calls(&newer), 1);
    app.resolve_attempt(
        &payment.obligation,
        payment.attempt_id,
        paykit_sdk::Resolution::Done,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    app.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&newer), 1);
}

#[tokio::test]
async fn test_restore_older_in_place_keeps_a_kept_payee_cancellation() {
    // The wallet is backed up holding bob's request. Bob then cancels it: the wallet keeps
    // the cancellation as the stop, but its placement in the request record doesn't reach
    // the Dispatch, and the read is acknowledged, so the inbox no longer holds it. Restored in
    // place from the older backup, the installation's stop stays: even once the user has
    // seen the request may have been cancelled, it isn't paid (Paykit spec 8.1).
    use pubky_dispatch_client::testing::Fault;
    let w = World::new();
    let storage = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&storage)).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    let app_id = wallet.app_id();
    for _ in 0..2 {
        w.alice.dispatch().fail_next(Fault::Unreachable {
            path: "/ops".into(),
            after: 0,
        });
    }
    crate::one_time::cancel_to(&w, &[app_id], request.request_hash);
    let _ = wallet.receive(None).await;
    let key = crate::one_time::stop_key(&w, &wallet, request.request_hash);
    assert!(wallet
        .app()
        .protocol_get("paykit", &key)
        .await
        .unwrap()
        .is_some());
    let mut flushed = wallet.app_mut().flush_cursor().await;
    for _ in 0..2 {
        if flushed.is_ok() {
            break;
        }
        flushed = wallet.app_mut().flush_cursor().await;
    }
    flushed.unwrap();
    drop(wallet);
    let mut app = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    // Before any read: the installation's kept cancellation stands.
    assert!(app
        .app()
        .protocol_get("paykit", &key)
        .await
        .unwrap()
        .is_some());
    app.receive(None).await.unwrap();
    app.reconcile().await.unwrap();
    app.finish_restore().await.unwrap();
    let options = crate::common::over_hold(&app, &request).await;
    let paid = app.pay_request(&request, options).await.outcome;
    assert!(
        !matches!(paid, Ok(PayOutcome::Paid { .. })),
        "paid a cancelled request: {paid:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    // The ordinary passes place the kept cancellation in the request record.
    assert_eq!(
        app.request(&request).await.unwrap().status,
        RequestStatus::Cancelled
    );
    // The request stays cancelled; a new request of bob's is paid.
    let next = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    app.receive(None).await.unwrap();
    let options = crate::common::over_hold(&app, &next).await;
    let paid = app.pay_request(&next, options).await.outcome.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
}

/// The store's journal entry of `attempt`, as written.
async fn entry_of(app: &Paykit, attempt: &paykit_lib::AttemptId) -> Option<serde_json::Value> {
    app.app()
        .protocol_get("paykit", format!("j/{}", attempt.to_text()).as_bytes())
        .await
        .unwrap()
        .map(|bytes| serde_json::from_slice(&bytes).unwrap())
}

/// A payment found made after the user's `unknown`, then `failed`, whose claim showed it
/// `failed` only once the backup holding its proof was taken. Alice's wallet, on `storage`,
/// pays bob's request; the method gives no word, and the user resolves the attempt `unknown`,
/// then `failed`, whose batch applies with its answer lost and stays kept. The method then
/// shows the payment made: the proof is learned while the claim can't be read, and
/// `with_proof` is taken. The outcome then reads `failed` on the claim, while its batch
/// can't go. Returns the wallet, the shop, the attempt, a backup taken while the payment was
/// open and `with_proof`.
async fn claim_failure_after_the_backup(
    w: &World,
    storage: Arc<dyn pubky_dispatch_client::store::StateStore>,
) -> (
    Paykit,
    Paykit,
    paykit_lib::AttemptId,
    PaykitBackup,
    PaykitBackup,
) {
    use paykit_sdk::Resolution;
    use pubky_dispatch_client::testing::Fault;
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true),
    );
    let mut wallet = w
        .wallet_with("wallet", storage, PaykitConfig::default())
        .await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("the payment is in flight");
    };
    let open = wallet.backup().await.unwrap();
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    // `unknown` is for an attempt orphaned on its claim.
    let orphan_after_s = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view
        .attempt(&attempt_id.to_bytes())
        .unwrap()
        .orphan_after;
    w.clock.advance_ms((orphan_after_s + 1) * 1000);
    wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            Resolution::Unknown,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    let unreachable = |path: &str| Fault::Unreachable {
        path: path.into(),
        after: 0,
    };
    w.alice.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    w.alice.dispatch().fail_next(unreachable("/ops"));
    let kept = wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            Resolution::Failed,
            UserConfirmed::new(),
        )
        .await;
    assert!(kept.is_err(), "{kept:?}");
    w.rail.settle(&attempt_id, true);
    w.alice.dispatch().fail_next(unreachable("claims"));
    let _ = wallet.resume_payments().await;
    let learned = entry_of(&wallet, &attempt_id).await.unwrap();
    assert!(learned["d"]["rail_proof"].is_object(), "{learned}");
    assert_eq!(learned["d"]["failed_on_claim"], false, "{learned}");
    let named = format!("ps/{}", pubky_dispatch_core::enc::b64(&obligation));
    assert!(!crate::paid_after_failure::holds(&wallet, &named).await);
    let with_proof = wallet.backup().await.unwrap();
    // The kept batch, and so the outcome's after it, doesn't go through.
    w.alice.dispatch().fail_next(unreachable("/ops"));
    w.alice.dispatch().fail_next(unreachable("/ops"));
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [PayOutcome::PaidOutcomeUnwritten { attempt_id: unwritten, .. }] if *unwritten == attempt_id
        ),
        "{resumed:?}"
    );
    let read = entry_of(&wallet, &attempt_id).await.unwrap();
    assert_eq!(read["d"]["failed_on_claim"], true, "{read}");
    // The outcome that read the claim's failure beside the proof named the obligation paid
    // (Paykit spec 7.1, No new attempt once paid).
    assert!(crate::paid_after_failure::holds(&wallet, &named).await);
    (wallet, shop, attempt_id, open, with_proof)
}

/// `backup` restored in place over `storage`, out of reconcile.
async fn restored_in_place(
    w: &World,
    storage: Arc<dyn pubky_dispatch_client::store::StateStore>,
    backup: &PaykitBackup,
) -> Paykit {
    let mut again = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    again.receive(None).await.unwrap();
    again.reconcile().await.unwrap();
    again.finish_restore().await.unwrap();
    again
}

#[tokio::test]
async fn test_restore_in_place_keeps_the_installations_claim_failure_over_an_older_proof() {
    // The backup holds the proof, taken before the claim was read `failed`; the
    // installation's entry holds that failure. Restored in place, the backup's copy is
    // taken with the installation's word, so once the claim is gone the payee's receipt
    // still tells the user it was paid after `failed` (Paykit spec 7.2, 7.3).
    let w = World::new();
    let storage = store();
    let (wallet, mut shop, attempt_id, _open, with_proof) =
        claim_failure_after_the_backup(&w, Arc::clone(&storage)).await;
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    drop(wallet);
    w.clock
        .advance_ms(32 * pubky_dispatch_core::records::DAY_MS);
    let mut again = restored_in_place(&w, storage, &with_proof).await;
    let restored = entry_of(&again, &attempt_id).await;
    assert_eq!(
        restored
            .as_ref()
            .map(|entry| entry["d"]["failed_on_claim"].clone()),
        Some(serde_json::json!(true)),
        "{restored:?}"
    );
    again.app_mut().prune_claim_evidence().await.unwrap();
    assert!(again
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .is_none());
    again.resume_payments().await.unwrap();
    shop.receive(None).await.unwrap();
    let record = shop.payee_activity().await.unwrap()[0].record;
    assert!(shop.confirm_payment(&record).await.unwrap().is_some());
    again.receive(None).await.unwrap();
    let notices = again.notices().await.unwrap();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].kind, paykit_sdk::NoticeKind::PaidAfterFailed);
    assert_eq!(notices[0].attempt_id, Some(attempt_id));
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_restore_in_place_takes_no_claim_failure_the_receipt_cleared() {
    // The installation's receipt cleared the claim's failure; the older backup's copy holds
    // the proof without it. Restored in place, the copy stays without it: the attempt's facts,
    // which only grow, still hold it, and taken from there it would wait again for a receipt
    // that already came (Paykit spec 7.2).
    let w = World::new();
    let storage = store();
    let (mut wallet, mut shop, attempt_id, _open, with_proof) =
        claim_failure_after_the_backup(&w, Arc::clone(&storage)).await;
    let resumed = wallet.resume_payments().await.unwrap();
    wallet.flush().await.unwrap();
    assert!(
        resumed.iter().any(
            |o| matches!(o, PayOutcome::Paid { attempt_id: paid, proof_msg_id: Some(_), .. } if *paid == attempt_id)
        ),
        "{resumed:?}"
    );
    shop.receive(None).await.unwrap();
    let record = shop.payee_activity().await.unwrap()[0].record;
    assert!(shop.confirm_payment(&record).await.unwrap().is_some());
    wallet.receive(None).await.unwrap();
    let received = entry_of(&wallet, &attempt_id).await.unwrap();
    assert_eq!(received["d"]["failed_on_claim"], false, "{received}");
    drop(wallet);
    let mut again = restored_in_place(&w, storage, &with_proof).await;
    let restored = entry_of(&again, &attempt_id).await.unwrap();
    assert_eq!(restored["d"]["failed_on_claim"], false, "{restored}");
    again.resume_payments().await.unwrap();
    again.receive(None).await.unwrap();
    let notices = again.notices().await.unwrap();
    assert!(notices.len() <= 1, "{notices:?}");
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_restore_in_place_gives_no_claim_failure_to_a_copy_without_the_proof() {
    // The installation's entry holds the claim's failure, which another own app's user wrote,
    // but what the method said holds no proof, and the backup's copy is still open. Restored
    // in place, that copy takes no claim failure: it waits for no receipt of a payment it
    // doesn't know made (Paykit spec 7.2).
    let w = World::new();
    let storage = store();
    let (mut wallet, _shop, attempt_id, open, _with_proof) =
        claim_failure_after_the_backup(&w, Arc::clone(&storage)).await;
    let facts_key = format!("jf/{}", attempt_id.to_text()).into_bytes();
    let mut facts: serde_json::Value = serde_json::from_slice(
        &wallet
            .app()
            .protocol_get("paykit", &facts_key)
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let d = &mut facts["d"];
    d["proof"] = serde_json::Value::Null;
    d["paid_at_ms"] = serde_json::Value::Null;
    d["proof_msg_id"] = serde_json::Value::Null;
    d["failed_on_claim"] = serde_json::json!(false);
    let mut entry = entry_of(&wallet, &attempt_id).await.unwrap();
    entry["d"]["user_resolved"] = serde_json::Value::Null;
    let put = |key, value: &serde_json::Value| pubky_dispatch_client::app::LocalWrite::Put {
        key,
        value: serde_json::to_vec(value).unwrap(),
    };
    let entry_key = format!("j/{}", attempt_id.to_text()).into_bytes();
    wallet
        .app_mut()
        .protocol_commit("paykit", &[put(facts_key, &facts), put(entry_key, &entry)])
        .await
        .unwrap();
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    drop(wallet);
    let again = restored_in_place(&w, storage, &open).await;
    let restored = entry_of(&again, &attempt_id).await.unwrap();
    assert!(restored["d"]["rail_proof"].is_null(), "{restored}");
    assert_eq!(restored["d"]["failed_on_claim"], false, "{restored}");
    // The installation's record of the obligation found paid stays, with the facts it names,
    // though the backup was taken before either.
    let named = format!("ps/{}", pubky_dispatch_core::enc::b64(&obligation));
    assert!(crate::paid_after_failure::holds(&again, &named).await);
    let facts = entry_of_facts(&again, &attempt_id).await;
    assert_eq!(
        facts["d"]["paid_seen"]["source"],
        serde_json::json!({ "kind": "method_proof" }),
        "{facts}"
    );
}

/// The attempt's facts (`jf/`) as `wallet` keeps them.
async fn entry_of_facts(wallet: &Paykit, attempt_id: &paykit_lib::AttemptId) -> serde_json::Value {
    serde_json::from_slice(
        &wallet
            .app()
            .protocol_get("paykit", format!("jf/{}", attempt_id.to_text()).as_bytes())
            .await
            .unwrap()
            .expect("the facts the record names"),
    )
    .unwrap()
}

#[tokio::test]
async fn test_restore_refuses_a_layer_over_the_stores_sizes_as_a_store_failure() {
    // A small backup whose Paykit layer unpacks to more than one commit takes: refused as
    // the store refuses a restore of that size, before anything is written.
    let w = World::new();
    let (mut backup, app_id) = backup_with_a_payment(&w).await;
    let cap = pubky_dispatch_client::store::MAX_BATCH_BYTES;
    let row = (b"zz/".to_vec(), vec![b'0'; usize::try_from(cap).unwrap()]);
    let layer = paykit_sdk::write_backup_layer(&[row]);
    assert!(layer.len() < 100_000, "{}", layer.len());
    backup["layers"][0]["data"] = pubky_dispatch_core::enc::b64(&layer).into();
    let target = store();
    let error = refused_restore(&w, backup, Arc::clone(&target)).await;
    assert!(
        matches!(
            &error,
            paykit_sdk::PaykitError::Client(pubky_dispatch_client::app::AppError::Store(
                pubky_dispatch_client::error::StoreError::TooLarge { .. }
            ))
        ),
        "{error:?}"
    );
    nothing_restored(&w, target, app_id).await;
}

#[tokio::test]
async fn test_backup_layer_holds_none_of_the_apps_keys() {
    // Paykit's layer is compressed, and its size tells about everything in it
    // (`src/backup_layer.rs`): none of the client's secret members may be in it.
    let w = World::new();
    let (backup, _) = backup_with_a_payment(&w).await;
    let layer = layer_of(&backup)
        .into_iter()
        .map(|(key, value)| format!("{} {value}", String::from_utf8_lossy(&key)))
        .collect::<Vec<_>>()
        .join("\n");
    // Something every payment holds, so an unread layer doesn't pass.
    assert!(layer.contains("j/"), "no journal entry in the layer");
    for member in [
        "keys",
        "receive_keys",
        "scope_keys",
        "naming",
        "naming_part",
    ] {
        let secrets = long_strings(&backup[member]);
        assert!(!secrets.is_empty(), "the client renamed `{member}`");
        for secret in secrets {
            assert!(!layer.contains(&secret), "a value of `{member}`");
        }
    }
}

/// Every string in `value` long enough for a key.
fn long_strings(value: &serde_json::Value) -> Vec<String> {
    match value {
        serde_json::Value::String(text) if text.len() >= 40 => vec![text.clone()],
        serde_json::Value::Array(items) => items.iter().flat_map(long_strings).collect(),
        serde_json::Value::Object(members) => members.values().flat_map(long_strings).collect(),
        _ => Vec::new(),
    }
}
