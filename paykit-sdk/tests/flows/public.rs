//! Public payments (Paykit spec 4, 8.4; Paykit wire 3.2): to a payee app's public endpoints,
//! read from its record on the Homeserver, only while the record is valid, current and
//! within its lifetime.

use paykit_sdk::app_records::{PublicAppFailureReason, PublicPaymentList};
use paykit_sdk::{PayOptions, PayOutcome, PayeeStatus, PaymentMode, Refusal, UnrequestedPayment};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_core::records::{app_record_path, AppCert, AppRecord, RenewedCert};
use serde_json::{json, Value};

use crate::common::{btc, endpoint, FinishRestore, World, HOUR_MS};

const DAY_MS: u64 = 24 * HOUR_MS;

/// Bob's `shop` publishes its record on his Homeserver with `member` as its Paykit member,
/// expiring at `expires_at`, made now.
pub(crate) fn publish(w: &World, member: Value, expires_at: Option<u64>) -> Vec<u8> {
    publish_at(w, member, w.clock.now_ms(), expires_at)
}

/// As [`publish`], made at `updated_at`. Returns the bytes served.
fn publish_at(w: &World, member: Value, updated_at: u64, expires_at: Option<u64>) -> Vec<u8> {
    publish_app_at(w, "shop", member, updated_at, expires_at)
}

/// As [`publish_at`], for bob's app `app`.
pub(crate) fn publish_app_at(
    w: &World,
    app: &str,
    member: Value,
    updated_at: u64,
    expires_at: Option<u64>,
) -> Vec<u8> {
    let keys = w.bob.identity().app_keys(app);
    let app_id = keys.app_id_bytes();
    let held = w.bob.dispatch().app(&app_id).record.unwrap();
    let mut body = AppRecord::verify(&held, &w.bob_id())
        .unwrap()
        .body()
        .clone();
    let Value::Object(member) = member else {
        unreachable!()
    };
    body.protocols.insert("paykit".into(), member);
    body.updated_at = updated_at;
    body.expires_at = expires_at;
    let record = AppRecord::sign(&keys, body).unwrap();
    let bytes = serde_json::to_vec(record.signed()).unwrap();
    w.homeserver
        .put(w.bob_id(), &app_record_path(&app_id), bytes.clone());
    bytes
}

/// Bob's Homeserver serves `bytes` as the shop's record.
fn serve(w: &World, bytes: &[u8]) {
    let app_id = w.bob.identity().app_keys("shop").app_id_bytes();
    w.homeserver
        .put(w.bob_id(), &app_record_path(&app_id), bytes.to_vec());
}

/// A member with one public endpoint.
pub(crate) fn one_endpoint(id: &str, payload: &str) -> Value {
    json!({ "public_endpoints": { id: payload } })
}

/// The endpoint identifiers of bob's public endpoints, as the wallet reads them now.
async fn listed(wallet: &mut paykit_sdk::Paykit, w: &World) -> Vec<String> {
    wallet
        .public_endpoints(&w.bob_id(), None)
        .await
        .unwrap()
        .endpoints
        .into_iter()
        .map(|e| e.endpoint_id.as_str().to_owned())
        .collect()
}

/// Bob's public Payment List as the wallet reads it now.
async fn read(wallet: &mut paykit_sdk::Paykit, w: &World) -> PublicPaymentList {
    wallet.public_endpoints(&w.bob_id(), None).await.unwrap()
}

/// The endpoint identifiers of `list`.
fn ids(list: &PublicPaymentList) -> Vec<&str> {
    list.endpoints
        .iter()
        .map(|e| e.endpoint_id.as_str())
        .collect()
}

/// Whether `list` reports exactly `app`'s failures, in order, each `Refused` or `Expired`
/// naming its rule as `rules` give.
fn fails_with(list: &PublicPaymentList, app: [u8; 16], rules: &[&str]) -> bool {
    list.failures.len() == rules.len()
        && list.failures.iter().zip(rules).all(|(failure, rule)| {
            failure.app_id == app
                && match &failure.reason {
                    PublicAppFailureReason::Refused(text)
                    | PublicAppFailureReason::Expired(text) => text.contains(rule),
                    _ => false,
                }
        })
}

pub(crate) fn tip_jar() -> Value {
    json!({
        "capabilities": { "endpoint_identifiers": ["btc-lightning-bolt12"] },
        "public_endpoints": { "btc-lightning-bolt12": "lno1tips" }
    })
}

pub(crate) fn public_to_bob(w: &World) -> UnrequestedPayment {
    UnrequestedPayment::new(w.bob_id(), btc("0.001"))
        .with_options(PayOptions::default().with_mode(PaymentMode::Public(UserConfirmed::new())))
}

#[tokio::test]
async fn test_public_endpoint_paid_proven_and_credited() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    // Bob shares nothing privately; his shop's public endpoint is on his Homeserver. He
    // admits alice's proof as a conversation he starts.
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    publish(&w, tip_jar(), Some(w.clock.now_ms() + 30 * DAY_MS));
    let listed = wallet
        .public_endpoints(&w.bob_id(), None)
        .await
        .unwrap()
        .endpoints;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].endpoint_id, endpoint("btc-lightning-bolt12"));
    assert_eq!(listed[0].app_id, shop.app_id());

    let outcome = wallet
        .pay_without_request(public_to_bob(&w))
        .await
        .outcome
        .unwrap();
    let PayOutcome::Paid { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(w.rail.executions(&attempt_id), 1);
    assert_eq!(
        wallet.payments().await.unwrap()[0].endpoint_id,
        endpoint("btc-lightning-bolt12")
    );
    // The payee credits it by its settlement and verifies it by its own method.
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].status, PayeeStatus::ProofReceived);
    assert!(shop
        .verify_payment(&sales[0].record)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn test_public_malformed_record_refused() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let shop = w.shop().await;
    // A key of public_endpoints that isn't a Payment Endpoint Identifier (Paykit wire 1.4,
    // 3.2): the reader refuses the whole record.
    publish(
        &w,
        json!({ "public_endpoints": { "private": "lno1tips", "btc-lightning-bolt12": "lno1" } }),
        Some(w.clock.now_ms() + 30 * DAY_MS),
    );
    let read = wallet.public_endpoints(&w.bob_id(), None).await.unwrap();
    assert!(read.endpoints.is_empty());
    assert_eq!(read.failures.len(), 1, "{read:?}");
    assert_eq!(read.failures[0].app_id, shop.app_id());
    assert!(
        matches!(read.failures[0].reason, PublicAppFailureReason::Refused(_)),
        "{read:?}"
    );
    let refused = wallet
        .pay_without_request(public_to_bob(&w))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::NoDestination(_))),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    assert!(wallet.payments().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_public_expired_or_stale_record_refused() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    // Expired: past its own expires_at.
    publish(&w, tip_jar(), Some(w.clock.now_ms() + HOUR_MS));
    w.clock.advance_ms(HOUR_MS);
    let refused = wallet
        .pay_without_request(public_to_bob(&w))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::NoDestination(_))),
        "{refused:?}"
    );
    // Stale: it signed an expiry a year ahead, but the identity trusts a record for 90 days
    // after its updated_at (Paykit spec 4, record age limit).
    publish(&w, tip_jar(), Some(w.clock.now_ms() + 365 * DAY_MS));
    w.clock.advance_ms(90 * DAY_MS);
    // The payer's copy of bob's identity.json is renewed meanwhile, as it would be.
    let refused = wallet
        .pay_without_request(public_to_bob(&w))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::NoDestination(_))),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_public_record_under_a_renewed_certificate_paid_only_while_open_and_unexpired() {
    // Bob's shop still serves its record under its earlier certificate, one that lasts two
    // hours, after his signer renewed it. The record is paid while the renewal is open and
    // that certificate hasn't expired. Once the renewal is closed, whatever its `until`, or
    // the certificate has expired, nothing is handed to the payment method (Paykit spec 4;
    // Dispatch wire 3.8).
    for (closed_in, after, refused_for) in [
        (None, 0, None),
        (Some(HOUR_MS), 0, Some("the sending app isn't current")),
        (
            None,
            2 * HOUR_MS,
            Some("the certificate the record carries has expired"),
        ),
    ] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        shop.app_mut().invite(&w.alice_id()).await.unwrap();
        let held = w.bob.dispatch().app(&shop.app_id()).record.unwrap();
        let held = AppRecord::verify(&held, &w.bob_id()).unwrap();
        let now = w.clock.now_ms();
        let mut body = held.cert().body().clone();
        body.issued_at = now;
        body.expires_at = now + 2 * HOUR_MS;
        let earlier = AppCert::issue(w.bob.identity().key(), body).unwrap();
        w.bob
            .next_doc(|body| {
                body.renewed.push(RenewedCert {
                    app_id: shop.app_id(),
                    cert: earlier.hash(),
                    until: closed_in.map(|ms| now + ms),
                });
            })
            .unwrap();
        w.clock.advance_ms(after);
        crate::final_check::serve_shop_under(&w, &earlier, w.clock.now_ms(), None);

        let outcome = wallet.pay_without_request(public_to_bob(&w)).await.outcome;
        let Some(rule) = refused_for else {
            assert!(
                matches!(outcome, Ok(PayOutcome::Paid { .. })),
                "{outcome:?}"
            );
            assert_eq!(w.rail.all_executions().len(), 1);
            continue;
        };
        let refused = outcome.unwrap_err();
        assert!(
            matches!(refused.refusal(), Some(Refusal::NoDestination(_))),
            "{rule}: {refused:?}"
        );
        assert!(w.rail.all_executions().is_empty(), "{rule}");
        assert!(wallet.payments().await.unwrap().is_empty(), "{rule}");
        let read = read(&mut wallet, &w).await;
        assert!(fails_with(&read, shop.app_id(), &[rule]), "{read:?}");
    }
}

#[tokio::test]
async fn test_public_record_expired_by_the_service_time_alone_is_refused() {
    // The wallet's device clock runs ten seconds behind the service. Once the service time
    // it verified reaches the record's expiry, by its own expires_at and by its updated_at
    // plus the record age limit alike, the record has expired, and the refusal says the
    // device clock is behind (Paykit spec 7.2, check the destination).
    for age_limit in [false, true] {
        let w = World::new();
        let wallet_store = crate::common::store();
        let wallet = w
            .wallet_on("wallet", std::sync::Arc::clone(&wallet_store))
            .await;
        let app_id = wallet.app_id();
        drop(wallet);
        let _shop = w.shop().await;
        let expires = if age_limit {
            // A null expires_at lasts until updated_at plus the 90-day age limit.
            publish(&w, tip_jar(), None);
            w.clock.now_ms() + 90 * DAY_MS
        } else {
            publish(&w, tip_jar(), Some(w.clock.now_ms() + HOUR_MS));
            w.clock.now_ms() + HOUR_MS
        };
        w.clock.set_ms(expires);
        let behind = std::sync::Arc::new(pubky_dispatch_client::clock::TestClock::new(
            expires - 10_000,
        ));
        let mut wallet = w
            .load_on_clock(&w.alice, wallet_store, app_id, behind)
            .await;
        wallet.receive(None).await.unwrap();
        assert!(wallet
            .app()
            .highest_service_time()
            .is_some_and(|at| at >= expires));
        let refused = wallet
            .pay_without_request(public_to_bob(&w))
            .await
            .outcome
            .unwrap_err();
        assert!(
            matches!(refused.refusal(), Some(Refusal::NoDestination(_))),
            "{age_limit}: {refused:?}"
        );
        assert!(
            format!("{refused:?}").contains("the device clock is behind"),
            "{age_limit}: {refused:?}"
        );
        assert!(w.rail.all_executions().is_empty(), "{age_limit}");
    }
}

#[tokio::test]
async fn test_public_record_without_public_endpoints_offers_none() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    // No record on the Homeserver at all, then one without public endpoints: neither offers
    // an endpoint, and neither is a failure.
    let none = PublicPaymentList::default();
    assert_eq!(
        wallet.public_endpoints(&w.bob_id(), None).await.unwrap(),
        none
    );
    publish(
        &w,
        json!({ "capabilities": { "endpoint_identifiers": [] } }),
        None,
    );
    assert_eq!(
        wallet.public_endpoints(&w.bob_id(), None).await.unwrap(),
        none
    );
    let refused = wallet
        .pay_without_request(public_to_bob(&w))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::NoDestination(_))),
        "{refused:?}"
    );
}

#[tokio::test]
async fn test_public_older_record_after_a_newer_one_not_used() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    let older = publish_at(
        &w,
        one_endpoint("btc-lightning-bolt11", "lnbc1old"),
        t0,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt11"]);
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt12", "lno1new"),
        t0 + 1000,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt12"]);
    // A stale copy is served again: an older record never replaces a newer one (Dispatch spec
    // 4.2), and the payment goes to the newer record's endpoint.
    serve(&w, &older);
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt12"]);
    let outcome = wallet
        .pay_without_request(public_to_bob(&w))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(
        wallet.payments().await.unwrap()[0].endpoint_id,
        endpoint("btc-lightning-bolt12")
    );
}

#[tokio::test]
async fn test_public_conflicting_records_use_the_earlier_one_until_a_later_one() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt11", "lnbc1first"),
        t0,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt11"]);
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt12", "lno1a"),
        t0 + 1000,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt12"]);
    // Another body at the same updated_at: a conflict. Neither is used, it is told as the
    // shop's failure, and the wallet keeps using the earlier record it holds (Dispatch spec
    // 4.2): discovery and a payment agree.
    publish_at(
        &w,
        one_endpoint("btc-bitcoin-p2wpkh", "bc1qother"),
        t0 + 1000,
        expiry,
    );
    let list = read(&mut wallet, &w).await;
    assert_eq!(ids(&list), ["btc-lightning-bolt11"]);
    assert!(
        fails_with(&list, shop.app_id(), &["Dispatch spec 4.2"]),
        "{list:?}"
    );
    let paid = wallet.pay_without_request(public_to_bob(&w)).await;
    assert_eq!(paid.public_failures, list.failures);
    let outcome = paid.outcome.unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(
        wallet.payments().await.unwrap()[0].endpoint_id,
        endpoint("btc-lightning-bolt11")
    );
    // A strictly later record ends the conflict, and with it the failure.
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt12", "lno1b"),
        t0 + 2000,
        expiry,
    );
    let list = read(&mut wallet, &w).await;
    assert_eq!(ids(&list), ["btc-lightning-bolt12"]);
    assert!(list.failures.is_empty(), "{list:?}");
}

#[tokio::test]
async fn test_public_conflict_sides_leave_the_history_together() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    // Every updated_at is a conflict, more of them than the history keeps: no side of an
    // older one is ever the earlier record a later conflict falls back to.
    for i in 0..34u64 {
        publish_at(
            &w,
            one_endpoint("btc-lightning-bolt11", &format!("lnbc1a{i}")),
            t0 + i,
            expiry,
        );
        listed(&mut wallet, &w).await;
        publish_at(
            &w,
            one_endpoint("btc-lightning-bolt12", &format!("lno1b{i}")),
            t0 + i,
            expiry,
        );
        let list = read(&mut wallet, &w).await;
        assert!(list.endpoints.is_empty(), "pair {i}: {list:?}");
    }
}

#[tokio::test]
async fn test_public_older_record_served_again_answered_from_the_newer_one() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let t0 = w.clock.now_ms();
    let older = publish_at(
        &w,
        one_endpoint("btc-lightning-bolt11", "lnbc1old"),
        t0,
        Some(t0 + 2 * HOUR_MS),
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt11"]);
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt12", "lno1new"),
        t0 + 1000,
        Some(t0 + 30 * DAY_MS),
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt12"]);
    // The older record, now expired, is served again: it is superseded, never the app's
    // record again (Dispatch spec 4.2), and the newer one, checked as any record used, is.
    w.clock.advance_ms(3 * HOUR_MS);
    serve(&w, &older);
    let list = read(&mut wallet, &w).await;
    assert_eq!(ids(&list), ["btc-lightning-bolt12"]);
    assert!(list.failures.is_empty(), "{list:?}");
    let outcome = wallet
        .pay_without_request(public_to_bob(&w))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(
        wallet.payments().await.unwrap()[0].endpoint_id,
        endpoint("btc-lightning-bolt12")
    );
}

#[tokio::test]
async fn test_public_record_comparison_survives_a_reload() {
    let w = World::new();
    let base = crate::common::store();
    let mut wallet = w.wallet_on("wallet", std::sync::Arc::clone(&base)).await;
    let app_id = wallet.app_id();
    let _shop = w.shop().await;
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    let older = publish_at(
        &w,
        one_endpoint("btc-lightning-bolt11", "lnbc1old"),
        t0,
        expiry,
    );
    listed(&mut wallet, &w).await;
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt12", "lno1new"),
        t0 + 1000,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt12"]);
    drop(wallet);
    // Restarted, the wallet is served the older copy: what it saw is in its store.
    serve(&w, &older);
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            std::sync::Arc::clone(&base),
            app_id,
            std::sync::Arc::clone(&w.clock),
        )
        .await;
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt12"]);
}

/// Alice's wallet, its requests to bob's Dispatch going through a slow Dispatch, which doesn't
/// answer its public read of bob's identity.json until released, and a request from bob's
/// `shop` it holds. Bob's copy held is old, so paying looks it up again.
async fn beside_a_slow_dispatch(
    w: &World,
    shop: &mut paykit_sdk::Paykit,
) -> (
    paykit_sdk::Paykit,
    std::sync::Arc<crate::common::SlowDispatch>,
    paykit_sdk::RequestRef,
) {
    let base = crate::common::store();
    let mut wallet = w.wallet_on("wallet", std::sync::Arc::clone(&base)).await;
    let app_id = wallet.app_id();
    let request = crate::common::request_from(
        shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    drop(wallet);
    w.clock.advance_ms(11 * 60_000);
    let slow = std::sync::Arc::new(crate::common::SlowDispatch::new(
        std::sync::Arc::clone(&w.router),
        crate::common::BOB_ORIGIN,
    ));
    let wallet = w
        .load_with_transport(
            &w.alice,
            base,
            app_id,
            std::sync::Arc::clone(&slow)
                as std::sync::Arc<dyn pubky_dispatch_client::transport::Transport>,
        )
        .await;
    (wallet, slow, request)
}

/// `call`, which must finish in real time whatever the slow Dispatch does.
async fn bounded<T>(call: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(std::time::Duration::from_secs(10), call)
        .await
        .expect("the payment waited on the payee's Dispatch past its grace")
}

#[tokio::test]
async fn test_public_slow_dispatch_waited_on_only_through_its_grace() {
    let w = World::new();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    publish(&w, tip_jar(), Some(w.clock.now_ms() + 30 * DAY_MS));
    let (mut wallet, slow, _) = beside_a_slow_dispatch(&w, &mut shop).await;
    // The Dispatch doesn't answer within the grace after the Homeserver's reads: the user is
    // asked to confirm, and nothing is written (Paykit spec 4, 14; Dispatch spec 4.3).
    let unconfirmed = public_to_bob(&w)
        .with_options(PayOptions::default().with_mode(PaymentMode::Public(UserConfirmed::new())));
    let refused = bounded(wallet.pay_without_request(unconfirmed.clone()))
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::IdentityUnconfirmed));
    assert!(wallet.payments().await.unwrap().is_empty());
    // Its answer, arriving later, is still taken: the next payment goes on without asking.
    slow.release();
    let outcome = bounded(wallet.pay_without_request(unconfirmed))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

#[tokio::test]
async fn test_public_identity_source_starts_a_new_lookup_after_rollback() {
    let w = World::new();
    let mut shop = w.shop().await;
    publish(&w, tip_jar(), Some(w.clock.now_ms() + 30 * DAY_MS));
    let (mut wallet, _slow, _) = beside_a_slow_dispatch(&w, &mut shop).await;
    let began = w.clock.now_ms();
    let first = bounded(wallet.public_endpoints(&w.bob_id(), None))
        .await
        .unwrap_err();
    assert_eq!(first.refusal(), Some(&Refusal::IdentityUnconfirmed));

    // The first Dispatch lookup is still pending when the clock moves behind its
    // start. A fresh Homeserver read and a fresh grace can serve this confirmed call.
    w.clock.set_ms(began - 60_000);
    let reads = w.homeserver.identity_reads(&w.bob_id());
    let list = bounded(wallet.public_endpoints(&w.bob_id(), Some(UserConfirmed::new())))
        .await
        .unwrap();
    assert_eq!(ids(&list), ["btc-lightning-bolt12"]);
    assert!(w.homeserver.identity_reads(&w.bob_id()) > reads);
}

#[tokio::test]
async fn test_public_automatic_payment_waits_for_a_pending_dispatch() {
    use std::future::{poll_fn, Future};
    use std::sync::Arc;
    use std::task::Poll;
    let w = World::new();
    let saved = crate::common::store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&saved)).await;
    let app_id = wallet.app_id();
    let mut shop = w.shop().await;
    let mut draft = crate::common::draft("1", w.clock.now_ms());
    draft.destination = paykit_lib::bodies::RequestDestination::Any;
    let request = crate::common::request_from(&mut shop, w.alice_id(), draft).await;
    wallet.receive(None).await.unwrap();
    drop(wallet);
    w.clock.advance_ms(11 * 60_000);
    publish(&w, tip_jar(), Some(w.clock.now_ms() + DAY_MS));
    let slow = Arc::new(crate::common::SlowDispatch::new(
        Arc::clone(&w.router),
        crate::common::BOB_ORIGIN,
    ));
    let mut wallet = w
        .load_with_transport(
            &w.alice,
            saved,
            app_id,
            Arc::clone(&slow) as Arc<dyn pubky_dispatch_client::transport::Transport>,
        )
        .await;
    // An automatic payment waits for a read of this load (Paykit spec 8.1).
    bounded(wallet.receive(None)).await.unwrap();
    let mut payment =
        Box::pin(wallet.pay_request_automatically(&request, public_to_bob(&w).options));
    bounded(poll_fn(|cx| {
        assert!(
            payment.as_mut().poll(cx).is_pending(),
            "the payment stopped before the Dispatch answered"
        );
        if slow.has_waiter() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }))
    .await;
    assert!(w.rail.all_executions().is_empty());
    slow.release();
    let outcome = bounded(payment).await.outcome.unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

#[tokio::test]
async fn test_public_slow_dispatch_paid_once_the_user_confirms() {
    let w = World::new();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    publish(&w, tip_jar(), Some(w.clock.now_ms() + 30 * DAY_MS));
    let (mut wallet, _slow, _) = beside_a_slow_dispatch(&w, &mut shop).await;
    let mut payment = public_to_bob(&w);
    payment.options.unconfirmed_identity_confirmed = Some(UserConfirmed::new());
    let outcome = bounded(wallet.pay_without_request(payment))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_public_identity_source_stale_service_requires_user_confirmation() {
    use pubky_dispatch_client::app::DispatchCopy;
    use pubky_dispatch_client::clock::TestClock;
    use pubky_dispatch_client::testing::START_MS;
    use std::sync::Arc;

    let w = World::on_clocks(
        Arc::new(TestClock::new(START_MS)),
        Arc::new(TestClock::new(START_MS)),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut draft = crate::common::draft("1", w.clock.now_ms());
    draft.destination = paykit_lib::bodies::RequestDestination::Any;
    let request = crate::common::request_from(&mut shop, w.alice_id(), draft).await;
    wallet.receive(None).await.unwrap();
    publish(&w, tip_jar(), Some(w.clock.now_ms() + 30 * DAY_MS));

    // Bob's Dispatch still signs with its old clock. Only his Homeserver supplies a
    // current observation of the same document to the wallet.
    w.clock.advance_ms(11 * 60_000 + 1);
    let source = wallet
        .app_mut()
        .identity_of(&w.bob_id(), true)
        .await
        .unwrap();
    assert_eq!(source.dispatch_copy, DispatchCopy::Stale);
    assert_eq!(source.homeserver_read_ms, Some(w.clock.now_ms()));
    let public = public_to_bob(&w).options;
    let confirmed = public
        .clone()
        .with_unconfirmed_identity_confirmed(UserConfirmed::new());
    let refused = wallet
        .pay_request_automatically(&request, confirmed.clone())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::IdentityUnavailable(_))),
        "{refused:?}"
    );
    let refused = wallet
        .pay_request(&request, public)
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::IdentityUnconfirmed));
    assert!(w.rail.all_executions().is_empty());
    assert!(wallet.payments().await.unwrap().is_empty());
    let paid = wallet
        .pay_request(&request, confirmed)
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_public_failed_lookup_needs_the_exact_homeserver_version_even_with_consent() {
    use pubky_dispatch_client::app::DispatchCopy;
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    publish(&w, tip_jar(), Some(w.clock.now_ms() + 30 * DAY_MS));
    let higher = w.bob_directory_version(&mut wallet).await;
    let source = wallet
        .app_mut()
        .identity_of(&w.bob_id(), true)
        .await
        .unwrap();
    assert_eq!(source.doc.hash(), higher.hash());
    assert_eq!(source.dispatch_copy, DispatchCopy::Read);
    assert!(source.dispatch_read_ms.is_some());
    assert_eq!(source.homeserver_read_ms, None);

    w.router.remove(crate::common::BOB_ORIGIN);
    let source = wallet
        .app_mut()
        .identity_of(&w.bob_id(), true)
        .await
        .unwrap();
    assert_eq!(source.dispatch_copy, DispatchCopy::Unavailable);
    assert_eq!(source.homeserver_read_ms, None);
    let mut payment = public_to_bob(&w);
    payment.options.unconfirmed_identity_confirmed = Some(UserConfirmed::new());
    let refused = wallet
        .pay_without_request(payment.clone())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::IdentityUnavailable(_))),
        "{refused:?}"
    );
    assert!(wallet.payments().await.unwrap().is_empty());
    assert!(w.rail.all_executions().is_empty());

    w.homeserver.publish(&higher).unwrap();
    let source = wallet
        .app_mut()
        .identity_of(&w.bob_id(), true)
        .await
        .unwrap();
    assert_eq!(source.dispatch_copy, DispatchCopy::Unavailable);
    assert_eq!(source.homeserver_read_ms, Some(w.clock.now_ms()));
    let refused = wallet
        .pay_without_request(public_to_bob(&w))
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::IdentityUnconfirmed));
    assert!(wallet.payments().await.unwrap().is_empty());
    let paid = wallet.pay_without_request(payment).await.outcome.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_public_unconfirmed_payee_paid_only_once_the_user_confirms() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    publish(&w, tip_jar(), Some(w.clock.now_ms() + 30 * DAY_MS));
    // Bob's Dispatch can't be reached: a public endpoint needs its confirmation, or the
    // user's (Dispatch spec 4.3).
    w.router.remove(crate::common::BOB_ORIGIN);
    w.clock.advance_ms(11 * 60_000);
    let refused = wallet
        .pay_without_request(public_to_bob(&w))
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::IdentityUnconfirmed));
    let mut payment = public_to_bob(&w);
    payment.options.unconfirmed_identity_confirmed = Some(UserConfirmed::new());
    let outcome = wallet.pay_without_request(payment).await.outcome.unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

#[tokio::test]
async fn test_public_request_endpoint_beside_a_slow_dispatch_not_waited_on() {
    let w = World::new();
    let mut shop = w.shop().await;
    // A request's own endpoint is a verified message's: the Dispatch's answer isn't waited on
    // (Paykit spec 7.2).
    let (mut wallet, _slow, request) = beside_a_slow_dispatch(&w, &mut shop).await;
    let outcome = bounded(wallet.pay_request(&request, PayOptions::default()))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

#[tokio::test]
async fn test_public_record_of_an_app_only_the_dispatch_lists_read() {
    let w = World::new();
    // Bob's identity.json lists another app first; the Homeserver keeps serving that copy
    // after the shop joins, while his Dispatch serves the newer one listing the shop.
    let _other = w.labelled_shop("other", "other").await;
    let older = w
        .homeserver
        .file(w.bob_id(), pubky_dispatch_core::records::IDENTITY_PATH)
        .unwrap();
    let _shop = w.shop().await;
    publish(&w, tip_jar(), Some(w.clock.now_ms() + 30 * DAY_MS));
    w.homeserver.put(
        w.bob_id(),
        pubky_dispatch_core::records::IDENTITY_PATH,
        older,
    );
    // A wallet that never looked bob up: the first lookup starts from the older copy.
    let mut phone = w
        .join(
            &w.alice,
            "phone",
            paykit_sdk::AppScopes::new().pay().build().unwrap(),
        )
        .await;
    assert_eq!(listed(&mut phone, &w).await, ["btc-lightning-bolt12"]);
}

#[tokio::test]
async fn test_public_malformed_newer_record_is_the_apps_record_and_unusable() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let shop = w.shop().await;
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    let valid = publish_at(
        &w,
        one_endpoint("btc-lightning-bolt11", "lnbc1ok"),
        t0,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt11"]);
    // A newer record whose Paykit member doesn't read: it is the app's newest record (Dispatch
    // spec 4.2), and its endpoints are unusable (Paykit wire 3.2): the shop's failure, with
    // no endpoints from the valid record kept (Paykit spec 4).
    publish_at(
        &w,
        json!({ "public_endpoints": { "btc-lightning-bolt12": 7 } }),
        t0 + 1000,
        expiry,
    );
    let list = read(&mut wallet, &w).await;
    assert!(list.endpoints.is_empty(), "{list:?}");
    assert!(
        fails_with(&list, shop.app_id(), &["Paykit wire 3.2"]),
        "{list:?}"
    );
    // The valid record served again is older than the newest seen: it never comes back, and
    // the shop still fails.
    serve(&w, &valid);
    let list = read(&mut wallet, &w).await;
    assert!(list.endpoints.is_empty(), "{list:?}");
    assert!(
        fails_with(&list, shop.app_id(), &["Paykit wire 3.2"]),
        "{list:?}"
    );
}

#[tokio::test]
async fn test_public_equal_time_malformed_record_is_a_conflict_across_a_reload() {
    let w = World::new();
    let base = crate::common::store();
    let mut wallet = w.wallet_on("wallet", std::sync::Arc::clone(&base)).await;
    let app_id = wallet.app_id();
    let shop = w.shop().await;
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt11", "lnbc1old"),
        t0,
        expiry,
    );
    listed(&mut wallet, &w).await;
    let valid = publish_at(
        &w,
        one_endpoint("btc-lightning-bolt12", "lno1new"),
        t0 + 1000,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt12"]);
    // Another body at the same updated_at, its Paykit member malformed: still two bodies at
    // one updated_at, a conflict (Dispatch wire 3.2). The earlier record is used meanwhile.
    publish_at(
        &w,
        json!({ "public_endpoints": { "btc-lightning-bolt12": 7 } }),
        t0 + 1000,
        expiry,
    );
    let conflict = |list: &PublicPaymentList| {
        ids(list) == ["btc-lightning-bolt11"]
            && fails_with(list, shop.app_id(), &["Dispatch spec 4.2"])
    };
    let list = read(&mut wallet, &w).await;
    assert!(conflict(&list), "{list:?}");
    // Restarted and served the valid side again: the conflict was kept, and stays until a
    // strictly later record.
    drop(wallet);
    serve(&w, &valid);
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            std::sync::Arc::clone(&base),
            app_id,
            std::sync::Arc::clone(&w.clock),
        )
        .await;
    let list = read(&mut wallet, &w).await;
    assert!(conflict(&list), "{list:?}");
}

#[tokio::test]
async fn test_public_record_ahead_of_the_clock_gives_no_endpoints_of_the_held_one() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let shop = w.shop().await;
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt11", "lnbc1ok"),
        t0,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt11"]);
    // A record made a day ahead of the wallet's clock takes no part, and is the shop's
    // failure, with no endpoints from the record kept (Paykit spec 4).
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt12", "lno1ahead"),
        t0 + DAY_MS,
        expiry,
    );
    let list = read(&mut wallet, &w).await;
    assert!(list.endpoints.is_empty(), "{list:?}");
    assert!(
        fails_with(&list, shop.app_id(), &["ahead of the payer's clock"]),
        "{list:?}"
    );
}

#[tokio::test]
async fn test_public_refused_record_reported_over_a_held_record_without_endpoints() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let shop = w.shop().await;
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    publish_at(&w, json!({ "public_endpoints": {} }), t0, expiry);
    assert_eq!(read(&mut wallet, &w).await, PublicPaymentList::default());
    // The record held offers no endpoints, and nothing of it fails; the newer one served is
    // refused, which is the shop's failure all the same (Paykit spec 4).
    publish_at(
        &w,
        json!({ "public_endpoints": { "btc-lightning-bolt12": 7 } }),
        t0 + 1000,
        expiry,
    );
    let list = read(&mut wallet, &w).await;
    assert!(list.endpoints.is_empty(), "{list:?}");
    assert!(
        fails_with(&list, shop.app_id(), &["Paykit wire 3.2"]),
        "{list:?}"
    );
    // A payment finds no destination, and its refusal names that failure.
    let refused = wallet
        .pay_without_request(public_to_bob(&w))
        .await
        .outcome
        .unwrap_err();
    let Some(Refusal::NoDestination(text)) = refused.refusal() else {
        panic!("{refused:?}");
    };
    assert!(text.contains("Paykit wire 3.2"), "{text}");
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_public_refused_record_reported_once_over_an_expired_held_one() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let shop = w.shop().await;
    let t0 = w.clock.now_ms();
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt11", "lnbc1ok"),
        t0,
        Some(t0 + 2 * HOUR_MS),
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt11"]);
    // Past the held record's expires_at, a newer record served is refused: that is the
    // shop's one failure, and the record kept isn't judged.
    w.clock.advance_ms(3 * HOUR_MS);
    publish_at(
        &w,
        json!({ "public_endpoints": { "btc-lightning-bolt12": 7 } }),
        t0 + 1000,
        Some(t0 + 30 * DAY_MS),
    );
    let list = read(&mut wallet, &w).await;
    assert!(list.endpoints.is_empty(), "{list:?}");
    assert!(
        fails_with(&list, shop.app_id(), &["Paykit wire 3.2"]),
        "{list:?}"
    );
}

#[tokio::test]
async fn test_public_conflict_kept_past_the_history_bound_and_a_reload() {
    let w = World::new();
    let base = crate::common::store();
    let mut wallet = w.wallet_on("wallet", std::sync::Arc::clone(&base)).await;
    let app_id = wallet.app_id();
    let _shop = w.shop().await;
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    // More renewals than the history keeps, then a conflict at the newest updated_at.
    for i in 0..70u64 {
        publish_at(
            &w,
            one_endpoint("btc-lightning-bolt11", &format!("lnbc1r{i}")),
            t0 + i,
            expiry,
        );
        listed(&mut wallet, &w).await;
    }
    publish_at(
        &w,
        one_endpoint("btc-bitcoin-p2wpkh", "bc1qother"),
        t0 + 69,
        expiry,
    );
    // Neither side of the conflict is used: the wallet falls back to the earlier record.
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt11"]);
    // Many more bodies at that updated_at keep the conflict as it is, and a reload too: the
    // rejected endpoint never becomes usable.
    for i in 0..70u64 {
        publish_at(
            &w,
            one_endpoint("btc-bitcoin-p2tr", &format!("bc1p{i}")),
            t0 + 69,
            expiry,
        );
        assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt11"]);
    }
    drop(wallet);
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            std::sync::Arc::clone(&base),
            app_id,
            std::sync::Arc::clone(&w.clock),
        )
        .await;
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt11"]);
    publish_at(
        &w,
        one_endpoint("btc-bitcoin-p2wpkh", "bc1qsecond"),
        t0 + 69,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt11"]);
}

#[tokio::test]
async fn test_public_endpoint_the_payment_method_doesnt_pay_refused() {
    // Bob's public endpoint is Lightning; alice's method pays only on-chain: refused as
    // unsupported, nothing paid.
    let w = World::new();
    w.rail
        .set_endpoint_identifiers(vec![endpoint("btc-bitcoin-p2wpkh")]);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    publish(&w, tip_jar(), Some(w.clock.now_ms() + 30 * DAY_MS));
    let refused = wallet
        .pay_without_request(public_to_bob(&w))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(paykit_sdk::Refusal::UnsupportedEndpoint(_))
        ),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_public_endpoints_pay_the_payment_methods_first() {
    // Bob publishes two Lightning endpoints; the method prefers the one that comes second
    // by identifier.
    let w = World::new();
    w.rail.set_endpoint_identifiers(vec![
        endpoint("btc-lightning-bolt12"),
        endpoint("btc-lightning-bolt11"),
    ]);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    publish(
        &w,
        json!({ "public_endpoints": {
            "btc-lightning-bolt11": "lnbc1pub",
            "btc-lightning-bolt12": "lno1pub"
        } }),
        Some(w.clock.now_ms() + 30 * DAY_MS),
    );
    let outcome = wallet
        .pay_without_request(public_to_bob(&w))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(
        wallet.payments().await.unwrap()[0].endpoint_id.as_str(),
        "btc-lightning-bolt12"
    );
}

#[tokio::test]
async fn test_public_endpoints_of_every_app_in_the_payment_methods_order() {
    // Bob's public Payment List is both apps' endpoints together: the method's first choice
    // is paid though only the later app, by App ID, offers it, and the earlier one offers
    // its second.
    let w = World::new();
    w.rail.set_endpoint_identifiers(vec![
        endpoint("btc-lightning-bolt12"),
        endpoint("btc-lightning-bolt11"),
    ]);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut seller_wallet = w
        .join(
            &w.bob,
            "seller-wallet",
            paykit_sdk::AppScopes::new().request().build().unwrap(),
        )
        .await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    seller_wallet.app_mut().invite(&w.alice_id()).await.unwrap();
    let (earlier, later) = if shop.app_id() < seller_wallet.app_id() {
        ("shop", "seller-wallet")
    } else {
        ("seller-wallet", "shop")
    };
    let now = w.clock.now_ms();
    let expires_at = Some(now + 30 * DAY_MS);
    publish_app_at(
        &w,
        earlier,
        one_endpoint("btc-lightning-bolt11", "lnbc1earlier"),
        now,
        expires_at,
    );
    publish_app_at(
        &w,
        later,
        one_endpoint("btc-lightning-bolt12", "lno1later"),
        now,
        expires_at,
    );
    assert_eq!(
        listed(&mut wallet, &w).await.len(),
        2,
        "both apps' endpoints are listed"
    );
    let outcome = wallet
        .pay_without_request(public_to_bob(&w))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    // Only the later app offers it.
    assert_eq!(
        wallet.payments().await.unwrap()[0].endpoint_id.as_str(),
        "btc-lightning-bolt12"
    );
    // Both apps' endpoints were handed to the method at once, by App ID.
    let handed: Vec<String> = w
        .rail
        .selections()
        .last()
        .unwrap()
        .0
        .iter()
        .map(|c| format!("{} {} {}", c.id.get(), c.endpoint_id, c.payload.as_str()))
        .collect();
    assert_eq!(
        handed,
        [
            "0 btc-lightning-bolt11 lnbc1earlier",
            "1 btc-lightning-bolt12 lno1later"
        ]
    );
}

#[tokio::test]
async fn test_public_same_identifier_from_two_apps_pays_the_first_by_app_id() {
    // Bob's shop and second wallet both offer `btc-lightning-bolt12`, each its own payload. The
    // method is handed the endpoints by App ID (Paykit spec 4), and the fake rail's default
    // takes the first it is handed: the app with the lower App ID is paid.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut seller_wallet = w
        .join(
            &w.bob,
            "seller-wallet",
            paykit_sdk::AppScopes::new().request().build().unwrap(),
        )
        .await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    seller_wallet.app_mut().invite(&w.alice_id()).await.unwrap();
    let expires = Some(w.clock.now_ms() + 30 * DAY_MS);
    let now = w.clock.now_ms();
    publish_app_at(
        &w,
        "shop",
        one_endpoint("btc-lightning-bolt12", "lno1shop"),
        now,
        expires,
    );
    publish_app_at(
        &w,
        "seller-wallet",
        one_endpoint("btc-lightning-bolt12", "lno1wallet"),
        now,
        expires,
    );
    let (first, payload) = if shop.app_id() < seller_wallet.app_id() {
        (shop.app_id(), "lno1shop")
    } else {
        (seller_wallet.app_id(), "lno1wallet")
    };
    let offered = wallet
        .public_endpoints(&w.bob_id(), None)
        .await
        .unwrap()
        .endpoints;
    assert_eq!(offered.len(), 2, "{offered:?}");

    let outcome = wallet
        .pay_without_request(public_to_bob(&w))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    let (handed, _) = w.rail.selections().pop().unwrap();
    let payloads: Vec<&str> = handed.iter().map(|c| c.payload.as_str()).collect();
    assert_eq!(payloads[0], payload, "{payloads:?}");
    let records = wallet
        .app()
        .records_of("paykit.payer_activity")
        .await
        .unwrap();
    assert_eq!(records.len(), 1);
    let value: Value = serde_json::from_slice(records[0].content.value().unwrap()).unwrap();
    assert_eq!(value["unrequested"]["payload"], payload, "{value}");
    assert_eq!(
        value["unrequested"]["app_id"],
        pubky_dispatch_core::enc::zbase32_encode(&first),
        "{value}"
    );
}

#[tokio::test]
async fn test_public_record_past_its_age_limit_on_the_device_clock_names_no_clock_behind() {
    // The record's updated_at plus the 90-day age limit has passed on the device clock too;
    // only its later expires_at is passed by the service's time alone. The device clock
    // shows the record expired, so the refusal says nothing of a clock behind (Paykit spec
    // 7.2, check the destination).
    let w = World::new();
    let wallet_store = crate::common::store();
    let wallet = w
        .wallet_on("wallet", std::sync::Arc::clone(&wallet_store))
        .await;
    let app_id = wallet.app_id();
    drop(wallet);
    let _shop = w.shop().await;
    let expires = w.clock.now_ms() + 90 * DAY_MS + HOUR_MS;
    publish(&w, tip_jar(), Some(expires));
    w.clock.set_ms(expires);
    let behind = std::sync::Arc::new(pubky_dispatch_client::clock::TestClock::new(
        expires - 10_000,
    ));
    let mut wallet = w
        .load_on_clock(&w.alice, wallet_store, app_id, behind)
        .await;
    wallet.receive(None).await.unwrap();
    let refused = wallet
        .pay_without_request(public_to_bob(&w))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::NoDestination(_))),
        "{refused:?}"
    );
    let shown = format!("{refused:?}");
    assert!(shown.contains("record age limit"), "{shown}");
    assert!(!shown.contains("the device clock is behind"), "{shown}");
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_public_record_read_again_before_handoff_keeps_the_clock_note() {
    // The device clock runs 10 s behind the service. Bob's identity.json and record are read
    // 10 minutes 20 s before the record's age limit, and the payment is planned 9 minutes
    // later on that copy. Just after the attempt is recorded both clocks reach the limit: the
    // copy is no longer fresh, the record is read again before handoff, and only the
    // service's time has reached the limit, so the refusal says the device clock is behind
    // (Paykit spec 7.2, check the destination).
    let w = World::new();
    let base = std::sync::Arc::new(crate::period_payments::StageStore::default());
    let wallet = w
        .wallet_on(
            "wallet",
            std::sync::Arc::clone(&base)
                as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
        )
        .await;
    let app_id = wallet.app_id();
    drop(wallet);
    let _shop = w.shop().await;
    publish(&w, tip_jar(), None);
    let expires = w.clock.now_ms() + 90 * DAY_MS;
    let read = expires - 10 * 60_000 - 20_000;
    w.clock.set_ms(read);
    let device = std::sync::Arc::new(pubky_dispatch_client::clock::TestClock::new(read - 10_000));
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            std::sync::Arc::clone(&base)
                as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
            app_id,
            std::sync::Arc::clone(&device),
        )
        .await;
    wallet.receive(None).await.unwrap();
    assert!(wallet.public_endpoints(&w.bob_id(), None).await.is_ok());
    w.clock.set_ms(read + 9 * 60_000);
    device.set_ms(read + 9 * 60_000 - 10_000);
    let service = std::sync::Arc::clone(&w.clock);
    let moved = std::sync::Arc::clone(&device);
    base.on_stage("recorded", move || {
        service.set_ms(expires);
        moved.set_ms(expires - 10_000);
    });
    let refused = wallet
        .pay_without_request(public_to_bob(&w))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(Refusal::AttemptFailed(inner)) if matches!(&**inner, Refusal::Destination(_))
        ),
        "{refused:?}"
    );
    assert!(
        format!("{refused:?}").contains("the device clock is behind"),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_public_record_expired_by_service_time_refused_when_the_identity_fails() {
    // The device clock runs 10 s behind the service. Bob's record is read 10 minutes 20 s
    // before its expires_at and the payment is planned 9 minutes later. Just after the
    // attempt is recorded only the service's time reaches the deadline, and neither bob's
    // Dispatch nor his Homeserver serves his identity.json: the expiry the service's time showed stays the
    // refusal, not the identity lookup's (Paykit spec 4, 7.2).
    let w = World::new();
    let base = std::sync::Arc::new(crate::period_payments::StageStore::default());
    let wallet = w
        .wallet_on(
            "wallet",
            std::sync::Arc::clone(&base)
                as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
        )
        .await;
    let app_id = wallet.app_id();
    drop(wallet);
    let _shop = w.shop().await;
    let expires = w.clock.now_ms() + 90 * DAY_MS;
    publish(&w, tip_jar(), Some(expires));
    let read = expires - 10 * 60_000 - 20_000;
    w.clock.set_ms(read);
    let device = std::sync::Arc::new(pubky_dispatch_client::clock::TestClock::new(read - 10_000));
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            std::sync::Arc::clone(&base)
                as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
            app_id,
            std::sync::Arc::clone(&device),
        )
        .await;
    wallet.receive(None).await.unwrap();
    assert!(wallet.public_endpoints(&w.bob_id(), None).await.is_ok());
    w.clock.set_ms(read + 9 * 60_000);
    device.set_ms(read + 9 * 60_000 - 10_000);
    let service = std::sync::Arc::clone(&w.clock);
    let moved = std::sync::Arc::clone(&device);
    let homeserver = std::sync::Arc::clone(&w.homeserver);
    let router = std::sync::Arc::clone(&w.router);
    let bob = w.bob_id();
    base.on_stage("recorded", move || {
        service.set_ms(expires);
        moved.set_ms(expires - 10_000);
        router.remove(crate::common::BOB_ORIGIN);
        homeserver.put(
            bob,
            pubky_dispatch_core::records::IDENTITY_PATH,
            b"not a document".to_vec(),
        );
    });
    let refused = wallet
        .pay_without_request(public_to_bob(&w))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(Refusal::AttemptFailed(inner)) if matches!(&**inner, Refusal::Destination(_))
        ),
        "{refused:?}"
    );
    assert!(
        format!("{refused:?}").contains("the device clock is behind"),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

/// Bob's Homeserver, running a change once when his shop's record is next read.
struct OnShopRead {
    inner: std::sync::Arc<pubky_dispatch_client::testing::TestHomeserver>,
    bob: [u8; 32],
    path: String,
    change: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl pubky_dispatch_client::app::HomeserverReader for OnShopRead {
    fn get(
        &self,
        identity: [u8; 32],
        path: String,
        limit_ms: Option<u64>,
    ) -> pubky_dispatch_client::transport::BoxFuture<
        '_,
        Result<Option<Vec<u8>>, pubky_dispatch_client::error::TransportError>,
    > {
        if identity == self.bob && path == self.path {
            if let Some(change) = self.change.lock().unwrap().take() {
                change();
            }
        }
        self.inner.get(identity, path, limit_ms)
    }
}

#[tokio::test]
async fn test_public_record_expired_by_service_time_refused_when_the_reread_fails() {
    // The device clock runs 10 s behind the service. Bob's record is read 10 minutes 20 s
    // before its expires_at and the payment is planned 9 minutes later. Just after the
    // attempt is recorded only the service's time reaches the deadline. Bob's identity.json
    // is confirmed again, but while his shop's record is read again the copy ages past its
    // use and neither his Dispatch nor his Homeserver serves it: the expiry the service's
    // time showed stays the refusal, not the read's (Paykit spec 4, 7.2).
    use std::sync::Arc;
    let w = World::new();
    let base = Arc::new(crate::period_payments::StageStore::default());
    let wallet = w
        .wallet_on(
            "wallet",
            Arc::clone(&base) as Arc<dyn pubky_dispatch_client::store::StateStore>,
        )
        .await;
    let app_id = wallet.app_id();
    drop(wallet);
    let _shop = w.shop().await;
    let expires = w.clock.now_ms() + 90 * DAY_MS;
    publish(&w, tip_jar(), Some(expires));
    let read = expires - 10 * 60_000 - 20_000;
    w.clock.set_ms(read);
    let device = Arc::new(pubky_dispatch_client::clock::TestClock::new(read - 10_000));
    let shop = w.bob.identity().app_keys("shop").app_id_bytes();
    let reads = Arc::new(OnShopRead {
        inner: Arc::clone(&w.homeserver),
        bob: w.bob_id(),
        path: app_record_path(&shop),
        change: std::sync::Mutex::new(None),
    });
    let mut env = w.env(
        &w.alice,
        Arc::clone(&base) as Arc<dyn pubky_dispatch_client::store::StateStore>,
    );
    env.clock = Arc::clone(&device) as Arc<dyn Clock>;
    env.homeserver = Arc::clone(&reads) as Arc<dyn pubky_dispatch_client::app::HomeserverReader>;
    let mut wallet = paykit_sdk::Paykit::load(
        env,
        paykit_sdk::PaykitConfig::default(),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    wallet.receive(None).await.unwrap();
    assert!(wallet.public_endpoints(&w.bob_id(), None).await.is_ok());
    w.clock.set_ms(read + 9 * 60_000);
    device.set_ms(read + 9 * 60_000 - 10_000);
    let service = Arc::clone(&w.clock);
    let moved = Arc::clone(&device);
    let homeserver = Arc::clone(&w.homeserver);
    let router = Arc::clone(&w.router);
    let bob = w.bob_id();
    let armed = Arc::clone(&reads);
    base.on_stage("recorded", move || {
        service.set_ms(expires);
        moved.set_ms(expires - 10_000);
        *armed.change.lock().unwrap() = Some(Box::new(move || {
            moved.advance_ms(11 * 60_000);
            router.remove(crate::common::BOB_ORIGIN);
            homeserver.put(
                bob,
                pubky_dispatch_core::records::IDENTITY_PATH,
                b"not a document".to_vec(),
            );
        }));
    });
    let refused = wallet
        .pay_without_request(public_to_bob(&w))
        .await
        .outcome
        .unwrap_err();
    assert!(reads.change.lock().unwrap().is_none(), "{refused:?}");
    assert!(
        matches!(
            refused.refusal(),
            Some(Refusal::AttemptFailed(inner)) if matches!(&**inner, Refusal::Destination(_))
        ),
        "{refused:?}"
    );
    assert!(
        format!("{refused:?}").contains("the device clock is behind"),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_public_record_past_its_age_limit_at_handoff_names_no_clock_behind() {
    // The record's age limit falls 20 s before its expires_at, and the device clock runs
    // 10 s behind the service. Planned a minute before either, just after the attempt is
    // recorded the device clock passes the age limit and only the service's time passes
    // expires_at. The device clock shows the record expired, so the refusal before handoff
    // says nothing of a clock behind (Paykit spec 4, 7.2).
    let w = World::new();
    let base = std::sync::Arc::new(crate::period_payments::StageStore::default());
    let wallet = w
        .wallet_on(
            "wallet",
            std::sync::Arc::clone(&base)
                as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
        )
        .await;
    let app_id = wallet.app_id();
    drop(wallet);
    let _shop = w.shop().await;
    let age_limit = w.clock.now_ms() + 90 * DAY_MS;
    publish(&w, tip_jar(), Some(age_limit + 20_000));
    w.clock.set_ms(age_limit - 60_000);
    let device = std::sync::Arc::new(pubky_dispatch_client::clock::TestClock::new(
        age_limit - 70_000,
    ));
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            std::sync::Arc::clone(&base)
                as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
            app_id,
            std::sync::Arc::clone(&device),
        )
        .await;
    wallet.receive(None).await.unwrap();
    let service = std::sync::Arc::clone(&w.clock);
    base.on_stage("recorded", move || {
        service.set_ms(age_limit + 25_000);
        device.set_ms(age_limit + 15_000);
    });
    let refused = wallet
        .pay_without_request(public_to_bob(&w))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(Refusal::AttemptFailed(inner)) if matches!(&**inner, Refusal::Destination(_))
        ),
        "{refused:?}"
    );
    let shown = format!("{refused:?}");
    assert!(shown.contains("record age limit"), "{shown}");
    assert!(!shown.contains("the device clock is behind"), "{shown}");
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_public_older_record_after_an_older_in_place_restore_not_used() {
    // The wallet sees bob's record, is backed up, then sees a newer record that replaces the
    // endpoint. Restored in place from the older backup, the records the installation has
    // seen are kept: a stale copy of the older record served again never replaces the newer
    // one, and the payment goes to the newer record's endpoint (Dispatch spec 4.2).
    let w = World::new();
    let storage = crate::common::store();
    let mut wallet = w.wallet_on("wallet", std::sync::Arc::clone(&storage)).await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    let older = publish_at(
        &w,
        one_endpoint("btc-lightning-bolt11", "lnbc1old"),
        t0,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt11"]);
    let backup = wallet.backup().await.unwrap();
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt12", "lno1new"),
        t0 + 1000,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt12"]);
    drop(wallet);
    let mut wallet = paykit_sdk::Paykit::restore(
        w.env(&w.alice, storage),
        paykit_sdk::PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    // Before any receive, the first read already refuses the stale copy.
    serve(&w, &older);
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt12"]);
    wallet.receive(None).await.unwrap();
    wallet.reconcile().await.unwrap();
    wallet.finish_restore().await.unwrap();
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt12"]);
    // A record newer than both is used as usual.
    publish_at(
        &w,
        one_endpoint("btc-bitcoin-p2wpkh", "bc1qnewest"),
        t0 + 2000,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-bitcoin-p2wpkh"]);
}

#[tokio::test]
async fn test_public_conflict_seen_after_the_backup_kept_across_an_in_place_restore() {
    // The wallet sees bob's record and is backed up; then it sees a second, different record
    // at the same time, a conflict, so neither is used. Restored in place from the older
    // backup, the installation's seen records are merged with the backup's, the conflict
    // with them: the first record served again alone is still not used (Dispatch spec 4.2).
    let w = World::new();
    let storage = crate::common::store();
    let mut wallet = w.wallet_on("wallet", std::sync::Arc::clone(&storage)).await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    let first = publish_at(
        &w,
        one_endpoint("btc-lightning-bolt11", "lnbc1first"),
        t0,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt11"]);
    let backup = wallet.backup().await.unwrap();
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt12", "lno1second"),
        t0,
        expiry,
    );
    let conflicted = listed(&mut wallet, &w).await;
    drop(wallet);
    let mut wallet = paykit_sdk::Paykit::restore(
        w.env(&w.alice, storage),
        paykit_sdk::PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    // Before any receive, the first read already sees the conflict.
    serve(&w, &first);
    assert_eq!(listed(&mut wallet, &w).await, conflicted);
    wallet.receive(None).await.unwrap();
    wallet.reconcile().await.unwrap();
    wallet.finish_restore().await.unwrap();
    assert_eq!(listed(&mut wallet, &w).await, conflicted);
    assert_ne!(conflicted, ["btc-lightning-bolt11"]);
}

#[tokio::test]
async fn test_public_conflict_evicted_ahead_of_the_clock_not_bypassed_once_it_goes_back() {
    // Bob's two records at one time are a conflict. The payer's clock runs a day ahead, and
    // it reads more of bob's records than the history keeps, which drops the conflict. Once
    // the clock goes back, a side of that conflict served again is never used (Dispatch spec
    // 4.2).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    let first = publish_at(
        &w,
        one_endpoint("btc-lightning-bolt11", "lnbc1a"),
        t0,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt11"]);
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt12", "lno1b"),
        t0,
        expiry,
    );
    assert!(listed(&mut wallet, &w).await.is_empty());
    w.clock.set_ms(t0 + DAY_MS);
    for i in 1..=63u64 {
        publish_at(
            &w,
            one_endpoint("btc-bitcoin-p2wpkh", &format!("bc1q{i}")),
            t0 + DAY_MS + i,
            expiry,
        );
        assert_eq!(listed(&mut wallet, &w).await, ["btc-bitcoin-p2wpkh"], "{i}");
    }
    w.clock.set_ms(t0);
    serve(&w, &first);
    // No record later than the floor is held to answer for it: the app's endpoints wait for one.
    let shop = w.bob.identity().app_keys("shop").app_id_bytes();
    for _ in 0..2 {
        let list = read(&mut wallet, &w).await;
        assert!(ids(&list).is_empty());
        assert!(
            fails_with(
                &list,
                shop,
                &[&format!(
                    "unusable until a record of it after {} ms can be used",
                    floor_of(&wallet).await.unwrap()
                )]
            ),
            "{list:?}"
        );
    }
}

/// As [`publish_at`], with a `pad` protocol member of `pad` bytes beside the Paykit member.
fn publish_padded(
    w: &World,
    member: Value,
    pad: usize,
    updated_at: u64,
    expires_at: Option<u64>,
) -> Vec<u8> {
    let keys = w.bob.identity().app_keys("shop");
    let app_id = keys.app_id_bytes();
    let held = w.bob.dispatch().app(&app_id).record.unwrap();
    let mut body = AppRecord::verify(&held, &w.bob_id())
        .unwrap()
        .body()
        .clone();
    let (Value::Object(member), Value::Object(padding)) = (member, json!({ "x": "a".repeat(pad) }))
    else {
        unreachable!()
    };
    body.protocols.insert("paykit".into(), member);
    body.protocols.insert("pad".into(), padding);
    body.updated_at = updated_at;
    body.expires_at = expires_at;
    let record = AppRecord::sign(&keys, body).unwrap();
    let bytes = serde_json::to_vec(record.signed()).unwrap();
    w.homeserver
        .put(w.bob_id(), &app_record_path(&app_id), bytes.clone());
    bytes
}

/// The wallet's kept comparison of bob's records (`ar/`), as stored.
async fn seen_of(wallet: &paykit_sdk::Paykit) -> Vec<(Vec<u8>, Vec<u8>)> {
    let seen = wallet.app().protocol_scan("paykit", b"ar/").await.unwrap();
    assert_eq!(seen.len(), 1);
    seen
}

/// Put `seen` back as the wallet's kept comparison, as an installation older than its backup.
async fn put_seen(wallet: &mut paykit_sdk::Paykit, seen: Vec<(Vec<u8>, Vec<u8>)>) {
    let writes: Vec<_> = seen
        .into_iter()
        .map(|(key, value)| pubky_dispatch_client::app::LocalWrite::Put { key, value })
        .collect();
    wallet
        .app_mut()
        .protocol_commit("paykit", &writes)
        .await
        .unwrap();
}

/// The floor of the wallet's kept comparison of bob's records (`ar/`).
async fn floor_of(wallet: &paykit_sdk::Paykit) -> Option<u64> {
    let seen = seen_of(wallet).await;
    let value: Value = serde_json::from_slice(&seen[0].1).unwrap();
    value["d"]["dropped_at"].as_u64()
}

/// `backup` restored in place over the installation on `storage`, before any receive.
async fn restored_over(
    w: &World,
    storage: std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
    backup: &paykit_sdk::PaykitBackup,
) -> paykit_sdk::Paykit {
    paykit_sdk::Paykit::restore(
        w.env(&w.alice, storage),
        paykit_sdk::PaykitConfig::default(),
        backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap()
}

/// Bob's record with E0 is seen, then withdrawn by a large record, then two records at one
/// time conflict, which drops the withdrawal and the record before it from the history.
/// Returns E0's record and the last side of the conflict.
async fn withdrawn_then_conflicted(
    w: &World,
    wallet: &mut paykit_sdk::Paykit,
    t0: u64,
    expiry: Option<u64>,
) -> (Vec<u8>, Vec<u8>) {
    let first = publish_at(
        w,
        one_endpoint("btc-lightning-bolt11", "lnbc1old"),
        t0,
        expiry,
    );
    assert_eq!(listed(wallet, w).await, ["btc-lightning-bolt11"]);
    publish_padded(
        w,
        json!({ "public_endpoints": {} }),
        3_900_000,
        t0 + 1000,
        expiry,
    );
    assert!(listed(wallet, w).await.is_empty());
    let side = |id: &str, payload: &str| {
        publish_padded(w, one_endpoint(id, payload), 2_200_000, t0 + 2000, expiry)
    };
    side("btc-lightning-bolt12", "lno1a");
    assert_eq!(listed(wallet, w).await, ["btc-lightning-bolt12"]);
    let last = side("btc-bitcoin-p2wpkh", "bc1qb");
    assert!(listed(wallet, w).await.is_empty());
    // An ordinary read never goes back to the withdrawn record.
    serve(w, &first);
    assert!(listed(wallet, w).await.is_empty());
    serve(w, &last);
    (first, last)
}

#[tokio::test]
async fn test_public_withdrawn_record_not_back_under_a_conflict_after_an_older_in_place_restore() {
    // Backed up when bob's record offered E0; the installation then sees E0 withdrawn and a
    // conflict that drops the withdrawal from its history. Restored in place from the older
    // backup, E0's record is never the fallback under the conflict (Dispatch spec 4.2); a
    // newer record of bob's is used as usual.
    let w = World::new();
    let storage = crate::common::store();
    let mut wallet = w.wallet_on("wallet", std::sync::Arc::clone(&storage)).await;
    let _shop = w.shop().await;
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt11", "lnbc1old"),
        t0,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt11"]);
    let backup = wallet.backup().await.unwrap();
    withdrawn_then_conflicted(&w, &mut wallet, t0, expiry).await;
    drop(wallet);
    let mut wallet = restored_over(&w, storage, &backup).await;
    assert!(listed(&mut wallet, &w).await.is_empty());
    publish_at(
        &w,
        one_endpoint("btc-bitcoin-p2wpkh", "bc1qnew"),
        t0 + 3000,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-bitcoin-p2wpkh"]);
}

#[tokio::test]
async fn test_public_withdrawn_record_not_back_under_a_conflict_after_a_newer_in_place_restore() {
    // The backup holds the conflict that dropped bob's withdrawal; the installation holds
    // only E0's record. Restored in place, the backup's history is never weakened: E0's
    // record is never the fallback under the conflict (Dispatch spec 4.2).
    let w = World::new();
    let storage = crate::common::store();
    let mut wallet = w.wallet_on("wallet", std::sync::Arc::clone(&storage)).await;
    let _shop = w.shop().await;
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt11", "lnbc1old"),
        t0,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt11"]);
    let older = seen_of(&wallet).await;
    withdrawn_then_conflicted(&w, &mut wallet, t0, expiry).await;
    let backup = wallet.backup().await.unwrap();
    put_seen(&mut wallet, older).await;
    drop(wallet);
    let mut wallet = restored_over(&w, storage, &backup).await;
    assert!(listed(&mut wallet, &w).await.is_empty());
    publish_at(
        &w,
        one_endpoint("btc-bitcoin-p2wpkh", "bc1qnew"),
        t0 + 3000,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-bitcoin-p2wpkh"]);
}

/// Bob's two records at `t0` conflict. Returns a side of the conflict.
async fn conflict_at(
    w: &World,
    wallet: &mut paykit_sdk::Paykit,
    t0: u64,
    expiry: Option<u64>,
) -> Vec<u8> {
    let first = publish_at(
        w,
        one_endpoint("btc-lightning-bolt11", "lnbc1a"),
        t0,
        expiry,
    );
    assert_eq!(listed(wallet, w).await, ["btc-lightning-bolt11"]);
    publish_at(w, one_endpoint("btc-lightning-bolt12", "lno1b"), t0, expiry);
    assert!(listed(wallet, w).await.is_empty());
    first
}

/// The payer's clock runs a day past `t0` and it reads more of bob's records than the
/// history keeps, which drops the records at `t0`.
async fn read_ahead(w: &World, wallet: &mut paykit_sdk::Paykit, t0: u64, expiry: Option<u64>) {
    w.clock.set_ms(t0 + DAY_MS);
    for i in 1..=63u64 {
        publish_at(
            w,
            one_endpoint("btc-bitcoin-p2wpkh", &format!("bc1q{i}")),
            t0 + DAY_MS + i,
            expiry,
        );
        assert_eq!(listed(wallet, w).await, ["btc-bitcoin-p2wpkh"], "{i}");
    }
}

#[tokio::test]
async fn test_public_conflict_dropped_ahead_of_the_clock_kept_by_an_older_in_place_restore() {
    // Backed up holding bob's conflict at t0; the installation's clock then runs ahead and
    // drops it from the history. Restored in place with the clock back at t0, a side of the
    // conflict served again is never used (Dispatch spec 4.2); a newer record is.
    let w = World::new();
    let storage = crate::common::store();
    let mut wallet = w.wallet_on("wallet", std::sync::Arc::clone(&storage)).await;
    let _shop = w.shop().await;
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    let first = conflict_at(&w, &mut wallet, t0, expiry).await;
    let backup = wallet.backup().await.unwrap();
    read_ahead(&w, &mut wallet, t0, expiry).await;
    drop(wallet);
    w.clock.set_ms(t0);
    let mut wallet = restored_over(&w, storage, &backup).await;
    // The merge keeps the floor of the copy that dropped the conflict.
    assert!(
        floor_of(&wallet).await >= Some(t0),
        "{:?}",
        floor_of(&wallet).await
    );
    serve(&w, &first);
    assert!(listed(&mut wallet, &w).await.is_empty());
    w.clock.set_ms(t0 + DAY_MS + 100);
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt11", "lnbc1new"),
        t0 + DAY_MS + 100,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt11"]);
}

#[tokio::test]
async fn test_public_conflict_dropped_ahead_of_the_clock_kept_by_a_newer_in_place_restore() {
    // The installation holds bob's conflict at t0; a backup taken while the clock ran ahead
    // holds the records that dropped it. Restored in place with the clock back at t0, a side
    // of the conflict served again is never used (Dispatch spec 4.2).
    let w = World::new();
    let storage = crate::common::store();
    let mut wallet = w.wallet_on("wallet", std::sync::Arc::clone(&storage)).await;
    let _shop = w.shop().await;
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    let first = conflict_at(&w, &mut wallet, t0, expiry).await;
    let conflicted = seen_of(&wallet).await;
    read_ahead(&w, &mut wallet, t0, expiry).await;
    let backup = wallet.backup().await.unwrap();
    put_seen(&mut wallet, conflicted).await;
    drop(wallet);
    w.clock.set_ms(t0);
    let mut wallet = restored_over(&w, storage, &backup).await;
    // The merge keeps the floor of the copy that dropped the conflict.
    assert!(
        floor_of(&wallet).await >= Some(t0),
        "{:?}",
        floor_of(&wallet).await
    );
    serve(&w, &first);
    assert!(listed(&mut wallet, &w).await.is_empty());
}

#[tokio::test]
async fn test_public_floor_ahead_of_the_clock_holds_only_the_public_endpoints() {
    // The payer's clock runs a day fast and it reads more of bob's records, dated within it,
    // than the history keeps, which raises the floor a day ahead. Back at real time bob's
    // record from before them is at or before the floor and isn't used, until the clock
    // reaches the floor and he publishes a newer one; a payment to his Private Payment List
    // goes as usual (Dispatch spec 4.2; Paykit spec 4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    w.clock.set_ms(t0 + DAY_MS);
    for i in 1..=65u64 {
        publish_at(
            &w,
            one_endpoint("btc-bitcoin-p2wpkh", &format!("bc1q{i}")),
            t0 + DAY_MS + i,
            expiry,
        );
        assert_eq!(listed(&mut wallet, &w).await, ["btc-bitcoin-p2wpkh"], "{i}");
    }
    w.clock.set_ms(t0);
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt11", "lnbc1now"),
        t0 + 1000,
        expiry,
    );
    let shop_id = w.bob.identity().app_keys("shop").app_id_bytes();
    for _ in 0..2 {
        let list = read(&mut wallet, &w).await;
        assert!(ids(&list).is_empty());
        assert!(
            fails_with(
                &list,
                shop_id,
                &[&format!(
                    "unusable until a record of it after {} ms can be used",
                    floor_of(&wallet).await.unwrap()
                )]
            ),
            "{list:?}"
        );
    }
    w.list_to_alice(
        &mut shop,
        &[wallet.app_id()],
        crate::common::list_version(1, 1),
    )
    .await;
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_without_request(UnrequestedPayment::new(w.bob_id(), btc("1")))
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    // So does a request carrying its own destination.
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    w.clock.set_ms(t0 + DAY_MS + 100);
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt12", "lno1new"),
        t0 + DAY_MS + 100,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt12"]);
}

#[tokio::test]
async fn test_public_stale_copy_of_a_dropped_record_still_answered_from_the_newest() {
    // The wallet has read more of bob's records than the history keeps, so the oldest is
    // dropped. The floor refuses no more than before: a stale copy of the dropped record
    // served again is answered from the newest record seen, as for any older copy (Dispatch
    // spec 4.2).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    let oldest = publish_at(
        &w,
        one_endpoint("btc-lightning-bolt11", "lnbc1old"),
        t0,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt11"]);
    for i in 1..=64u64 {
        publish_at(
            &w,
            one_endpoint("btc-bitcoin-p2wpkh", &format!("bc1q{i}")),
            t0 + i,
            expiry,
        );
        assert_eq!(listed(&mut wallet, &w).await, ["btc-bitcoin-p2wpkh"], "{i}");
    }
    serve(&w, &oldest);
    assert_eq!(listed(&mut wallet, &w).await, ["btc-bitcoin-p2wpkh"]);
    assert_eq!(listed(&mut wallet, &w).await, ["btc-bitcoin-p2wpkh"]);
}

#[tokio::test]
async fn test_public_conflict_kept_across_a_restore_of_itself_after_a_small_clock_step() {
    // One device, its clock never fast: bob's records dated within the clock tolerance are
    // read, and one is dropped from the history, so the floor sits up to the tolerance
    // ahead. The clock then steps back three minutes, a routine correction, and bob's two
    // records at one time conflict. Restoring a backup of this very state in place keeps
    // the conflict: a side of it served again is never used (Dispatch spec 4.2).
    let w = World::new();
    let storage = crate::common::store();
    let mut wallet = w.wallet_on("wallet", std::sync::Arc::clone(&storage)).await;
    let _shop = w.shop().await;
    let t0 = w.clock.now_ms();
    let tolerance = pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
    let expiry = Some(t0 + 30 * DAY_MS);
    for at in [t0 + tolerance - 1, t0 + tolerance] {
        publish_padded(
            &w,
            one_endpoint("btc-bitcoin-p2wpkh", "bc1qahead"),
            3_400_000,
            at,
            expiry,
        );
        listed(&mut wallet, &w).await;
    }
    w.clock.set_ms(t0 - 3 * 60_000);
    let now = w.clock.now_ms();
    let first = publish_at(
        &w,
        one_endpoint("btc-lightning-bolt11", "lnbc1a"),
        now,
        expiry,
    );
    listed(&mut wallet, &w).await;
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt12", "lno1b"),
        now,
        expiry,
    );
    assert!(listed(&mut wallet, &w).await.is_empty());
    serve(&w, &first);
    assert!(listed(&mut wallet, &w).await.is_empty());
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut wallet = restored_over(&w, storage, &backup).await;
    serve(&w, &first);
    assert!(listed(&mut wallet, &w).await.is_empty());
}

#[tokio::test]
async fn test_public_record_dated_beyond_the_tolerance_never_moves_the_floor() {
    // Records served once dated a day ahead, one large enough to fill the history, take part
    // in nothing, so they move no floor: bob's next record is used as soon as he publishes
    // it (Paykit spec 4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt11", "lnbc1a"),
        t0,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt11"]);
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt12", "lno1far"),
        t0 + DAY_MS,
        expiry,
    );
    assert!(listed(&mut wallet, &w).await.is_empty());
    publish_padded(
        &w,
        one_endpoint("btc-lightning-bolt12", "lno1wide"),
        9_000_000,
        t0 + DAY_MS + 1,
        expiry,
    );
    assert!(listed(&mut wallet, &w).await.is_empty());
    assert_eq!(floor_of(&wallet).await, None);
    w.clock.advance_ms(1000);
    publish_at(
        &w,
        one_endpoint("btc-bitcoin-p2wpkh", "bc1qnext"),
        t0 + 1000,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-bitcoin-p2wpkh"]);
}

#[tokio::test]
async fn test_public_payment_after_the_clock_steps_back_judges_again() {
    // Bob's record is read and its endpoint listed. The clock then steps back so that the
    // record is ahead of it: a public payment judges the record again at that clock and pays
    // nothing to it (Dispatch spec 4.2; Paykit spec 4).
    let w = World::new();
    let storage = crate::common::store();
    let wallet = w.wallet_on("wallet", std::sync::Arc::clone(&storage)).await;
    let app_id = wallet.app_id();
    drop(wallet);
    let t0 = w.clock.now_ms();
    // The payer's own clock, so that it steps back without the services'.
    let device = w.device_clock(t0);
    let mut wallet = w
        .load_on_clock(&w.alice, storage, app_id, std::sync::Arc::clone(&device))
        .await;
    let _shop = w.shop().await;
    let expiry = Some(t0 + 30 * DAY_MS);
    publish_at(&w, tip_jar(), t0, expiry);
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt12"]);
    device.set_ms(t0 - pubky_dispatch_core::records::CLOCK_TOLERANCE_MS - 60_000);
    let paid = wallet.pay_without_request(public_to_bob(&w)).await;
    let refused = paid.outcome.unwrap_err();
    assert!(
        refused.to_string().contains("ahead of the payer's clock"),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_public_repeat_never_pays_a_record_the_comparison_left_behind() {
    // A public payment to bob's record is in flight on a method that is idempotent and keeps
    // no history. Bob then publishes a later record, which the wallet reads: the record paid
    // is no longer the one used. The resume's repeat judges the record against the
    // comparison kept now and isn't made (Dispatch spec 4.2; Paykit spec 4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    publish_at(&w, tip_jar(), t0, expiry);
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt12"]);
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let pending = wallet
        .pay_without_request(public_to_bob(&w))
        .await
        .outcome
        .unwrap();
    let PayOutcome::Pending { attempt_id, .. } = pending else {
        panic!("{pending:?}");
    };
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true),
    );
    w.clock.advance_ms(1000);
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt11", "lnbc1later"),
        t0 + 1000,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt11"]);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Uncertain { attempt_id: id, .. }] if *id == attempt_id
        ),
        "{outcomes:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_public_unkept_group_beside_a_later_record_answered_from_it_after_a_restore() {
    // The installation was served a group at T too large to keep; a copy that went on to read
    // bob's later record is restored in place over it, so the merge holds both the unkept
    // time and the later record. A copy of the group served again is answered from the later
    // record, which stays usable (Dispatch spec 4.2; Paykit spec 4).
    let w = World::new();
    let storage = crate::common::store();
    let mut wallet = w.wallet_on("wallet", std::sync::Arc::clone(&storage)).await;
    let _shop = w.shop().await;
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt11", "lnbc1a"),
        t0,
        expiry,
    );
    listed(&mut wallet, &w).await;
    let wide = publish_padded(
        &w,
        one_endpoint("btc-lightning-bolt12", "lno1wide"),
        9_000_000,
        t0,
        expiry,
    );
    assert!(listed(&mut wallet, &w).await.is_empty());
    let unkept = seen_of(&wallet).await;
    w.clock.advance_ms(1000);
    publish_at(
        &w,
        one_endpoint("btc-bitcoin-p2wpkh", "bc1qlater"),
        t0 + 1000,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-bitcoin-p2wpkh"]);
    let backup = wallet.backup().await.unwrap();
    put_seen(&mut wallet, unkept).await;
    drop(wallet);
    let mut wallet = restored_over(&w, storage, &backup).await;
    serve(&w, &wide);
    assert_eq!(listed(&mut wallet, &w).await, ["btc-bitcoin-p2wpkh"]);
}

/// Bob's records dated a day ahead are read while the wallet's clock runs a day fast, more
/// than the history keeps, so the floor sits a day ahead; the clock is then corrected, bob
/// publishes a record at the corrected time, and a backup of that state is restored in place
/// over it. Returns the wallet, that record and the corrected time.
async fn floor_a_day_ahead_restored(w: &World) -> (paykit_sdk::Paykit, Vec<u8>, u64) {
    let storage = crate::common::store();
    let mut wallet = w.wallet_on("wallet", std::sync::Arc::clone(&storage)).await;
    let _shop = w.shop().await;
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    w.clock.set_ms(t0 + DAY_MS);
    for i in 1..=65u64 {
        publish_at(
            w,
            one_endpoint("btc-bitcoin-p2wpkh", &format!("bc1q{i}")),
            t0 + DAY_MS + i,
            expiry,
        );
        listed(&mut wallet, w).await;
    }
    w.clock.set_ms(t0);
    let current = publish_at(
        w,
        one_endpoint("btc-lightning-bolt11", "lnbc1now"),
        t0 + 1000,
        expiry,
    );
    assert!(listed(&mut wallet, w).await.is_empty());
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let wallet = restored_over(w, storage, &backup).await;
    (wallet, current, t0)
}

#[tokio::test]
async fn test_public_floor_far_ahead_of_the_corrected_clock_holds_across_an_in_place_restore() {
    // The floor is a day ahead of the corrected clock, far more than the clock tolerance:
    // after the restore, bob's record at the corrected time is still not used, and the
    // failure names the floor (Paykit spec 4).
    let w = World::new();
    let (mut wallet, current, t0) = floor_a_day_ahead_restored(&w).await;
    let floor = floor_of(&wallet).await.unwrap();
    assert!(floor > t0 + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS);
    serve(&w, &current);
    let shop = w.bob.identity().app_keys("shop").app_id_bytes();
    let list = read(&mut wallet, &w).await;
    assert!(ids(&list).is_empty());
    assert!(
        fails_with(
            &list,
            shop,
            &[&format!(
                "unusable until a record of it after {floor} ms can be used"
            )]
        ),
        "{list:?}"
    );
}

#[tokio::test]
async fn test_public_later_record_after_the_floor_brings_the_endpoints_back_after_a_restore() {
    // Past the floor, once the clock reaches it, bob's next record is used as usual
    // (Paykit spec 4).
    let w = World::new();
    let (mut wallet, _, t0) = floor_a_day_ahead_restored(&w).await;
    let floor = floor_of(&wallet).await.unwrap();
    let later = t0 + DAY_MS + 100;
    assert!(later > floor);
    w.clock.set_ms(later);
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt12", "lno1later"),
        later,
        Some(t0 + 30 * DAY_MS),
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt12"]);
}

#[tokio::test]
async fn test_public_small_record_at_a_group_too_large_to_keep_names_the_floor() {
    // Bob's record at T is followed by a second body at T too large to keep. A small third
    // body served at T is refused naming T, the time a later record must pass, not as one
    // over the history bound (Paykit spec 4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    publish_at(
        &w,
        one_endpoint("btc-lightning-bolt11", "lnbc1a"),
        t0,
        expiry,
    );
    listed(&mut wallet, &w).await;
    publish_padded(
        &w,
        one_endpoint("btc-lightning-bolt12", "lno1wide"),
        9_000_000,
        t0,
        expiry,
    );
    assert!(listed(&mut wallet, &w).await.is_empty());
    publish_at(
        &w,
        one_endpoint("btc-bitcoin-p2wpkh", "bc1qsmall"),
        t0,
        expiry,
    );
    let shop = w.bob.identity().app_keys("shop").app_id_bytes();
    let list = read(&mut wallet, &w).await;
    assert!(ids(&list).is_empty());
    assert!(
        fails_with(
            &list,
            shop,
            &[&format!("up to {t0} ms left the history a reader keeps")]
        ),
        "{list:?}"
    );
}

#[tokio::test]
async fn test_public_group_refusal_after_a_restore_names_the_later_floor() {
    // The installation holds a group at T too large to keep; a backup taken while the clock
    // ran a day ahead holds a floor past T. Restored in place with the clock back, the floor
    // is past the group's time: a record served at T is refused naming the floor, not the
    // group's time, as the time a later record must pass (Paykit spec 4).
    let w = World::new();
    let storage = crate::common::store();
    let mut wallet = w.wallet_on("wallet", std::sync::Arc::clone(&storage)).await;
    let _shop = w.shop().await;
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    let first = publish_at(
        &w,
        one_endpoint("btc-lightning-bolt11", "lnbc1a"),
        t0,
        expiry,
    );
    listed(&mut wallet, &w).await;
    publish_padded(
        &w,
        one_endpoint("btc-lightning-bolt12", "lno1wide"),
        9_000_000,
        t0,
        expiry,
    );
    assert!(listed(&mut wallet, &w).await.is_empty());
    let unkept = seen_of(&wallet).await;
    read_ahead(&w, &mut wallet, t0, expiry).await;
    // Two more than the history keeps: the earliest read ahead is dropped too.
    for i in 64..=65u64 {
        publish_at(
            &w,
            one_endpoint("btc-bitcoin-p2wpkh", &format!("bc1q{i}")),
            t0 + DAY_MS + i,
            expiry,
        );
        listed(&mut wallet, &w).await;
    }
    let backup = wallet.backup().await.unwrap();
    put_seen(&mut wallet, unkept).await;
    drop(wallet);
    w.clock.set_ms(t0);
    let mut wallet = restored_over(&w, storage, &backup).await;
    let floor = floor_of(&wallet).await.unwrap();
    assert!(floor > t0);
    serve(&w, &first);
    let shop = w.bob.identity().app_keys("shop").app_id_bytes();
    let list = read(&mut wallet, &w).await;
    assert!(ids(&list).is_empty());
    assert!(
        fails_with(&list, shop, &[&format!("up to {floor} ms")]),
        "{list:?}"
    );
}

#[tokio::test]
async fn test_public_restored_history_over_the_bound_never_brings_back_a_dropped_fallback() {
    // A backup holds bob's record at T0 and 64 distinct bodies at T1, more than a reader
    // keeps, with no floor: no reader writes that. Restored, the history is kept as a read
    // keeps it, so the record at T0 is dropped and is never the fallback under the conflict
    // at T1 (Dispatch spec 4.2; Paykit spec 4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let t0 = w.clock.now_ms();
    let expiry = Some(t0 + 30 * DAY_MS);
    let first = publish_at(
        &w,
        one_endpoint("btc-lightning-bolt11", "lnbc1a"),
        t0,
        expiry,
    );
    assert_eq!(listed(&mut wallet, &w).await, ["btc-lightning-bolt11"]);
    let mut records = vec![serde_json::from_slice::<Value>(&first).unwrap()];
    let mut last = Vec::new();
    for i in 0..64 {
        last = publish_at(
            &w,
            one_endpoint("btc-lightning-bolt12", &format!("lno1b{i}")),
            t0 + 1000,
            expiry,
        );
        records.push(serde_json::from_slice(&last).unwrap());
    }
    let mut seen = seen_of(&wallet).await;
    let mut value: Value = serde_json::from_slice(&seen[0].1).unwrap();
    value["d"]["records"] = Value::Array(records);
    value["d"]["unkept_at"] = Value::Null;
    value["d"]["dropped_at"] = Value::Null;
    seen[0].1 = serde_json::to_vec(&value).unwrap();
    put_seen(&mut wallet, seen).await;
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut wallet = restored_over(&w, crate::common::store(), &backup).await;
    serve(&w, &last);
    assert!(listed(&mut wallet, &w).await.is_empty());
}

/// A payment by hand of a request to bob's public endpoint, journaled waiting on a staged
/// commit, which its user confirmed over bob's Dispatch serving a stale copy. When `newer`,
/// bob then publishes a newer `identity.json` to his Homeserver only. The wallet goes on once
/// its copy of bob's document is due to be read again. Returns the world, the attempt and
/// what funding gave.
async fn staged_over_a_stale_dispatch(
    newer: bool,
) -> (World, paykit_lib::AttemptId, paykit_sdk::Result<PayOutcome>) {
    use pubky_dispatch_client::clock::TestClock;
    use pubky_dispatch_client::testing::START_MS;
    use std::sync::Arc;

    let w = World::on_clocks(
        Arc::new(TestClock::new(START_MS)),
        Arc::new(TestClock::new(START_MS)),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut draft = crate::common::draft("1", w.clock.now_ms());
    draft.destination = paykit_lib::bodies::RequestDestination::Any;
    let request = crate::common::request_from(&mut shop, w.alice_id(), draft).await;
    wallet.receive(None).await.unwrap();
    publish(&w, tip_jar(), Some(w.clock.now_ms() + 30 * DAY_MS));
    w.clock.advance_ms(11 * 60_000 + 1);
    let options = public_to_bob(&w)
        .options
        .with_unconfirmed_identity_confirmed(UserConfirmed::new())
        .with_orphan_after_s(2 * 86_400);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request_staged(&request, options, |_staged| async {
            paykit_sdk::CommitOutcome::Pending
        })
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    if newer {
        w.bob.sign_next(|_| {}).unwrap();
    }
    w.clock.advance_ms(11 * 60_000);
    let funded = wallet.fund_staged_attempt(attempt_id).await;
    (w, attempt_id, funded)
}

#[tokio::test]
async fn test_public_staged_confirmation_pays_the_version_it_was_given_for() {
    let (w, attempt_id, funded) = staged_over_a_stale_dispatch(false).await;
    let funded = funded.unwrap();
    assert!(matches!(funded, PayOutcome::Paid { .. }), "{funded:?}");
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_public_staged_confirmation_not_reused_for_another_identity_version() {
    // The user confirmed paying over the exact version observed at the Homeserver: a newer
    // version, which the Dispatch hasn't confirmed either, needs the Dispatch's answer, and
    // nothing is paid meanwhile.
    let (w, attempt_id, funded) = staged_over_a_stale_dispatch(true).await;
    assert!(!matches!(funded, Ok(PayOutcome::Paid { .. })), "{funded:?}");
    assert_eq!(w.rail.executions(&attempt_id), 0);
}

#[tokio::test]
async fn test_public_waiting_payment_without_a_request_held_on_an_unreadable_record() {
    // While a payment without a request waits, another own app writes a value over its own
    // record that doesn't read: the renewed view can't read the payment's record, so
    // nothing is paid and the attempt keeps waiting (Paykit spec 7.2 step 1).
    use paykit_lib::derive::natural_key;
    use pubky_dispatch_client::app::{Collection as DispatchCollection, OpBatch, RecordTarget};
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    publish(&w, tip_jar(), Some(w.clock.now_ms() + 30 * DAY_MS));
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_without_request_staged(
            public_to_bob(&w)
                .with_options(public_to_bob(&w).options.with_orphan_after_s(2 * 86_400)),
            |_staged| async { paykit_sdk::CommitOutcome::Pending },
        )
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    let collection = paykit_lib::collections::Collection::PayerActivity;
    let target = RecordTarget::new(
        DispatchCollection::new(collection.name(), collection.policy(None)),
        &natural_key::payer_payment_record(&w.alice_id(), &attempt_id),
    );
    let mut phone = w.wallet("phone").await;
    let op = phone
        .app_mut()
        .record_op(&target, Some(crate::outcome_record::INVALID), Vec::new())
        .await
        .unwrap();
    phone
        .app_mut()
        .submit_batch(OpBatch::for_protocol("paykit").entry(op))
        .await
        .unwrap();
    let held = wallet.fund_staged_attempt(attempt_id).await.unwrap_err();
    assert!(
        matches!(held.refusal(), Some(Refusal::NotNow(_))),
        "{held:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Attempted
    );
}

#[tokio::test]
async fn test_public_waiting_payment_closed_at_resume_once_its_endpoint_record_expires() {
    // The public endpoint record a waiting payment pays expires: the resume writes the
    // attempt failed, as funding would, judging the record kept with it by both clocks with
    // no read (Paykit spec 7.2).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    publish(&w, tip_jar(), Some(w.clock.now_ms() + DAY_MS));
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_without_request_staged(
            public_to_bob(&w)
                .with_options(public_to_bob(&w).options.with_orphan_after_s(2 * 86_400)),
            |_staged| async { paykit_sdk::CommitOutcome::Pending },
        )
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    w.clock.advance_ms(DAY_MS + 1);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        resumed
            .iter()
            .any(|o| matches!(o, PayOutcome::Failed { attempt_id: a, .. } if *a == attempt_id)),
        "{resumed:?}"
    );
    assert_eq!(w.rail.executions(&attempt_id), 0);
}

#[tokio::test]
async fn test_public_payment_bound_to_the_reviewed_payload() {
    // Alice reviews bob's public endpoint; bob replaces its payload under the same
    // identifier. A payment bound to the reviewed payload is refused before anything is
    // written or handed to the method, and one bound to the current payload pays it (Paykit
    // spec 8.4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let expires = Some(w.clock.now_ms() + 30 * DAY_MS);
    publish(&w, tip_jar(), expires);
    let reviewed = wallet
        .public_endpoints(&w.bob_id(), None)
        .await
        .unwrap()
        .endpoints
        .remove(0);
    let replaced = json!({
        "capabilities": { "endpoint_identifiers": ["btc-lightning-bolt12"] },
        "public_endpoints": { "btc-lightning-bolt12": "lno1replaced" }
    });
    publish_at(&w, replaced, w.clock.now_ms() + 1, expires);
    let bound = |hash: [u8; 32]| {
        UnrequestedPayment::new(w.bob_id(), btc("0.001")).with_options(
            PayOptions::default()
                .with_mode(PaymentMode::Public(UserConfirmed::new()))
                .with_list_app(reviewed.app_id)
                .with_endpoint(reviewed.endpoint_id.clone())
                .with_expected_payload_hash(hash),
        )
    };

    let error = wallet
        .pay_without_request(bound(reviewed.payload_hash()))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            error.refusal(),
            Some(Refusal::HeldForUser(
                paykit_sdk::HeldForUserReason::PublicEndpointChanged
            ))
        ),
        "{error:?}"
    );
    assert!(w.rail.selections().is_empty());
    assert!(wallet.payments().await.unwrap().is_empty());

    let current = wallet
        .public_endpoints(&w.bob_id(), None)
        .await
        .unwrap()
        .endpoints
        .remove(0);
    assert_eq!(current.payload.as_str(), "lno1replaced");
    let outcome = wallet
        .pay_without_request(bound(current.payload_hash()))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    let (handed, _) = w.rail.selections().pop().unwrap();
    assert_eq!(handed.len(), 1);
    assert_eq!(handed[0].payload.as_str(), "lno1replaced");

    // A hash without the app and identifier it was reviewed under binds nothing.
    let private = UnrequestedPayment::new(w.bob_id(), btc("0.001"))
        .with_options(PayOptions::default().with_expected_payload_hash(current.payload_hash()));
    let error = wallet
        .pay_without_request(private)
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(error.refusal(), Some(Refusal::Usage(_))),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_public_payload_replaced_after_the_attempt_fails_it_unsubmitted() {
    // Alice reviews bob's public endpoint and pays it: the record read at payment time still
    // offers the reviewed payload, so it passes the first comparison and the attempt is
    // recorded. Just after, bob replaces the payload under the same identifier and the copy
    // ages, so the record is read again before the handoff and offers the replacement:
    // nothing is handed off and the attempt is written `failed` (Paykit spec 7.2, 8.4).
    let w = World::new();
    let base = std::sync::Arc::new(crate::period_payments::StageStore::default());
    let mut wallet = w
        .wallet_on(
            "wallet",
            std::sync::Arc::clone(&base)
                as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
        )
        .await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let expires = Some(w.clock.now_ms() + 30 * DAY_MS);
    let original = publish(&w, tip_jar(), expires);
    let read = w.clock.now_ms();
    let reviewed = wallet
        .public_endpoints(&w.bob_id(), None)
        .await
        .unwrap()
        .endpoints
        .remove(0);
    let replaced = json!({
        "capabilities": { "endpoint_identifiers": ["btc-lightning-bolt12"] },
        "public_endpoints": { "btc-lightning-bolt12": "lno1replaced" }
    });
    // Signed now, served only once the attempt is recorded.
    let replacement = publish_at(&w, replaced, read + 1, expires);
    serve(&w, &original);
    w.clock.set_ms(read + 9 * 60_000);
    let clock = std::sync::Arc::clone(&w.clock);
    let homeserver = std::sync::Arc::clone(&w.homeserver);
    let (bob, path) = (w.bob_id(), app_record_path(&reviewed.app_id));
    base.on_stage("recorded", move || {
        homeserver.put(bob, &path, replacement);
        clock.set_ms(read + 10 * 60_000 + 20_000);
    });
    let payment = UnrequestedPayment::new(w.bob_id(), btc("0.001")).with_options(
        PayOptions::default()
            .with_mode(PaymentMode::Public(UserConfirmed::new()))
            .with_list_app(reviewed.app_id)
            .with_endpoint(reviewed.endpoint_id.clone())
            .with_expected_payload_hash(reviewed.payload_hash()),
    );
    let refused = wallet
        .pay_without_request(payment)
        .await
        .outcome
        .unwrap_err();
    assert!(base.fired(), "{refused:?}");
    assert!(
        matches!(
            refused.refusal(),
            Some(Refusal::AttemptFailed(inner)) if matches!(&**inner, Refusal::Destination(_))
        ),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    let attempt = wallet.payments().await.unwrap().remove(0);
    assert_eq!(attempt.stage, paykit_sdk::Stage::Finished);
    assert_eq!(w.rail.pay_calls(&attempt.attempt_id), 0);

    // The user chooses the current endpoint again, and it is paid.
    let current = wallet
        .public_endpoints(&w.bob_id(), None)
        .await
        .unwrap()
        .endpoints
        .remove(0);
    assert_eq!(current.payload.as_str(), "lno1replaced");
    let outcome = wallet
        .pay_without_request(
            UnrequestedPayment::new(w.bob_id(), btc("0.001")).with_options(
                PayOptions::default()
                    .with_mode(PaymentMode::Public(UserConfirmed::new()))
                    .with_list_app(current.app_id)
                    .with_endpoint(current.endpoint_id.clone())
                    .with_expected_payload_hash(current.payload_hash()),
            ),
        )
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

#[tokio::test]
async fn test_public_expected_payload_refused_for_a_request_with_its_own_endpoints() {
    // A request that names its own endpoints is paid to them, never to a public endpoint, so
    // an expected payload hash for it is the caller's mistake (Paykit spec 8.4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let request = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    for mode in [
        PaymentMode::Private,
        PaymentMode::Public(UserConfirmed::new()),
    ] {
        let options = PayOptions::default()
            .with_mode(mode)
            .with_expected_payload_hash([7; 32]);
        let error = wallet
            .pay_request(&request, options)
            .await
            .outcome
            .unwrap_err();
        assert!(
            matches!(error.refusal(), Some(Refusal::Usage(_))),
            "{error:?}"
        );
    }
    assert!(w.rail.selections().is_empty());
    assert!(wallet.payments().await.unwrap().is_empty());
}

/// A public payment bound to the payload `hash`, reviewed under `app` and `endpoint`.
fn bound_to(w: &World, app: [u8; 16], endpoint: &str, hash: [u8; 32]) -> UnrequestedPayment {
    UnrequestedPayment::new(w.bob_id(), btc("0.001")).with_options(
        PayOptions::default()
            .with_mode(PaymentMode::Public(UserConfirmed::new()))
            .with_list_app(app)
            .with_endpoint(crate::common::endpoint(endpoint))
            .with_expected_payload_hash(hash),
    )
}

/// The refusal of a payment expected to send nothing and record no attempt.
async fn refused_unsent(
    wallet: &mut paykit_sdk::Paykit,
    w: &World,
    payment: UnrequestedPayment,
) -> Refusal {
    let error = wallet
        .pay_without_request(payment)
        .await
        .outcome
        .unwrap_err();
    assert!(w.rail.selections().is_empty());
    assert!(wallet.payments().await.unwrap().is_empty());
    error.refusal().cloned().unwrap()
}

#[tokio::test]
async fn test_public_expected_payload_needs_list_app_and_endpoint() {
    // A reviewed payload is one app's under one identifier: bound without either, the
    // payment is the caller's mistake (Paykit spec 8.4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    publish(&w, tip_jar(), Some(w.clock.now_ms() + 30 * DAY_MS));
    let reviewed = wallet
        .public_endpoints(&w.bob_id(), None)
        .await
        .unwrap()
        .endpoints
        .remove(0);
    let base = PayOptions::default()
        .with_mode(PaymentMode::Public(UserConfirmed::new()))
        .with_expected_payload_hash(reviewed.payload_hash());
    for options in [
        base.clone().with_endpoint(reviewed.endpoint_id.clone()),
        base.clone().with_list_app(reviewed.app_id),
    ] {
        let payment = UnrequestedPayment::new(w.bob_id(), btc("0.001")).with_options(options);
        let refusal = refused_unsent(&mut wallet, &w, payment).await;
        assert!(matches!(refusal, Refusal::Usage(_)), "{refusal:?}");
    }
}

#[tokio::test]
async fn test_public_expected_payload_not_paid_to_another_app_with_the_same_bytes() {
    // Bob's shop and second wallet offer the same payload under one identifier. Alice
    // reviews the shop's; the shop then moves it to another identifier. The payment bound to
    // the shop's reviewed endpoint has no destination: the wallet's identical bytes are
    // never paid in its place (Paykit spec 8.4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut seller_wallet = w
        .join(
            &w.bob,
            "seller-wallet",
            paykit_sdk::AppScopes::new().request().build().unwrap(),
        )
        .await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    seller_wallet.app_mut().invite(&w.alice_id()).await.unwrap();
    let expires = Some(w.clock.now_ms() + 30 * DAY_MS);
    let now = w.clock.now_ms();
    for app in ["shop", "seller-wallet"] {
        let same = one_endpoint("btc-lightning-bolt12", "lno1same");
        publish_app_at(&w, app, same, now, expires);
    }
    let reviewed = wallet
        .public_endpoints(&w.bob_id(), None)
        .await
        .unwrap()
        .endpoints
        .into_iter()
        .find(|e| e.app_id == shop.app_id())
        .unwrap();
    let moved = one_endpoint("btc-lightning-bolt12-b", "lno1same");
    publish_app_at(&w, "shop", moved, now + 1, expires);
    let payment = bound_to(
        &w,
        shop.app_id(),
        "btc-lightning-bolt12",
        reviewed.payload_hash(),
    );
    let refusal = refused_unsent(&mut wallet, &w, payment).await;
    assert!(matches!(refusal, Refusal::NoDestination(_)), "{refusal:?}");
}

#[tokio::test]
async fn test_public_expected_payload_not_paid_under_another_identifier_with_the_same_bytes() {
    // Bob's shop offers the same payload under two identifiers. Alice reviews one; the shop
    // then withdraws it. The payment bound to it has no destination: the other identifier's
    // identical bytes are never paid in its place (Paykit spec 8.4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let expires = Some(w.clock.now_ms() + 30 * DAY_MS);
    let now = w.clock.now_ms();
    let both = json!({
        "public_endpoints": {
            "btc-lightning-bolt12": "lno1same",
            "btc-lightning-bolt12-b": "lno1same"
        }
    });
    publish_at(&w, both, now, expires);
    let reviewed = wallet
        .public_endpoints(&w.bob_id(), None)
        .await
        .unwrap()
        .endpoints
        .into_iter()
        .find(|e| e.endpoint_id.as_str() == "btc-lightning-bolt12")
        .unwrap();
    let left = one_endpoint("btc-lightning-bolt12-b", "lno1same");
    publish_at(&w, left, now + 1, expires);
    let payment = bound_to(
        &w,
        shop.app_id(),
        "btc-lightning-bolt12",
        reviewed.payload_hash(),
    );
    let refusal = refused_unsent(&mut wallet, &w, payment).await;
    assert!(matches!(refusal, Refusal::NoDestination(_)), "{refusal:?}");
}

#[tokio::test]
async fn test_public_required_app_refuses_another_list_app() {
    // A request that requires the shop is paid only to the shop: a list_app naming another
    // app is the caller's mistake, never paid to either (Paykit spec 8.1, 8.4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    publish(&w, tip_jar(), Some(w.clock.now_ms() + 30 * DAY_MS));
    let mut invoice = crate::common::draft("1", w.clock.now_ms());
    invoice.destination = paykit_lib::bodies::RequestDestination::RequiredApp(shop.app_id());
    let request = crate::common::request_from(&mut shop, w.alice_id(), invoice).await;
    wallet.receive(None).await.unwrap();
    let public = || PayOptions::default().with_mode(PaymentMode::Public(UserConfirmed::new()));
    let error = wallet
        .pay_request(&request, public().with_list_app([9; 16]))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(error.refusal(), Some(Refusal::Usage(_))),
        "{error:?}"
    );
    assert!(w.rail.selections().is_empty());
    assert!(wallet.payments().await.unwrap().is_empty());
    let outcome = wallet
        .pay_request(&request, public().with_list_app(shop.app_id()))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

#[tokio::test]
async fn test_public_endpoint_changed_keeps_the_newer_record_across_a_restart() {
    // Refused as changed, the payment kept the newer record it compared. Restarted, the
    // wallet is served the older record again: it isn't taken as current, the wallet still
    // answers from the newer one, and the reviewed payload isn't paid on the older copy
    // (Paykit spec 4, 8.4; Dispatch spec 4.2).
    let w = World::new();
    let storage = crate::common::store();
    let mut wallet = w.wallet_on("wallet", std::sync::Arc::clone(&storage)).await;
    let app_id = wallet.app_id();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let expires = Some(w.clock.now_ms() + 30 * DAY_MS);
    let original = publish(&w, tip_jar(), expires);
    let reviewed = wallet
        .public_endpoints(&w.bob_id(), None)
        .await
        .unwrap()
        .endpoints
        .remove(0);
    let replaced = one_endpoint("btc-lightning-bolt12", "lno1replaced");
    publish_at(&w, replaced, w.clock.now_ms() + 1, expires);
    let id = reviewed.endpoint_id.as_str().to_owned();
    let payment = bound_to(&w, reviewed.app_id, &id, reviewed.payload_hash());
    let refusal = refused_unsent(&mut wallet, &w, payment).await;
    assert_eq!(
        refusal,
        Refusal::HeldForUser(paykit_sdk::HeldForUserReason::PublicEndpointChanged)
    );
    drop(wallet);

    let mut wallet = w
        .load_on_clock(&w.alice, storage, app_id, std::sync::Arc::clone(&w.clock))
        .await;
    wallet.receive(None).await.unwrap();
    serve(&w, &original);
    let current = wallet
        .public_endpoints(&w.bob_id(), None)
        .await
        .unwrap()
        .endpoints;
    assert_eq!(current.len(), 1, "{current:?}");
    assert_eq!(current[0].payload.as_str(), "lno1replaced");
    let payment = bound_to(&w, reviewed.app_id, &id, reviewed.payload_hash());
    let refusal = refused_unsent(&mut wallet, &w, payment).await;
    assert_eq!(
        refusal,
        Refusal::HeldForUser(paykit_sdk::HeldForUserReason::PublicEndpointChanged)
    );
}
