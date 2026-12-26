//! A restore's first read precedes outgoing requests (Dispatch spec 12.4).

use std::sync::Arc;

use paykit_sdk::{MessageDelivery, Paykit, PaykitConfig, Rail, Refusal, WaitingCalls};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::{Fault, Router, ScriptedDispatch};
use pubky_dispatch_core::http::ErrorCode;

use crate::common::{draft, request_from, store, ScriptedIdentityReads, World};

/// The world's Dispatch services, where alice's refuses every block for good and applies
/// nothing of it.
struct BlocksRefused {
    inner: Arc<Router>,
    dispatch: Arc<ScriptedDispatch>,
}

impl BlocksRefused {
    /// The environment of alice's app on `store`, its requests going through these.
    fn env(
        w: &World,
        store: Arc<dyn pubky_dispatch_client::store::StateStore>,
    ) -> pubky_dispatch_client::app::AppEnv {
        let mut env = w.env(&w.alice, store);
        env.transport = Arc::new(Self {
            inner: Arc::clone(&w.router),
            dispatch: Arc::clone(w.alice.dispatch()),
        });
        env
    }
}

impl pubky_dispatch_client::transport::Transport for BlocksRefused {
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
        if request.method == "POST" && request.path_and_query.ends_with("/ops") {
            let batch = pubky_dispatch_client::client::Batch::from_body(request.body.clone());
            let blocks = batch.unwrap().ops().iter().any(|op| {
                matches!(
                    op.body().kind,
                    pubky_dispatch_core::ops::OpKind::DenyPut { .. }
                )
            });
            if blocks {
                self.dispatch.fail_next(Fault::Error {
                    path: "/ops".into(),
                    code: ErrorCode::PermissionMissing,
                    current: serde_json::Value::Null,
                });
            }
        }
        self.inner.send(request)
    }
}

/// Alice's app `wallet`, which pays and manages her contacts, with bob's shop invited.
async fn managing_wallet(w: &World) -> Paykit {
    let scopes = paykit_sdk::AppScopes::new().pay().manage_contacts();
    let mut wallet = w.join(&w.alice, "wallet", scopes.build().unwrap()).await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    wallet
}

async fn queued_request(w: &World, shop: &mut Paykit) -> String {
    w.alice.dispatch().fail_next(Fault::Error {
        path: "/inbox".into(),
        code: ErrorCode::Unavailable,
        current: serde_json::Value::Null,
    });
    let sent = shop
        .send_request(w.alice_id(), draft("1", w.clock.now_ms()))
        .await
        .unwrap();
    assert!(matches!(sent.delivery, MessageDelivery::Queued { .. }));
    sent.msg_id
}

async fn restore_shop(w: &World, shop: &mut Paykit, reads: &Arc<ScriptedIdentityReads>) -> Paykit {
    let backup = shop.backup().await.unwrap();
    let mut env = w.env(&w.bob, store());
    env.homeserver = Arc::clone(reads) as Arc<dyn pubky_dispatch_client::app::HomeserverReader>;
    let restored = Paykit::restore(
        env,
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_eq!(restored.app().restore_held_cursor(), None);
    restored
}

#[tokio::test]
async fn test_restore_first_read_holds_a_queued_request() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let msg_id = queued_request(&w, &mut shop).await;
    let reads = Arc::new(ScriptedIdentityReads::new(
        Arc::clone(&w.homeserver),
        Arc::clone(&w.clock),
    ));
    let mut restored = restore_shop(&w, &mut shop, &reads).await;
    assert!(matches!(
        restored.message_delivery(&msg_id).await.unwrap(),
        Some(MessageDelivery::Queued { .. })
    ));
    reads.then(w.bob_id(), 0, true);
    let result = restored.flush().await;
    wallet.receive(None).await.unwrap();
    assert!(wallet.requests().await.unwrap().is_empty());
    let error = result.expect_err("the restore's identity read is unavailable");
    assert!(matches!(
        error.refusal(),
        Some(Refusal::IdentityUnavailable(_))
    ));
    assert!(matches!(
        restored.message_delivery(&msg_id).await.unwrap(),
        Some(MessageDelivery::Queued { .. })
    ));
}

#[tokio::test]
async fn test_restore_first_read_holds_a_new_request() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let reads = Arc::new(ScriptedIdentityReads::new(
        Arc::clone(&w.homeserver),
        Arc::clone(&w.clock),
    ));
    let mut restored = restore_shop(&w, &mut shop, &reads).await;
    reads.then(w.bob_id(), 0, true);
    let result = restored
        .send_request(w.alice_id(), draft("1", w.clock.now_ms()))
        .await;
    wallet.receive(None).await.unwrap();
    assert!(wallet.requests().await.unwrap().is_empty());
    let error = result.expect_err("the restore's identity read is unavailable");
    assert!(matches!(
        error.refusal(),
        Some(Refusal::IdentityUnavailable(_))
    ));
    // The failed first read leaves the public activity view unlisted. Inspect the
    // retained records without asserting that the SDK view is already available.
    assert!(restored
        .app()
        .records_of("paykit.payee_activity")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn test_restore_first_read_withdraws_the_original_request_after_confirmation() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let msg_id = queued_request(&w, &mut shop).await;
    let reads = Arc::new(ScriptedIdentityReads::new(
        Arc::clone(&w.homeserver),
        Arc::clone(&w.clock),
    ));
    let mut restored = restore_shop(&w, &mut shop, &reads).await;
    assert!(restored
        .app_mut()
        .refresh_identity()
        .await
        .unwrap()
        .confirmed_at()
        .is_some());
    let checked = restored.receive(None).await.unwrap().held_messages;
    assert_eq!(checked.withdrawn, 1);
    assert!(restored.app().restore_held_cursor().is_some());
    restored.flush().await.unwrap();
    assert!(!wallet
        .receive(None)
        .await
        .unwrap()
        .applied
        .contains(&msg_id));
    assert!(wallet.requests().await.unwrap().is_empty());
    assert!(restored.message_delivery(&msg_id).await.unwrap().is_none());
}

#[tokio::test]
async fn test_restore_first_read_retries_a_queued_reply_after_reload() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.bob.dispatch().fail_next(Fault::Error {
        path: "/inbox".into(),
        code: ErrorCode::Unavailable,
        current: serde_json::Value::Null,
    });
    let msg_id = wallet.reject_request(&request, None).await.unwrap();
    assert!(matches!(
        wallet.message_delivery(&msg_id).await.unwrap(),
        Some(MessageDelivery::Queued { .. })
    ));
    let backup = wallet.backup().await.unwrap();
    let storage = store();
    let reads = Arc::new(ScriptedIdentityReads::new(
        Arc::clone(&w.homeserver),
        Arc::clone(&w.clock),
    ));
    let mut env = w.env(&w.alice, Arc::clone(&storage));
    env.homeserver = Arc::clone(&reads) as Arc<dyn pubky_dispatch_client::app::HomeserverReader>;
    let mut restored = Paykit::restore(
        env,
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let app_id = restored.app_id();
    for reload in [false, true] {
        if reload {
            drop(restored);
            restored = w
                .load_with_homeserver(
                    &w.alice,
                    Arc::clone(&storage),
                    app_id,
                    Arc::clone(&reads) as Arc<dyn pubky_dispatch_client::app::HomeserverReader>,
                )
                .await;
        }
        assert_eq!(restored.app().restore_held_cursor(), None);
        reads.then(w.alice_id(), 0, true);
        let error = restored.flush().await.unwrap_err();
        assert!(matches!(
            error.refusal(),
            Some(Refusal::IdentityUnavailable(_))
        ));
        assert!(matches!(
            restored.message_delivery(&msg_id).await.unwrap(),
            Some(MessageDelivery::Queued { .. })
        ));
        let summary = shop.receive(None).await.unwrap();
        assert!(!summary.applied.contains(&msg_id));
        assert_eq!(
            shop.payee_activity().await.unwrap()[0].status,
            paykit_sdk::PayeeStatus::Requested
        );
    }
    restored.flush().await.unwrap();
    assert!(restored.app().restore_held_cursor().is_some());
    let summary = shop.receive(None).await.unwrap();
    assert!(summary.applied.contains(&msg_id));
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        paykit_sdk::PayeeStatus::Rejected
    );
    assert!(matches!(
        restored.message_delivery(&msg_id).await.unwrap(),
        Some(MessageDelivery::Accepted { .. })
    ));
}

#[tokio::test]
async fn test_restore_first_read_retries_after_feed_failure() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let msg_id = queued_request(&w, &mut shop).await;
    let reads = Arc::new(ScriptedIdentityReads::new(
        Arc::clone(&w.homeserver),
        Arc::clone(&w.clock),
    ));
    let mut restored = restore_shop(&w, &mut shop, &reads).await;
    w.bob.dispatch().fail_next(Fault::Error {
        path: "/feed".into(),
        code: ErrorCode::Unavailable,
        current: serde_json::Value::Null,
    });
    assert!(restored.flush().await.is_err());
    wallet.receive(None).await.unwrap();
    assert!(wallet.requests().await.unwrap().is_empty());
    assert!(matches!(
        restored.message_delivery(&msg_id).await.unwrap(),
        Some(MessageDelivery::Queued { .. })
    ));
    restored.flush().await.unwrap();
    assert!(restored.message_delivery(&msg_id).await.unwrap().is_none());
    assert!(!wallet
        .receive(None)
        .await
        .unwrap()
        .applied
        .contains(&msg_id));
    assert!(wallet.requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_restore_first_read_preserves_the_implicit_report_through_an_error() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    drop(wallet);
    // The backup is behind the service cursor. This request is still unread by either wallet.
    let sent = shop
        .send_request(w.alice_id(), draft("3", w.clock.now_ms()))
        .await
        .unwrap();
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.flush().await.unwrap();
    assert!(matches!(
        restored.app().restore_held_cursor(),
        Some(pubky_dispatch_client::app::HeldCursor::Ahead { .. })
    ));
    assert!(restored
        .app()
        .sent_to(&w.bob_id(), 0, u64::MAX)
        .await
        .unwrap()
        .iter()
        .any(|message| message.kind == "paykit.resend_request"));
    assert!(
        matches!(sent.delivery, MessageDelivery::Accepted { .. }),
        "{:?}",
        sent.delivery
    );
    w.alice.dispatch().fail_next(Fault::Error {
        path: "/feed".into(),
        code: ErrorCode::Unavailable,
        current: serde_json::Value::Null,
    });
    assert!(restored.receive(None).await.is_err());
    let summary = restored.receive(None).await.unwrap();
    assert!(
        summary.resends >= 1,
        "the implicit read's resend request stays in its summary"
    );
    assert_eq!(
        summary
            .applied
            .iter()
            .filter(|id| *id == &sent.msg_id)
            .count(),
        1,
        "{summary:?}"
    );
    assert_eq!(
        summary
            .report
            .events
            .iter()
            .filter(|event| matches!(event,
        pubky_dispatch_client::app::AppEvent::MessageReceived { msg_id, .. }
        if msg_id == &sent.msg_id))
            .count(),
        1
    );
    let later = restored.receive(None).await.unwrap();
    assert!(!later.applied.contains(&sent.msg_id));
}

#[tokio::test]
async fn test_restore_first_read_does_not_confirm_a_held_request() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.flush().await.unwrap();
    assert!(matches!(
        restored.app().restore_held_cursor(),
        Some(pubky_dispatch_client::app::HeldCursor::Ahead { .. })
    ));
    assert!(restored.request(&request).await.unwrap().held.is_some());
    assert!(restored
        .app()
        .protocol_scan("paykit", b"hc/")
        .await
        .unwrap()
        .is_empty());
    assert!(w.rail.all_executions().is_empty());
}
#[tokio::test]
async fn test_restore_first_read_block_refusal_keeps_other_current_blocks() {
    let w = World::new();
    let mut wallet = managing_wallet(&w).await;
    let backup = wallet.backup().await.unwrap();
    let mut manager = w
        .join(
            &w.alice,
            "manager",
            paykit_sdk::AppScopes::new()
                .manage_contacts()
                .build()
                .unwrap(),
        )
        .await;
    manager.block(&w.carol_id()).await.unwrap();
    let mut restored = Paykit::restore(
        BlocksRefused::env(&w, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_eq!(restored.app().restore_held_cursor(), None);
    let error = restored.block(&w.bob_id()).await.unwrap_err();
    assert_eq!(
        error.code(),
        Some(ErrorCode::PermissionMissing),
        "{error:?}"
    );
    assert!(restored.app().restore_held_cursor().is_some());
    let mark = format!("bk/{}", pubky_dispatch_core::enc::b64(&w.bob_id()));
    assert!(restored
        .app()
        .protocol_get("paykit", mark.as_bytes())
        .await
        .unwrap()
        .is_none());
    let bytes = restored
        .app()
        .protocol_get("paykit", b"dl")
        .await
        .unwrap()
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let denied: Vec<[u8; 32]> = serde_json::from_value(value["d"].clone()).unwrap();
    assert_eq!(denied, vec![w.carol_id()]);
    let actual = restored.app_mut().allow_list().await.unwrap();
    assert_eq!(actual.deny, denied);
}

#[tokio::test]
async fn test_restore_first_read_block_refusal_preserves_the_page_report() {
    let w = World::new();
    let mut wallet = managing_wallet(&w).await;
    let mut shop = w.shop().await;
    let backup = wallet.backup().await.unwrap();
    let sent = shop
        .send_request(w.alice_id(), draft("1", w.clock.now_ms()))
        .await
        .unwrap();
    assert!(matches!(sent.delivery, MessageDelivery::Accepted { .. }));
    let mut restored = Paykit::restore(
        BlocksRefused::env(&w, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let error = restored.block(&w.carol_id()).await.unwrap_err();
    assert_eq!(
        error.code(),
        Some(ErrorCode::PermissionMissing),
        "{error:?}"
    );
    assert!(restored.app().restore_held_cursor().is_some());
    let summary = restored.receive(None).await.unwrap();
    assert_eq!(
        summary
            .applied
            .iter()
            .filter(|id| *id == &sent.msg_id)
            .count(),
        1
    );
    assert_eq!(
        summary
            .report
            .events
            .iter()
            .filter(|event| matches!(event,
        pubky_dispatch_client::app::AppEvent::MessageReceived { msg_id, .. }
        if msg_id == &sent.msg_id))
            .count(),
        1
    );
    let later = restored.receive(None).await.unwrap();
    assert!(!later.applied.contains(&sent.msg_id));
    assert!(!later.report.events.iter().any(|event| matches!(event,
        pubky_dispatch_client::app::AppEvent::MessageReceived { msg_id, .. }
        if msg_id == &sent.msg_id)));
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_restore_first_read_keeps_block_intent_when_identity_is_unavailable() {
    let w = World::new();
    let mut wallet = w
        .join(
            &w.alice,
            "manager",
            paykit_sdk::AppScopes::new()
                .pay()
                .manage_contacts()
                .build()
                .unwrap(),
        )
        .await;
    let backup = wallet.backup().await.unwrap();
    let storage = store();
    let reads = Arc::new(ScriptedIdentityReads::new(
        Arc::clone(&w.homeserver),
        Arc::clone(&w.clock),
    ));
    let mut env = w.env(&w.alice, Arc::clone(&storage));
    env.homeserver = Arc::clone(&reads) as Arc<dyn pubky_dispatch_client::app::HomeserverReader>;
    let mut restored = Paykit::restore(
        env,
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    reads.then(w.alice_id(), 0, true);
    let error = restored.block(&w.bob_id()).await.unwrap_err();
    assert!(matches!(
        error.refusal(),
        Some(Refusal::IdentityUnavailable(_))
    ));
    let mark = format!("bk/{}", pubky_dispatch_core::enc::b64(&w.bob_id()));
    let before = restored
        .app()
        .protocol_get("paykit", mark.as_bytes())
        .await
        .unwrap()
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&before).unwrap();
    assert_eq!(value["d"]["blocked"], true);
    assert!(value["d"]["batch"].is_null());
    let app_id = restored.app_id();
    drop(restored);
    let mut restored = w
        .load_with_homeserver(
            &w.alice,
            storage,
            app_id,
            Arc::clone(&reads) as Arc<dyn pubky_dispatch_client::app::HomeserverReader>,
        )
        .await;
    assert_eq!(
        restored
            .app()
            .protocol_get("paykit", mark.as_bytes())
            .await
            .unwrap(),
        Some(before)
    );
    restored.flush().await.unwrap();
    assert!(restored
        .app_mut()
        .allow_list()
        .await
        .unwrap()
        .deny
        .contains(&w.bob_id()));
    assert!(restored
        .app()
        .protocol_get("paykit", mark.as_bytes())
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn test_restore_first_read_missing_identity_holds_the_queued_request() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let msg_id = queued_request(&w, &mut shop).await;
    let reads = Arc::new(ScriptedIdentityReads::new(
        Arc::clone(&w.homeserver),
        Arc::clone(&w.clock),
    ));
    let mut restored = restore_shop(&w, &mut shop, &reads).await;
    w.homeserver
        .remove(w.bob_id(), pubky_dispatch_core::records::IDENTITY_PATH);
    assert_eq!(restored.app().identity_confirmed_at(), None);
    let result = restored.flush().await;
    assert_eq!(restored.app().identity_confirmed_at(), None);
    let summary = wallet.receive(None).await.unwrap();
    assert!(
        !summary.applied.contains(&msg_id),
        "queued request delivered with no identity confirmation; flush={result:?}, verdict={:?}",
        restored.app().restore_held_cursor()
    );
    let delivery = restored.message_delivery(&msg_id).await.unwrap();
    assert!(
        matches!(delivery, Some(MessageDelivery::Queued { .. })),
        "unconfirmed identity delivery={delivery:?}; flush={result:?}; verdict={:?}",
        restored.app().restore_held_cursor()
    );
}

#[tokio::test]
async fn test_restore_first_read_older_identity_holds_the_queued_request() {
    use pubky_dispatch_client::app::HomeserverReader;
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let old = w
        .homeserver
        .get(
            w.bob_id(),
            pubky_dispatch_core::records::IDENTITY_PATH.into(),
            None,
        )
        .await
        .unwrap()
        .unwrap();
    let msg_id = queued_request(&w, &mut shop).await;
    let _spare = w
        .join(
            &w.bob,
            "spare",
            paykit_sdk::AppScopes::new().request().build().unwrap(),
        )
        .await;
    shop.receive(None).await.unwrap();
    let reads = Arc::new(ScriptedIdentityReads::new(
        Arc::clone(&w.homeserver),
        Arc::clone(&w.clock),
    ));
    let mut restored = restore_shop(&w, &mut shop, &reads).await;
    w.homeserver
        .put(w.bob_id(), pubky_dispatch_core::records::IDENTITY_PATH, old);
    assert_eq!(restored.app().identity_confirmed_at(), None);
    assert!(matches!(
        restored.app_mut().refresh_identity().await.unwrap(),
        pubky_dispatch_client::app::IdentityRefresh::Older { .. }
    ));
    let result = restored.flush().await;
    assert_eq!(restored.app().identity_confirmed_at(), None);
    let delivery = restored.message_delivery(&msg_id).await.unwrap();
    let summary = wallet.receive(None).await.unwrap();
    assert!(
        !summary.applied.contains(&msg_id),
        "queued request delivered after unconfirmed Older identity; flush={result:?}, verdict={:?}",
        restored.app().restore_held_cursor()
    );
    assert!(
        matches!(delivery, Some(MessageDelivery::Queued { .. })),
        "unconfirmed identity delivery={delivery:?}; flush={result:?}; verdict={:?}",
        restored.app().restore_held_cursor()
    );
}

#[tokio::test]
async fn test_restore_first_read_newer_directory_identity_requires_confirmation() {
    use pubky_dispatch_client::app::HomeserverReader;
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let old = w
        .homeserver
        .get(
            w.bob_id(),
            pubky_dispatch_core::records::IDENTITY_PATH.into(),
            None,
        )
        .await
        .unwrap()
        .unwrap();
    let msg_id = queued_request(&w, &mut shop).await;
    let backup = shop.backup().await.unwrap();
    let _spare = w
        .join(
            &w.bob,
            "spare",
            paykit_sdk::AppScopes::new().request().build().unwrap(),
        )
        .await;
    w.homeserver
        .put(w.bob_id(), pubky_dispatch_core::records::IDENTITY_PATH, old);
    let mut restored = Paykit::restore(
        w.env(&w.bob, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_eq!(restored.app().restore_held_cursor(), None);
    assert_eq!(restored.app().identity_confirmed_at(), None);
    let result = restored.flush().await;
    assert_eq!(
        restored.app().identity_confirmed_at(),
        None,
        "newer directory copy must not be mistaken for the prior Homeserver confirmation"
    );
    let delivery = restored.message_delivery(&msg_id).await.unwrap();
    let summary = wallet.receive(None).await.unwrap();
    assert!(!summary.applied.contains(&msg_id), "request delivered while newest own identity is unconfirmed; flush={result:?}; verdict={:?}; delivery={delivery:?}", restored.app().restore_held_cursor());
    assert!(
        matches!(delivery, Some(MessageDelivery::Queued { .. })),
        "delivery={delivery:?}; flush={result:?}; verdict={:?}",
        restored.app().restore_held_cursor()
    );
}

#[tokio::test]
async fn test_restore_first_read_newer_directory_identity_confirmed_withdraws() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let msg_id = queued_request(&w, &mut shop).await;
    let backup = shop.backup().await.unwrap();
    let _spare = w
        .join(
            &w.bob,
            "spare",
            paykit_sdk::AppScopes::new().request().build().unwrap(),
        )
        .await;
    let mut restored = Paykit::restore(
        w.env(&w.bob, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_eq!(restored.app().restore_held_cursor(), None);
    assert_eq!(restored.app().identity_confirmed_at(), None);
    restored.flush().await.unwrap();
    assert!(restored.app().identity_confirmed_at().is_some());
    assert!(restored.message_delivery(&msg_id).await.unwrap().is_none());
    assert!(!wallet
        .receive(None)
        .await
        .unwrap()
        .applied
        .contains(&msg_id));
}

#[derive(Clone, Copy)]
enum BlockFailure {
    None,
    Keep,
    Commit,
}

struct BlockFailureStore {
    inner: pubky_dispatch_client::store::MemoryStore,
    target: Vec<u8>,
    failure: BlockFailure,
    finalization_fails: bool,
    armed: std::sync::atomic::AtomicBool,
    failures: std::sync::atomic::AtomicUsize,
}

impl pubky_dispatch_client::store::StateStore for BlockFailureStore {
    fn get(
        &self,
        ns: &str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, pubky_dispatch_client::error::StoreError> {
        self.inner.get(ns, key)
    }

    fn scan(
        &self,
        ns: &str,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: u32,
    ) -> Result<Vec<pubky_dispatch_client::store::KeyValue>, pubky_dispatch_client::error::StoreError>
    {
        use std::sync::atomic::Ordering;
        if self.finalization_fails
            && prefix == b"duty/"
            && self
                .failures
                .compare_exchange(1, 2, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            return Err(pubky_dispatch_client::error::StoreError::Corrupt);
        }
        self.inner.scan(ns, prefix, after, limit)
    }

    fn commit(
        &self,
        batch: pubky_dispatch_client::store::WriteBatch,
    ) -> Result<(), pubky_dispatch_client::error::StoreError> {
        self.commit_with(batch, |batch| {
            self.inner
                .commit(batch)
                .map(|()| pubky_dispatch_client::store::CommitOutcome::Applied)
        })
        .map(|_| ())
    }

    fn acquire(
        &self,
        ns: &str,
        owner: pubky_dispatch_client::store::StoreOwner,
    ) -> Result<
        pubky_dispatch_client::store::AcquireOutcome,
        pubky_dispatch_client::error::StoreError,
    > {
        self.inner.acquire(ns, owner)
    }

    fn commit_if(
        &self,
        ns: &str,
        owner: pubky_dispatch_client::store::StoreOwner,
        batch: pubky_dispatch_client::store::WriteBatch,
    ) -> Result<pubky_dispatch_client::store::CommitOutcome, pubky_dispatch_client::error::StoreError>
    {
        self.commit_with(batch, |batch| self.inner.commit_if(ns, owner, batch))
    }
}
impl BlockFailureStore {
    fn commit_with(
        &self,
        batch: pubky_dispatch_client::store::WriteBatch,
        apply: impl FnOnce(
            pubky_dispatch_client::store::WriteBatch,
        ) -> Result<
            pubky_dispatch_client::store::CommitOutcome,
            pubky_dispatch_client::error::StoreError,
        >,
    ) -> Result<pubky_dispatch_client::store::CommitOutcome, pubky_dispatch_client::error::StoreError>
    {
        use pubky_dispatch_client::store::Write;
        use std::sync::atomic::Ordering;
        let matches = batch
            .writes()
            .iter()
            .any(|write| match (self.failure, write) {
                (BlockFailure::Commit, Write::Delete { key, .. }) => key == &self.target,
                (BlockFailure::Keep, Write::Put { key, value, .. }) if key.starts_with(b"opq/") => {
                    let value: serde_json::Value = serde_json::from_slice(value).unwrap();
                    let bytes =
                        pubky_dispatch_core::enc::unb64(value["d"]["body"].as_str().unwrap())
                            .unwrap();
                    pubky_dispatch_client::client::Batch::from_body(bytes)
                        .unwrap()
                        .ops()
                        .iter()
                        .any(|op| {
                            matches!(
                                op.body().kind,
                                pubky_dispatch_core::ops::OpKind::DenyPut { .. }
                            )
                        })
                }
                _ => false,
            });
        if matches && self.armed.swap(false, Ordering::SeqCst) {
            self.failures.fetch_add(1, Ordering::SeqCst);
            return Err(pubky_dispatch_client::error::StoreError::Unavailable);
        }
        apply(batch)
    }
}

async fn block_after_first_page(failure: BlockFailure, refused: bool, finalization_fails: bool) {
    use pubky_dispatch_client::error::StoreError;
    use pubky_dispatch_client::store::StateStore;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let w = World::new();
    let mut wallet = managing_wallet(&w).await;
    let mut shop = w.shop().await;
    let backup = wallet.backup().await.unwrap();
    let sent = shop
        .send_request(w.alice_id(), draft("1", w.clock.now_ms()))
        .await
        .unwrap();
    assert!(matches!(sent.delivery, MessageDelivery::Accepted { .. }));
    let target = format!(
        "p/paykit/bk/{}",
        pubky_dispatch_core::enc::b64(&w.carol_id())
    )
    .into_bytes();
    let faults = Arc::new(BlockFailureStore {
        inner: Default::default(),
        target,
        failure,
        finalization_fails,
        armed: AtomicBool::new(false),
        failures: AtomicUsize::new(0),
    });
    let kept = Arc::clone(&faults) as Arc<dyn StateStore>;
    let env = if refused {
        BlocksRefused::env(&w, kept)
    } else {
        w.env(&w.alice, kept)
    };
    let mut restored = Paykit::restore(
        env,
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    faults.armed.store(true, Ordering::SeqCst);
    let result = restored.block(&w.carol_id()).await;
    match (failure, finalization_fails) {
        (BlockFailure::None, false) => result.unwrap(),
        (_, true) => assert!(
            matches!(
                result,
                Err(paykit_sdk::PaykitError::Client(
                    pubky_dispatch_client::app::AppError::Store(StoreError::Corrupt)
                ))
            ),
            "{result:?}"
        ),
        _ => assert!(
            matches!(
                result,
                Err(paykit_sdk::PaykitError::Client(
                    pubky_dispatch_client::app::AppError::Store(StoreError::Unavailable)
                ))
            ),
            "{result:?}"
        ),
    }
    let expected = if matches!(failure, BlockFailure::None) {
        0
    } else {
        1 + usize::from(finalization_fails)
    };
    assert_eq!(faults.failures.load(Ordering::SeqCst), expected);
    assert!(restored.app().restore_held_cursor().is_some());
    if !finalization_fails {
        let summary = restored.receive(None).await.unwrap();
        assert_eq!(
            summary
                .applied
                .iter()
                .filter(|id| *id == &sent.msg_id)
                .count(),
            1
        );
        assert_eq!(summary.report.events.iter().filter(|event| matches!(event,
            pubky_dispatch_client::app::AppEvent::MessageReceived { msg_id, .. } if msg_id == &sent.msg_id)).count(), 1);
        let later = restored.receive(None).await.unwrap();
        assert!(!later.applied.contains(&sent.msg_id));
        assert!(!later.report.events.iter().any(|event| matches!(event,
            pubky_dispatch_client::app::AppEvent::MessageReceived { msg_id, .. } if msg_id == &sent.msg_id)));
    }
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_restore_first_read_block_success_reports_the_page_once() {
    Box::pin(block_after_first_page(BlockFailure::None, false, false)).await;
}

#[tokio::test]
async fn test_restore_first_read_block_store_error_reports_the_page_once() {
    Box::pin(block_after_first_page(BlockFailure::Keep, false, false)).await;
}

#[tokio::test]
async fn test_restore_first_read_block_commit_error_reports_the_page_once() {
    Box::pin(block_after_first_page(BlockFailure::Commit, false, false)).await;
}

#[tokio::test]
async fn test_restore_first_read_block_rollback_error_reports_the_page_once() {
    Box::pin(block_after_first_page(BlockFailure::Commit, true, false)).await;
}

#[tokio::test]
async fn test_restore_first_read_finalization_error_precedes_block_error() {
    Box::pin(block_after_first_page(BlockFailure::Commit, true, true)).await;
}

/// Alice's wallet, which has invited bob, restored from a backup under `backed_up`, and the
/// script of its reads of `identity.json`. Its signer has renewed it for `renewed` since, if
/// given: the first read takes the renewal.
pub(crate) async fn restored_wallet(
    w: &World,
    backed_up: paykit_sdk::AppScopes,
    renewed: Option<paykit_sdk::AppScopes>,
) -> (Paykit, Arc<ScriptedIdentityReads>) {
    restored_wallet_with(w, backed_up, renewed, true).await
}

/// [`restored_wallet`], the signer having stored the keys of the renewed scopes or not yet
/// (`keys`).
async fn restored_wallet_with(
    w: &World,
    backed_up: paykit_sdk::AppScopes,
    renewed: Option<paykit_sdk::AppScopes>,
    keys: bool,
) -> (Paykit, Arc<ScriptedIdentityReads>) {
    let backed_up = crate::blocked::with_every_permission(backed_up);
    let mut wallet = w.join(&w.alice, "wallet", backed_up).await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    restored_from(w, wallet, renewed, keys, false).await
}

/// `wallet`, one of alice's, restored from its backup as [`restored_wallet_with`] does. With
/// `published`, `wallet` has taken the renewal and put it in the app's record before.
async fn restored_from(
    w: &World,
    mut wallet: Paykit,
    renewed: Option<paykit_sdk::AppScopes>,
    keys: bool,
    published: bool,
) -> (Paykit, Arc<ScriptedIdentityReads>) {
    let (app_id, held) = (wallet.app_id(), wallet.app().cert().clone());
    let backup = wallet.backup().await.unwrap();
    if let Some(scopes) = renewed {
        renewed_for(w, app_id, &held, scopes, keys);
    }
    if published {
        wallet.receive(None).await.unwrap();
        assert_ne!(wallet.app().cert().hash(), held.hash());
    }
    drop(wallet);
    let reads = Arc::new(ScriptedIdentityReads::new(
        Arc::clone(&w.homeserver),
        Arc::clone(&w.clock),
    ));
    let mut env = w.env(&w.alice, store());
    env.homeserver = Arc::clone(&reads) as Arc<dyn pubky_dispatch_client::app::HomeserverReader>;
    let restored = Paykit::restore(
        env,
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    (restored, reads)
}

/// Alice's signer renews her wallet `app_id`, under `held` until then, for `scopes`: a later
/// read of the wallet takes the renewal. The signer has stored the keys of `scopes` or not yet
/// (`keys`).
pub(crate) fn renewed_for(
    w: &World,
    app_id: [u8; 16],
    held: &pubky_dispatch_core::records::AppCert,
    scopes: paykit_sdk::AppScopes,
    keys: bool,
) {
    use crate::{blocked::with_every_permission, certificate};
    let renewed = certificate::renew(w, app_id, &with_every_permission(scopes), 1_000);
    certificate::list(w, app_id, held, &renewed);
    if keys {
        certificate::store_bundle_for(&w.alice, app_id, &renewed);
    }
}

/// Whether `error` is the refusal of an app without `paykit_manage_contacts`.
fn manage_contacts_missing(error: &paykit_sdk::PaykitError) -> bool {
    matches!(error.refusal(), Some(Refusal::ScopeMissing(scope)) if scope == "paykit_manage_contacts")
}

#[tokio::test]
async fn test_restore_first_read_contact_changes_need_the_scope_of_the_renewed_certificate() {
    // The first read takes a renewal without `paykit_manage_contacts`. `lists.manage` stays,
    // for another protocol's scope, and changes no list in Paykit: nothing is sent, and no
    // block stays counted (Paykit spec 3.1).
    let scopes = paykit_sdk::AppScopes::new;
    for block in [true, false] {
        let w = World::new();
        let backed_up = scopes().pay().manage_contacts();
        let (mut wallet, _) = restored_wallet(&w, backed_up, Some(scopes().pay())).await;
        let error = if block {
            wallet.block(&w.bob_id()).await.unwrap_err()
        } else {
            wallet.manage_contacts().await.map(|_| ()).unwrap_err()
        };
        assert!(manage_contacts_missing(&error), "block {block}: {error:?}");
        assert!(wallet.blocked_counterparties().await.unwrap().is_empty());
        let lists = wallet.app_mut().allow_list().await.unwrap();
        assert!(lists.deny.is_empty());
    }
}

#[tokio::test]
async fn test_restore_first_read_still_owed_without_the_scope_leaves_no_block() {
    // The renewal the first read takes drops `paykit_manage_contacts` and adds a scope whose
    // key hasn't come, so that read isn't done. The block is refused for the scope and taken
    // back all the same, since this app could no longer lift it (Paykit spec 3.1, 8.1).
    let scopes = paykit_sdk::AppScopes::new;
    let w = World::new();
    let (backed_up, renewed) = (scopes().pay().manage_contacts(), scopes().pay().request());
    let (mut wallet, _) = restored_wallet_with(&w, backed_up, Some(renewed), false).await;
    let error = wallet.block(&w.bob_id()).await.unwrap_err();
    assert_eq!(wallet.app().restore_held_cursor(), None);
    assert!(manage_contacts_missing(&error), "{error:?}");
    assert!(wallet.blocked_counterparties().await.unwrap().is_empty());
}

/// The renewals the next receive tells of, after the calls that made the first read.
async fn renewals_told(wallet: &mut Paykit) -> usize {
    use pubky_dispatch_client::app::AppEvent;
    let events = wallet.receive(None).await.unwrap().report.events;
    let taken = |event: &&AppEvent| matches!(event, AppEvent::CertificateTaken { .. });
    events.iter().filter(taken).count()
}

#[tokio::test]
async fn test_restore_first_read_contact_changes_go_once_it_takes_the_scope() {
    // The renewal the first read takes has `paykit_manage_contacts`, whether the certificate
    // in the backup had it or not (Paykit spec 3.1). The call that made the read goes
    // through, and the host is told of the renewal once.
    let scopes = paykit_sdk::AppScopes::new;
    let managing = || scopes().pay().manage_contacts();
    for backed_up in [scopes().pay(), managing()] {
        for block in [true, false] {
            let w = World::new();
            let (mut wallet, _) = restored_wallet(&w, backed_up.clone(), Some(managing())).await;
            if block {
                wallet.block(&w.bob_id()).await.unwrap();
                let lists = wallet.app_mut().allow_list().await.unwrap();
                assert_eq!(lists.deny, [w.bob_id()]);
            } else {
                let app = wallet.manage_contacts().await.unwrap();
                app.keep_peer(&w.carol_id()).await.unwrap();
                assert!(app.admits(&w.carol_id()).await.unwrap());
            }
            assert_eq!(renewals_told(&mut wallet).await, 1);
        }
    }
}

#[tokio::test]
async fn test_restore_first_read_goes_on_past_a_renewal_in_one_receive() {
    // The client ends a read at the renewal it takes, before the feed (Dispatch spec 8.2):
    // the receive reads on to the page that settles the restore (Dispatch spec 12.4).
    let pay = || paykit_sdk::AppScopes::new().pay();
    let w = World::new();
    let (mut wallet, _) = restored_wallet(&w, pay(), Some(pay())).await;
    let earlier = wallet.app().cert().hash();
    let report = wallet.receive(None).await.unwrap().report;
    assert_ne!(wallet.app().cert().hash(), earlier);
    assert!(!report.more && report.held_cursor.is_some(), "{report:?}");
}

#[tokio::test]
async fn test_restore_first_read_goes_on_past_a_renewal_while_a_call_waits() {
    // While a call waits, a read lists one page (Dispatch spec 8.2), so the first read takes
    // several receives. Each gets a page further and says that there is more, and the answer
    // the backup holds stays held until the restore is settled (Dispatch spec 12.4). The
    // receive that takes a renewal reads on past it, so a renewal takes no receive more. It
    // lists no second page either, when another copy of the wallet has published the renewal.
    let pay = || paykit_sdk::AppScopes::new().pay();
    let mut receives = Vec::new();
    for (renewed, published) in [(None, false), (Some(pay()), false), (Some(pay()), true)] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        w.bob.dispatch().fail_next(Fault::Error {
            path: "/inbox".into(),
            code: ErrorCode::Unavailable,
            current: serde_json::Value::Null,
        });
        let answer = wallet.reject_request(&request, None).await.unwrap();
        let (mut wallet, _) = restored_from(&w, wallet, renewed, true, published).await;
        let calls = WaitingCalls::default();
        let call = calls.add();
        let (mut listed, mut owed) = (Vec::new(), 0);
        let settled = loop {
            let before = w.router.log().len();
            let read = wallet.receive_until_called(&calls).await.unwrap();
            if read.report.held_cursor.is_some() {
                break read;
            }
            owed += 1;
            let mut asked = w.router.log().split_off(before);
            asked.retain(|request| request.contains("records?collection"));
            asked.dedup();
            assert_eq!(asked.len(), 1, "published {published}: {asked:?}");
            let further = asked.last().is_some_and(|page| !listed.contains(page));
            assert!(further, "{asked:?} after {listed:?}");
            listed.append(&mut asked);
            assert!(read.report.more && wallet.reads_on(), "{read:?}");
            let held = read.held_messages;
            assert_eq!((held.released, held.still_held), (0, Some(1)));
            assert!(shop.receive(None).await.unwrap().applied.is_empty());
        };
        receives.push(owed);
        drop(call);
        let read = wallet.receive(None).await.unwrap();
        let released = settled.held_messages.released + read.held_messages.released;
        assert_eq!(released, 1, "{settled:?} {read:?}");
        wallet.flush().await.unwrap();
        let applied = shop.receive(None).await.unwrap().applied;
        assert!(applied.contains(&answer));
    }
    assert!(receives[0] > 1, "{receives:?}");
    assert!(receives.iter().all(|n| *n == receives[0]), "{receives:?}");
}

#[tokio::test]
async fn test_restore_first_read_that_fails_past_a_renewal_keeps_its_report() {
    // The read that goes on past the renewal can't confirm the own identity: the call ends
    // with that failure and changes nothing. The next one goes, and the host is told of the
    // renewal once (Dispatch spec 12.4).
    let scopes = paykit_sdk::AppScopes::new;
    let w = World::new();
    let renewed = Some(scopes().pay().manage_contacts());
    let (mut wallet, reads) = restored_wallet(&w, scopes().pay(), renewed).await;
    reads.then(w.alice_id(), 0, false);
    reads.then(w.alice_id(), 0, true);
    let error = wallet.block(&w.bob_id()).await.unwrap_err();
    assert!(
        matches!(error.refusal(), Some(Refusal::IdentityUnavailable(_))),
        "{error:?}"
    );
    assert!(wallet.blocked_counterparties().await.unwrap().is_empty());
    wallet.block(&w.bob_id()).await.unwrap();
    assert_eq!(renewals_told(&mut wallet).await, 1);
}

#[tokio::test]
async fn test_restore_first_read_that_fails_without_the_scope_leaves_no_block() {
    // The certificate has no `paykit_manage_contacts`, and the first read fails: the block
    // wasn't marked before it, so the refusal of the next try leaves bob as he was, and the
    // request of his that waits in the inbox is taken as any other (Paykit spec 3.1, 8.1).
    let pay = paykit_sdk::AppScopes::new().pay();
    let w = World::new();
    let (mut wallet, reads) = restored_wallet(&w, pay, None).await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    reads.then(w.alice_id(), 0, true);
    let error = wallet.block(&w.bob_id()).await.unwrap_err();
    assert!(
        matches!(error.refusal(), Some(Refusal::IdentityUnavailable(_))),
        "{error:?}"
    );
    assert!(wallet.blocked_counterparties().await.unwrap().is_empty());
    let error = wallet.block(&w.bob_id()).await.unwrap_err();
    assert!(manage_contacts_missing(&error), "{error:?}");
    assert!(wallet.blocked_counterparties().await.unwrap().is_empty());
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.spam_count(&w.bob_id()).await.unwrap(), 0);
    assert_eq!(wallet.requests().await.unwrap().len(), 1);
}

/// Block bob from a wallet whose backup has `paykit_manage_contacts`, so that the block counts
/// before the first read. The first read takes a renewal without the scope, and the call then
/// fails as `fail` scripts it, with the error `expected`. It leaves no block, since this app
/// could no longer lift one: bob's next request is taken as any other (Paykit spec 3.1, 8.1).
async fn block_taken_back_after_a_failed_read(
    fail: impl FnOnce(&World, &ScriptedIdentityReads),
    expected: impl FnOnce(&paykit_sdk::PaykitError) -> bool,
) {
    let scopes = paykit_sdk::AppScopes::new;
    let w = World::new();
    let backed_up = scopes().pay().manage_contacts();
    let (mut wallet, reads) = restored_wallet(&w, backed_up, Some(scopes().pay())).await;
    let earlier = wallet.app().cert().hash();
    fail(&w, &reads);
    let error = wallet.block(&w.bob_id()).await.unwrap_err();
    assert!(expected(&error), "{error:?}");
    assert_ne!(wallet.app().cert().hash(), earlier);
    assert!(wallet.blocked_counterparties().await.unwrap().is_empty());
    let error = wallet.block(&w.bob_id()).await.unwrap_err();
    assert!(manage_contacts_missing(&error), "{error:?}");
    assert_eq!(renewals_told(&mut wallet).await, 1);
    assert!(wallet.blocked_counterparties().await.unwrap().is_empty());
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.spam_count(&w.bob_id()).await.unwrap(), 0);
    assert_eq!(wallet.requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_restore_first_read_that_fails_once_it_lost_the_scope_leaves_no_block() {
    // The read that takes the renewal fails at the listing it makes next.
    let fail = |w: &World, _: &ScriptedIdentityReads| {
        w.alice.dispatch().fail_next(Fault::Error {
            path: "records?collection".into(),
            code: ErrorCode::Unavailable,
            current: serde_json::Value::Null,
        });
    };
    let unlisted = |error: &paykit_sdk::PaykitError| {
        matches!(
            error,
            paykit_sdk::PaykitError::Client(pubky_dispatch_client::app::AppError::Dispatch(_))
        )
    };
    Box::pin(block_taken_back_after_a_failed_read(fail, unlisted)).await;
}

#[tokio::test]
async fn test_restore_first_read_that_fails_past_a_renewal_without_the_scope_leaves_no_block() {
    // The read that takes the renewal ends before the feed, at a page from before a newer
    // directory. The one that goes on past it can't confirm the own identity.
    let fail = |w: &World, reads: &ScriptedIdentityReads| {
        w.alice.dispatch().fail_next(Fault::Head {
            path: "records?collection".into(),
            at: Some(w.alice.dispatch().tip_seq()),
            forked: false,
        });
        reads.then(w.alice_id(), 0, false);
        reads.then(w.alice_id(), 0, true);
    };
    let unconfirmed = |error: &paykit_sdk::PaykitError| {
        matches!(error.refusal(), Some(Refusal::IdentityUnavailable(_)))
    };
    Box::pin(block_taken_back_after_a_failed_read(fail, unconfirmed)).await;
}
