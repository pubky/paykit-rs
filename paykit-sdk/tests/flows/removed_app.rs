//! An app its identity's signer removed (Dispatch spec 12.2): what proves the removal, what the
//! app answers from then on, and what the user's new approval finds of its payments.

use std::sync::Arc;

use crate::common::{draft, request_from, store, World, ALICE_ORIGIN};
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AppScopes, MessageDelivery, PayOptions, Paykit, PaykitConfig, PaykitError, Refusal, RequestRef,
    RequestStatus,
};
use pubky_dispatch_client::app::AppEvent;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::StateStore;

/// Alice's wallet, which pays and requests, on `kept`, with bob invited.
async fn wallet_on(w: &World, name: &str, kept: Arc<dyn StateStore>) -> Paykit {
    let scopes = AppScopes::new().pay().request().contacts().build().unwrap();
    let mut wallet = w
        .join_with(&w.alice, name, scopes, PaykitConfig::default(), kept)
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    wallet
}

async fn reload(w: &World, kept: Arc<dyn StateStore>, app_id: [u8; 16]) -> Paykit {
    w.load_with(
        &w.alice,
        kept,
        app_id,
        w.clock.clone(),
        PaykitConfig::default(),
    )
    .await
}

/// Alice's signer publishes the version that removes `app` and raises the data epoch
/// (Dispatch spec 12.2 step 3), to the Dispatch and then the Homeserver.
fn publish_removal(w: &World, app: [u8; 16]) {
    let now = w.clock.now_ms();
    w.alice
        .next_doc(|body| {
            body.apps.retain(|listed| listed.app_id != app);
            body.removed.push(pubky_dispatch_core::records::RemovedApp {
                app_id: app,
                distrust_from: now,
            });
            body.data_epoch += 1;
        })
        .unwrap();
}

/// Alice's signer removes `app`: revoked at the Dispatch, then published.
fn remove(w: &World, app: [u8; 16]) {
    w.alice.dispatch().revoke(app).unwrap();
    publish_removal(w, app);
}

#[track_caller]
fn assert_removed<T: std::fmt::Debug>(told: Result<T, PaykitError>) {
    let error = told.unwrap_err();
    assert_eq!(error.refusal(), Some(&Refusal::AppRemoved), "{error:?}");
}

/// A receive the Dispatch refuses while nothing proves the removal: it ends as the Dispatch or
/// the client says, and never as a removal.
async fn assert_not_told(w: &World, app: &mut Paykit) {
    for _ in 0..3 {
        match app.receive(None).await {
            Ok(summary) => assert!(summary.report.stopped, "{summary:?}"),
            Err(error) => assert_eq!(
                error.code(),
                Some(pubky_dispatch_core::http::ErrorCode::NotCurrent),
                "{error:?}"
            ),
        }
        assert!(!app.app_removed());
    }
    let sent = app
        .send_request(w.bob_id(), draft("1", w.clock.now_ms()))
        .await
        .unwrap_err();
    assert_ne!(sent.refusal(), Some(&Refusal::AppRemoved), "{sent:?}");
}

#[tokio::test]
async fn test_removed_app_is_told_by_the_first_receive_and_every_call_after() {
    // The wallet learns of its removal at the first receive after a restart, not at a later
    // one, and every call that needs the approval says the same from then on, also after
    // another restart with no network. Nothing is sent or paid, and what it paid, and a request
    // it kept with no network before, still read.
    let w = World::new();
    let kept = store();
    let mut wallet = wallet_on(&w, "wallet", Arc::clone(&kept)).await;
    let mut shop = w.shop().await;
    let paid = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let open = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet
        .pay_request(&paid, PayOptions::default())
        .await
        .outcome
        .unwrap();
    w.router.remove(ALICE_ORIGIN);
    let offline = draft("4", w.clock.now_ms());
    let unsent = wallet.send_request(w.bob_id(), offline).await.unwrap();
    w.router.add_dispatch(ALICE_ORIGIN, w.alice.dispatch());
    let app_id = wallet.app_id();
    drop(wallet);
    remove(&w, app_id);

    let mut wallet = reload(&w, Arc::clone(&kept), app_id).await;
    assert_removed(wallet.receive(None).await);
    for restarted in [false, true] {
        if restarted {
            drop(wallet);
            w.router.remove(ALICE_ORIGIN);
            w.homeserver.set_down(true);
            wallet = reload(&w, Arc::clone(&kept), app_id).await;
        }
        assert!(wallet.app_removed());
        assert_removed(wallet.receive(None).await);
        let request = draft("3", w.clock.now_ms());
        assert_removed(wallet.send_request(w.bob_id(), request).await);
        let refused = wallet.pay_request(&open, PayOptions::default()).await;
        assert_removed(refused.outcome);
        assert_removed(wallet.resume_payments().await);
        assert_removed(wallet.reconcile().await);
        assert_eq!(wallet.payments().await.unwrap().len(), 1);
        wallet.payment_outcomes().await.unwrap();
        let delivery = wallet.message_delivery(&unsent.msg_id).await.unwrap();
        assert!(
            matches!(delivery, Some(MessageDelivery::Kept { .. })),
            "{delivery:?}"
        );
    }
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_removed_app_send_and_payment_tell_the_removal_themselves() {
    // With no receive in between, the first request or payment after the removal says it too.
    for pays in [false, true] {
        let w = World::new();
        let mut wallet = wallet_on(&w, "wallet", store()).await;
        let mut shop = w.shop().await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        remove(&w, wallet.app_id());
        if pays {
            let refused = wallet.pay_request(&request, PayOptions::default()).await;
            assert_removed(refused.outcome);
            assert!(wallet.payments().await.unwrap().is_empty());
        } else {
            let request = draft("3", w.clock.now_ms());
            assert_removed(wallet.send_request(w.bob_id(), request).await);
        }
        assert!(w.rail.all_executions().is_empty());
    }
}

#[tokio::test]
async fn test_removed_app_refused_before_the_publication_is_told_once_published() {
    // The signer revokes at the Dispatch first and publishes after (Dispatch spec 12.2). A
    // wallet that reads in between is stopped by its client, which reads no document from then
    // on. The published one still proves the removal, and the proof is kept.
    let w = World::new();
    let kept = store();
    let mut wallet = wallet_on(&w, "wallet", Arc::clone(&kept)).await;
    let app_id = wallet.app_id();
    w.alice.dispatch().revoke(app_id).unwrap();
    assert_not_told(&w, &mut wallet).await;

    publish_removal(&w, app_id);
    assert_removed(wallet.receive(None).await);
    drop(wallet);
    w.homeserver.set_down(true);
    let mut wallet = reload(&w, kept, app_id).await;
    assert!(wallet.app_removed());
    assert_removed(wallet.receive(None).await);
}

#[tokio::test]
async fn test_removed_app_is_never_told_from_the_dispatch_alone() {
    // A Dispatch that lost the identity, or was set back to before the wallet joined, refuses it
    // as it refuses a removed app, and the first makes the client report `Removed`. The published
    // identity.json still lists the wallet, so it isn't removed.
    let w = World::new();
    let mut wallet = wallet_on(&w, "wallet", store()).await;
    w.alice.dispatch().lose_identity();
    let summary = wallet.receive(None).await.unwrap();
    assert!(summary
        .report
        .events
        .iter()
        .any(|event| matches!(event, AppEvent::Removed)));
    assert_not_told(&w, &mut wallet).await;

    let w = World::new();
    let _tablet = w.wallet("tablet").await;
    let before = w.homeserver.identity_doc(&w.alice_id()).unwrap();
    let mut wallet = wallet_on(&w, "wallet", store()).await;
    w.alice.dispatch().set_back_to(&before);
    assert_not_told(&w, &mut wallet).await;
    // Nor does a Homeserver set back with it, whose older document lists no such app yet.
    w.homeserver.publish(&before).unwrap();
    assert_not_told(&w, &mut wallet).await;
}

#[tokio::test]
async fn test_removed_app_is_not_told_while_the_homeserver_is_down() {
    // The Dispatch refuses the wallet and nothing can be proven yet: no removal is told, and
    // the first receive that reaches the Homeserver tells it.
    let w = World::new();
    let mut wallet = wallet_on(&w, "wallet", store()).await;
    remove(&w, wallet.app_id());
    w.homeserver.set_down(true);
    assert_not_told(&w, &mut wallet).await;
    w.homeserver.set_down(false);
    assert_removed(wallet.receive(None).await);
}

/// A new approval of Alice's wallet after `old` was removed: received, and reconciled as often
/// as it asks for.
async fn approved_again(w: &World, old: &Paykit, kept: Arc<dyn StateStore>) -> Paykit {
    remove(w, old.app_id());
    let mut wallet = wallet_on(w, "wallet again", kept).await;
    wallet.receive(None).await.unwrap();
    if let Err(error) = wallet.reconcile().await {
        assert!(
            matches!(
                error.refusal(),
                Some(Refusal::NotNow(
                    paykit_sdk::NotNowReason::RecordsUnlisted { .. }
                ))
            ),
            "{error:?}"
        );
        wallet.reconcile().await.unwrap();
    }
    wallet
}

async fn requested(w: &World) -> (Paykit, RequestRef) {
    let mut wallet = wallet_on(w, "wallet", store()).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    (wallet, request)
}

#[tokio::test]
async fn test_removed_app_payment_is_paid_for_the_new_approval_too() {
    // A request paid before the removal is never paid again by the user's new approval.
    let w = World::new();
    let (mut old, request) = requested(&w).await;
    old.pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let mut wallet = approved_again(&w, &old, store()).await;
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Paid
    );
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::AlreadyPaid));
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_removed_app_open_payment_stays_in_doubt_for_the_new_approval() {
    // A payment open at the removal reads "may already be paid" for the user's new approval,
    // also after a restart, and is never paid again by itself (Paykit spec 7.3). The host asks
    // nothing and answers nothing: the attempt stays open.
    let w = World::new();
    let (mut old, request) = requested(&w).await;
    w.rail.next(Behaviour::Hang);
    old.pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let kept = store();
    let mut wallet = approved_again(&w, &old, Arc::clone(&kept)).await;
    for restarted in [false, true] {
        if restarted {
            let app_id = wallet.app_id();
            drop(wallet);
            wallet = reload(&w, Arc::clone(&kept), app_id).await;
            wallet.receive(None).await.unwrap();
        }
        assert_eq!(
            wallet.request(&request).await.unwrap().status,
            RequestStatus::MayBePaid
        );
        let refused = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap_err();
        assert!(
            matches!(
                refused.refusal(),
                Some(Refusal::MayBePaid { doubt: None, .. })
            ),
            "{refused:?}"
        );
    }
    assert_eq!(w.rail.all_executions().len(), 1);
}
