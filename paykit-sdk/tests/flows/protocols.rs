//! Certificates holding several protocols' scopes (Dispatch wire 3.1 "Several protocols",
//! Paykit wire 3.1): another protocol's scopes authorize nothing in Paykit.

use paykit_sdk::Paykit;
use pubky_dispatch_client::app::AppEvent;
use pubky_dispatch_client::testing::AppSpec;
use pubky_dispatch_core::scopes::Permission;
use serde_json::json;

use crate::common::World;

/// Bob's app `name`, registered at his Dispatch with `scopes` and `permissions`, sends alice's
/// `wallet` a `paykit.payment_request`. Returns whether the wallet dropped it at check 8 and
/// whether it recorded the request.
async fn request_from_app(scopes: &[&str], permissions: &[Permission]) -> (bool, bool) {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let keys = w.bob.identity().app_keys("app");
    w.bob
        .register_app(&keys, &AppSpec::new(scopes).with_permissions(permissions))
        .unwrap();
    let body = json!({
        "amount": { "asset": "btc", "value": "1" },
        "payment_reference": "order-1",
        "proposal_expires_at": null,
        "payment_endpoints": { "btc-lightning-bolt11": "lnbc1invoice" }
    });
    w.inject(
        &w.bob,
        "app",
        &w.alice,
        &[wallet.app_id()],
        "paykit.payment_request",
        Vec::new(),
        body.as_object().cloned().unwrap(),
    );
    let summary = wallet.receive(None).await.unwrap();
    let dropped = summary
        .report
        .events
        .iter()
        .any(|e| matches!(e, AppEvent::MessageDropped { check: 8, .. }));
    let recorded = !wallet.requests().await.unwrap().is_empty();
    (dropped, recorded)
}

#[tokio::test]
async fn test_protocols_chat_only_payment_request_dropped() {
    // A chat-only certificate is valid at Paykit's verifiers, but its payment_request is
    // dropped at check 8: it holds no `paykit_request` (Paykit spec 3.3).
    let (dropped, recorded) = request_from_app(&["chat"], &[Permission::ListsRead]).await;
    assert!(dropped, "dropped at check 8");
    assert!(!recorded);
}

#[tokio::test]
async fn test_protocols_payee_that_also_chats_request_recorded() {
    // `paykit_request` beside `chat`, with the chat's lists.read: a Paykit App, and its request is
    // taken.
    let (dropped, recorded) = request_from_app(
        &[
            "paykit_request",
            "paykit_settlements",
            "paykit_contacts",
            "chat",
        ],
        &[Permission::ListsRead, Permission::ReplyAdd],
    )
    .await;
    assert!(!dropped);
    assert!(recorded);
}

#[tokio::test]
async fn test_protocols_chat_only_app_requires_its_registered_protocol() {
    // A valid chat certificate holds no Paykit kind, but Paykit alone cannot own its
    // scope root (Dispatch wire 3.1): the host must register the chat protocol too.
    let w = World::new();
    let scopes = paykit_sdk::RequestedScopes::new(vec!["chat".into()], vec![Permission::ListsRead]);
    let request = w.approve(&w.alice, "chat", &scopes);
    let result = Paykit::join(
        w.env(&w.alice, crate::common::store()),
        paykit_sdk::PaykitConfig::default(),
        request,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await;
    assert!(matches!(
        result,
        Err(paykit_sdk::PaykitError::Client(
            pubky_dispatch_client::app::AppError::Refused(
                pubky_dispatch_client::app::Refusal::Usage(_)
            )
        ))
    ));
}

#[tokio::test]
async fn test_protocols_local_writes_require_the_registered_owner() {
    use pubky_dispatch_client::app::{AppError, LocalWrite, OpBatch, Refusal};

    let w = World::new();
    let storage = crate::common::store();
    let mut wallet = w.wallet_on("wallet", std::sync::Arc::clone(&storage)).await;
    let app_id = wallet.app_id();
    let before = wallet.app().protocol_scan("paykit", b"").await.unwrap();
    let (key, value) = before.first().unwrap().clone();
    let write = LocalWrite::Put {
        key: key.clone(),
        value: value.clone(),
    };
    assert!(matches!(
        wallet
            .app_mut()
            .protocol_commit("chat", std::slice::from_ref(&write))
            .await,
        Err(AppError::Refused(Refusal::Usage(_)))
    ));
    assert!(matches!(
        wallet
            .app_mut()
            .submit_batch(OpBatch::new().locals(vec![write.clone()]))
            .await,
        Err(AppError::Refused(Refusal::Usage(_)))
    ));
    assert_eq!(
        wallet.app().protocol_scan("paykit", b"").await.unwrap(),
        before
    );
    assert!(matches!(
        wallet.app().protocol_get("chat", &key).await,
        Err(AppError::Refused(Refusal::Usage(_)))
    ));
    wallet
        .app_mut()
        .protocol_commit("paykit", &[write])
        .await
        .unwrap();
    assert_eq!(
        wallet.app().protocol_get("paykit", &key).await.unwrap(),
        Some(value)
    );
    drop(wallet);
    let wallet = w
        .load_with(
            &w.alice,
            storage,
            app_id,
            std::sync::Arc::clone(&w.clock),
            paykit_sdk::PaykitConfig::default(),
        )
        .await;
    assert_eq!(
        wallet.app().protocol_scan("paykit", b"").await.unwrap(),
        before
    );
}

/// The reason of every check-8 drop in `events`.
fn check_8_reasons(events: &[AppEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            AppEvent::MessageDropped {
                check: 8, reason, ..
            } => Some(reason.clone()),
            _ => None,
        })
        .collect()
}

/// Asserts that `events` hold exactly one check-8 drop, whose reason is the Dispatch's one
/// `invalid: ` in front of the rule starting `rule` (Dispatch wire 5.1 check 8).
fn assert_one_check_8_drop_naming(events: &[AppEvent], rule: &str) {
    let reasons = check_8_reasons(events);
    assert_eq!(reasons.len(), 1, "one check-8 drop: {reasons:?}");
    let reason = &reasons[0];
    assert_eq!(reason.matches("invalid: ").count(), 1, "{reason}");
    assert!(reason.starts_with(&format!("invalid: {rule}")), "{reason}");
}

#[tokio::test]
async fn test_protocols_check_8_drop_reason_names_its_rule_once() {
    // A Paykit kind recipients don't know, from a Paykit App of another identity, is dropped at
    // check 8 (Paykit wire 4.1), and the reason names that rule once.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let keys = w.bob.identity().app_keys("app");
    w.bob
        .register_app(
            &keys,
            &AppSpec::new(&["paykit_request", "paykit_settlements", "paykit_contacts"])
                .with_permissions(&[Permission::ListsRead, Permission::ReplyAdd]),
        )
        .unwrap();
    w.inject(
        &w.bob,
        "app",
        &w.alice,
        &[wallet.app_id()],
        "paykit.no_such_kind",
        Vec::new(),
        serde_json::Map::new(),
    );
    let summary = wallet.receive(None).await.unwrap();
    assert_one_check_8_drop_naming(&summary.report.events, "Paykit wire 4.1: ");
}

#[tokio::test]
async fn test_protocols_check_8_scope_drop_reason_names_its_rule_once() {
    // A chat-only app's payment_request is dropped at check 8: its scopes don't allow the kind
    // (Paykit spec 3.3), and the reason names that rule once.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let keys = w.bob.identity().app_keys("app");
    w.bob
        .register_app(
            &keys,
            &AppSpec::new(&["chat"]).with_permissions(&[Permission::ListsRead]),
        )
        .unwrap();
    let body = json!({
        "amount": { "asset": "btc", "value": "1" },
        "payment_reference": "order-1",
        "proposal_expires_at": null,
        "payment_endpoints": { "btc-lightning-bolt11": "lnbc1invoice" }
    });
    w.inject(
        &w.bob,
        "app",
        &w.alice,
        &[wallet.app_id()],
        "paykit.payment_request",
        Vec::new(),
        body.as_object().cloned().unwrap(),
    );
    let summary = wallet.receive(None).await.unwrap();
    assert_one_check_8_drop_naming(&summary.report.events, "Paykit spec 3.3: ");
}
