//! The block floor after a provider loss (Paykit wire 5.6, Rewriting the floor; Paykit spec
//! 7.3 and 8.1): an app holding `paykit_pay` rewrites the floor at its next receive, past the
//! loss's window, once for all of the user's apps. A one-time request dated before the
//! rewritten floor is paid only by hand; a later one goes automatically. An app added after
//! the loss takes the loss's time from the first floor it reads proved after it.

use std::sync::Arc;

use paykit_lib::periods::{AnchoredRule, PeriodRef, Recurrence, Unit};
use paykit_sdk::{PayOptions, PayOutcome, Paykit, PaykitConfig, PeriodPrice, Rail};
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

/// Alice's wallet holding `paykit_pay` and `paykit_manage_contacts`, inviting bob.
async fn contacts_wallet(w: &World) -> Paykit {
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
            store(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    wallet
}

/// Alice's payer app `name`, approved after the loss: the `identity.json` listing it is
/// delivered to `next`, the service recovering the account, which it joins.
async fn joined_after_loss(w: &World, next: &ScriptedDispatch, name: &str) -> Paykit {
    let request = w.approve(
        &w.alice,
        name,
        &paykit_sdk::AppScopes::new().pay().build().unwrap(),
    );
    next.deliver_identity(&w.homeserver.identity_doc(&w.alice_id()).unwrap())
        .unwrap();
    let mut app = Paykit::join(
        w.env(&w.alice, store()),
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
    // floor past the loss's window; the phone, following the loss after it, reads that write
    // proved after the loss and writes nothing. A request from before the loss is never paid
    // automatically; one dated after the rewritten floor is.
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
async fn test_floor_rewrite_app_added_after_the_loss_takes_its_time_from_the_floor() {
    // Paykit spec 7.3, an app added after a loss: the laptop joins after the wallet rewrote
    // the floor. It takes the end of the loss's window from that floor, less the clock
    // tolerance, and keeps it in its backup. A subscription accepted after that time stays
    // payable automatically there when a later unblock raises the floor: the raise doesn't
    // move the time it took.
    let w = World::new();
    let mut wallet = contacts_wallet(&w).await;
    let mut shop = w.shop().await;
    // Bob's request before the loss makes him a counterparty the loss's steps carry over.
    request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(60_000);
    let next = declare_loss(&w);
    follow_loss(&mut wallet).await;
    let floor = shared_floor(&wallet).await.unwrap();
    let mut laptop = joined_after_loss(&w, &next, "laptop").await;
    let taken = kept_loss(&laptop).await;
    assert_eq!(taken.uncertain_until_ms(), floor - CLOCK_TOLERANCE_MS);

    // A subscription accepted past that time, then carol blocked and unblocked.
    past_the_floor(&w, floor);
    let now = w.clock.now_ms();
    let sent = shop
        .send_request(w.alice_id(), crate::periods::monthly(now, None))
        .await
        .unwrap();
    let subscription = sent.request.unwrap();
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&subscription).await.unwrap();
    shop.receive(None).await.unwrap();
    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
    wallet.block(&w.carol_id()).await.unwrap();
    w.clock.advance_ms(60_000);
    wallet.unblock(&w.carol_id()).await.unwrap();
    let raised = shared_floor(&wallet).await.unwrap();
    assert!(raised > floor);
    laptop.receive(None).await.unwrap();
    assert_eq!(shared_floor(&laptop).await, Some(raised));
    assert_eq!(kept_loss(&laptop).await, taken);
    let period = PeriodRef::from(
        Recurrence::new(AnchoredRule::new(now, 1, Unit::Month).unwrap(), now, None)
            .unwrap()
            .periods(1)
            .unwrap()
            .remove(0),
    );
    let paid = Box::pin(laptop.pay_period_automatically(
        &subscription,
        &period,
        PeriodPrice::RequestedAmount,
    ))
    .await
    .outcome
    .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");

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
    assert_eq!(kept_loss(&restored).await, taken);
}

#[tokio::test]
async fn test_floor_rewrite_app_added_before_the_rewrite_takes_its_own() {
    // Paykit spec 7.3: the laptop joins after the loss, before any app rewrote the floor. The
    // floor it rewrites itself is the first it reads proved after the loss, and the end of the
    // loss's window comes from it.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(60_000);
    let next = declare_loss(&w);
    drop(wallet);
    let laptop = joined_after_loss(&w, &next, "laptop").await;
    assert!(floor_revision(&w, &laptop, &next).is_some());
    let floor = shared_floor(&laptop).await.expect("the floor, rewritten");
    assert_eq!(
        kept_loss(&laptop).await.uncertain_until_ms(),
        floor - CLOCK_TOLERANCE_MS
    );
}
