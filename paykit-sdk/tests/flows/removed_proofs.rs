//! A payment's proof whose app the user removed before the payee took it: another own app
//! signs a new one and sends it once (Paykit spec 7.3, "A removed app's proof"). Each test
//! looks at what the payee takes, shows and credits.

use std::sync::Arc;

use paykit_lib::records::{ActivityRecord, ActivitySide};
use paykit_sdk::{
    AppScopes, PayOptions, PayeeStatus, Paykit, PaykitConfig, Rail, UnrequestedPayment,
};
use pubky_dispatch_client::app::{AppEvent, DOC_CACHE_MS};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::{Fault, FaultStore, StateStore};

use crate::common::{
    btc, delay_listing_pages, draft, endpoint, kept_keys, list_version, request_from, store,
    FinishRestore, World, BOB_ORIGIN, HOUR_MS,
};
use crate::list_reads::ReadStore;
use crate::message_size::Recording;
use crate::period_payments::{by_user, january, subscribed};
use crate::pushes::Inbox;
use crate::removed_app::remove;
use crate::restore_held::reply_grants;

const DAY_MS: u64 = 24 * HOUR_MS;
const MINUTE_MS: u64 = 60_000;

/// What alice's app pays bob for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum For {
    Request,
    BillingPeriod,
    NoRequest,
}

const EVERY_KIND: [For; 3] = [For::Request, For::BillingPeriod, For::NoRequest];

/// Alice's `wallet` pays `shop`. The proof is recorded and queued. It goes to bob's Dispatch
/// now if `sent`, and otherwise never.
async fn pays(w: &World, wallet: &mut Paykit, shop: &mut Paykit, what: For, sent: bool) {
    let request = match what {
        For::Request => {
            let sent = draft("1", w.clock.now_ms());
            Some(request_from(shop, w.alice_id(), sent).await)
        }
        For::BillingPeriod => Some(subscribed(w, shop, wallet).await.0),
        For::NoRequest => {
            let (to, version) = ([wallet.app_id()], list_version(1, 1));
            w.list_to_alice(shop, &to, version).await;
            None
        }
    };
    wallet.receive(None).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let options = PayOptions::default();
    match (what, &request) {
        (For::BillingPeriod, Some(request)) => {
            by_user(wallet, request, january(), options).await.unwrap();
        }
        (_, Some(request)) => {
            wallet.pay_request(request, options).await.outcome.unwrap();
        }
        (_, None) => {
            let options = options.with_endpoint(endpoint("btc-lightning-bolt12"));
            let payment = UnrequestedPayment::new(w.bob_id(), btc("0.0015")).with_options(options);
            let paid = wallet.pay_without_request(payment).await;
            paid.outcome.unwrap();
        }
    }
    if sent {
        wallet.app_mut().release_queued(&w.bob_id()).await.unwrap();
        wallet.flush().await.unwrap();
    }
}

/// Alice's signer removes `old`, and gives those of her apps that `stay` the keys of the data
/// epoch this starts (Dispatch spec 12.2).
fn removes(w: &World, old: &Paykit, stay: &[&Paykit]) {
    remove(w, old.app_id());
    for app in stay {
        crate::certificate::store_bundle(w, app.app_id(), app.app().cert());
    }
}

/// Alice's app `name` that pays, once it read.
async fn app(w: &World, name: &str) -> Paykit {
    let mut app = w.wallet(name).await;
    reads(&mut app).await;
    app
}

/// Alice's app that pays and blocks, on `kept`, once it read.
async fn blocking_app(w: &World, name: &str, kept: Arc<dyn StateStore>) -> Paykit {
    let scopes = AppScopes::new().pay().manage_contacts().build().unwrap();
    let config = PaykitConfig::default();
    let mut app = w.join_with(&w.alice, name, scopes, config, kept).await;
    app.app_mut().invite(&w.bob_id()).await.unwrap();
    reads(&mut app).await;
    app
}

/// `app` of alice's, restored into a fresh store from a backup taken now.
async fn again(w: &World, mut app: Paykit) -> Paykit {
    let backup = app.backup().await.unwrap();
    drop(app);
    let mut app = crate::restore_held::restore(w, &w.alice, store(), &backup).await;
    app.finish_restore().await.unwrap();
    app
}

/// Turns of the host loop of `app`, enough for it to list its records.
async fn reads(app: &mut Paykit) {
    for _ in 0..4 {
        app.receive(None).await.unwrap();
        app.flush().await.unwrap();
    }
}

/// How many proofs `shop` takes, reading its feed to the end.
async fn proofs(shop: &mut Paykit) -> usize {
    let mut taken = 0;
    for _ in 0..3 {
        let events = shop.receive(None).await.unwrap().report.events;
        let proof = |event: &&AppEvent| {
            matches!(event, AppEvent::MessageReceived { kind, .. }
                if kind == "paykit.payment_proof")
        };
        taken += events.iter().filter(proof).count();
    }
    taken
}

/// The records in which `shop` shows a payment of alice's proven.
async fn proven(shop: &Paykit) -> Vec<[u8; 32]> {
    let mut shown = Vec::new();
    for of in shop.payee_activity().await.unwrap() {
        shown.extend(of.attempt_id.map(|_| of.record));
        let paid = of.periods.iter().filter(|period| period.paid);
        shown.extend(paid.map(|period| period.record));
    }
    shown
}

/// The one record in which `shop` shows the only payment made proven.
async fn the_payment(w: &World, shop: &Paykit) -> [u8; 32] {
    let [record] = proven(shop).await[..] else {
        panic!("not one payment: {:?}", shop.payee_activity().await)
    };
    assert_eq!(w.rail.all_executions().len(), 1);
    record
}

/// The payer's record that holds the only proof, as `app` holds it.
async fn payer_record(w: &World, app: &Paykit) -> ([u8; 32], ActivityRecord) {
    let held = app.app().records_of("paykit.payer_activity").await.unwrap();
    let mut proven = held.iter().filter_map(|held| {
        let value = held.content.value()?;
        let record = ActivityRecord::read(value, &w.alice_id(), ActivitySide::Payer).ok()?;
        record.proof.is_some().then_some((held.key, record))
    });
    let only = proven
        .next()
        .unwrap_or_else(|| panic!("no proof: {held:?}"));
    assert!(proven.next().is_none());
    only
}

#[tokio::test]
async fn test_removed_proofs_never_sent_goes_once_from_an_app_approved_later() {
    // The wallet paid and recorded its proof, and was removed before it sent it. The user's new
    // app sends one, once and with no push: the payee shows the payment, credits it and is told
    // nothing else.
    for what in EVERY_KIND {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        pays(&w, &mut wallet, &mut shop, what, false).await;
        remove(&w, wallet.app_id());
        assert_eq!(proofs(&mut shop).await, 0, "{what:?}");
        assert!(proven(&shop).await.is_empty(), "{what:?}");

        let to_bob = Inbox::of(&w, &w.bob, BOB_ORIGIN);
        let mut phone = app(&w, "phone").await;
        assert_eq!(to_bob.pushes(), [false], "{what:?}");
        assert_eq!(proofs(&mut shop).await, 1, "{what:?}");
        let record = the_payment(&w, &shop).await;
        assert!(shop.confirm_payment(&record).await.unwrap().is_some());
        reads(&mut phone).await;
        assert_eq!(proofs(&mut shop).await, 0, "{what:?}");
        assert!(shop.notices().await.unwrap().is_empty(), "{what:?}");
    }
}

#[tokio::test]
async fn test_removed_proofs_receipt_naming_a_new_one_is_processed_at_every_app() {
    // The payee took only new proofs, and its receipt names the first of them, which no record
    // of the payer's holds. The app that sent that proof and the user's other app both take the
    // receipt as processed: neither writes it, keeps it, nor tells the user it was given up.
    for what in EVERY_KIND {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        pays(&w, &mut wallet, &mut shop, what, false).await;
        let mut tablet = app(&w, "tablet").await;
        removes(&w, &wallet, &[&tablet]);
        let mut phone = app(&w, "phone").await;
        reads(&mut tablet).await;
        let (_, before) = payer_record(&w, &phone).await;
        assert_eq!(proofs(&mut shop).await, 2, "{what:?}");
        let record = the_payment(&w, &shop).await;
        assert!(shop.confirm_payment(&record).await.unwrap().is_some());
        assert!(shop.notices().await.unwrap().is_empty(), "{what:?}");
        for app in [&mut tablet, &mut phone] {
            reads(app).await;
            assert!(kept_keys(app, "pr/").await.is_empty(), "{what:?}");
            let (_, after) = payer_record(&w, app).await;
            assert_eq!(after.to_json().unwrap(), before.to_json().unwrap());
        }
        w.clock.advance_ms(31 * DAY_MS);
        for app in [&mut tablet, &mut phone] {
            reads(app).await;
            assert!(app.notices().await.unwrap().is_empty(), "{what:?}");
        }
        assert_eq!(proofs(&mut shop).await, 0, "{what:?}");
    }
}

#[tokio::test]
async fn test_removed_proofs_read_by_the_payee_after_the_removal_goes_again() {
    // The proof reached the payee's inbox less than 5 minutes before the removal, and the
    // payee's app, reading it later, drops it as a removed app's (Dispatch spec 11).
    for what in EVERY_KIND {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        pays(&w, &mut wallet, &mut shop, what, true).await;
        w.clock.advance_ms(60_000);
        remove(&w, wallet.app_id());
        w.clock.advance_ms(DOC_CACHE_MS + 1);
        assert_eq!(proofs(&mut shop).await, 0, "{what:?}");
        assert!(proven(&shop).await.is_empty(), "{what:?}");

        let _phone = app(&w, "phone").await;
        assert_eq!(proofs(&mut shop).await, 1, "{what:?}");
        let record = the_payment(&w, &shop).await;
        assert!(shop.confirm_payment(&record).await.unwrap().is_some());
    }
}

#[tokio::test]
async fn test_removed_proofs_taken_before_are_credited_once_with_two_apps_sending() {
    // The payee took the proof, and its receipt isn't sent yet. Each of the user's two current
    // apps, which can't know, sends one more. The payee shows and credits one payment, sends one
    // receipt and is told nothing.
    for what in EVERY_KIND {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        pays(&w, &mut wallet, &mut shop, what, true).await;
        assert_eq!(proofs(&mut shop).await, 1, "{what:?}");
        let record = the_payment(&w, &shop).await;
        let mut tablet = app(&w, "tablet").await;
        removes(&w, &wallet, &[&tablet]);
        let mut phone = app(&w, "phone").await;
        reads(&mut tablet).await;
        assert_eq!(proofs(&mut shop).await, 2, "{what:?}");
        assert_eq!(the_payment(&w, &shop).await, record, "{what:?}");
        assert!(shop.confirm_payment(&record).await.unwrap().is_some());
        assert!(shop.notices().await.unwrap().is_empty(), "{what:?}");
        for app in [&mut tablet, &mut phone] {
            reads(app).await;
            // The receipt names the proof the record holds.
            assert!(payer_record(&w, app).await.1.receipt.is_some(), "{what:?}");
        }
        assert_eq!(proofs(&mut shop).await, 0, "{what:?}");
    }
}

#[tokio::test]
async fn test_removed_proofs_with_a_receipt_or_a_current_signer_never_go_again() {
    // None goes while the app that signed it is current, its certificate renewed or not, nor
    // for one the signer purged from the removed apps, nor once the record holds the receipt,
    // nor past the 30 days in which a proof may be sent.
    for case in ["current", "renewed", "purged", "receipted", "too old"] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let receipted = case == "receipted";
        pays(&w, &mut wallet, &mut shop, For::Request, receipted).await;
        let id = wallet.app_id();
        match case {
            "renewed" => {
                let old = w.alice.dispatch().app(&id).cert.unwrap();
                let scopes = AppScopes::new().pay().build().unwrap();
                let renewed = crate::certificate::renew(&w, id, &scopes, 60_000);
                crate::certificate::list(&w, id, &old, &renewed);
            }
            "receipted" => {
                assert_eq!(proofs(&mut shop).await, 1);
                let record = the_payment(&w, &shop).await;
                shop.confirm_payment(&record).await.unwrap().unwrap();
                wallet.receive(None).await.unwrap();
            }
            _ => {}
        }
        if case == "too old" {
            w.clock.advance_ms(30 * DAY_MS);
        }
        if !matches!(case, "current" | "renewed") {
            remove(&w, id);
        }
        if case == "purged" {
            w.alice.next_doc(|body| body.removed.clear()).unwrap();
        }
        let kept = Arc::new(Recording::default());
        let mut phone = w.wallet_on("phone", kept.clone()).await;
        reads(&mut phone).await;
        assert_eq!(proofs(&mut shop).await, 0, "{case}");
        let written = kept.keys.lock().unwrap().clone();
        let queued = written.iter().any(|key| key.starts_with("p/paykit/qs/"));
        assert!(!queued, "{case}: one was signed");
        // A purged app's record doesn't read any more.
        if case != "purged" {
            let receipt = payer_record(&w, &phone).await.1.receipt;
            assert_eq!(receipt.is_some(), receipted, "{case}");
        }
    }
}

#[tokio::test]
async fn test_removed_proofs_wait_until_the_records_are_listed() {
    // The phone's first read doesn't get the records: it looks for the payment once it has them.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    pays(&w, &mut wallet, &mut shop, For::Request, false).await;
    let earlier = w.alice.dispatch().tip_seq();
    remove(&w, wallet.app_id());
    // Joined directly: the helpers read once.
    let scopes = AppScopes::new().pay().build().unwrap();
    let mut phone = Paykit::join(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        w.approve(&w.alice, "phone", &scopes),
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    delay_listing_pages(&w.alice, earlier);
    let first = phone.receive(None).await.unwrap();
    assert!(first.records_unlisted.is_some(), "{first:?}");
    assert_eq!(proofs(&mut shop).await, 0);
    reads(&mut phone).await;
    assert_eq!(proofs(&mut shop).await, 1);
}

#[tokio::test]
async fn test_removed_proofs_go_until_their_last_day() {
    // The 30 days count from the removed app's proof, less the clock tolerance.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    pays(&w, &mut wallet, &mut shop, For::Request, false).await;
    remove(&w, wallet.app_id());
    w.clock.advance_ms(30 * DAY_MS - HOUR_MS);
    let _phone = app(&w, "phone").await;
    assert_eq!(proofs(&mut shop).await, 1);
    the_payment(&w, &shop).await;
}

#[tokio::test]
async fn test_removed_proofs_dated_after_the_removal_go_until_their_last_day() {
    // The wallet's clock is two minutes fast, so its proof is dated after its removal. The
    // proof's own 30 days end it, not the removal's.
    let w = World::new();
    let kept = store();
    let id = w.wallet_on("wallet", Arc::clone(&kept)).await.app_id();
    let fast = w.device_clock(w.clock.now_ms() + 2 * MINUTE_MS);
    let mut wallet = w.load_on_clock(&w.alice, kept, id, fast).await;
    let mut shop = w.shop().await;
    pays(&w, &mut wallet, &mut shop, For::Request, false).await;
    remove(&w, id);
    w.clock.advance_ms(30 * DAY_MS - 4 * MINUTE_MS);
    let _phone = app(&w, "phone").await;
    assert_eq!(proofs(&mut shop).await, 1);
    the_payment(&w, &shop).await;
}

#[tokio::test]
async fn test_removed_proofs_dont_go_again_after_a_clock_was_corrected() {
    // The phone sent its proof in place of the wallet's. Shortly before the 30 days end its clock
    // runs four minutes fast, so they look over, and the tablet is removed. Once the clock is right
    // again, the wallet's payment isn't looked for a second time.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    pays(&w, &mut wallet, &mut shop, For::Request, false).await;
    let tablet = app(&w, "tablet").await;
    let kept = store();
    let id = w.wallet_on("phone", Arc::clone(&kept)).await.app_id();
    let clock = w.device_clock(w.clock.now_ms());
    let mut phone = w.load_on_clock(&w.alice, kept, id, clock.clone()).await;
    reads(&mut phone).await;
    removes(&w, &wallet, &[&tablet, &phone]);
    reads(&mut phone).await;
    assert_eq!(proofs(&mut shop).await, 1);
    w.clock.advance_ms(30 * DAY_MS - 7 * MINUTE_MS);
    clock.set_ms(w.clock.now_ms() + 4 * MINUTE_MS);
    removes(&w, &tablet, &[&phone]);
    reads(&mut phone).await;
    clock.set_ms(w.clock.now_ms());
    reads(&mut phone).await;
    assert_eq!(proofs(&mut shop).await, 0);
}

#[tokio::test]
async fn test_removed_proofs_wait_while_the_payee_is_blocked() {
    // A user who blocked the payee sends it nothing. The proof goes after the unblock, and an
    // app restored from a backup made in between still owes it.
    for restored in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        pays(&w, &mut wallet, &mut shop, For::Request, false).await;
        let mut phone = blocking_app(&w, "phone", store()).await;
        phone.block(&w.bob_id()).await.unwrap();
        removes(&w, &wallet, &[&phone]);
        reads(&mut phone).await;
        assert_eq!(proofs(&mut shop).await, 0);
        if restored {
            phone = again(&w, phone).await;
            assert_eq!(proofs(&mut shop).await, 0);
        }
        phone.unblock(&w.bob_id()).await.unwrap();
        reads(&mut phone).await;
        assert_eq!(proofs(&mut shop).await, 1, "restored {restored}");
        the_payment(&w, &shop).await;
    }
}

#[tokio::test]
async fn test_removed_proofs_wait_while_the_record_is_paused_as_divergent() {
    // Two versions of the record conflict after a provider loss: nothing is sent on it until
    // the user confirmed what the record shows (Paykit spec 6, "Divergent records").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    pays(&w, &mut wallet, &mut shop, For::Request, false).await;
    let kept = store();
    let mut phone = blocking_app(&w, "phone", Arc::clone(&kept)).await;
    let (record, _) = payer_record(&w, &phone).await;
    crate::divergent::set_divergent(&kept, &phone, &record, true);
    removes(&w, &wallet, &[&phone]);
    reads(&mut phone).await;
    assert_eq!(proofs(&mut shop).await, 0);
    crate::divergent::confirm(&mut phone, &record)
        .await
        .unwrap();
    reads(&mut phone).await;
    assert_eq!(proofs(&mut shop).await, 1);
    the_payment(&w, &shop).await;
}

#[tokio::test]
async fn test_removed_proofs_are_looked_for_until_30_days_after_the_removal() {
    // A record that never reads, here of an app purged since, waits while a proof of the tablet,
    // removed after it, could still go: 30 days and twice the clock tolerance. From then on the
    // phone reads nothing for it, and an app approved later doesn't look for one.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    pays(&w, &mut wallet, &mut shop, For::Request, false).await;
    let tablet = app(&w, "tablet").await;
    remove(&w, wallet.app_id());
    w.alice.next_doc(|body| body.removed.clear()).unwrap();
    remove(&w, tablet.app_id());
    let kept = Arc::new(ReadStore::default());
    let mut phone = w.wallet_on("phone", kept.clone()).await;
    reads(&mut phone).await;
    let row = phone.app().protocol_get("paykit", b"rp").await.unwrap();
    let row: serde_json::Value = serde_json::from_slice(&row.unwrap()).unwrap();
    assert_eq!(row["d"]["waiting"].as_array().unwrap().len(), 1, "{row}");
    for (later, looks) in [(30 * DAY_MS + 9 * MINUTE_MS, true), (2 * MINUTE_MS, false)] {
        w.clock.advance_ms(later);
        reads(&mut phone).await;
        kept.take();
        phone.receive(None).await.unwrap();
        let read = kept.take();
        assert_eq!(
            read.iter().any(|key| key == "p/paykit/rp"),
            looks,
            "{later}"
        );
    }
    let late = app(&w, "late").await;
    assert!(kept_keys(&late, "rp").await.is_empty());
}

#[tokio::test]
async fn test_removed_proofs_of_an_earlier_removal_dont_go_again_at_a_later_one() {
    // Each removed app's payments are looked through once: removing another app later sends the
    // new proofs of that one's payments only.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    pays(&w, &mut wallet, &mut shop, For::Request, false).await;
    let mut tablet = app(&w, "tablet").await;
    removes(&w, &wallet, &[&tablet]);
    let mut phone = app(&w, "phone").await;
    reads(&mut tablet).await;
    assert_eq!(proofs(&mut shop).await, 2);
    let second = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    tablet.receive(None).await.unwrap();
    tablet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    let paid = tablet.pay_request(&second, PayOptions::default()).await;
    paid.outcome.unwrap();
    removes(&w, &tablet, &[&phone]);
    reads(&mut phone).await;
    assert_eq!(proofs(&mut shop).await, 1);
    let shown = shop.payee_activity().await.unwrap();
    assert!(shown.iter().all(|s| s.status == PayeeStatus::ProofReceived));
    assert_eq!((shown.len(), proven(&shop).await.len()), (2, 2));
}

/// Alice's wallet paid and is removed with its proof unsent, and her `phone`, on `kept`, hasn't
/// read since.
async fn owed(w: &World, kept: Arc<dyn StateStore>) -> (Paykit, Paykit) {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    pays(w, &mut wallet, &mut shop, For::Request, false).await;
    let mut phone = blocking_app(w, "phone", kept).await;
    reads(&mut phone).await;
    removes(w, &wallet, &[&phone]);
    (phone, shop)
}

#[tokio::test]
async fn test_removed_proofs_go_once_across_a_stop_at_any_write() {
    // The app stops before or after any of its writes and starts again: the payee takes one
    // proof, neither none nor two, and no reply grant, which the user removed.
    for stop in [Fault::StopAfter as fn(u64) -> Fault, Fault::StopBefore] {
        for n in 1.. {
            assert!(n < 64, "the read never finished");
            let w = World::new();
            let kept = store();
            let (mut phone, mut shop) = owed(&w, Arc::clone(&kept)).await;
            phone.app_mut().remove_reply(&w.bob_id()).await.unwrap();
            let grants = reply_grants(&w.alice, w.bob_id());
            let id = phone.app_id();
            drop(phone);
            let load = |on: Arc<dyn StateStore>| {
                let (clock, config) = (w.clock.clone(), PaykitConfig::default());
                w.load_with(&w.alice, on, id, clock, config)
            };
            let faulty = Arc::new(FaultStore::new(Arc::clone(&kept), stop(n)));
            let on = Arc::clone(&faulty) as Arc<dyn StateStore>;
            let mut stopping = load(on).await;
            for _ in 0..3 {
                let _ = stopping.receive(None).await;
            }
            let stopped = faulty.stopped();
            drop(stopping);
            let mut phone = load(Arc::clone(&kept)).await;
            // The host may send what is queued before it reads.
            let _ = phone.flush().await;
            reads(&mut phone).await;
            assert_eq!(proofs(&mut shop).await, 1, "{:?}", stop(n));
            let after = reply_grants(&w.alice, w.bob_id());
            assert_eq!(after, grants, "{:?}", stop(n));
            the_payment(&w, &shop).await;
            if !stopped {
                break;
            }
        }
    }
}

#[tokio::test]
async fn test_removed_proofs_for_a_payee_blocked_throughout_tell_nothing() {
    // A payee the user keeps blocked gets nothing, and the user isn't told of a proof that was
    // never theirs to send.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    pays(&w, &mut wallet, &mut shop, For::Request, false).await;
    let mut phone = blocking_app(&w, "phone", store()).await;
    phone.block(&w.bob_id()).await.unwrap();
    removes(&w, &wallet, &[&phone]);
    reads(&mut phone).await;
    w.clock.advance_ms(31 * DAY_MS);
    reads(&mut phone).await;
    assert_eq!(phone.notices().await.unwrap(), []);
    phone.unblock(&w.bob_id()).await.unwrap();
    reads(&mut phone).await;
    assert_eq!(proofs(&mut shop).await, 0);
}

#[tokio::test]
async fn test_removed_proofs_queued_wait_while_the_payee_is_blocked() {
    // The new proof is queued, as bob's Dispatch can't be reached, and the user then blocks bob.
    // An app's own proof goes all the same (Paykit spec 8.1); this one waits for the unblock,
    // also when a restored app carries it.
    for restored in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        pays(&w, &mut wallet, &mut shop, For::Request, false).await;
        let mut phone = blocking_app(&w, "phone", store()).await;
        removes(&w, &wallet, &[&phone]);
        w.router.remove(BOB_ORIGIN);
        reads(&mut phone).await;
        phone.block(&w.bob_id()).await.unwrap();
        w.router.add_dispatch(BOB_ORIGIN, w.bob.dispatch());
        if restored {
            phone = again(&w, phone).await;
        }
        reads(&mut phone).await;
        assert_eq!(proofs(&mut shop).await, 0, "restored {restored}");
        phone.unblock(&w.bob_id()).await.unwrap();
        reads(&mut phone).await;
        assert_eq!(proofs(&mut shop).await, 1, "restored {restored}");
        the_payment(&w, &shop).await;
    }
}

#[tokio::test]
async fn test_removed_proofs_add_no_reply_grant() {
    // The user removed bob's reply grant, so he can't write to her any more. The proof goes and
    // doesn't give it back.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    pays(&w, &mut wallet, &mut shop, For::Request, false).await;
    let mut phone = blocking_app(&w, "phone", store()).await;
    phone.app_mut().remove_reply(&w.bob_id()).await.unwrap();
    let before = reply_grants(&w.alice, w.bob_id());
    removes(&w, &wallet, &[&phone]);
    reads(&mut phone).await;
    assert_eq!(proofs(&mut shop).await, 1);
    assert_eq!(reply_grants(&w.alice, w.bob_id()), before);
}

#[tokio::test]
async fn test_removed_proofs_queued_end_with_the_first_ones_30_days() {
    // Signed on the 29th day while bob's Dispatch can't be reached, the new proof isn't sent
    // once the removed app's is 30 days old, also from a restored app, and the host is told
    // nothing of it.
    for restored in [false, true] {
        let w = World::new();
        let (mut phone, mut shop) = owed(&w, store()).await;
        w.clock.advance_ms(29 * DAY_MS);
        w.router.remove(BOB_ORIGIN);
        reads(&mut phone).await;
        if restored {
            phone = again(&w, phone).await;
        }
        w.clock.advance_ms(DAY_MS);
        w.router.add_dispatch(BOB_ORIGIN, w.bob.dispatch());
        phone.flush().await.unwrap();
        let shown = phone.receive(None).await.unwrap().report.events;
        assert!(!shown.iter().any(ended), "{shown:?}");
        reads(&mut phone).await;
        assert_eq!(proofs(&mut shop).await, 0, "restored {restored}");
        assert!(proven(&shop).await.is_empty());
        assert_eq!(phone.notices().await.unwrap(), []);
        w.clock.advance_ms(31 * DAY_MS);
        reads(&mut phone).await;
        assert_eq!(proofs(&mut shop).await, 0, "restored {restored}");
        assert_eq!(phone.notices().await.unwrap(), []);
    }
}

/// Whether `event` tells that a message ended undelivered or may have been delivered.
fn ended(event: &AppEvent) -> bool {
    matches!(
        event,
        AppEvent::MessageUndelivered { .. } | AppEvent::DeliveryUnknown { .. }
    )
}

#[tokio::test]
async fn test_removed_proofs_withdrawn_at_a_restore_tell_nothing() {
    // The backup carries a new proof the phone couldn't send yet. Bob's receipt for the wallet's
    // own proof comes before the restore decides on it, so the copy is withdrawn. The host never
    // sent it and isn't told that it ended.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    pays(&w, &mut wallet, &mut shop, For::Request, true).await;
    let mut phone = app(&w, "phone").await;
    assert_eq!(proofs(&mut shop).await, 1);
    let record = the_payment(&w, &shop).await;
    removes(&w, &wallet, &[&phone]);
    w.router.remove(BOB_ORIGIN);
    reads(&mut phone).await;
    w.router.add_dispatch(BOB_ORIGIN, w.bob.dispatch());
    assert_eq!(kept_keys(&phone, "qs/").await.len(), 1);
    let backup = phone.backup().await.unwrap();
    drop(phone);
    shop.confirm_payment(&record).await.unwrap().unwrap();
    let mut phone = crate::restore_held::restore(&w, &w.alice, store(), &backup).await;
    let mut shown = Vec::new();
    for _ in 0..4 {
        shown.extend(phone.receive(None).await.unwrap().report.events);
        shown.extend(phone.unacknowledged_events().await.unwrap());
    }
    phone.finish_restore().await.unwrap();
    shown.extend(phone.unacknowledged_events().await.unwrap());
    assert!(!shown.iter().any(ended), "{shown:?}");
    assert_eq!(phone.notices().await.unwrap(), []);
    assert!(kept_keys(&phone, "qs/").await.is_empty());
    assert_eq!(proofs(&mut shop).await, 0);
}

#[tokio::test]
async fn test_removed_proofs_queued_in_a_backup_go_from_the_restored_app() {
    // The phone signed the new proof while bob's Dispatch was unreachable, and is restored from
    // a backup that carries it. The record holds the removed app's proof, not this one: it goes
    // all the same, once, and its delivery isn't told as unknown.
    let w = World::new();
    let (mut phone, mut shop) = owed(&w, store()).await;
    w.router.remove(BOB_ORIGIN);
    reads(&mut phone).await;
    w.router.add_dispatch(BOB_ORIGIN, w.bob.dispatch());
    let mut phone = again(&w, phone).await;
    reads(&mut phone).await;
    assert_eq!(proofs(&mut shop).await, 1);
    the_payment(&w, &shop).await;
    let owed = phone.app_mut().pending_duty_events().await.unwrap();
    assert!(
        !owed
            .iter()
            .any(|duty| matches!(duty.event, AppEvent::DeliveryUnknown { .. })),
        "{owed:?}"
    );
}
