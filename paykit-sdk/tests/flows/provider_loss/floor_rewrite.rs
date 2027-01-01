//! The block floor after a provider loss (Paykit wire 5.6, Rewriting the floor; Paykit spec
//! 7.3 and 8.1): an app holding `paykit_pay` that followed the loss rewrites the floor while
//! it is below the app's loss bound, whoever wrote it. A one-time request dated before the
//! rewritten floor is paid only by hand; a later one goes automatically. An app added after
//! the loss rewrites nothing for it: it keeps its own window, from the first service time it
//! verified.

use std::sync::Arc;

use paykit_sdk::{PayOptions, PayOutcome, Paykit, PaykitConfig, Rail};
use pubky_dispatch_client::app::{RecordTarget, UserConfirmed, LOSS_WINDOW_MS};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::ScriptedDispatch;
use pubky_dispatch_core::records::{Inbox, CLOCK_TOLERANCE_MS};

use super::{
    declare_loss, declare_second_loss, doubt_of, executions, follow_loss, held_after_loss as held,
    kept_loss,
};
use crate::common::{draft, received_request, request_from, store, World};

/// The identity's `block_floor` record.
fn floor_record(w: &World) -> RecordTarget {
    RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(
            "paykit.block_floor",
            paykit_lib::collections::Collection::BlockFloor.fixed_policy(),
        ),
        &paykit_lib::derive::natural_key::block_floor(&w.alice_id()),
    )
}

/// The block floor `app` holds in the identity's `block_floor` record.
async fn shared_floor(app: &Paykit) -> Option<u64> {
    app.app()
        .records_of("paykit.block_floor")
        .await
        .unwrap()
        .iter()
        .find_map(|record| {
            let value = record.content.value()?;
            paykit_lib::records::BlockFloorRecord::read(value)
                .ok()
                .map(|record| record.floor_ms)
        })
}

/// The revision of the floor record `dispatch` holds, if any.
fn floor_revision(
    w: &World,
    app: &Paykit,
    dispatch: &ScriptedDispatch,
) -> Option<pubky_dispatch_core::shared::ApplicationRef> {
    let key = app.app().record_key(&floor_record(w)).unwrap();
    dispatch.record(&key).map(|held| held.revision)
}

/// Move the clock past `floor_ms` and the clock tolerance, so that a request created then is
/// dated after the floor.
fn past_the_floor(w: &World, floor_ms: u64) {
    let now = w.clock.now_ms();
    w.clock
        .advance_ms(floor_ms.saturating_sub(now) + CLOCK_TOLERANCE_MS + 1_000);
}

/// Alice's payer app `name`, approved after the loss: the `identity.json` listing it is
/// delivered to `next`, the service recovering the account, which it joins.
async fn joined_after_loss(w: &World, next: &ScriptedDispatch, name: &str) -> Paykit {
    joined_after_loss_on(w, next, name, store()).await
}

/// [`joined_after_loss`], on `storage`.
async fn joined_after_loss_on(
    w: &World,
    next: &ScriptedDispatch,
    name: &str,
    storage: Arc<dyn pubky_dispatch_client::store::StateStore>,
) -> Paykit {
    joined_after_loss_as(
        w,
        next,
        name,
        storage,
        paykit_sdk::AppScopes::new().pay().build().unwrap(),
    )
    .await
}

/// [`joined_after_loss_on`], with `scopes`.
async fn joined_after_loss_as(
    w: &World,
    next: &ScriptedDispatch,
    name: &str,
    storage: Arc<dyn pubky_dispatch_client::store::StateStore>,
    scopes: paykit_sdk::RequestedScopes,
) -> Paykit {
    let request = w.approve(&w.alice, name, &scopes);
    next.deliver_identity(&w.homeserver.identity_doc(&w.alice_id()).unwrap())
        .unwrap();
    let mut app = Paykit::join(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        request,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    for _ in 0..2 {
        app.receive(None).await.unwrap();
    }
    crate::common::finish_listing(&mut app).await;
    app.receive(None).await.unwrap();
    app
}

#[tokio::test]
async fn test_floor_rewrite_after_a_loss_once_for_every_app() {
    // Paykit wire 5.6, Rewriting the floor: after the loss the wallet's receive rewrites the
    // floor to its loss bound; the phone, following the loss after it, reads a floor at no
    // lower bound than its own and writes nothing. A request from before the loss is never
    // paid automatically; one dated after the rewritten floor is.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let before = request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    w.clock.advance_ms(60_000);
    let next = declare_loss(&w);
    let until = follow_loss(&mut wallet).await;
    let floor = shared_floor(&wallet).await.expect("the floor, rewritten");
    assert!(floor >= until + CLOCK_TOLERANCE_MS, "{floor} {until}");
    let written = floor_revision(&w, &wallet, &next);
    assert!(written.is_some());
    follow_loss(&mut phone).await;
    phone.receive(None).await.unwrap();
    assert_eq!(floor_revision(&w, &phone, &next), written);
    assert_eq!(shared_floor(&phone).await, Some(floor));
    // Nothing from before the loss goes automatically.
    for app in [&mut wallet, &mut phone] {
        let outcome = app
            .pay_request_automatically(&before, PayOptions::default())
            .await
            .outcome;
        assert!(held(&outcome), "{outcome:?}");
    }
    assert_eq!(executions(&w), 0);
    // A request dated after the rewritten floor does.
    past_the_floor(&w, floor);
    let later = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    phone.receive(None).await.unwrap();
    let paid = phone
        .pay_request_automatically(&later, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(executions(&w), 1);
    // Later receives leave the floor as it is.
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    assert_eq!(floor_revision(&w, &wallet, &next), written);
}

#[tokio::test]
async fn test_floor_rewrite_not_written_by_an_app_without_pay() {
    // Paykit wire 5.6, Rewriting the floor: only an app holding `paykit_pay` rewrites the
    // floor. A contacts app follows the loss and writes nothing; the wallet's next receive
    // writes it.
    let w = World::new();
    let mut contacts = w
        .join_with(
            &w.alice,
            "contacts",
            paykit_sdk::AppScopes::new()
                .manage_contacts()
                .build()
                .unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    let mut wallet = w.wallet("wallet").await;
    w.clock.advance_ms(60_000);
    let next = declare_loss(&w);
    contacts.app_mut().refresh_identity().await.unwrap();
    for _ in 0..4 {
        contacts.receive(None).await.unwrap();
    }
    assert!(contacts.app().own_identity().body().recovery_from.is_some());
    assert_eq!(floor_revision(&w, &contacts, &next), None);
    follow_loss(&mut wallet).await;
    assert!(floor_revision(&w, &wallet, &next).is_some());
}

#[tokio::test]
async fn test_floor_rewrite_not_needed_after_a_key_change_without_loss() {
    // Paykit wire 5.6, Rewriting the floor: a key change in place declares no loss, so the
    // floor isn't rewritten, and a new request goes automatically.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let changed = w.alice.dispatch().change_key_into([74; 32]);
    w.router.add_dispatch(crate::common::ALICE_ORIGIN, &changed);
    let current = w
        .alice
        .sign_next(|body| {
            body.generation += 1;
            body.inbox = Inbox::new(crate::common::ALICE_ORIGIN, changed.service_key());
        })
        .unwrap();
    assert_eq!(current.body().recovery_from, None);
    changed.deliver_identity(&current).unwrap();
    wallet.app_mut().refresh_identity().await.unwrap();
    wallet.app_mut().follow_provider().await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.app().own_identity().generation(),
        current.generation()
    );
    assert_eq!(floor_revision(&w, &wallet, &changed), None);
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_request_automatically(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(executions(&w), 1);
}

#[tokio::test]
async fn test_floor_rewrite_statement_lifts_no_automatic_payment() {
    // Paykit spec 7.3; Paykit wire 5.6: the user's statement that a request from before the
    // loss wasn't paid ends its doubt for a payment by hand. It is still dated before the
    // rewritten floor, so it is never paid automatically.
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut wallet).await;
    let doubt = doubt_of(
        &wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
    );
    wallet
        .confirm_not_paid_before_loss(
            &doubt.obligation,
            &doubt.before_loss.unwrap(),
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    let outcome = wallet
        .pay_request_automatically(&request, PayOptions::default())
        .await
        .outcome;
    assert!(held(&outcome), "{outcome:?}");
    assert_eq!(executions(&w), 0);
}

#[tokio::test]
async fn test_floor_rewrite_again_after_a_second_loss() {
    // Paykit wire 5.6, Rewriting the floor: a second loss needs the floor rewritten again,
    // past that loss's window.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut wallet).await;
    let first = shared_floor(&wallet).await.unwrap();
    past_the_floor(&w, first);
    w.clock.advance_ms(60_000);
    declare_second_loss(&w);
    let until = follow_loss(&mut wallet).await;
    let second = shared_floor(&wallet).await.unwrap();
    assert!(second > first && second >= until + CLOCK_TOLERANCE_MS);
}

#[tokio::test]
async fn test_floor_rewrite_corrects_a_low_floor_written_after_the_loss() {
    // Paykit wire 5.6, Rewriting the floor: after the wallet rewrote the floor, the phone
    // writes a lower floor at the new service, as an old write signed again there would. The
    // wallet's next receive finds the floor below its loss bound, whoever wrote it, and
    // rewrites it.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    w.clock.advance_ms(60_000);
    let next = declare_loss(&w);
    let until = follow_loss(&mut wallet).await;
    follow_loss(&mut phone).await;
    let rewritten = shared_floor(&phone).await.unwrap();
    phone
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(1)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    let low = floor_revision(&w, &phone, &next);
    w.clock.advance_ms(1_000);
    wallet.receive(None).await.unwrap();
    assert_ne!(floor_revision(&w, &wallet, &next), low);
    let corrected = shared_floor(&wallet).await.unwrap();
    assert!(
        corrected >= until + CLOCK_TOLERANCE_MS,
        "{corrected} {until}"
    );
    assert!(corrected >= rewritten, "{corrected} {rewritten}");
}

#[tokio::test]
async fn test_floor_rewrite_bound_over_a_floor_raised_at_the_lost_service() {
    // Paykit wire 5.6, Rewriting the floor, in seconds with a tolerance of 300: a loss
    // declared at 9710, its window ending 35 minutes later at 11810 (Dispatch spec 12.6,
    // Residual risk), so a loss bound of 12110, and a floor of 10580 another app raised at
    // the lost service, written again at the new one. The wallet rewrites it to at least
    // 12110, and a request created at 10700 opens `manual_only`.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    // A request before the loss makes the seller a counterparty the loss carries.
    request_from(&mut shop, w.alice_id(), draft("9", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    w.clock.advance_ms(60_000);
    let next = declare_loss(&w);
    follow_loss(&mut phone).await;
    let declared = kept_loss(&phone).await.declared_at_ms();
    let at = |seconds: u64| declared + (seconds - 9_710) * 1_000;
    assert_eq!(CLOCK_TOLERANCE_MS, 300_000);
    assert_eq!(kept_loss(&phone).await.uncertain_until_ms(), at(11_810));
    phone
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(at(10_580))
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    let raised = floor_revision(&w, &phone, &next);
    follow_loss(&mut wallet).await;
    assert_eq!(kept_loss(&wallet).await.uncertain_until_ms(), at(11_810));
    assert_ne!(floor_revision(&w, &wallet, &next), raised);
    let floor = shared_floor(&wallet).await.expect("the floor, rewritten");
    assert!(floor >= at(12_110), "{floor}");
    w.clock.advance_ms(at(10_700) - w.clock.now_ms());
    let request = request_from(&mut shop, w.alice_id(), draft("0", at(10_700))).await;
    wallet.receive(None).await.unwrap();
    let outcome = wallet
        .pay_request_automatically(&request, PayOptions::default())
        .await
        .outcome;
    assert!(held(&outcome), "{outcome:?}");
    assert_eq!(executions(&w), 0);
}

#[tokio::test]
async fn test_floor_rewrite_request_past_the_bound_pays_automatically() {
    // Paykit wire 5.6, Rewriting the floor, in seconds with a tolerance of 300: a loss
    // declared at 10000, its window ending 35 minutes later at 12100 (Dispatch spec 12.6,
    // Residual risk), rewritten to 12400. A request created at 12680, below 12700, opens
    // `manual_only`; one created and accepted at 12780 isn't held by the floor and is paid
    // automatically.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    // A request before the loss makes the seller a counterparty the loss carries.
    request_from(&mut shop, w.alice_id(), draft("9", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut wallet).await;
    let declared = kept_loss(&wallet).await.declared_at_ms();
    let at = |seconds: u64| declared + (seconds - 10_000) * 1_000;
    assert_eq!(CLOCK_TOLERANCE_MS, 300_000);
    assert_eq!(shared_floor(&wallet).await, Some(at(12_400)));
    w.clock.advance_ms(at(12_680) - w.clock.now_ms());
    let below = request_from(&mut shop, w.alice_id(), draft("0", at(12_680))).await;
    wallet.receive(None).await.unwrap();
    let outcome = wallet
        .pay_request_automatically(&below, PayOptions::default())
        .await
        .outcome;
    assert!(held(&outcome), "{outcome:?}");
    w.clock.advance_ms(at(12_780) - w.clock.now_ms());
    let after = request_from(&mut shop, w.alice_id(), draft("1", at(12_780))).await;
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_request_automatically(&after, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(executions(&w), 1);
}

#[tokio::test]
async fn test_floor_rewrite_waits_for_the_declaration_time_then_writes() {
    // Paykit wire 5.6, Rewriting the floor: while the follow of a loss stops before its
    // declaration time is known, the loss bound is unknown and nothing is written; the next
    // receive ends the step, and the rewrite then goes, at no less than the end of the loss's
    // window plus the tolerance.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(60_000);
    let next = declare_loss(&w);
    next.fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
        path: "/ops".into(),
        after: 0,
    });
    wallet.app_mut().refresh_identity().await.unwrap();
    assert!(wallet.receive(None).await.is_err());
    let info = wallet.app().recovery_info().await.unwrap().unwrap();
    assert!(!info.steps_done, "{info:?}");
    assert_eq!(info.loss.declared_at_ms, 0);
    assert_eq!(floor_revision(&w, &wallet, &next), None);
    follow_loss(&mut wallet).await;
    let declared = kept_loss(&wallet).await.declared_at_ms();
    assert_ne!(declared, 0);
    assert!(floor_revision(&w, &wallet, &next).is_some());
    let floor = shared_floor(&wallet).await.expect("the floor, rewritten");
    assert!(
        floor >= declared + LOSS_WINDOW_MS + CLOCK_TOLERANCE_MS,
        "{floor} {declared}"
    );
}

/// A transport over [`crate::common::ReadHook`] that counts the `409 conflict` answers to
/// operation batches.
struct Conflicts {
    inner: Arc<crate::common::ReadHook>,
    seen: std::sync::atomic::AtomicUsize,
    sent: std::sync::Mutex<Vec<String>>,
}

impl pubky_dispatch_client::transport::Transport for Conflicts {
    fn sleep(&self, ms: u64) -> pubky_dispatch_client::transport::BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(
        &self,
        request: pubky_dispatch_client::transport::Request,
    ) -> pubky_dispatch_client::transport::BoxFuture<
        '_,
        Result<
            pubky_dispatch_client::transport::Response,
            pubky_dispatch_client::error::TransportError,
        >,
    > {
        let batch = request.method == "POST" && request.path_and_query.contains("/ops");
        self.sent
            .lock()
            .unwrap()
            .push(format!("{} {}", request.method, request.path_and_query));
        Box::pin(async move {
            let answer = self.inner.send(request).await;
            if batch && answer.as_ref().is_ok_and(|answer| answer.status == 409) {
                self.seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            answer
        })
    }
}

#[tokio::test]
async fn test_floor_rewrite_app_that_loses_the_race_writes_nothing_more() {
    // Paykit wire 5.6, Rewriting the floor: both apps follow the loss. Right after the
    // phone reads the floor record, before its rewrite, the wallet rewrites the floor, so the phone's
    // view is stale by construction and its write meets `409 conflict`. The phone reads the
    // floor again, finds it no longer needs rewriting, and writes nothing more.
    let w = World::new();
    let wallet = w.wallet("wallet").await;
    let reads = Arc::new(crate::common::ReadHook::new(Arc::clone(&w.router)));
    let conflicts = Arc::new(Conflicts {
        inner: Arc::clone(&reads),
        seen: std::sync::atomic::AtomicUsize::new(0),
        sent: std::sync::Mutex::new(Vec::new()),
    });
    let mut phone = Box::pin(w.join_through(
        &w.alice,
        "phone",
        paykit_sdk::AppScopes::new().pay().build().unwrap(),
        PaykitConfig::default(),
        store(),
        Arc::clone(&conflicts) as Arc<dyn pubky_dispatch_client::transport::Transport>,
    ))
    .await;
    phone.receive(None).await.unwrap();
    w.clock.advance_ms(60_000);
    let next = declare_loss(&w);
    phone.app_mut().refresh_identity().await.unwrap();
    conflicts.sent.lock().unwrap().clear();
    let (wrote, written) = std::sync::mpsc::channel();
    let floor_key = phone.app().record_key(&floor_record(&w)).unwrap();
    let at = Arc::clone(&next);
    reads.after_read("/records/", move || {
        let mut wallet = wallet;
        // The wallet runs on its own thread while the phone waits for its answer.
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(async move { follow_loss(&mut wallet).await })
        })
        .join()
        .unwrap();
        assert!(wrote
            .send(at.record(&floor_key).map(|held| held.revision))
            .is_ok());
    });
    follow_loss(&mut phone).await;
    assert!(reads.fired());
    let written = written.try_recv().unwrap();
    assert!(written.is_some());
    assert_eq!(
        conflicts.seen.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "{:?}",
        conflicts.sent.lock().unwrap()
    );
    phone.receive(None).await.unwrap();
    assert_eq!(floor_revision(&w, &phone, &next), written);
}

/// The time `app`, added after the loss, keeps as the end of the loss's window.
async fn added_until(app: &Paykit) -> u64 {
    kept_loss(app).await.uncertain_until_ms()
}

#[tokio::test]
async fn test_floor_rewrite_app_added_after_the_loss_keeps_its_own_window() {
    // Paykit spec 7.3, an app added after a loss: the laptop joins after the wallet rewrote
    // the floor. It keeps the end of the loss's window from the first service time it
    // verified, plus the residual window (Dispatch spec 12.6, Residual risk), whatever
    // floor it reads. A request dated before it is in doubt there; one after it plus the
    // tolerance goes automatically. The time is kept across a restart and a restore.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.clock.advance_ms(60_000);
    let next = declare_loss(&w);
    follow_loss(&mut wallet).await;
    let floor = shared_floor(&wallet).await.unwrap();
    past_the_floor(&w, floor);
    let joined_from = w.clock.now_ms();
    let laptop_store = store();
    let mut laptop = joined_after_loss_on(&w, &next, "laptop", Arc::clone(&laptop_store)).await;
    let joined_to = w.clock.now_ms();
    laptop.app_mut().invite(&w.bob_id()).await.unwrap();
    shop.app_mut()
        .identity_of(&w.alice_id(), true)
        .await
        .unwrap();
    let window = LOSS_WINDOW_MS;
    let until = added_until(&laptop).await;
    assert!(
        (joined_from + window..=joined_to + window).contains(&until),
        "{until}"
    );
    // The laptop rewrites nothing for the loss.
    let written = floor_revision(&w, &laptop, &next);
    assert_eq!(written, floor_revision(&w, &wallet, &next));

    // Dated after the floor but before the laptop's window ends: in doubt, not paid.
    let early = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    laptop.receive(None).await.unwrap();
    doubt_of(
        &laptop
            .pay_request(&early, PayOptions::default())
            .await
            .outcome,
    );
    let outcome = laptop
        .pay_request_automatically(&early, PayOptions::default())
        .await
        .outcome;
    assert!(outcome.is_err(), "{outcome:?}");
    assert_eq!(executions(&w), 0);

    // Kept across a restart.
    let app_id = laptop.app_id();
    drop(laptop);
    let mut laptop = w
        .load_on_clock(&w.alice, laptop_store, app_id, Arc::clone(&w.clock))
        .await;
    laptop.receive(None).await.unwrap();
    assert_eq!(added_until(&laptop).await, until);

    // Dated after it plus the tolerance: paid automatically.
    past_the_floor(&w, until);
    let later = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    laptop.receive(None).await.unwrap();
    assert_eq!(added_until(&laptop).await, until);
    let paid = laptop
        .pay_request_automatically(&later, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(executions(&w), 1);
    assert_eq!(floor_revision(&w, &laptop, &next), written);

    // Restored on a fresh device from its backup, it keeps the same time.
    let backup = laptop.backup().await.unwrap();
    drop(laptop);
    let restored = Box::pin(Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    ))
    .await
    .unwrap();
    assert_eq!(added_until(&restored).await, until);
}

#[tokio::test]
async fn test_floor_rewrite_app_added_before_any_rewrite_writes_nothing() {
    // Paykit spec 7.3; Paykit wire 5.6, Rewriting the floor: the laptop joins after the loss,
    // before any app rewrote the floor. It keeps no loss bound, so it never rewrites the
    // floor for the loss; its own window holds what the loss may hide.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(60_000);
    let next = declare_loss(&w);
    drop(wallet);
    let joined_from = w.clock.now_ms();
    let mut laptop = joined_after_loss(&w, &next, "laptop").await;
    laptop.receive(None).await.unwrap();
    assert_eq!(floor_revision(&w, &laptop, &next), None);
    assert!(added_until(&laptop).await >= joined_from + LOSS_WINDOW_MS);
}

#[tokio::test]
async fn test_floor_rewrite_app_added_after_a_loss_takes_the_later_window_of_a_second() {
    // Paykit spec 7.3; Paykit wire 5.6, Rewriting the floor: the laptop joins after a loss
    // and keeps its join-time window. It then follows a second loss, whose window ends as
    // long after its later declaration (Dispatch spec 12.6, Residual risk): it keeps that
    // one, and, having followed a loss, rewrites the floor to its end plus the tolerance.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(60_000);
    let next = declare_loss(&w);
    drop(wallet);
    let mut laptop = joined_after_loss(&w, &next, "laptop").await;
    let joined = added_until(&laptop).await;
    assert_eq!(floor_revision(&w, &laptop, &next), None);
    w.clock.advance_ms(60_000);
    let later = declare_second_loss(&w);
    let second = super::follow_generation(&mut laptop).await;
    assert!(second > joined, "{second} {joined}");
    assert_eq!(follow_loss(&mut laptop).await, second);
    assert_eq!(added_until(&laptop).await, second);
    let floor = shared_floor(&laptop).await.expect("the floor, rewritten");
    assert!(floor >= second + CLOCK_TOLERANCE_MS, "{floor} {second}");
    assert!(floor_revision(&w, &laptop, &later).is_some());
}

/// Which of alice's apps pays a request dated inside a provider loss's window.
#[derive(Clone, Copy, Debug)]
enum Payer {
    /// The wallet that followed the loss, and rewrote the floor over the request.
    Followed,
    /// A laptop added after the wallet rewrote the floor; the request is dated after that
    /// floor, inside the laptop's own window.
    AddedAfterTheRewrite,
    /// A laptop added before any app rewrote the floor; the request is dated inside its
    /// window.
    AddedWithNoRewrite,
}

const PAYERS: [Payer; 3] = [
    Payer::Followed,
    Payer::AddedAfterTheRewrite,
    Payer::AddedWithNoRewrite,
];

/// The payer app `payer` names, holding `paykit_pay` and `paykit_allowance_execute`; bob's
/// shop, which sends requests and takes Allowances; and bob's request, dated inside the loss's
/// window as the payer keeps it.
async fn request_in_the_window(
    w: &World,
    payer: Payer,
) -> (Paykit, Paykit, paykit_sdk::RequestRef) {
    // The payment method's history, which an Allowance reads.
    w.rail.set_history_payer(w.alice_id());
    let scopes = || {
        paykit_sdk::AppScopes::new()
            .pay()
            .allowance_execute()
            .build()
            .unwrap()
    };
    let mut wallet = w
        .join_with(&w.alice, "wallet", scopes(), Default::default(), store())
        .await;
    let mut shop = w
        .join(
            &w.bob,
            "shop",
            paykit_sdk::AppScopes::new()
                .allowance()
                .request()
                .build()
                .unwrap(),
        )
        .await;
    wallet.app_mut().invite(&shop.identity()).await.unwrap();
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    if let Payer::Followed = payer {
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        w.clock.advance_ms(60_000);
        declare_loss(w);
        follow_loss(&mut wallet).await;
        wallet.app_mut().invite(&shop.identity()).await.unwrap();
        shop.app_mut()
            .identity_of(&w.alice_id(), true)
            .await
            .unwrap();
        return (wallet, shop, request);
    }
    w.clock.advance_ms(60_000);
    let next = declare_loss(w);
    if let Payer::AddedAfterTheRewrite = payer {
        follow_loss(&mut wallet).await;
        let floor = shared_floor(&wallet).await.unwrap();
        past_the_floor(w, floor);
    }
    drop(wallet);
    let mut laptop = joined_after_loss_as(w, &next, "laptop", store(), scopes()).await;
    laptop.app_mut().invite(&shop.identity()).await.unwrap();
    shop.app_mut()
        .identity_of(&w.alice_id(), true)
        .await
        .unwrap();
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    laptop.receive(None).await.unwrap();
    assert!(w.clock.now_ms() < added_until(&laptop).await, "{payer:?}");
    (laptop, shop, request)
}

/// An Allowance `payer` proposes to `shop`, which accepts it, and `payer` executes.
pub(super) async fn allowance(payer: &mut Paykit, shop: &mut Paykit) -> [u8; 32] {
    let (record, _) = accepted_allowance(payer, shop).await;
    Box::pin(payer.resume_allowance_executor(&record))
        .await
        .unwrap();
    record
}

/// An Allowance `payer` proposes to `shop`, which accepts it: its record and its ID.
pub(super) async fn accepted_allowance(
    payer: &mut Paykit,
    shop: &mut Paykit,
) -> ([u8; 32], paykit_lib::AllowanceId) {
    let terms = paykit_lib::allowances::AllowanceTerms::from_json(&serde_json::json!({
        "asset": "btc", "lifetime_amount_limit": "100", "period_limits": [],
        "per_payment_amount": null, "active_from": null, "expires_at": null,
        "allowed_payment_endpoint_identifiers": null
    }))
    .unwrap();
    let proposal =
        Box::pin(payer.propose_executable_allowance(shop.identity(), terms, UserConfirmed::new()))
            .await
            .unwrap();
    Box::pin(shop.receive(None)).await.unwrap();
    let offer = shop
        .allowances()
        .await
        .unwrap()
        .into_iter()
        .find(|offer| offer.allowance_id == proposal.allowance_id)
        .unwrap();
    Box::pin(shop.accept_allowance(&offer.record))
        .await
        .unwrap();
    Box::pin(payer.receive(None)).await.unwrap();
    (proposal.record, proposal.allowance_id)
}

/// The time past which `payer` holds no request in doubt for the loss and its floor holds
/// none: the end of its window, or the floor it reads, whichever is later.
pub(super) async fn past_the_loss(w: &World, payer: &Paykit) {
    let until = added_until(payer).await;
    past_the_floor(w, shared_floor(payer).await.unwrap_or(0).max(until));
}

#[tokio::test]
async fn test_floor_rewrite_statement_lifts_no_automatic_payment_in_the_window() {
    // Paykit spec 7.3, Consent to one attempt: nothing a user states releases an automatic
    // payment. A request dated inside a loss's window is in doubt; the user's statement that
    // it wasn't paid before the loss lets a payment by hand go, never an automatic one or one
    // under an Allowance, at the wallet that followed the loss and at an app added after it,
    // whether or not the floor was rewritten. A request dated past the window and the floor
    // goes under the Allowance.
    let mut failures = Vec::new();
    for payer in PAYERS {
        let w = World::new();
        let (mut app, mut shop, request) = request_in_the_window(&w, payer).await;
        let key = allowance(&mut app, &mut shop).await;
        let doubt = doubt_of(
            &app.pay_request(&request, PayOptions::default())
                .await
                .outcome,
        );
        app.confirm_not_paid_before_loss(
            &doubt.obligation,
            &doubt.before_loss.unwrap(),
            UserConfirmed::new(),
        )
        .await
        .unwrap();
        let automatic = app
            .pay_request_automatically(&request, PayOptions::default())
            .await
            .outcome;
        if !held(&automatic) {
            failures.push(format!("{payer:?}: automatic {automatic:?}"));
        }
        let under = Box::pin(app.pay_under_allowance(&request, &key))
            .await
            .outcome;
        if !held(&under) {
            failures.push(format!("{payer:?}: under the Allowance {under:?}"));
        }
        if executions(&w) != 0 {
            failures.push(format!("{payer:?}: {} executions", executions(&w)));
            continue;
        }
        let by_hand = app
            .pay_request(&request, PayOptions::default())
            .await
            .outcome;
        if !matches!(by_hand, Ok(PayOutcome::Paid { .. })) {
            failures.push(format!("{payer:?}: by hand {by_hand:?}"));
        }
        past_the_loss(&w, &app).await;
        let later = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
        app.receive(None).await.unwrap();
        let later = Box::pin(app.pay_under_allowance(&later, &key))
            .await
            .outcome;
        if !matches!(later, Ok(PayOutcome::Paid { .. })) {
            failures.push(format!("{payer:?}: later under the Allowance {later:?}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[tokio::test]
async fn test_floor_rewrite_consent_releases_no_repeat_in_the_window() {
    // Paykit spec 7.3, Consent to one attempt: nothing a user consents to releases a repeat.
    // The user pays a request dated inside a loss's window over its doubt; the rail doesn't
    // answer, and has no history to show. A resume doesn't repeat the attempt, at the wallet
    // that followed the loss and at an app added after it.
    let mut failures = Vec::new();
    for payer in PAYERS {
        let w = World::new();
        w.rail.set_declaration(
            paykit_sdk::RailDeclaration::new(
                paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
                paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
            )
            .with_idempotent(true),
        );
        let (mut app, _shop, request) = request_in_the_window(&w, payer).await;
        let doubt = doubt_of(
            &app.pay_request(&request, PayOptions::default())
                .await
                .outcome,
        );
        w.rail.next(paykit_sdk::rail::Behaviour::Hang);
        let outcome = app
            .pay_request(
                &request,
                PayOptions::default().with_may_be_paid_confirmed(doubt),
            )
            .await
            .outcome;
        let Ok(PayOutcome::Pending { attempt_id, .. }) = outcome else {
            failures.push(format!("{payer:?}: by hand {outcome:?}"));
            continue;
        };
        w.clock.advance_ms(60_000);
        app.resume_payments().await.unwrap();
        app.receive(None).await.unwrap();
        app.resume_payments().await.unwrap();
        let calls = w.rail.pay_calls(&attempt_id);
        if calls != 1 {
            failures.push(format!("{payer:?}: {calls} rail calls"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// The recorded loss `app` keeps (`rl`), as stored.
async fn recorded(app: &Paykit) -> Option<Vec<u8>> {
    app.app().protocol_get("paykit", b"rl").await.unwrap()
}

/// The provider loss window `app` keeps (`pl`), as stored.
async fn window(app: &Paykit) -> Option<Vec<u8>> {
    app.app().protocol_get("paykit", b"pl").await.unwrap()
}

/// `app`'s request from bob, dated before the floor `app` reads, isn't paid automatically.
async fn floor_holds_a_new_request(w: &World, app: &mut Paykit, shop: &mut Paykit, amount: &str) {
    let floor = shared_floor(app).await.unwrap();
    assert!(w.clock.now_ms() + CLOCK_TOLERANCE_MS < floor);
    shop.app_mut()
        .identity_of(&w.alice_id(), true)
        .await
        .unwrap();
    let request = request_from(shop, w.alice_id(), draft(amount, w.clock.now_ms())).await;
    crate::common::finish_listing(app).await;
    app.receive(None).await.unwrap();
    let before = executions(w);
    let outcome = app
        .pay_request_automatically(&request, PayOptions::default())
        .await
        .outcome;
    assert!(held(&outcome), "{outcome:?}");
    assert_eq!(executions(w), before);
}

/// The loss bound `app` keeps (`fk`), if any.
async fn bound_kept(app: &Paykit) -> Option<u64> {
    let bytes = app.app().protocol_get("paykit", b"fk").await.unwrap()?;
    let kept: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    kept["d"]["loss_bound_ms"].as_u64()
}

/// Whether `app` keeps a loss bound, at least `first`, the bound it kept before, and at
/// least the end of the window it keeps plus the tolerance (Paykit wire 5.6, Rewriting the
/// floor).
async fn bound_covers_the_window(app: &Paykit, first: u64) -> Result<(), String> {
    let Some(bound) = bound_kept(app).await else {
        return Err(format!("no bound kept, {first} kept before"));
    };
    if bound < first {
        return Err(format!("bound {bound} below the {first} kept before"));
    }
    let window = kept_loss(app).await;
    let least = window.uncertain_until_ms() + CLOCK_TOLERANCE_MS;
    if bound < least {
        return Err(format!("bound {bound} below {least}, window {window:?}"));
    }
    Ok(())
}

#[tokio::test]
async fn test_floor_rewrite_bound_kept_never_below_the_window_kept() {
    // Paykit wire 5.6, Rewriting the floor: the loss bound is the highest end of a window
    // kept plus the tolerance, whatever raised the window. The wallet followed a first loss and keeps a bound. Restored after
    // a second loss, on a fresh device or in place over the installation, from a backup
    // taken before that loss or after the wallet moved to its generation but before its
    // registration measured the loss, every window it keeps then raises the bound with it.
    let mut failures = Vec::new();
    for (in_place, moved) in [(false, false), (true, false), (false, true), (true, true)] {
        let w = World::new();
        let storage = store();
        let mut wallet = w.wallet_on("wallet", Arc::clone(&storage)).await;
        w.clock.advance_ms(60_000);
        declare_loss(&w);
        follow_loss(&mut wallet).await;
        let first = bound_kept(&wallet).await.expect("the first loss's bound");
        let mut backup = wallet.backup().await.unwrap();
        w.clock.advance_ms(10 * 60_000);
        declare_second_loss(&w);
        if moved {
            wallet.app_mut().refresh_identity().await.unwrap();
            backup = wallet.backup().await.unwrap();
        }
        drop(wallet);
        let mut restored = Box::pin(Paykit::restore(
            w.env(
                &w.alice,
                if in_place {
                    Arc::clone(&storage)
                } else {
                    store()
                },
            ),
            PaykitConfig::default(),
            &backup,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        ))
        .await
        .unwrap();
        if let Err(failure) = bound_covers_the_window(&restored, first).await {
            failures.push(format!(
                "in place {in_place}, moved {moved}, restored: {failure}"
            ));
        }
        for step in 0..4 {
            let _ = restored.receive(None).await;
            crate::common::finish_listing(&mut restored).await;
            if let Err(failure) = bound_covers_the_window(&restored, first).await {
                failures.push(format!(
                    "in place {in_place}, moved {moved}, receive {step}: {failure}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[tokio::test]
async fn test_floor_rewrite_in_place_restore_keeps_the_recorded_loss_and_its_window() {
    // Paykit spec 7.3: the recorded loss and the window an app keeps never move earlier,
    // after a restore too. An in-place restore from a backup taken before the loss keeps the
    // installation's; one from a backup taken after the first of two losses keeps the
    // second's, the later window. A fresh device restored from the earlier backup has none
    // until it follows the loss again.
    let w = World::new();
    let storage = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&storage)).await;
    let before = wallet.backup().await.unwrap();
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut wallet).await;
    let first = wallet.backup().await.unwrap();
    w.clock.advance_ms(60_000);
    declare_second_loss(&w);
    follow_loss(&mut wallet).await;
    let (kept, kept_window) = (recorded(&wallet).await, window(&wallet).await);
    assert!(kept.is_some() && kept_window.is_some());
    drop(wallet);
    for backup in [&before, &first] {
        let restored = Box::pin(Paykit::restore(
            w.env(&w.alice, Arc::clone(&storage)),
            PaykitConfig::default(),
            backup,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        ))
        .await
        .unwrap();
        assert_eq!(recorded(&restored).await, kept);
        assert_eq!(window(&restored).await, kept_window);
    }
    let fresh = Box::pin(Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &before,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    ))
    .await
    .unwrap();
    assert_eq!(recorded(&fresh).await, None);
}

#[tokio::test]
async fn test_floor_rewrite_recorded_loss_kept_through_a_key_change_and_a_second_loss() {
    // Paykit spec 7.3, 8.1: a key change in place after a loss keeps the recorded loss and
    // its window, and the floor rewritten for it; a second loss raises them and rewrites the
    // floor again, which holds a request dated before it.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(60_000);
    let next = declare_loss(&w);
    follow_loss(&mut wallet).await;
    let (kept, kept_window) = (recorded(&wallet).await, window(&wallet).await);
    let floor = shared_floor(&wallet).await.unwrap();
    let changed = next.change_key_into([75; 32]);
    w.router
        .add_dispatch(pubky_dispatch_client::testing::DISPATCH_ORIGIN, &changed);
    let current = w
        .alice
        .sign_next(|body| {
            body.generation += 1;
            body.inbox = Inbox::new(
                pubky_dispatch_client::testing::DISPATCH_ORIGIN,
                changed.service_key(),
            );
        })
        .unwrap();
    assert!(current.body().recovery_from.unwrap() < current.generation() - 1);
    changed.deliver_identity(&current).unwrap();
    wallet.app_mut().refresh_identity().await.unwrap();
    wallet.app_mut().follow_provider().await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, kept);
    assert_eq!(window(&wallet).await, kept_window);
    assert!(shared_floor(&wallet).await.unwrap() >= floor);
    floor_holds_a_new_request(&w, &mut wallet, &mut shop, "1").await;
    w.clock.advance_ms(60_000);
    declare_second_loss(&w);
    follow_loss(&mut wallet).await;
    assert!(
        kept_loss(&wallet).await.uncertain_until_ms() > {
            let first: serde_json::Value = serde_json::from_slice(&kept_window.unwrap()).unwrap();
            first["d"]["uncertain_until_ms"].as_u64().unwrap()
        }
    );
    floor_holds_a_new_request(&w, &mut wallet, &mut shop, "2").await;
}

#[tokio::test]
async fn test_floor_rewrite_recorded_loss_kept_across_a_scope_change() {
    // Paykit spec 7.3; Paykit wire 5.6, Raising: the recorded loss and its window stay
    // through a renewal to other scopes, as does the floor rewritten for the loss.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(60_000);
    let next = declare_loss(&w);
    follow_loss(&mut wallet).await;
    let before = recorded(&wallet).await;
    let kept_window = window(&wallet).await;
    let floor = shared_floor(&wallet).await.unwrap();
    assert!(before.is_some());
    let first = wallet.app().cert().clone();
    let scopes = paykit_sdk::AppScopes::new()
        .pay()
        .request()
        .build()
        .unwrap();
    let names: Vec<&str> = scopes.scopes.iter().map(String::as_str).collect();
    let wider = pubky_dispatch_client::testing::issue_cert(
        w.alice.identity().key(),
        &w.alice.identity().app_keys("wallet"),
        &pubky_dispatch_client::testing::AppSpec::new(&names).with_permissions(&scopes.permissions),
        w.clock.now_ms() + 1_000,
    )
    .unwrap();
    next.signer_op(pubky_dispatch_core::ops::OpKind::CertPut {
        target_app_id: me,
        cert: wider.signed().clone(),
    })
    .unwrap();
    // The signer stores a bundle with the scope keys the renewed certificate needs.
    let epoch = next.identity_doc().unwrap().data_epoch();
    for part in pubky_dispatch_core::records::seal_bundle_parts(
        w.alice.identity().key(),
        &wider,
        1,
        epoch,
        &|scope| crate::common::spec().has_keys(scope),
    )
    .unwrap()
    {
        next.signer_op(pubky_dispatch_core::ops::OpKind::KeyBundlePut(
            pubky_dispatch_core::ops::KeyBundlePut {
                target_app_id: me,
                bundle: part.bundle,
                first_epoch: part.first_epoch,
                last_epoch: part.last_epoch,
            },
        ))
        .unwrap();
    }
    let _ = wallet.receive(None).await;
    let doc = w
        .alice
        .sign_next(|body| {
            body.apps.retain(|listed| listed.app_id != me);
            body.apps.push(pubky_dispatch_core::records::ListedApp {
                app_id: me,
                cert: wider.hash(),
            });
            body.renewed
                .push(pubky_dispatch_core::records::RenewedCert {
                    app_id: me,
                    cert: first.hash(),
                    until: None,
                });
        })
        .unwrap();
    next.deliver_identity(&doc).unwrap();
    for _ in 0..3 {
        let _ = wallet.receive(None).await;
    }
    assert_eq!(wallet.app().cert().hash(), wider.hash());
    assert_eq!(recorded(&wallet).await, before);
    assert_eq!(window(&wallet).await, kept_window);
    assert!(shared_floor(&wallet).await.unwrap() >= floor);
}

#[tokio::test]
async fn test_floor_rewrite_carries_the_highest_of_the_floor_seen_and_the_raise_owed() {
    // Paykit wire 5.6, Rewriting the floor: the rewrite writes the highest of the floor the
    // app has seen, any raise it owes and the service time of its latest read plus the
    // tolerance. The wallet saw a floor an hour ahead and owes a raise two hours ahead, then
    // the record stops reading; its receive writes the raise's time, the highest.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut other = w
        .join(
            &w.alice,
            "other",
            paykit_sdk::AppScopes::new()
                .pay()
                .contacts()
                .build()
                .unwrap(),
        )
        .await;
    let seen = w.clock.now_ms() + 3_600_000;
    let owed = w.clock.now_ms() + 2 * 3_600_000;
    other
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(seen)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(shared_floor(&wallet).await, Some(seen));
    other
        .app_mut()
        .put_record(&floor_record(&w), br#"{"v":1}"#, Vec::new())
        .await
        .unwrap();
    let pending = serde_json::json!({ "v": 11, "d": {
        "to_ms": owed,
        "senders": [w.bob_id()]
    } });
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: b"bf".to_vec(),
                value: serde_json::to_vec(&pending).unwrap(),
            }],
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    assert!(wallet
        .app()
        .protocol_get("paykit", b"bf")
        .await
        .unwrap()
        .is_none());
    other.receive(None).await.unwrap();
    assert_eq!(shared_floor(&other).await, Some(owed));
}

/// What `outcome` is: `ok`, or the error.
fn told<T>(outcome: &paykit_sdk::Result<T>) -> String {
    match outcome {
        Ok(_) => "ok".into(),
        Err(error) => format!("{error:?}"),
    }
}

/// Alice's wallet on `storage`, which has seen the floor another own app wrote, and the
/// value an earlier build kept of that floor (`fk`), with its divergence flag.
async fn wallet_with_a_floor_seen(
    w: &World,
    storage: Arc<dyn pubky_dispatch_client::store::StateStore>,
) -> (Paykit, serde_json::Value) {
    let mut wallet = w.wallet_on("wallet", storage).await;
    let mut other = w
        .join(
            &w.alice,
            "other",
            paykit_sdk::AppScopes::new()
                .pay()
                .contacts()
                .build()
                .unwrap(),
        )
        .await;
    other
        .app_mut()
        .put_record(
            &floor_record(w),
            &paykit_lib::records::BlockFloorRecord::new(w.clock.now_ms())
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    let kept: serde_json::Value = serde_json::from_slice(
        &wallet
            .app()
            .protocol_get("paykit", b"fk")
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let earlier = serde_json::json!({ "v": kept["v"], "d": {
        "seen_ms": kept["d"]["seen_ms"],
        "live_in": kept["d"]["live_in"],
        "divergent": false,
    } });
    (wallet, earlier)
}

#[tokio::test]
async fn test_floor_rewrite_state_of_an_earlier_build_refused() {
    // State an earlier build kept and this one doesn't write isn't read: the floor kept with
    // its divergence flag (`fk`), and the notice of the floor's hold, are refused as the
    // app's own state not reading, never taken for something else. The floor kept is read by
    // every receive, a load and a backup, so each is refused, and an in-place restore over it
    // too; a restore on a fresh device is the way on. The notice is read only by the
    // notices and a backup; an in-place restore from a backup replaces it.
    let mut seen = Vec::new();
    for name in ["fk", "notice"] {
        let w = World::new();
        let storage = store();
        let (mut wallet, earlier) = wallet_with_a_floor_seen(&w, Arc::clone(&storage)).await;
        let (key, value) = if name == "fk" {
            (b"fk".to_vec(), earlier)
        } else {
            (
                b"nt/floor_held".to_vec(),
                serde_json::json!({ "v": earlier["v"], "d": {
                    "kind": "block_floor_held", "attempt_id": null, "msg_id": null,
                    "counterparty": null, "request_hash": null,
                    "raised_at_ms": w.clock.now_ms(), "acknowledged": false,
                } }),
            )
        };
        let clean = wallet.backup().await.unwrap();
        wallet
            .app_mut()
            .protocol_commit(
                "paykit",
                &[pubky_dispatch_client::app::LocalWrite::Put {
                    key: key.clone(),
                    value: serde_json::to_vec(&value).unwrap(),
                }],
            )
            .await
            .unwrap();
        seen.push(format!(
            "{name} receive: {}",
            told(&wallet.receive(None).await)
        ));
        seen.push(format!("{name} notices: {}", told(&wallet.notices().await)));
        let backup = wallet.backup().await;
        seen.push(format!("{name} backup: {}", told(&backup)));
        let app_id = wallet.app_id();
        drop(wallet);
        let loaded = Box::pin(Paykit::load(
            w.env(&w.alice, Arc::clone(&storage)),
            PaykitConfig::default(),
            app_id,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        ))
        .await;
        seen.push(format!("{name} load: {}", told(&loaded)));
        if let Ok(mut loaded) = loaded {
            seen.push(format!(
                "{name} loaded receive: {}",
                told(&loaded.receive(None).await)
            ));
        }
        if let Ok(backup) = backup {
            let restored = Box::pin(Paykit::restore(
                w.env(&w.alice, store()),
                PaykitConfig::default(),
                &backup,
                Arc::clone(&w.rail) as Arc<dyn Rail>,
                w.timer(),
            ))
            .await;
            seen.push(format!("{name} restore: {}", told(&restored)));
        }
        let in_place = Box::pin(Paykit::restore(
            w.env(&w.alice, Arc::clone(&storage)),
            PaykitConfig::default(),
            &clean,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        ))
        .await;
        seen.push(format!(
            "{name} in-place restore over it: {}",
            told(&in_place)
        ));
    }
    let corrupt = "Client(Store(Corrupt))";
    assert_eq!(
        seen,
        [
            format!("fk receive: {corrupt}"),
            "fk notices: ok".into(),
            format!("fk backup: {corrupt}"),
            format!("fk load: {corrupt}"),
            "fk in-place restore over it: Client(InvalidData(\"the backup layer of `paykit`: \
             invalid retained block floor hold\"))"
                .into(),
            "notice receive: ok".into(),
            format!("notice notices: {corrupt}"),
            "notice backup: Client(InvalidData(\"the backup layer of `paykit`: Paykit's local \
             state in the backup holds a key the SDK doesn't write\"))"
                .into(),
            "notice load: ok".into(),
            "notice loaded receive: ok".into(),
            "notice in-place restore over it: ok".into(),
        ]
    );
}

#[tokio::test]
async fn test_floor_rewrite_payment_without_a_request_goes_after_a_loss() {
    // Paykit spec 7.3, 8.1: a payment without a request has no obligation a loss leaves in
    // doubt and no request the floor dates, so it goes after a loss as before it.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut wallet).await;
    crate::public::publish(
        &w,
        serde_json::json!({
            "capabilities": { "endpoint_identifiers": ["btc-lightning-bolt12"] },
            "public_endpoints": { "btc-lightning-bolt12": "lno1tips" }
        }),
        Some(w.clock.now_ms() + 30 * 24 * 3_600_000),
    );
    let payment = paykit_sdk::UnrequestedPayment::new(w.bob_id(), crate::common::btc("0.001"))
        .with_options(
            PayOptions::default().with_mode(paykit_sdk::PaymentMode::Public(UserConfirmed::new())),
        );
    let paid = wallet.pay_without_request(payment).await.outcome.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(executions(&w), 1);
}

/// Alice's wallet on `storage`, its provider lost and every evidence upload unanswered, so
/// its recovery waits at the upload step with the loss's window known from its registration
/// (Dispatch spec 12.6).
async fn wallet_waiting_at_upload(
    w: &World,
    storage: Arc<dyn pubky_dispatch_client::store::StateStore>,
) -> Paykit {
    let mut wallet = w.wallet_on("wallet", storage).await;
    w.clock.advance_ms(60_000);
    let next = declare_loss(w);
    for _ in 0..64 {
        next.fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/recovery/upload".into(),
            after: 0,
        });
    }
    wallet.app_mut().refresh_identity().await.unwrap();
    for _ in 0..2 {
        let _ = wallet.receive(None).await;
    }
    let info = wallet.app().recovery_info().await.unwrap().unwrap();
    assert_eq!(info.step, pubky_dispatch_client::app::RecoveryStep::Upload);
    assert!(info.loss.declared_at_ms > 0);
    wallet
}

#[tokio::test]
async fn test_floor_rewrite_backup_during_a_recovery_keeps_the_window_known() {
    // Paykit spec 7.3: the window an app knows is kept, in its backup too. A backup taken
    // while the recovery waits at its upload step carries the window the registration
    // measured; restored on a fresh store or in place, the app keeps that window and not
    // one it would take as an app added after the loss.
    for in_place in [false, true] {
        let w = World::new();
        let storage = store();
        let mut wallet = wallet_waiting_at_upload(&w, Arc::clone(&storage)).await;
        let info = wallet.app().recovery_info().await.unwrap().unwrap();
        let backup = wallet.backup().await.unwrap();
        drop(wallet);
        w.clock.advance_ms(60_000);
        let target = if in_place {
            Arc::clone(&storage)
        } else {
            store()
        };
        let mut restored = Box::pin(Paykit::restore(
            w.env(&w.alice, target),
            PaykitConfig::default(),
            &backup,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        ))
        .await
        .unwrap();
        let _ = restored.receive(None).await;
        let kept = kept_loss(&restored).await;
        assert_eq!(
            (kept.generation(), kept.declared_at_ms()),
            (info.loss.generation, info.loss.declared_at_ms),
            "in place: {in_place}"
        );
        assert!(
            kept.uncertain_until_ms() >= info.loss.uncertain_until_ms,
            "in place: {in_place}"
        );
    }
}

#[tokio::test]
async fn test_floor_rewrite_backup_after_an_in_place_restore_restores() {
    // Paykit spec 7.3: an in-place restore keeps the installation's newer loss over an older
    // backup's generation, until the app follows the losses again. A backup taken then
    // restores, on a fresh store and in place, and keeps that loss and its window.
    let w = World::new();
    let storage = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&storage)).await;
    let before = wallet.backup().await.unwrap();
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut wallet).await;
    let first = wallet.backup().await.unwrap();
    w.clock.advance_ms(60_000);
    declare_second_loss(&w);
    follow_loss(&mut wallet).await;
    let (kept, kept_window) = (recorded(&wallet).await, window(&wallet).await);
    drop(wallet);
    for (generation, older) in [(1, &before), (2, &first)] {
        let mut restored = Box::pin(Paykit::restore(
            w.env(&w.alice, Arc::clone(&storage)),
            PaykitConfig::default(),
            older,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        ))
        .await
        .unwrap();
        let again = restored.backup().await.unwrap();
        drop(restored);
        for in_place in [false, true] {
            let target = if in_place {
                Arc::clone(&storage)
            } else {
                store()
            };
            let back = Box::pin(Paykit::restore(
                w.env(&w.alice, target),
                PaykitConfig::default(),
                &again,
                Arc::clone(&w.rail) as Arc<dyn Rail>,
                w.timer(),
            ))
            .await;
            let back = match back {
                Ok(back) => back,
                Err(error) => panic!("generation {generation}, in place {in_place}: {error}"),
            };
            assert_eq!(recorded(&back).await, kept, "generation {generation}");
            assert_eq!(window(&back).await, kept_window, "generation {generation}");
        }
    }
}

#[tokio::test]
async fn test_floor_rewrite_recorded_loss_alone_holds_automatic_payments() {
    // Paykit spec 6, 7.3: a recorded loss no kept or followed boundary covers leaves history
    // unverified: an automatic payment of a request is held, and a payment by hand shows the
    // doubt.
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: b"rl".to_vec(),
                value: br#"{"v":11,"d":2}"#.to_vec(),
            }],
        )
        .await
        .unwrap();
    assert_eq!(window(&wallet).await, None);
    let automatic = wallet
        .pay_request_automatically(&request, PayOptions::default())
        .await
        .outcome;
    assert!(held(&automatic), "{automatic:?}");
    let options = crate::common::over_hold(&wallet, &request).await;
    let by_hand = wallet.pay_request(&request, options.clone()).await.outcome;
    let doubt = doubt_of(&by_hand);
    assert_eq!(executions(&w), 0);
    // The doubt is the user's to confirm: the payment then goes.
    let paid = wallet
        .pay_request(&request, options.with_may_be_paid_confirmed(doubt))
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
}

#[tokio::test]
async fn test_floor_rewrite_added_app_window_from_the_joins_answer() {
    // Paykit spec 7.3: an app added after a loss takes its window from the service time of
    // the first answer it verified after it joined, not from a later one.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    w.clock.advance_ms(60_000);
    let next = declare_loss(&w);
    follow_loss(&mut wallet).await;
    let request = w.approve(
        &w.alice,
        "laptop",
        &paykit_sdk::AppScopes::new().pay().build().unwrap(),
    );
    next.deliver_identity(&w.homeserver.identity_doc(&w.alice_id()).unwrap())
        .unwrap();
    let mut laptop = Paykit::join(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        request,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let joined = w.clock.now_ms();
    w.clock.advance_ms(10 * 60_000);
    let _ = laptop.receive(None).await;
    let kept = kept_loss(&laptop).await;
    assert!(kept.declared_at_ms() <= joined, "{kept:?} after {joined}");
}

#[tokio::test]
async fn test_floor_rewrite_high_floor_absent_after_a_loss_is_rewritten() {
    // Paykit wire 5.6, Seen floor and permanence and Rewriting the floor: the wallet saw a
    // floor ahead of its loss bound, and the replacement service holds no record of it while
    // the wallet's evidence upload waits. The loss covers the absence, which raises no alarm,
    // and nothing is paid automatically meanwhile; once the wallet follows the loss the
    // service holds a floor no lower than the one it saw, and a request dated after that
    // floor goes automatically.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let before = request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
    let high = w.clock.now_ms() + 2 * 3_600_000;
    wallet
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(high)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(shared_floor(&wallet).await, Some(high));
    let key = wallet.app().record_key(&floor_record(&w)).unwrap();
    w.clock.advance_ms(60_000);
    let next = declare_loss(&w);
    for _ in 0..4 {
        next.fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/recovery/upload".into(),
            after: 0,
        });
    }
    wallet.app_mut().refresh_identity().await.unwrap();
    for _ in 0..2 {
        let _ = wallet.receive(None).await;
    }
    assert!(next.record(&key).is_none());
    let held = wallet
        .pay_request_automatically(&before, PayOptions::default())
        .await
        .outcome;
    assert!(!matches!(held, Ok(PayOutcome::Paid { .. })), "{held:?}");
    assert!(wallet.app().alarm().is_none());
    for _ in 0..4 {
        let _ = wallet.receive(None).await;
    }
    follow_loss(&mut wallet).await;
    wallet.receive(None).await.unwrap();
    assert!(
        next.record(&key).is_some(),
        "the floor is not at the replacement"
    );
    let reader = joined_after_loss(&w, &next, "reader").await;
    let floor = shared_floor(&reader).await;
    assert!(
        floor.is_some_and(|floor| floor >= high),
        "{floor:?} below {high}"
    );
    past_the_floor(&w, floor.unwrap_or(high));
    let later = request_from(&mut shop, w.alice_id(), draft("7", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_request_automatically(&later, PayOptions::default())
        .await
        .outcome;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
}

#[tokio::test]
async fn test_floor_rewrite_lower_write_after_a_loss_not_named_and_rewritten() {
    // Paykit wire 5.6, Seen floor and permanence and Rewriting the floor: the wallet saw a
    // floor ahead of its loss bound before the loss. After it, another app writes a lower
    // floor. A loss came since the floor seen, so the write is taken, its writer not named,
    // and the wallet rewrites the floor up to the floor it saw.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let high = w.clock.now_ms() + 2 * 3_600_000;
    phone
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(high)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(shared_floor(&wallet).await, Some(high));
    let key = wallet.app().record_key(&floor_record(&w)).unwrap();
    w.clock.advance_ms(60_000);
    let next = declare_loss(&w);
    // The phone follows first, then writes a floor lower than the one seen, at its bound,
    // as an app that never saw the higher floor would.
    let bound = follow_loss(&mut phone).await + CLOCK_TOLERANCE_MS;
    assert!(bound < high);
    phone
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(bound)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    follow_loss(&mut wallet).await;
    wallet.receive(None).await.unwrap();
    let flagged = wallet.app().flagged_writes().await.unwrap();
    assert!(flagged.iter().all(|write| write.key != key), "{flagged:?}");
    let reader = joined_after_loss(&w, &next, "reader").await;
    let floor = shared_floor(&reader).await;
    assert!(
        floor.is_some_and(|floor| floor >= high),
        "{floor:?} below {high}"
    );
}

#[tokio::test]
async fn test_floor_rewrite_lower_write_after_a_restore_named_in_continuous_history() {
    // Paykit wire 5.6, Seen floor and permanence: after a loss, the wallet sees a floor
    // written in the new generation. What it has seen, the generation included, comes back
    // with its backup. Restored on a fresh device or in place, with no loss since that floor,
    // it refuses the phone's lower write, above the loss bound, in the first receive after
    // the restore, and names it.
    let mut failures = Vec::new();
    for in_place in [false, true] {
        let w = World::new();
        let storage = store();
        let mut wallet = w.wallet_on("wallet", Arc::clone(&storage)).await;
        let mut phone = w.wallet("phone").await;
        w.clock.advance_ms(60_000);
        declare_loss(&w);
        let bound = follow_loss(&mut phone).await + CLOCK_TOLERANCE_MS;
        follow_loss(&mut wallet).await;
        let high = w.clock.now_ms() + 2 * 3_600_000;
        assert!(bound + 3_600_000 < high);
        phone
            .app_mut()
            .put_record(
                &floor_record(&w),
                &paykit_lib::records::BlockFloorRecord::new(high)
                    .to_json()
                    .unwrap(),
                Vec::new(),
            )
            .await
            .unwrap();
        wallet.receive(None).await.unwrap();
        assert_eq!(floor_seen_kept(&wallet).await, Some(high));
        let backup = wallet.backup().await.unwrap();
        drop(wallet);
        let mut restored = Box::pin(Paykit::restore(
            w.env(
                &w.alice,
                if in_place {
                    Arc::clone(&storage)
                } else {
                    store()
                },
            ),
            PaykitConfig::default(),
            &backup,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        ))
        .await
        .unwrap();
        phone
            .app_mut()
            .put_record(
                &floor_record(&w),
                &paykit_lib::records::BlockFloorRecord::new(high - 3_600_000)
                    .to_json()
                    .unwrap(),
                Vec::new(),
            )
            .await
            .unwrap();
        let _ = restored.receive(None).await;
        let key = restored.app().record_key(&floor_record(&w)).unwrap();
        let flagged = restored.app().flagged_writes().await.unwrap();
        if !flagged.iter().any(|write| write.key == key) {
            failures.push(format!("in place {in_place}: {flagged:?}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[tokio::test]
async fn test_floor_rewrite_lower_write_read_after_a_load_named_in_continuous_history() {
    // Paykit wire 5.6, Seen floor and permanence: after a loss, the wallet sees a floor
    // written in the new generation. Loaded again, its first read of the floor is a direct
    // one, the read before the raise of an unblock, before any receive: it refuses the
    // phone's lower write, above the loss bound, in continuous history, and names it.
    let w = World::new();
    let storage = store();
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            paykit_sdk::AppScopes::new()
                .pay()
                .manage_contacts()
                .build()
                .unwrap(),
            PaykitConfig::default(),
            Arc::clone(&storage),
        )
        .await;
    wallet.app_mut().deny(&w.carol_id()).await.unwrap();
    let mut phone = w.wallet("phone").await;
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    let bound = follow_loss(&mut phone).await + CLOCK_TOLERANCE_MS;
    follow_loss(&mut wallet).await;
    let high = w.clock.now_ms() + 2 * 3_600_000;
    assert!(bound + 3_600_000 < high);
    phone
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(high)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(floor_seen_kept(&wallet).await, Some(high));
    let app_id = wallet.app_id();
    drop(wallet);
    let mut loaded = Box::pin(Paykit::load(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    ))
    .await
    .unwrap();
    phone
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(high - 3_600_000)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    let _ = loaded.unblock(&w.carol_id()).await;
    let key = loaded.app().record_key(&floor_record(&w)).unwrap();
    let flagged = loaded.app().flagged_writes().await.unwrap();
    assert!(flagged.iter().any(|write| write.key == key), "{flagged:?}");
}

#[tokio::test]
async fn test_floor_rewrite_loss_learnt_before_a_payment_leaves_an_honest_lower_write_unnamed() {
    // Paykit wire 5.6, Seen floor and permanence: the wallet saw a floor before a loss. The
    // phone follows the loss and writes a lower floor, as an app that never saw the higher one
    // would. The wallet learns of the loss when an automatic payment reads its own
    // `identity.json` again; the read of the floor before the handoff then takes the lower
    // write with a loss since the floor seen, so its writer isn't named. The request is
    // signed past the floor, so nothing holds it before that read.
    let shop_clock = Arc::new(pubky_dispatch_client::clock::TestClock::new(
        pubky_dispatch_client::testing::START_MS,
    ));
    let w = World::on_clocks(
        Arc::new(pubky_dispatch_client::clock::TestClock::new(
            pubky_dispatch_client::testing::START_MS,
        )),
        Arc::clone(&shop_clock),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let high = w.clock.now_ms() + 2 * 3_600_000;
    shop_clock.set_ms(high + 3 * CLOCK_TOLERANCE_MS);
    phone
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(high)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let key = wallet.app().record_key(&floor_record(&w)).unwrap();
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    let bound = follow_loss(&mut phone).await + CLOCK_TOLERANCE_MS;
    phone
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(bound)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    w.clock.advance_ms(10 * 60_000);
    let paid = wallet
        .pay_request_automatically(&request, PayOptions::default())
        .await
        .outcome;
    let flagged = wallet.app().flagged_writes().await.unwrap();
    assert!(
        flagged.iter().all(|write| write.key != key),
        "{flagged:?}, {paid:?}"
    );
}

#[tokio::test]
async fn test_floor_rewrite_window_kept_without_its_declaration_time_takes_it() {
    // Paykit spec 7.3; Paykit wire 5.6, Rewriting the floor: a loss window kept before the
    // client gave the loss's declaration time lacks it, which the loss bound needs. Once the
    // client gives it, the window kept takes it, even where the bound kept already covers it.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut wallet).await;
    let kept = kept_loss(&wallet).await;
    assert!(kept.declared_at_ms() > 0);
    let bytes = wallet
        .app()
        .protocol_get("paykit", b"pl")
        .await
        .unwrap()
        .unwrap();
    let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    value["d"]["declared_at_ms"] = 0.into();
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: b"pl".to_vec(),
                value: serde_json::to_vec(&value).unwrap(),
            }],
        )
        .await
        .unwrap();
    assert_eq!(kept_loss(&wallet).await.declared_at_ms(), 0);
    wallet.receive(None).await.unwrap();
    assert_eq!(
        kept_loss(&wallet).await.declared_at_ms(),
        kept.declared_at_ms()
    );
}

#[tokio::test]
async fn test_floor_rewrite_high_floor_not_uploaded_is_rewritten() {
    // Paykit wire 5.6, Rewriting the floor: the wallet saw a floor ahead of its loss bound,
    // and the replacement service refuses its evidence upload, so it never holds that floor.
    // The loss covers the absence, which raises no alarm; the wallet rewrites the floor no
    // lower than the floor it saw, and a request dated after it goes automatically.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
    let high = w.clock.now_ms() + 2 * 3_600_000;
    wallet
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(high)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    let key = wallet.app().record_key(&floor_record(&w)).unwrap();
    w.clock.advance_ms(60_000);
    let next = declare_loss(&w);
    for _ in 0..4 {
        next.fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/recovery/upload".into(),
            code: pubky_dispatch_core::http::ErrorCode::QuotaExceeded,
            current: serde_json::Value::Null,
        });
    }
    follow_loss(&mut wallet).await;
    for _ in 0..3 {
        wallet.receive(None).await.unwrap();
    }
    assert!(wallet.app().alarm().is_none());
    assert!(
        next.record(&key).is_some(),
        "the floor is not at the replacement"
    );
    let reader = joined_after_loss(&w, &next, "reader").await;
    let floor = shared_floor(&reader).await;
    assert!(
        floor.is_some_and(|floor| floor >= high),
        "{floor:?} below {high}"
    );
    past_the_floor(&w, floor.unwrap_or(high));
    let later = request_from(&mut shop, w.alice_id(), draft("7", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_request_automatically(&later, PayOptions::default())
        .await
        .outcome;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
}

#[tokio::test]
async fn test_floor_rewrite_lower_write_after_a_loss_found_in_the_receive_rewritten() {
    // Paykit wire 5.6, Seen floor and permanence and Rewriting the floor: the wallet learns
    // of the loss inside its receive, with no refresh of its identity first. The lower floor
    // another app wrote at the replacement is ignored, and the wallet rewrites the floor up to
    // the one it saw.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let high = w.clock.now_ms() + 2 * 3_600_000;
    phone
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(high)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(shared_floor(&wallet).await, Some(high));
    w.clock.advance_ms(60_000);
    let next = declare_loss(&w);
    let bound = follow_loss(&mut phone).await + CLOCK_TOLERANCE_MS;
    assert!(bound < high);
    phone
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(bound)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    // The lost service answers again, as one that no longer hosts the account: the wallet
    // learns of the loss from it, inside its receive.
    w.alice.dispatch().lose_account();
    w.alice.dispatch().lose_mark();
    w.router
        .add_dispatch(crate::common::ALICE_ORIGIN, w.alice.dispatch());
    assert_eq!(wallet.app().own_identity().body().recovery_from, None);
    for _ in 0..6 {
        let _ = wallet.receive(None).await;
    }
    assert!(wallet.app().own_identity().body().recovery_from.is_some());
    crate::common::finish_listing(&mut wallet).await;
    let _ = wallet.reconcile().await;
    wallet.receive(None).await.unwrap();
    let reader = joined_after_loss(&w, &next, "reader").await;
    let floor = shared_floor(&reader).await;
    assert!(
        floor.is_some_and(|floor| floor >= high),
        "{floor:?} below {high}"
    );
}

#[tokio::test]
#[ignore = "the pinned client tells a followed loss to protocols only after its list step"]
async fn test_floor_rewrite_lower_write_after_a_loss_found_in_the_receive_not_named() {
    // Paykit wire 5.6, Seen floor and permanence: the wallet learns of the loss inside its
    // receive, with no refresh of its identity first. The lower floor another app wrote at
    // the replacement is judged with the loss the client has just followed: not named, and
    // the wallet rewrites the floor up to the one it saw.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let high = w.clock.now_ms() + 2 * 3_600_000;
    phone
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(high)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(shared_floor(&wallet).await, Some(high));
    let key = wallet.app().record_key(&floor_record(&w)).unwrap();
    w.clock.advance_ms(60_000);
    let next = declare_loss(&w);
    let bound = follow_loss(&mut phone).await + CLOCK_TOLERANCE_MS;
    assert!(bound < high);
    phone
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(bound)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    // The lost service answers again, as one that no longer hosts the account: the wallet
    // learns of the loss from it, inside its receive.
    w.alice.dispatch().lose_account();
    w.alice.dispatch().lose_mark();
    w.router
        .add_dispatch(crate::common::ALICE_ORIGIN, w.alice.dispatch());
    assert_eq!(wallet.app().own_identity().body().recovery_from, None);
    for _ in 0..6 {
        let _ = wallet.receive(None).await;
    }
    assert!(wallet.app().own_identity().body().recovery_from.is_some());
    let flagged = wallet.app().flagged_writes().await.unwrap();
    assert!(flagged.iter().all(|write| write.key != key), "{flagged:?}");
    crate::common::finish_listing(&mut wallet).await;
    let _ = wallet.reconcile().await;
    wallet.receive(None).await.unwrap();
    let reader = joined_after_loss(&w, &next, "reader").await;
    let floor = shared_floor(&reader).await;
    assert!(
        floor.is_some_and(|floor| floor >= high),
        "{floor:?} below {high}"
    );
}

/// The floor seen `app` keeps in its own state (`fk`), if any.
async fn floor_seen_kept(app: &Paykit) -> Option<u64> {
    let bytes = app.app().protocol_get("paykit", b"fk").await.unwrap()?;
    let kept: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    kept["d"]["seen_ms"].as_u64()
}

#[tokio::test]
async fn test_floor_rewrite_floor_from_an_upload_kept_when_its_keep_failed() {
    // Paykit wire 5.6, Seen floor and permanence: an app added after the loss first reads the
    // floor from the replacement's copy of the wallet's recovery upload, which nothing
    // authenticates there. Its own keep of that floor fails after the client took it, and the
    // host goes on with the same handle. Its next read keeps what the client holds before
    // anything else, so a lower write read in it never replaces the floor seen.
    let w = World::new();
    let reads = Arc::new(crate::common::ReadHook::new(Arc::clone(&w.router)));
    let mut wallet = Box::pin(w.join_through(
        &w.alice,
        "wallet",
        paykit_sdk::AppScopes::new().pay().build().unwrap(),
        PaykitConfig::default(),
        store(),
        Arc::clone(&reads) as Arc<dyn pubky_dispatch_client::transport::Transport>,
    ))
    .await;
    let high = w.clock.now_ms() + 2 * 3_600_000;
    wallet
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(high)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(60_000);
    let next = declare_loss(&w);
    // Both join the replacement before the wallet follows the loss: it holds no floor yet.
    let faulty = Arc::new(pubky_dispatch_client::store::FaultStore::new(
        store(),
        pubky_dispatch_client::store::Fault::None,
    ));
    let mut reader = joined_after_loss_on(
        &w,
        &next,
        "reader",
        Arc::clone(&faulty) as Arc<dyn pubky_dispatch_client::store::StateStore>,
    )
    .await;
    let mut writer = joined_after_loss(&w, &next, "writer").await;
    assert_eq!(shared_floor(&reader).await, None);
    let (told, kept) = std::sync::mpsc::channel();
    let target = floor_record(&w);
    // Right after the wallet's upload, as its list step reads the replacement.
    reads.after_read("/records", move || {
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    faulty.refuse_puts_as_too_large(Some(b"p/paykit/fk"));
                    for _ in 0..3 {
                        let _ = reader.receive(None).await;
                    }
                    faulty.refuse_puts_as_too_large(None);
                    let held = shared_floor(&reader).await;
                    let before = floor_seen_kept(&reader).await;
                    for _ in 0..2 {
                        let _ = writer.receive(None).await;
                    }
                    let lower = writer
                        .app_mut()
                        .put_record(
                            &target,
                            &paykit_lib::records::BlockFloorRecord::new(high - 60_000)
                                .to_json()
                                .unwrap(),
                            Vec::new(),
                        )
                        .await
                        .is_ok();
                    let _ = reader.receive(None).await;
                    assert!(told
                        .send((held, before, lower, floor_seen_kept(&reader).await))
                        .is_ok());
                })
        })
        .join()
        .unwrap();
    });
    let _ = Box::pin(follow_loss(&mut wallet)).await;
    assert!(reads.fired());
    let (held, before, lower, after) = kept.try_recv().unwrap();
    // The reader took the upload's floor, its keep failed, and the lower write went.
    assert_eq!(held, Some(high));
    assert_eq!(before, None);
    assert!(lower);
    assert_eq!(after, Some(high));
}

#[tokio::test]
async fn test_floor_rewrite_upload_then_lower_write_in_one_receive_keeps_the_upload() {
    // Paykit wire 5.6, Seen floor and permanence: an app added after the loss lists the
    // wallet's recovery upload of the floor, which nothing authenticates, and, in the same
    // receive, reads a lower floor another app wrote over it since. The lower write is taken
    // after the loss, but the floor seen stays the upload's, and the floor needs rewriting.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let high = w.clock.now_ms() + 2 * 3_600_000;
    wallet
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(high)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(60_000);
    let next = declare_loss(&w);
    let mut writer = joined_after_loss(&w, &next, "writer").await;
    follow_loss(&mut wallet).await;
    for _ in 0..2 {
        writer.receive(None).await.unwrap();
    }
    assert_eq!(shared_floor(&writer).await, Some(high));
    let reads = Arc::new(crate::common::ReadHook::new(Arc::clone(&w.router)));
    let target = floor_record(&w);
    let (wrote, written) = std::sync::mpsc::channel();
    // After the reader's listing of the floor's collection and of those asked for beside it,
    // before it reads the feed.
    let feed_read = Arc::clone(&reads);
    let listing = format!(
        "records?collection={}",
        pubky_dispatch_core::enc::b64(&writer.app().collection_id("paykit.block_floor"))
    );
    let write_lower = move || {
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    let lower = writer
                        .app_mut()
                        .put_record(
                            &target,
                            &paykit_lib::records::BlockFloorRecord::new(high - 60_000)
                                .to_json()
                                .unwrap(),
                            Vec::new(),
                        )
                        .await
                        .is_ok();
                    assert!(wrote.send(lower).is_ok());
                })
        })
        .join()
        .unwrap();
    };
    reads.after_read(&listing, move || {
        feed_read.before_read("/feed", write_lower)
    });
    let request = w.approve(
        &w.alice,
        "reader",
        &paykit_sdk::AppScopes::new().pay().build().unwrap(),
    );
    next.deliver_identity(&w.homeserver.identity_doc(&w.alice_id()).unwrap())
        .unwrap();
    let mut env = w.env(&w.alice, store());
    env.transport = Arc::clone(&reads) as Arc<dyn pubky_dispatch_client::transport::Transport>;
    let mut reader = Box::pin(Paykit::join(
        env,
        PaykitConfig::default(),
        request,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    ))
    .await
    .unwrap();
    let _ = reader.receive(None).await;
    assert!(reads.fired());
    assert!(written.try_recv().unwrap());

    for _ in 0..2 {
        let _ = reader.receive(None).await;
    }
    assert_eq!(floor_seen_kept(&reader).await, Some(high));
}

#[tokio::test]
async fn test_floor_rewrite_upload_read_by_an_unblock_kept_when_its_keep_failed() {
    // Paykit wire 5.6, Seen floor and permanence: an app added after the loss, holding no
    // floor yet, reads the wallet's recovery upload of the floor in an unblock's fresh read,
    // and its keep of that floor fails. A lower floor another app writes before its next
    // receive never replaces the floor seen.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let high = w.clock.now_ms() + 2 * 3_600_000;
    wallet
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(high)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(60_000);
    let next = declare_loss(&w);
    let faulty = Arc::new(pubky_dispatch_client::store::FaultStore::new(
        store(),
        pubky_dispatch_client::store::Fault::None,
    ));
    let mut reader = joined_after_loss_as(
        &w,
        &next,
        "reader",
        Arc::clone(&faulty) as Arc<dyn pubky_dispatch_client::store::StateStore>,
        paykit_sdk::AppScopes::new()
            .pay()
            .manage_contacts()
            .build()
            .unwrap(),
    )
    .await;
    let mut writer = joined_after_loss(&w, &next, "writer").await;
    let shop_id = w.bob_id();
    reader.block(&shop_id).await.unwrap();
    reader.receive(None).await.unwrap();
    assert_eq!(shared_floor(&reader).await, None);
    follow_loss(&mut wallet).await;
    faulty.refuse_puts_as_too_large(Some(b"p/paykit/fk"));
    let _ = reader.unblock(&shop_id).await;
    faulty.refuse_puts_as_too_large(None);
    assert_eq!(shared_floor(&reader).await, Some(high));
    assert_eq!(floor_seen_kept(&reader).await, None);
    writer.receive(None).await.unwrap();
    writer
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(high - 60_000)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    for _ in 0..2 {
        let _ = reader.receive(None).await;
    }
    assert_eq!(floor_seen_kept(&reader).await, Some(high));
}
