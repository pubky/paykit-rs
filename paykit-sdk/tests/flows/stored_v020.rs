//! A store and a backup written by v0.2.0 (`tests/stored/v0.2.0/`), which every later version
//! keeps reading. Both hold Paykit's rows and the Dispatch client's, of keys and identities of
//! the test world only. `state.rs` checks that every stored Paykit row writes back as it was.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use paykit_lib::records::PaymentListRecord;
use paykit_lib::{Body, Kind};
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AppScopes, PayOptions, PayOutcome, Paykit, PaykitBackup, PaykitConfig, Rail, ReceiptsOf,
    UserConfirmed,
};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::{client_namespace, StateStore, WriteBatch};
use pubky_dispatch_core::enc::{b64, unb64};
use serde_json::Value;

use crate::allowance_executor::terms;
use crate::common::{draft, request_from, store, World};
use crate::period_payments::{january, monthly};
use crate::publishing::offered;

/// Where the stored files are written, only when the ignored test below is run on purpose.
const WRITE_TO: &str = "PAYKIT_STORED_DIR";

fn stored_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/stored/v0.2.0")
}

/// A key or value as text where it is UTF-8, else as base64 under `name` with `_b64`.
fn text_or_base64(out: &mut serde_json::Map<String, Value>, name: &str, bytes: &[u8]) {
    match std::str::from_utf8(bytes) {
        Ok(text) => out.insert(name.to_owned(), text.into()),
        Err(_) => out.insert(format!("{name}_b64"), b64(bytes).into()),
    };
}

fn bytes_of(row: &Value, name: &str) -> Vec<u8> {
    match row[name].as_str() {
        Some(text) => text.as_bytes().to_vec(),
        None => unb64(row[format!("{name}_b64")].as_str().unwrap()).unwrap(),
    }
}

/// The stored app store: the time it was written at, its App ID, and one row to a line.
fn store_file(storage: &Arc<dyn StateStore>, app_id: [u8; 16], now_ms: u64) -> String {
    let rows: Vec<String> = storage
        .scan(&client_namespace(&app_id), b"", None, u32::MAX)
        .unwrap()
        .into_iter()
        .map(|(key, value)| {
            let mut row = serde_json::Map::new();
            text_or_base64(&mut row, "key", &key);
            text_or_base64(&mut row, "value", &value);
            Value::Object(row).to_string()
        })
        .collect();
    format!(
        "{{\"now_ms\": {now_ms}, \"app_id\": \"{}\", \"rows\": [\n{}\n]}}\n",
        b64(&app_id),
        rows.join(",\n")
    )
}

/// The stored store put back into a fresh one, with the world at the time it was written and
/// the App ID.
fn stored_store() -> (World, Arc<dyn StateStore>, [u8; 16]) {
    let text = std::fs::read_to_string(stored_dir().join("store.json")).unwrap();
    let file: Value = serde_json::from_str(&text).unwrap();
    let app_id: [u8; 16] = unb64(file["app_id"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    let storage = store();
    let namespace = client_namespace(&app_id);
    let mut batch = WriteBatch::new();
    for row in file["rows"].as_array().unwrap() {
        batch
            .put(&namespace, bytes_of(row, "key"), bytes_of(row, "value"))
            .unwrap();
    }
    storage.commit(batch).unwrap();
    (World::at(file["now_ms"].as_u64().unwrap()), storage, app_id)
}

/// Alice's wallet after one of each thing it keeps, with bob's shop on the other side.
async fn scene(w: &World, storage: Arc<dyn StateStore>) -> Paykit {
    let scopes = AppScopes::new()
        .pay()
        .request()
        .allowance_execute()
        .manage_contacts();
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            scopes.build().unwrap(),
            PaykitConfig::default(),
            storage,
        )
        .await;
    let mut shop = w
        .join(
            &w.bob,
            "shop",
            AppScopes::new()
                .pay()
                .request()
                .allowance()
                .build()
                .unwrap(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    w.rail.set_history_payer(w.alice_id());

    let proposal =
        Box::pin(wallet.propose_executable_allowance(w.bob_id(), terms(), UserConfirmed::new()))
            .await
            .unwrap();
    Box::pin(shop.receive(None)).await.unwrap();
    let offer = shop.allowances().await.unwrap().entries.pop().unwrap();
    Box::pin(shop.accept_allowance(&offer.record))
        .await
        .unwrap();
    Box::pin(wallet.receive(None)).await.unwrap();
    Box::pin(wallet.resume_allowance_executor(&proposal.record))
        .await
        .unwrap();

    // A subscription, its first Billing Period paid under the Allowance.
    let subscription = request_from(&mut shop, w.alice_id(), monthly()).await;
    Box::pin(wallet.receive(None)).await.unwrap();
    Box::pin(wallet.accept_subscription_under_allowance(&subscription, &proposal.record))
        .await
        .unwrap();
    Box::pin(shop.receive(None)).await.unwrap();
    let paid = Box::pin(wallet.pay_period_under_allowance(&subscription, &january()))
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    Box::pin(shop.receive(None)).await.unwrap();

    // A one-time request paid by the user, one left unpaid, one cancelled and one whose
    // payment stays open.
    let now = w.clock.now_ms();
    let paid_request = request_from(&mut shop, w.alice_id(), draft("2", now)).await;
    request_from(&mut shop, w.alice_id(), draft("3", now)).await;
    let cancelled = request_from(&mut shop, w.alice_id(), draft("4", now)).await;
    let open = request_from(&mut shop, w.alice_id(), draft("5", now)).await;
    Box::pin(wallet.receive(None)).await.unwrap();
    let paid = wallet
        .pay_request(&paid_request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    wallet.cancel_request(&cancelled, None).await.unwrap();

    Box::pin(shop.receive(None)).await.unwrap();
    for sale in shop.payee_activity().await.unwrap().entries {
        if sale.request_hash == Some(paid_request.request_hash) {
            shop.confirm_payment(&sale.record).await.unwrap().unwrap();
        }
        if sale.request_hash == Some(subscription.request_hash) {
            shop.confirm_payment(&sale.periods[0].record)
                .await
                .unwrap()
                .unwrap();
        }
    }

    // A Private Payment List each way, a kept contact and a blocked one.
    shop.publish_list_to(w.alice_id(), offered("lno1frombob"))
        .await
        .unwrap();
    Box::pin(wallet.receive(None)).await.unwrap();
    wallet
        .publish_list_to(w.bob_id(), offered("lno1fromalice"))
        .await
        .unwrap();
    wallet.keep_peer(&w.bob_id()).await.unwrap();
    wallet.block(&w.carol_id()).await.unwrap();

    w.rail.next(Behaviour::Hang);
    let pending = wallet
        .pay_request(&open, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(pending, PayOutcome::Pending { .. }), "{pending:?}");
    Box::pin(wallet.receive(None)).await.unwrap();
    wallet
}

/// What `app` shows of the scene, a line to each thing, in an order that doesn't depend on
/// the identifiers a run makes.
async fn shown(w: &World, app: &Paykit) -> Vec<String> {
    let mut lines = Vec::new();
    for view in app.requests().await.unwrap().entries {
        let periods: Vec<String> = view
            .periods
            .iter()
            .map(|period| {
                format!(
                    "{}:paid={}:receipt={}",
                    period.billing_period.starts_at,
                    period.paid,
                    period.receipt.is_some()
                )
            })
            .collect();
        lines.push(format!(
            "request {} btc {} {:?} recurring={} proof={} receipt={} periods={periods:?}",
            view.amount.value.as_str(),
            view.payment_reference,
            view.status,
            view.recurring,
            view.proof.is_some(),
            view.receipt.is_some(),
        ));
    }
    for payment in app.payments().await.unwrap() {
        lines.push(format!(
            "payment {} btc {} {:?} restored={} period={} allowance={} proof={} receipt={}",
            payment.amount.value.as_str(),
            payment.endpoint_id.as_str(),
            payment.stage,
            payment.restored,
            payment.billing_period.is_some(),
            payment.allowance.is_some(),
            payment.proof.is_some(),
            payment.receipt.is_some(),
        ));
    }
    for allowance in app.allowances().await.unwrap().entries {
        let totals = allowance.totals.map(|totals| {
            (
                totals.paid.value.as_str().to_owned(),
                totals.reserved.value.as_str().to_owned(),
            )
        });
        let limit = allowance
            .terms
            .and_then(|terms| terms.lifetime_amount_limit)
            .map(|limit| limit.as_str().to_owned());
        lines.push(format!(
            "allowance {:?} {:?} limit={limit:?} totals={totals:?} consented={} executor={}",
            allowance.role,
            allowance.status,
            allowance.consented,
            allowance.executor_app_id == Some(app.app_id()),
        ));
    }
    let receipts = app.receipts(ReceiptsOf::All).await.unwrap().entries;
    lines.push(format!("receipts {}", receipts.len()));
    for record in app.app().records_of("paykit.payment_lists").await.unwrap() {
        let value = record.content.value().unwrap();
        let list = PaymentListRecord::read(value, &app.identity()).unwrap();
        let Body::PrivatePaymentList(body) = list.list.body() else {
            panic!("not a list");
        };
        let payloads: Vec<&str> = body
            .payment_endpoints
            .values()
            .map(|endpoint| endpoint.payload.as_str())
            .collect();
        let way = if list.payee == app.identity() {
            "sent"
        } else {
            "received"
        };
        lines.push(format!("list {way} {payloads:?}"));
    }
    let sent = app.app().sent_to(&w.bob_id(), 0, u64::MAX).await.unwrap();
    let lists = sent
        .iter()
        .filter(|sent| sent.kind == Kind::PrivatePaymentList.as_str())
        .count();
    lines.push(format!("lists sent to bob {lists}"));
    lines.push(format!(
        "kept bob={:?} carol={:?}",
        app.kept_peer(&w.bob_id()).await.unwrap(),
        app.kept_peer(&w.carol_id()).await.unwrap(),
    ));
    let blocked = app.blocked_counterparties().await.unwrap();
    lines.push(format!("blocked carol={}", blocked == [w.carol_id()]));
    lines.sort();
    lines
}

/// What the stored store shows.
const SHOWN: &[&str] = &[
    "allowance Some(Allower) Accepted limit=Some(\"100\") totals=Some((\"1\", \"0\")) consented=true executor=true",
    "blocked carol=true",
    "kept bob=Kept carol=Blocked",
    "list received [\"lno1frombob\"]",
    "lists sent to bob 1",
    "payment 1 btc btc-lightning-bolt11 Finished restored=false period=true allowance=true proof=true receipt=true",
    "payment 2 btc btc-lightning-bolt11 Finished restored=false period=false allowance=false proof=true receipt=true",
    "payment 5 btc btc-lightning-bolt11 Paying restored=false period=false allowance=false proof=false receipt=false",
    "receipts 2",
    "request 1 btc plan-1 Subscribed recurring=true proof=false receipt=false periods=[\"1767225600000:paid=true:receipt=true\"]",
    "request 2 btc order-1 Paid recurring=false proof=true receipt=true periods=[]",
    "request 3 btc order-1 Open recurring=false proof=false receipt=false periods=[]",
    "request 4 btc order-1 Cancelled recurring=false proof=false receipt=false periods=[]",
    "request 5 btc order-1 BeingPaidHere recurring=false proof=false receipt=false periods=[]",
];

/// What a restore of the stored backup into an empty store shows with no request made: the
/// records, and so most requests, the Allowance and the received list, are read from the
/// Dispatch again, so only what the backup itself holds shows.
const SHOWN_FROM_BACKUP: &[&str] = &[
    "blocked carol=true",
    "kept bob=Unknown carol=Blocked",
    "lists sent to bob 0",
    "payment 1 btc btc-lightning-bolt11 Finished restored=true period=true allowance=true proof=true receipt=true",
    "payment 2 btc btc-lightning-bolt11 Finished restored=true period=false allowance=false proof=true receipt=true",
    "payment 5 btc btc-lightning-bolt11 Paying restored=true period=false allowance=false proof=false receipt=false",
    "receipts 2",
    "request 1 btc plan-1 Held recurring=true proof=false receipt=false periods=[\"1767225600000:paid=true:receipt=true\"]",
    "request 2 btc order-1 Paid recurring=false proof=true receipt=true periods=[]",
];

async fn load(w: &World, storage: Arc<dyn StateStore>, app_id: [u8; 16]) -> Paykit {
    Paykit::load(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap()
}

async fn restore(w: &World, storage: Arc<dyn StateStore>) -> Paykit {
    let bytes = std::fs::read(stored_dir().join("backup.json")).unwrap();
    Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &PaykitBackup::from_bytes(&bytes).unwrap(),
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn test_stored_v020_store_loads_and_shows_what_it_held() {
    let (w, storage, app_id) = stored_store();
    let wallet = load(&w, storage, app_id).await;
    assert_eq!(shown(&w, &wallet).await, SHOWN);
}

#[tokio::test]
async fn test_stored_v020_backup_restores_over_the_stored_store() {
    let (w, storage, _) = stored_store();
    let wallet = Box::pin(restore(&w, storage)).await;
    // In place, the store keeps what it holds of the messages sent.
    let expected: Vec<String> = SHOWN_FROM_BACKUP
        .iter()
        .map(|line| line.replace("lists sent to bob 0", "lists sent to bob 1"))
        .collect();
    assert_eq!(shown(&w, &wallet).await, expected);
}

#[tokio::test]
async fn test_stored_v020_backup_restores_into_an_empty_store() {
    let w = stored_store().0;
    let wallet = Box::pin(restore(&w, store())).await;
    assert_eq!(shown(&w, &wallet).await, SHOWN_FROM_BACKUP);
}

#[tokio::test]
#[ignore = "writes the stored files anew; run only to replace them, with PAYKIT_STORED_DIR set"]
async fn test_stored_v020_files_are_written() {
    let dir = PathBuf::from(std::env::var_os(WRITE_TO).expect("PAYKIT_STORED_DIR is not set"));
    let w = World::new();
    let storage = store();
    let mut wallet = Box::pin(scene(&w, Arc::clone(&storage))).await;
    let backup = wallet.backup().await.unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("backup.json"), backup.to_bytes().unwrap()).unwrap();
    let file = store_file(&storage, wallet.app_id(), w.clock.now_ms());
    std::fs::write(dir.join("store.json"), file).unwrap();
}
