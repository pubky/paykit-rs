//! The block floor after a provider loss (Paykit wire 5.6, Rewriting the floor; Paykit spec
//! 7.3 and 8.1): an app holding `paykit_pay` that followed the loss rewrites the floor while
//! it is below the app's loss bound, whoever wrote it. A one-time request dated before the
//! rewritten floor is paid only by hand; a later one goes automatically. An app added after
//! the loss rewrites nothing for it: it keeps its own window, from the first service time it
//! verified.

use std::sync::Arc;

use paykit_sdk::{PayOptions, PayOutcome, Paykit, PaykitConfig, Rail};
use pubky_dispatch_client::app::{RecordTarget, UserConfirmed};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::ScriptedDispatch;
use pubky_dispatch_core::records::{Inbox, CLOCK_TOLERANCE_MS};

use super::{
    declare_loss, declare_second_loss, doubt_of, executions, follow_loss, held_after_loss as held,
    kept_loss,
};
use crate::common::{draft, request_from, store, World};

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
    let request = w.approve(
        &w.alice,
        name,
        &paykit_sdk::AppScopes::new().pay().build().unwrap(),
    );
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
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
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
    // Paykit wire 5.6, Rewriting the floor, with the numbers of the conformance case, in
    // seconds after a tolerance of 300: a loss declared at 9710, a window ending at 10070 with
    // no clock offset measured, so a loss bound of 11330, and a floor of 10580 another app
    // raised at the lost service, written again at the new one. The wallet rewrites it to at
    // least 11330, though its window plus the tolerance is below 10580, and a request created
    // at 10700 opens `manual_only`.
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
    assert_eq!(kept_loss(&phone).await.uncertain_until_ms(), at(10_070));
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
    assert_eq!(kept_loss(&wallet).await.uncertain_until_ms(), at(10_070));
    assert!(at(10_070) + CLOCK_TOLERANCE_MS < at(10_580));
    assert_ne!(floor_revision(&w, &wallet, &next), raised);
    let floor = shared_floor(&wallet).await.expect("the floor, rewritten");
    assert!(floor >= at(11_330), "{floor}");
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
    // Paykit wire 5.6, Rewriting the floor, the conformance numbers in seconds after a
    // tolerance of 300: a loss declared at 10000 with no clock offset measured, rewritten to
    // 11620. A request created at 11900, below 11920, opens `manual_only`; one created and
    // accepted at 12000 isn't held by the floor and is paid automatically.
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
    assert_eq!(shared_floor(&wallet).await, Some(at(11_620)));
    w.clock.advance_ms(at(11_900) - w.clock.now_ms());
    let below = request_from(&mut shop, w.alice_id(), draft("0", at(11_900))).await;
    wallet.receive(None).await.unwrap();
    let outcome = wallet
        .pay_request_automatically(&below, PayOptions::default())
        .await
        .outcome;
    assert!(held(&outcome), "{outcome:?}");
    w.clock.advance_ms(at(12_000) - w.clock.now_ms());
    let after = request_from(&mut shop, w.alice_id(), draft("1", at(12_000))).await;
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
    // receive ends the step, and the rewrite then goes, at no less than the declaration plus
    // 120 s and five tolerances.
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
        floor >= declared + 120_000 + 5 * CLOCK_TOLERANCE_MS,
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
    // verified, plus the residual window with no offset measured and the tolerance, whatever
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
    let window = 120_000 + 5 * CLOCK_TOLERANCE_MS;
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
    assert!(added_until(&laptop).await >= joined_from + 120_000 + 5 * CLOCK_TOLERANCE_MS);
}

#[tokio::test]
async fn test_floor_rewrite_app_added_after_a_loss_keeps_its_window_through_a_second() {
    // Paykit spec 7.3; Paykit wire 5.6, Rewriting the floor: the laptop joins after a loss
    // and keeps its join-time window. It then follows a second loss whose window ends
    // earlier: it keeps the later, join-time one, and, having followed a loss, rewrites the
    // floor to that window plus the tolerance.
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
    assert!(second < joined, "{second} {joined}");
    assert_eq!(follow_loss(&mut laptop).await, joined);
    assert_eq!(added_until(&laptop).await, joined);
    let floor = shared_floor(&laptop).await.expect("the floor, rewritten");
    assert!(floor >= joined + CLOCK_TOLERANCE_MS, "{floor} {joined}");
    assert!(floor_revision(&w, &laptop, &later).is_some());
}
