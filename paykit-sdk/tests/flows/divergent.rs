//! Divergent records (Paykit spec 6, "Divergent records"; 8.1): after a provider loss, a
//! record whose upload conflicts with the current write shows `divergent` until a newer write
//! clears it. The app pauses it once it has seen it so, until its user confirms.
//!
//! The view's flag is the client's durable mark of the latest view it read (Dispatch wire
//! 7.4.9, `rcdiv/<key>` in its namespace, `SharedRecord::divergent`): these flows set it
//! there, as a divergent view leaves it, and clear it as a view that isn't divergent does. The
//! client itself clears it on a newer write it takes, its own or one from the feed.

use std::sync::Arc;

use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::records::ActivitySide;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AppScopes, NoticeKind, PayOptions, PayOutcome, PayeeStatus, Paykit, PaykitConfig, Rail,
    RailDeclaration, Refusal, RequestRef, RequestStatus, UnrequestedPayment,
};
use pubky_dispatch_client::app::{Collection as DispatchCollection, RecordTarget, UserConfirmed};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::{StateStore, WriteBatch};
use pubky_dispatch_core::claims::ClaimStatus;

use crate::common::{
    btc, draft, endpoint, list_version, request_from, store, FinishRestore, World, HOUR_MS,
};

/// The row the client writes for `value`, at the version of its store.
pub(crate) fn client_row(value: serde_json::Value) -> Vec<u8> {
    let version = pubky_dispatch_client::app::SCHEMA_VERSION;
    serde_json::to_vec(&serde_json::json!({ "v": version, "d": value })).unwrap()
}

/// Set (`on`) or clear the client's flag that the latest view of `record` shows it divergent,
/// in the namespace of `app` on `store`.
pub fn set_divergent(store: &Arc<dyn StateStore>, app: &Paykit, record: &[u8; 32], on: bool) {
    set_divergent_for(store, &app.app_id(), record, on);
}

/// [`set_divergent`], in the namespace of the app `app_id`.
pub(crate) fn set_divergent_for(
    store: &Arc<dyn StateStore>,
    app_id: &[u8; 16],
    record: &[u8; 32],
    on: bool,
) {
    let ns = pubky_dispatch_client::store::client_namespace(app_id);
    let key = format!("rcdiv/{}", pubky_dispatch_core::enc::b64(record));
    let mut batch = WriteBatch::new();
    if on {
        batch
            .put(&ns, key.into_bytes(), client_row(().into()))
            .unwrap();
        needs_care(store, app_id, record);
    } else {
        batch.delete(&ns, key.into_bytes()).unwrap();
    }
    store.commit(batch).unwrap();
}

/// List `record` among those needing care in the namespace of the app `app_id` on `store`
/// (`rcare/<collection>/<key>` and their number), as the client does with a view that shows
/// it divergent or a value that doesn't open. It stays listed until the client hands a value
/// of it to its protocol again. One the app doesn't hold is never listed.
pub(crate) fn needs_care(store: &Arc<dyn StateStore>, app_id: &[u8; 16], record: &[u8; 32]) {
    let ns = pubky_dispatch_client::store::client_namespace(app_id);
    let name = pubky_dispatch_core::enc::b64(record);
    let Some((indexed, _)) = index_row(store, &ns, &name) else {
        return;
    };
    let listed_at = indexed.strip_prefix("recc/").unwrap();
    let listed_at = listed_at.strip_suffix(name.as_str()).unwrap();
    let list = format!("rcare/{}", listed_at.trim_end_matches('/'));
    let row = format!("{list}/{name}").into_bytes();
    if store.get(&ns, &row).unwrap().is_some() {
        return;
    }
    let count = store.get(&ns, list.as_bytes()).unwrap().map_or(0, |held| {
        serde_json::from_slice::<serde_json::Value>(&held).unwrap()["d"]
            .as_u64()
            .unwrap()
    });
    let mut batch = WriteBatch::new();
    batch.put(&ns, row, client_row(().into())).unwrap();
    batch
        .put(&ns, list.into_bytes(), client_row((count + 1).into()))
        .unwrap();
    store.commit(batch).unwrap();
}

/// The client's index row (`recc/<collection>/<key>`) of the record `name` in `ns` on `store`,
/// with its key, `None` for one the app doesn't hold.
fn index_row(
    store: &Arc<dyn StateStore>,
    ns: &str,
    name: &str,
) -> Option<(String, serde_json::Value)> {
    let index = store.scan(ns, b"recc/", None, u32::MAX).unwrap();
    index.into_iter().find_map(|(key, row)| {
        let key = String::from_utf8(key).unwrap();
        key.ends_with(name)
            .then(|| (key, serde_json::from_slice(&row).unwrap()))
    })
}

/// Change the row the client of the app `app_id` keeps of `record` on `store` to one that
/// needs care, and with it what the client's index says of the record.
pub(crate) fn edit_held(
    store: &Arc<dyn StateStore>,
    app_id: &[u8; 16],
    record: &[u8; 32],
    edit: impl FnOnce(&mut serde_json::Value),
) {
    let ns = pubky_dispatch_client::store::client_namespace(app_id);
    let key = format!("rec/{}", pubky_dispatch_core::enc::b64(record)).into_bytes();
    let held = store.get(&ns, &key).unwrap().expect("the record is held");
    let mut row: serde_json::Value = serde_json::from_slice(&held).unwrap();
    edit(&mut row["d"]);
    let name = pubky_dispatch_core::enc::b64(record);
    let (indexed, mut says) = index_row(store, &ns, &name).expect("a record held is indexed");
    let held = &row["d"];
    says["d"]["live"] = (held["content"] != "Deleted").into();
    says["d"]["version"] = held["version"].clone();
    says["d"]["written_at_ms"] = held["written_at_ms"].clone();
    says["d"]["value_len"] = value_len(&held["content"]).into();
    let mut batch = WriteBatch::new();
    batch
        .put(&ns, key, serde_json::to_vec(&row).unwrap())
        .unwrap();
    batch
        .put(
            &ns,
            indexed.into_bytes(),
            serde_json::to_vec(&says).unwrap(),
        )
        .unwrap();
    store.commit(batch).unwrap();
    needs_care(store, app_id, record);
}

/// The length of the value in a held record's `content`, 0 for one without: kept as text after
/// a colon, or as base64.
fn value_len(content: &serde_json::Value) -> usize {
    let Some(value) = content["Value"].as_str() else {
        return 0;
    };
    match value.strip_prefix(':') {
        Some(text) => text.len(),
        None => pubky_dispatch_core::enc::unb64(value).unwrap().len(),
    }
}

/// Confirm `record` as the app shows it now ([`Paykit::divergent_records`]), as a host does
/// once its user has seen it.
pub async fn confirm(app: &mut Paykit, record: &[u8; 32]) -> paykit_sdk::Result<()> {
    let shown = app
        .divergent_records()
        .await?
        .into_iter()
        .find(|shown| shown.record == *record)
        .expect("the record is shown divergent");
    app.confirm_divergent(&shown, UserConfirmed::new()).await
}

/// The divergent records a refusal names, as `(record, paused, divergent)`.
pub(crate) fn refused_records(error: &paykit_sdk::PaykitError) -> Vec<([u8; 32], bool, bool)> {
    match error.refusal() {
        Some(Refusal::Divergent { records }) => records
            .iter()
            .map(|r| (r.record, r.paused, r.divergent))
            .collect(),
        other => panic!("not a divergent refusal: {other:?} ({error:?})"),
    }
}

/// Confirm every record `refused`, a divergent refusal, names, as it shows them.
pub(crate) async fn confirm_refused(app: &mut Paykit, refused: &paykit_sdk::PaykitError) {
    let Some(Refusal::Divergent { records }) = refused.refusal() else {
        panic!("not a divergent refusal: {refused:?}");
    };
    for shown in records.clone() {
        app.confirm_divergent(&shown, UserConfirmed::new())
            .await
            .unwrap();
    }
}

/// Whether every record `refused`, a divergent refusal, names is shown for a credit.
pub(crate) fn shown_for_a_credit(refused: &paykit_sdk::PaykitError) -> bool {
    matches!(refused.refusal(), Some(Refusal::Divergent { records })
        if records.iter().all(|r| r.may_hold_credit))
}

/// Push every pause mark of `app` past the record it names: each then names a later write
/// than the one held, so it doesn't point to its record.
async fn mark_past_its_record(app: &mut Paykit) {
    marks_seen_at(app, u64::MAX).await;
}

/// Have every pause mark of `app` name a write of `generation`.
async fn marks_seen_at(app: &mut Paykit, generation: u64) {
    let mut writes = Vec::new();
    for (key, value) in app.app().protocol_scan("paykit", b"dv/").await.unwrap() {
        let mut mark: serde_json::Value = serde_json::from_slice(&value).unwrap();
        mark["d"]["seen"]["generation"] = serde_json::json!(generation);
        writes.push(pubky_dispatch_client::app::LocalWrite::Put {
            key,
            value: serde_json::to_vec(&mark).unwrap(),
        });
    }
    assert!(!writes.is_empty());
    app.app_mut()
        .protocol_commit("paykit", &writes)
        .await
        .unwrap();
}

/// Bob's shop on `store`.
pub(crate) async fn shop_on(w: &World, store: Arc<dyn StateStore>) -> Paykit {
    w.join_with(
        &w.bob,
        "shop",
        AppScopes::new().request().build().unwrap(),
        PaykitConfig::default(),
        store,
    )
    .await
}

/// The payee's record of `request` at `shop`.
async fn sale(shop: &Paykit, request: &RequestRef) -> paykit_sdk::PayeeActivity {
    shop.payee_activity()
        .await
        .unwrap()
        .into_iter()
        .find(|a| a.request_hash == Some(request.request_hash))
        .unwrap()
}

fn idempotent_without_history() -> RailDeclaration {
    RailDeclaration::new(
        paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
        paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
    )
    .with_idempotent(true)
}

#[tokio::test]
async fn test_divergent_request_paid_by_hand_only_after_confirmation() {
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let record = wallet.request(&request).await.unwrap().record;
    set_divergent(&base, &wallet, &record, true);

    // Shown divergent: the payee may have cancelled it.
    let view = crate::common::as_listed(&wallet, &request).await;
    assert_eq!(view.status, RequestStatus::Divergent);
    assert!(view.divergent);
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused_records(&refused), vec![(record, true, true)]);
    assert!(w.rail.all_executions().is_empty());
    let listed = wallet.divergent_records().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].record, record);
    assert_eq!(listed[0].collection, Collection::PayerActivity);

    // The user has seen it: the payment goes.
    crate::divergent::confirm(&mut wallet, &record)
        .await
        .unwrap();
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

/// Whether `wallet` shows `record` paused ([`Paykit::divergent_records`]).
pub async fn shown_paused(wallet: &Paykit, record: &[u8; 32]) -> bool {
    wallet
        .divergent_records()
        .await
        .unwrap()
        .iter()
        .any(|shown| shown.record == *record && shown.paused)
}

#[tokio::test]
async fn test_divergent_request_past_its_deadline_refused_for_the_deadline() {
    // The request record is divergent, and the request's deadline has passed on the
    // service's clock: no confirmation could let it be paid, so the payment is refused for
    // the deadline, naming no record. The record stays paused (Paykit spec 6, 7.1).
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    let mut short = draft("1", w.clock.now_ms());
    short.proposal_expires_at_ms = Some(w.clock.now_ms() + HOUR_MS);
    let request = request_from(&mut shop, w.alice_id(), short).await;
    wallet.receive(None).await.unwrap();
    let record = wallet.request(&request).await.unwrap().record;
    w.clock.advance_ms(2 * HOUR_MS);
    wallet.receive(None).await.unwrap();
    set_divergent(&base, &wallet, &record, true);
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::DeadlinePassed));
    assert!(w.rail.all_executions().is_empty());
    assert!(shown_paused(&wallet, &record).await);
}

#[tokio::test]
async fn test_divergent_request_past_its_deadline_on_the_device_clock_refused_for_it() {
    // As above, the payment deadline passed on the wallet's clock only: the payment is
    // refused for it, asking the user nothing about the record (Paykit spec 6, 7.2 step 1).
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let app_id = wallet.app_id();
    let mut shop = w.shop().await;
    let now = w.clock.now_ms();
    let due = draft("1", now).with_payment_deadline_ms(now + 60_000);
    let request = request_from(&mut shop, w.alice_id(), due).await;
    wallet.receive(None).await.unwrap();
    let record = wallet.request(&request).await.unwrap().record;
    set_divergent(&base, &wallet, &record, true);
    drop(wallet);
    let mut wallet = w
        .load_on_clock(&w.alice, base, app_id, w.device_clock(now + 60_001))
        .await;
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::DeadlinePassed));
    assert!(wallet.payments().await.unwrap().is_empty());
    assert!(shown_paused(&wallet, &record).await);
}

#[tokio::test]
async fn test_divergent_request_from_a_removed_app_refused_for_its_destination() {
    // The request record is divergent, and Bob's signer has removed the shop that sent the
    // request and owns its endpoints: no confirmation could let it be paid, so the payment
    // is refused as the destination check refuses it, naming no record (Paykit spec 4, 7.2).
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let record = wallet.request(&request).await.unwrap().record;
    set_divergent(&base, &wallet, &record, true);
    remove_from_bob(&w, shop.app_id());
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::Destination(_))),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    assert!(wallet.payments().await.unwrap().is_empty());
    assert!(shown_paused(&wallet, &record).await);
}

/// A request for 1 btc that requires the Private Payment List or public endpoints of
/// bob's app `app` (Paykit wire 4.5).
fn requiring(app: [u8; 16], now: u64) -> paykit_sdk::RequestDraft {
    paykit_sdk::RequestDraft::new(
        btc("1"),
        paykit_lib::PaymentReference::new("order-1").unwrap(),
        paykit_lib::bodies::RequestDestination::RequiredApp(app),
    )
    .with_proposal_expires_at_ms(now + 24 * HOUR_MS)
}

#[tokio::test]
async fn test_divergent_request_requiring_a_removed_app_refused_for_its_destination() {
    // The request record is divergent, and the request requires the shop, which Bob's
    // signer has since removed: a removed app is never listed again (Dispatch spec 4.3), so no
    // confirmation could let it be paid, and the payment is refused for that, naming no
    // record and asking no app for a list (Paykit spec 8.1).
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    let draft = requiring(shop.app_id(), w.clock.now_ms());
    let request = request_from(&mut shop, w.alice_id(), draft).await;
    wallet.receive(None).await.unwrap();
    let record = wallet.request(&request).await.unwrap().record;
    set_divergent(&base, &wallet, &record, true);
    remove_from_bob(&w, shop.app_id());
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::Destination(_))),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    assert!(wallet.payments().await.unwrap().is_empty());
    assert!(list_asks(&w, &wallet).await.is_empty());
    assert!(shown_paused(&wallet, &record).await);
}

#[tokio::test]
async fn test_divergent_request_requiring_an_app_not_listed_yet_still_paused() {
    // The request requires an app bob's identity.json neither lists nor has removed: it may
    // still be listed, so the request isn't one that can't be paid, and its divergent
    // record pauses the payment as any other (Paykit spec 6).
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    let request = request_from(
        &mut shop,
        w.alice_id(),
        requiring([7; 16], w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    let record = wallet.request(&request).await.unwrap().record;
    set_divergent(&base, &wallet, &record, true);
    w.clock.advance_ms(11 * 60_000);
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused_records(&refused), vec![(record, true, true)]);
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_divergent_request_unjudged_while_the_payees_identity_is_unreadable() {
    // The request record is divergent, and bob's identity.json can be read neither from his
    // Homeserver nor from his Dispatch, the copy held more than 10 minutes old. Whether the
    // shop is still current can't be told: the payment is refused for that, naming no record.
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let record = wallet.request(&request).await.unwrap().record;
    set_divergent(&base, &wallet, &record, true);
    w.homeserver
        .remove(w.bob_id(), pubky_dispatch_core::records::IDENTITY_PATH);
    w.router.remove(crate::common::BOB_ORIGIN);
    w.clock.advance_ms(11 * 60_000);
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::IdentityUnavailable(_))),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    assert!(wallet.payments().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_divergent_confirmation_of_another_write_than_the_one_shown_refused() {
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    // Nothing divergent: nothing to confirm.
    assert!(wallet.divergent_records().await.unwrap().is_empty());
    let record = wallet.request(&request).await.unwrap().record;
    set_divergent(&base, &wallet, &record, true);
    let shown = wallet.divergent_records().await.unwrap().remove(0);
    assert!(shown.version.is_some());
    // A newer write comes, a stop, and the record is divergent again: what the user saw is
    // not what the app holds.
    wallet.reject_request(&request, None).await.unwrap();
    set_divergent(&base, &wallet, &record, true);
    let refused = wallet
        .confirm_divergent(&shown, UserConfirmed::new())
        .await
        .unwrap_err();
    assert!(
        matches!(refused, paykit_sdk::PaykitError::Conflict(_)),
        "{refused:?}"
    );
    let now = wallet.divergent_records().await.unwrap().remove(0);
    assert_ne!(now.version, shown.version);
    wallet
        .confirm_divergent(&now, UserConfirmed::new())
        .await
        .unwrap();
    // Once its view clears, the confirmed mark goes; the old view then confirms nothing.
    set_divergent(&base, &wallet, &record, false);
    wallet.receive(None).await.unwrap();
    let refused = wallet
        .confirm_divergent(&now, UserConfirmed::new())
        .await
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::NotFound));
}

#[tokio::test]
async fn test_divergent_pause_kept_after_a_newer_write_clears_the_view() {
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let record = wallet.request(&request).await.unwrap().record;
    set_divergent(&base, &wallet, &record, true);
    assert!(wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .is_err());
    // A newer write clears the view: the pause stays until the user confirms.
    set_divergent(&base, &wallet, &record, false);
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused_records(&refused), vec![(record, true, false)]);
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Divergent
    );
    crate::divergent::confirm(&mut wallet, &record)
        .await
        .unwrap();
    // Confirmed with the view clear, the mark goes at the next receive.
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"dv/")
            .await
            .unwrap()
            .len(),
        1
    );
    wallet.receive(None).await.unwrap();
    assert!(wallet.divergent_records().await.unwrap().is_empty());
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"dv/")
        .await
        .unwrap()
        .is_empty());
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

#[tokio::test]
async fn test_divergent_flag_seen_at_a_load_pauses_once_the_view_clears() {
    // A crash before a receive took its events: the load looks at every record held.
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let record = wallet.request(&request).await.unwrap().record;
    let app_id = wallet.app_id();
    set_divergent(&base, &wallet, &record, true);
    drop(wallet);
    let mut wallet = w
        .load_on_clock(&w.alice, Arc::clone(&base), app_id, Arc::clone(&w.clock))
        .await;
    set_divergent(&base, &wallet, &record, false);
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused_records(&refused), vec![(record, true, false)]);
}

#[tokio::test]
async fn test_divergent_two_own_apps_each_pause_until_their_own_user_confirms() {
    let w = World::new();
    let (base_a, base_b) = (store(), store());
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base_a)).await;
    let mut phone = w.wallet_on("phone", Arc::clone(&base_b)).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    let record = wallet.request(&request).await.unwrap().record;
    assert_eq!(phone.request(&request).await.unwrap().record, record);
    set_divergent(&base_a, &wallet, &record, true);
    set_divergent(&base_b, &phone, &record, true);
    assert!(wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .is_err());
    assert!(phone
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .is_err());

    // The wallet's user confirms: the phone still pauses.
    crate::divergent::confirm(&mut wallet, &record)
        .await
        .unwrap();
    let refused = phone
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused_records(&refused), vec![(record, true, true)]);
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");

    // The wallet's write reaches the phone and clears its view: the phone's pause stays,
    // shown, until its own user confirms.
    phone.receive(None).await.unwrap();
    let held = phone.request(&request).await.unwrap();
    assert_eq!(held.status, RequestStatus::Paid);
    assert!(held.divergent);
    let listed = phone.divergent_records().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].paused && !listed[0].divergent);
    crate::divergent::confirm(&mut phone, &record)
        .await
        .unwrap();
    phone.receive(None).await.unwrap();
    assert!(phone.divergent_records().await.unwrap().is_empty());
    assert!(!phone.request(&request).await.unwrap().divergent);
}

/// The `payment_lists` record of bob's shop at `wallet`.
pub(crate) fn list_record(w: &World, wallet: &Paykit, shop: &Paykit) -> [u8; 32] {
    let target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PaymentLists.name(),
            Collection::PaymentLists.fixed_policy(),
        ),
        &natural_key::payment_list(&w.bob_id(), &shop.app_id()),
    );
    wallet.app().record_key(&target).unwrap()
}

#[tokio::test]
async fn test_divergent_list_endpoints_paused_single_use_and_reusable() {
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    let record = list_record(&w, &wallet, &shop);
    set_divergent(&base, &wallet, &record, true);
    for id in ["btc-bitcoin-p2wpkh", "btc-lightning-bolt12"] {
        let payment = UnrequestedPayment::new(w.bob_id(), btc("1"))
            .with_options(PayOptions::default().with_endpoint(endpoint(id)));
        let refused = wallet
            .pay_without_request(payment)
            .await
            .outcome
            .unwrap_err();
        assert_eq!(
            refused_records(&refused),
            vec![(record, true, true)],
            "{id}"
        );
    }
    assert!(w.rail.all_executions().is_empty());
    crate::divergent::confirm(&mut wallet, &record)
        .await
        .unwrap();
    let payment = UnrequestedPayment::new(w.bob_id(), btc("1"))
        .with_options(PayOptions::default().with_endpoint(endpoint("btc-lightning-bolt12")));
    let outcome = wallet.pay_without_request(payment).await.outcome.unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

#[tokio::test]
async fn test_divergent_payee_keeps_a_proof_and_writes_it_after_confirmation() {
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = shop_on(&w, Arc::clone(&base)).await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let record = sale(&shop, &request).await.record;
    set_divergent(&base, &shop, &record, true);
    wallet.receive(None).await.unwrap();
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");

    // The acceptance and the proof are kept, not written over the divergent record.
    let summary = shop.receive(None).await.unwrap();
    assert_eq!(summary.divergent.len(), 1, "{summary:?}");
    assert_eq!(summary.divergent[0].record, record);
    let held = sale(&shop, &request).await;
    assert_eq!(held.status, PayeeStatus::Requested);
    assert!(held.divergent);

    crate::divergent::confirm(&mut shop, &record).await.unwrap();
    shop.receive(None).await.unwrap();
    let held = sale(&shop, &request).await;
    assert_eq!(held.status, PayeeStatus::ProofReceived);
    // A plain confirmation lets the writes go, not a credit: the upload may hold a receipt
    // of the same settlement. The refusal shows it so, and a confirmation of that does.
    let refused = shop.confirm_payment(&record).await.unwrap_err();
    assert_eq!(refused_records(&refused), vec![(record, false, false)]);
    assert!(shown_for_a_credit(&refused));
    confirm_refused(&mut shop, &refused).await;
    assert!(shop.confirm_payment(&record).await.unwrap().is_some());
    assert_eq!(sale(&shop, &request).await.status, PayeeStatus::Receipted);
}

#[tokio::test]
async fn test_divergent_payee_writes_a_rejection_over_a_divergent_record() {
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = shop_on(&w, Arc::clone(&base)).await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let record = sale(&shop, &request).await.record;
    set_divergent(&base, &shop, &record, true);
    wallet.receive(None).await.unwrap();
    wallet.reject_request(&request, None).await.unwrap();
    shop.receive(None).await.unwrap();
    // A stop is written at once; the record stays paused until the user confirms.
    let held = sale(&shop, &request).await;
    assert_eq!(held.status, PayeeStatus::Rejected);
    assert!(held.divergent);
}

#[tokio::test]
async fn test_divergent_kept_proof_given_up_past_its_window_with_a_notice() {
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = shop_on(&w, Arc::clone(&base)).await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let record = sale(&shop, &request).await.record;
    set_divergent(&base, &shop, &record, true);
    wallet.receive(None).await.unwrap();
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    shop.receive(None).await.unwrap();
    assert!(shop.notices().await.unwrap().is_empty());
    // The user never confirms: 30 days after their acceptance the kept messages go, the
    // host told of each.
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    shop.receive(None).await.unwrap();
    let notices = shop.notices().await.unwrap();
    assert_eq!(notices.len(), 2, "{notices:?}");
    assert!(notices.iter().all(|n| n.kind == NoticeKind::MessageGivenUp));
    // A confirmation now writes nothing: they were given up.
    crate::divergent::confirm(&mut shop, &record).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(sale(&shop, &request).await.status, PayeeStatus::Requested);
}

#[tokio::test]
async fn test_divergent_credit_waits_for_the_record_and_another_of_the_payer() {
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = shop_on(&w, Arc::clone(&base)).await;
    let first = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let second = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet
        .pay_request(&first, PayOptions::default())
        .await
        .outcome
        .unwrap();
    shop.receive(None).await.unwrap();
    let paid = sale(&shop, &first).await.record;
    let other = sale(&shop, &second).await.record;

    // Another record of the same payer is divergent: the credit can't tell it isn't one.
    set_divergent(&base, &shop, &other, true);
    let refused = shop.confirm_payment(&paid).await.unwrap_err();
    assert_eq!(refused_records(&refused), vec![(other, true, true)]);
    assert!(shown_for_a_credit(&refused));
    // A plain confirmation, as the listing shows the record, doesn't count for a credit.
    let listed = shop.divergent_records().await.unwrap();
    assert!(listed.iter().all(|r| !r.may_hold_credit));
    crate::divergent::confirm(&mut shop, &other).await.unwrap();
    let refused = shop.confirm_payment(&paid).await.unwrap_err();
    assert_eq!(refused_records(&refused), vec![(other, false, true)]);
    confirm_refused(&mut shop, &refused).await;

    // The record itself divergent: the credit waits for it too.
    set_divergent(&base, &shop, &paid, true);
    let refused = shop.confirm_payment(&paid).await.unwrap_err();
    assert_eq!(refused_records(&refused), vec![(paid, true, true)]);
    confirm_refused(&mut shop, &refused).await;
    assert!(shop.confirm_payment(&paid).await.unwrap().is_some());
}

/// How the shop holds another payer's divergent record.
#[derive(Clone, Copy, Debug)]
enum Held {
    /// Its value reads: whose it is can be told.
    Reads,
    /// A different write is at its held version: its value still names its payer.
    DifferentWrite,
    /// Its value doesn't open: whose it is can't be told.
    Unopened,
}

#[tokio::test]
async fn test_divergent_credit_held_by_another_payers_record_only_while_it_doesnt_open() {
    // Carol's divergent record holds no credit of alice's payment: whose it is, its signed
    // request says, also with a different write at its version. One that doesn't open may be
    // alice's, so it holds the credit until the user confirms it (Paykit spec 8.1 step 4).
    for held in [Held::Reads, Held::DifferentWrite, Held::Unopened] {
        let w = World::new();
        let base = store();
        let mut wallet = w.wallet("wallet").await;
        let _carol = w
            .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
            .await;
        let mut shop = shop_on(&w, Arc::clone(&base)).await;
        let first = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        let carols = request_from(&mut shop, w.carol_id(), draft("2", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        wallet
            .pay_request(&first, PayOptions::default())
            .await
            .outcome
            .unwrap();
        shop.receive(None).await.unwrap();
        let paid = sale(&shop, &first).await.record;
        let other = sale(&shop, &carols).await.record;
        set_divergent(&base, &shop, &other, true);
        edit_held(&base, &shop.app_id(), &other, |row| match held {
            Held::Reads => {}
            Held::DifferentWrite => {
                let mut applied = row["applied"].clone();
                applied[2] = pubky_dispatch_core::enc::b64(&[7; 32]).into();
                row["follow"] = serde_json::json!({
                    "version": {
                        "version": row["version"],
                        "authenticated": false,
                        "expected": row["expected"],
                    },
                    "applied": applied,
                    "proof": null,
                    "written_at_ms": null,
                    "deleted": false,
                    "named": false,
                });
            }
            Held::Unopened => row["content"] = "DoesNotOpen".into(),
        });
        let copy = shop.app().shared_record(&other).await.unwrap().unwrap();
        assert!(copy.divergent);
        assert_eq!(
            (
                copy.different_write_at_held_version,
                copy.content.value().is_none()
            ),
            (
                matches!(held, Held::DifferentWrite),
                matches!(held, Held::Unopened)
            ),
            "{held:?}"
        );
        // What doesn't open may be a credit of this settlement too: the user is asked that
        // first, and has answered.
        let details =
            paykit_sdk::ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
        let credit = shop.confirm_payment_with(&paid, details.clone()).await;
        if matches!(held, Held::Unopened) {
            let refused = credit.unwrap_err();
            assert_eq!(refused_records(&refused), vec![(other, true, true)]);
            assert!(shown_for_a_credit(&refused));
            confirm_refused(&mut shop, &refused).await;
            let credit = shop.confirm_payment_with(&paid, details).await;
            assert!(credit.unwrap().is_some());
        } else {
            assert!(matches!(credit, Ok(Some(_))), "{held:?}: {credit:?}");
        }
    }
}

#[tokio::test]
async fn test_divergent_receipt_kept_over_the_payer_record_until_confirmed() {
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let record = wallet.request(&request).await.unwrap().record;
    shop.receive(None).await.unwrap();
    set_divergent(&base, &wallet, &record, true);
    let sold = sale(&shop, &request).await.record;
    assert!(shop.confirm_payment(&sold).await.unwrap().is_some());
    wallet.receive(None).await.unwrap();
    assert!(wallet.request(&request).await.unwrap().receipt.is_none());
    crate::divergent::confirm(&mut wallet, &record)
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    assert!(wallet.request(&request).await.unwrap().receipt.is_some());
}

#[tokio::test]
async fn test_divergent_repeat_withheld_while_divergent_and_made_once_clear_and_confirmed() {
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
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
    w.rail.set_declaration(idempotent_without_history());
    let record = wallet.request(&request).await.unwrap().record;
    set_divergent(&base, &wallet, &record, true);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
        "{resumed:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    // Confirmed while the view still shows it divergent: still no automatic repeat.
    crate::divergent::confirm(&mut wallet, &record)
        .await
        .unwrap();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
        "{resumed:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    // Clear and confirmed: the repeat goes.
    set_divergent(&base, &wallet, &record, false);
    wallet.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&attempt_id), 2);
}

#[tokio::test]
async fn test_divergent_repeat_withheld_after_the_view_clears_until_confirmed() {
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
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
    w.rail.set_declaration(idempotent_without_history());
    let record = wallet.request(&request).await.unwrap().record;
    set_divergent(&base, &wallet, &record, true);
    wallet.resume_payments().await.unwrap();
    set_divergent(&base, &wallet, &record, false);
    wallet.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    crate::divergent::confirm(&mut wallet, &record)
        .await
        .unwrap();
    wallet.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&attempt_id), 2);
}

#[tokio::test]
async fn test_divergent_outcome_waits_for_the_confirmation() {
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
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
    let record = wallet.request(&request).await.unwrap().record;
    set_divergent(&base, &wallet, &record, true);
    w.rail.settle(&attempt_id, true);
    w.rail.set_declaration(
        RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true)
        .with_history(true),
    );
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::RecordDivergent { record: r, .. }] if *r == record),
        "{resumed:?}"
    );
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let claim = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view;
    assert_eq!(claim.status, ClaimStatus::Attempting);
    crate::divergent::confirm(&mut wallet, &record)
        .await
        .unwrap();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Paid { .. }]),
        "{resumed:?}"
    );
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_divergent_restore_pauses_again_a_record_confirmed_before_the_backup() {
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let record = wallet.request(&request).await.unwrap().record;
    set_divergent(&base, &wallet, &record, true);
    assert!(wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .is_err());
    crate::divergent::confirm(&mut wallet, &record)
        .await
        .unwrap();
    let before = wallet.divergent_records().await.unwrap();
    assert!(!before[0].paused && before[0].divergent);
    let backup = wallet.backup().await.unwrap();
    let restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let listed = restored.divergent_records().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].record, record);
    assert!(listed[0].paused);
}

#[tokio::test]
async fn test_divergent_receipt_settles_its_claim_only_once_confirmed() {
    // A payment the method reported failed completed after all: its claim shows the attempt
    // `failed`, and only the payee's receipt settles it. The receipt comes while the payer's
    // record is divergent: it is kept whole, its settlement with it, until the user confirms.
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Fail);
    let PayOutcome::Failed { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("failed");
    };
    w.rail.complete_after_failure(&attempt_id);
    wallet.resume_payments().await.unwrap();
    let record = wallet.request(&request).await.unwrap().record;
    set_divergent(&base, &wallet, &record, true);
    shop.receive(None).await.unwrap();
    let sold = sale(&shop, &request).await.record;
    assert!(shop.confirm_payment(&sold).await.unwrap().is_some());
    wallet.receive(None).await.unwrap();
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let status = |view: Option<pubky_dispatch_client::app::ClaimRead>| view.unwrap().view.status;
    let claim = wallet.app_mut().read_claim(&obligation).await.unwrap();
    assert_ne!(status(claim), ClaimStatus::Settled);
    crate::divergent::confirm(&mut wallet, &record)
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    let claim = wallet.app_mut().read_claim(&obligation).await.unwrap();
    assert_eq!(status(claim), ClaimStatus::Settled);
    assert!(wallet.request(&request).await.unwrap().receipt.is_some());
}

#[tokio::test]
async fn test_divergent_kept_value_that_doesnt_read_holds_the_new_message() {
    // A value at the kept proof's key that doesn't read: the receive step holds the proof
    // rather than drop it on the key's presence, and once the value is mended and the user
    // confirms, the proof is written.
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = shop_on(&w, Arc::clone(&base)).await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let record = sale(&shop, &request).await.record;
    set_divergent(&base, &shop, &record, true);
    let ns = pubky_dispatch_client::store::client_namespace(&shop.app_id());
    let kept = format!(
        "p/paykit/dw/{}/proof/{}/123e4567-e89b-42d3-a456-426614174000",
        pubky_dispatch_core::enc::b64(&record),
        pubky_dispatch_core::enc::b64(&w.alice_id())
    );
    let mut batch = WriteBatch::new();
    batch
        .put(&ns, kept.clone().into_bytes(), b"not a kept write".to_vec())
        .unwrap();
    base.commit(batch).unwrap();
    wallet.receive(None).await.unwrap();
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    // The state doesn't read: the receive fails rather than act on it.
    assert!(shop.receive(None).await.is_err());
    let mut batch = WriteBatch::new();
    batch.delete(&ns, kept.into_bytes()).unwrap();
    base.commit(batch).unwrap();
    crate::divergent::confirm(&mut shop, &record).await.unwrap();
    shop.receive(None).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(
        sale(&shop, &request).await.status,
        PayeeStatus::ProofReceived
    );
}

/// The payee's kept messages over its divergent record: the shop's record of a request
/// alice pays, with the client's flag set before her acceptance and proof come. Returns the
/// shop's store, the shop, alice's wallet, the request and the record.
pub(crate) async fn kept_at_the_shop(
    w: &World,
) -> (Arc<dyn StateStore>, Paykit, Paykit, RequestRef, [u8; 32]) {
    let base = store();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = shop_on(w, Arc::clone(&base)).await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let record = sale(&shop, &request).await.record;
    set_divergent(&base, &shop, &record, true);
    wallet.receive(None).await.unwrap();
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.app()
            .protocol_scan("paykit", b"dw/")
            .await
            .unwrap()
            .len(),
        2
    );
    (base, shop, wallet, request, record)
}

#[tokio::test]
async fn test_divergent_kept_writes_wait_after_the_view_clears_until_confirmed() {
    let w = World::new();
    let (base, mut shop, _wallet, request, record) = kept_at_the_shop(&w).await;
    // A newer write clears the view; the user hasn't confirmed: nothing is written.
    set_divergent(&base, &shop, &record, false);
    shop.receive(None).await.unwrap();
    assert_eq!(sale(&shop, &request).await.status, PayeeStatus::Requested);
    assert_eq!(
        shop.app()
            .protocol_scan("paykit", b"dw/")
            .await
            .unwrap()
            .len(),
        2
    );
    confirm(&mut shop, &record).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(
        sale(&shop, &request).await.status,
        PayeeStatus::ProofReceived
    );
}

#[tokio::test]
async fn test_divergent_kept_write_pointing_past_its_record_never_written() {
    // A kept message whose recorded write is later than the record held isn't that record's:
    // it isn't written, nothing waits for it, and it is given up at its 30 days with the
    // host's notice, as any kept message (Paykit spec 8.1, "Stored entries").
    let w = World::new();
    let (_base, mut shop, _wallet, request, record) = kept_at_the_shop(&w).await;
    let mut writes = Vec::new();
    for (key, value) in shop.app().protocol_scan("paykit", b"dw/").await.unwrap() {
        let mut kept: serde_json::Value = serde_json::from_slice(&value).unwrap();
        kept["d"]["seen"]["generation"] = serde_json::json!(u64::MAX);
        writes.push(pubky_dispatch_client::app::LocalWrite::Put {
            key,
            value: serde_json::to_vec(&kept).unwrap(),
        });
    }
    shop.app_mut()
        .protocol_commit("paykit", &writes)
        .await
        .unwrap();
    confirm(&mut shop, &record).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(sale(&shop, &request).await.status, PayeeStatus::Requested);
    assert_eq!(
        shop.app()
            .protocol_scan("paykit", b"dw/")
            .await
            .unwrap()
            .len(),
        2
    );
    assert!(shop.notices().await.unwrap().is_empty());
    // Nothing waits for them: the record shows no writes waiting.
    assert!(shop
        .divergent_records()
        .await
        .unwrap()
        .iter()
        .all(|r| r.record != record || !r.writes_waiting));
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    shop.receive(None).await.unwrap();
    assert!(shop
        .app()
        .protocol_scan("paykit", b"dw/")
        .await
        .unwrap()
        .is_empty());
    let notices = shop.notices().await.unwrap();
    assert_eq!(notices.len(), 2, "{notices:?}");
    assert!(notices.iter().all(|n| n.kind == NoticeKind::MessageGivenUp));
    assert_eq!(sale(&shop, &request).await.status, PayeeStatus::Requested);
}

#[tokio::test]
async fn test_divergent_users_done_waits_for_the_confirmation_once_the_view_clears() {
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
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
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let record = wallet.request(&request).await.unwrap().record;
    let done = async |wallet: &mut Paykit| {
        wallet
            .resolve_attempt(
                &obligation,
                attempt_id,
                paykit_sdk::Resolution::Done,
                UserConfirmed::new(),
            )
            .await
    };
    set_divergent(&base, &wallet, &record, true);
    let refused = done(&mut wallet).await.unwrap_err();
    assert_eq!(refused_records(&refused), vec![(record, true, true)]);
    // The view clears: the pause stays until the user confirms.
    set_divergent(&base, &wallet, &record, false);
    let refused = done(&mut wallet).await.unwrap_err();
    assert_eq!(refused_records(&refused), vec![(record, true, false)]);
    confirm(&mut wallet, &record).await.unwrap();
    done(&mut wallet).await.unwrap();
}

#[tokio::test]
async fn test_divergent_users_done_of_a_billing_period_waits_on_either_record() {
    // The user's `done` on a Billing Period goes by the period's record and by its request's:
    // it waits while either is divergent, with nothing written, and goes once the user
    // confirmed it (Paykit spec 6, 7.3).
    use crate::period_payments::{by_user, january, monthly, subscribed_to};
    for on_the_request in [false, true] {
        let w = World::new();
        let base = store();
        let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
        let mut shop = w.shop().await;
        let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
        w.rail.next(Behaviour::Hang);
        let paid = by_user(&mut wallet, &request, january(), PayOptions::default()).await;
        let attempt_id = paid.unwrap().attempt_id();
        let obligation = wallet.payments().await.unwrap()[0].obligation;
        let shown = wallet.request(&request).await.unwrap();
        let record = if on_the_request {
            shown.record
        } else {
            shown.periods[0].record
        };
        let done = async |wallet: &mut Paykit| {
            wallet
                .resolve_attempt(
                    &obligation,
                    attempt_id,
                    paykit_sdk::Resolution::Done,
                    UserConfirmed::new(),
                )
                .await
        };
        let shown_paid = async |wallet: &Paykit| {
            let shown = wallet.request(&request).await.unwrap();
            shown.periods[0].paid
        };
        set_divergent(&base, &wallet, &record, true);
        let refused = done(&mut wallet).await.unwrap_err();
        assert_eq!(refused_records(&refused), vec![(record, true, true)]);
        assert!(!shown_paid(&wallet).await, "request: {on_the_request}");
        confirm(&mut wallet, &record).await.unwrap();
        done(&mut wallet).await.unwrap();
        assert!(shown_paid(&wallet).await, "request: {on_the_request}");
    }
}

#[tokio::test]
async fn test_divergent_older_kept_list_leaves_a_newer_held_list() {
    // A list v3 is held over a payment_lists record that doesn't read; the record goes
    // divergent and a list v2 is kept over it. Once confirmed, the kept v2 leaves v3 held.
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    let record = list_record(&w, &wallet, &shop);
    let target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PaymentLists.name(),
            Collection::PaymentLists.fixed_policy(),
        ),
        &natural_key::payment_list(&w.bob_id(), &shop.app_id()),
    );
    wallet
        .app_mut()
        .put_record(&target, b"{}", Vec::new())
        .await
        .unwrap();
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 3))
        .await;
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.held_lists().await.unwrap()[0].version,
        list_version(1, 3)
    );
    set_divergent(&base, &wallet, &record, true);
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 2))
        .await;
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"dw/")
            .await
            .unwrap()
            .len(),
        1
    );
    confirm(&mut wallet, &record).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"dw/")
        .await
        .unwrap()
        .is_empty());
    let held = wallet.held_lists().await.unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].version, list_version(1, 3));
}

#[tokio::test]
async fn test_divergent_stop_written_by_hand_over_a_divergent_view_leaves_it_paused() {
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let record = wallet.request(&request).await.unwrap().record;
    set_divergent(&base, &wallet, &record, true);
    wallet.cancel_request(&request, None).await.unwrap();
    // The app's own write cleared the view; it saw the record divergent first.
    let view = wallet.request(&request).await.unwrap();
    assert_eq!(view.status, RequestStatus::Cancelled);
    assert!(view.divergent);
    let listed = wallet.divergent_records().await.unwrap();
    assert!(listed[0].paused && !listed[0].divergent);
}

#[tokio::test]
async fn test_divergent_held_request_shows_held_and_divergent() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    let restored_store = store();
    let mut restored = Paykit::restore(
        w.env(&w.alice, Arc::clone(&restored_store)),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::restore_with_unknown_cursor(&mut restored).await;
    restored.reconcile().await.unwrap();
    restored.finish_restore().await.unwrap();
    restored.receive(None).await.unwrap();
    let record = restored.request(&request).await.unwrap().record;
    set_divergent(&restored_store, &restored, &record, true);
    // Held after the restore, and divergent: both show, the hold as the status.
    let view = crate::common::as_listed(&restored, &request).await;
    assert_eq!(view.status, RequestStatus::Held);
    assert!(view.divergent);
    restored
        .confirm_possibly_cancelled(&request, &view.held.unwrap(), UserConfirmed::new())
        .await
        .unwrap();
    assert_eq!(
        restored.request(&request).await.unwrap().status,
        RequestStatus::Divergent
    );
}

// Terminal decisions through a real backup and restore.

/// Bob's shop restored from `backup` on a store of its own.
async fn restored_shop(
    w: &World,
    backup: &paykit_sdk::PaykitBackup,
) -> (Arc<dyn StateStore>, Paykit) {
    let base = store();
    let shop = Paykit::restore(
        w.env(&w.bob, Arc::clone(&base)),
        PaykitConfig::default(),
        backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    (base, shop)
}

/// Bob's shop asks alice to send again what names `request`, and alice's wallet answers.
async fn sent_again(shop: &mut Paykit, wallet: &mut Paykit, alice: [u8; 32], request: &RequestRef) {
    let selection =
        paykit_sdk::ResendSelection::default().with_request_hashes(vec![request.request_hash]);
    shop.request_resend(alice, selection).await.unwrap();
    wallet.receive(None).await.unwrap();
    wallet.flush().await.unwrap();
}

#[tokio::test]
async fn test_divergent_restore_carries_a_kept_proof_and_writes_it_once_confirmed() {
    let w = World::new();
    let (_base, mut shop, mut wallet, request, record) = kept_at_the_shop(&w).await;
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let (_restored_store, mut restored) = restored_shop(&w, &backup).await;
    assert_eq!(
        restored
            .app()
            .protocol_scan("paykit", b"dw/")
            .await
            .unwrap()
            .len(),
        2
    );
    restored.receive(None).await.unwrap();
    confirm(&mut restored, &record).await.unwrap();
    restored.receive(None).await.unwrap();
    assert_eq!(
        sale(&restored, &request).await.status,
        PayeeStatus::ProofReceived
    );
    // The same messages sent again change nothing: they are in the record.
    sent_again(&mut restored, &mut wallet, w.alice_id(), &request).await;
    restored.receive(None).await.unwrap();
    assert!(restored
        .app()
        .protocol_scan("paykit", b"dw/")
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        sale(&restored, &request).await.status,
        PayeeStatus::ProofReceived
    );
}

#[tokio::test]
async fn test_divergent_restore_in_place_keeps_the_pause_and_the_messages_kept_over_it() {
    // The shop sees its record divergent after its backup, keeps the acceptance and the proof
    // over it, and a newer write clears the view. The backup restored in place knows none of
    // it: the record stays paused, a confirmation given before the restore included, and the
    // messages wait for the user's confirmation (Paykit spec 6, 7.2).
    for confirmed in [false, true] {
        let w = World::new();
        let base = store();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = shop_on(&w, Arc::clone(&base)).await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        let record = sale(&shop, &request).await.record;
        let backup = shop.backup().await.unwrap();
        set_divergent(&base, &shop, &record, true);
        wallet.receive(None).await.unwrap();
        wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap();
        shop.receive(None).await.unwrap();
        // The service deletes the entries the messages came in.
        shop.app_mut().flush_cursor().await.unwrap();
        set_divergent(&base, &shop, &record, false);
        if confirmed {
            confirm(&mut shop, &record).await.unwrap();
        }
        let kept = shop.app().protocol_scan("paykit", b"dw/").await.unwrap();
        assert_eq!(kept.len(), 2);
        drop(shop);
        let mut restored = Paykit::restore(
            w.env(&w.bob, base),
            PaykitConfig::default(),
            &backup,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        )
        .await
        .unwrap();
        assert_eq!(
            restored
                .app()
                .protocol_scan("paykit", b"dw/")
                .await
                .unwrap(),
            kept
        );
        for _ in 0..2 {
            restored.receive(None).await.unwrap();
        }
        assert!(shown_paused(&restored, &record).await);
        assert_eq!(
            sale(&restored, &request).await.status,
            PayeeStatus::Requested
        );
        confirm(&mut restored, &record).await.unwrap();
        restored.receive(None).await.unwrap();
        assert_eq!(
            sale(&restored, &request).await.status,
            PayeeStatus::ProofReceived
        );
    }
}

#[tokio::test]
async fn test_divergent_restore_in_place_keeps_the_mark_of_the_later_write() {
    // The backup and the installation it replaces each saw another write of the record
    // divergent. The restored app keeps the mark of the later one, whichever had it, and the
    // record is paused.
    for (in_backup, installed) in [(1, 2), (2, 1)] {
        let case = format!("in the backup: {in_backup}, installed: {installed}");
        let w = World::new();
        let base = store();
        let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
        let mut shop = w.shop().await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        let record = wallet.request(&request).await.unwrap().record;
        set_divergent(&base, &wallet, &record, true);
        let refused = wallet.pay_request(&request, PayOptions::default()).await;
        assert!(refused.outcome.is_err(), "{case}");
        marks_seen_at(&mut wallet, in_backup).await;
        let backup = wallet.backup().await.unwrap();
        marks_seen_at(&mut wallet, installed).await;
        drop(wallet);
        let restored = Paykit::restore(
            w.env(&w.alice, base),
            PaykitConfig::default(),
            &backup,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        )
        .await
        .unwrap();
        let marks = restored.app().protocol_scan("paykit", b"dv/").await;
        let marks = marks.unwrap();
        assert_eq!(marks.len(), 1, "{case}");
        let mark: serde_json::Value = serde_json::from_slice(&marks[0].1).unwrap();
        assert_eq!(mark["d"]["seen"]["generation"], 2, "{case}");
        assert!(mark["d"]["confirmed"].is_null(), "{case}");
        assert!(shown_paused(&restored, &record).await, "{case}");
    }
}

#[tokio::test]
async fn test_divergent_placed_write_stays_placed_through_a_restore_and_a_resend() {
    let w = World::new();
    let (_base, mut shop, mut wallet, request, record) = kept_at_the_shop(&w).await;
    confirm(&mut shop, &record).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(
        sale(&shop, &request).await.status,
        PayeeStatus::ProofReceived
    );
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let (_restored_store, mut restored) = restored_shop(&w, &backup).await;
    restored.receive(None).await.unwrap();
    sent_again(&mut restored, &mut wallet, w.alice_id(), &request).await;
    restored.receive(None).await.unwrap();
    assert!(restored
        .app()
        .protocol_scan("paykit", b"dw/")
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        sale(&restored, &request).await.status,
        PayeeStatus::ProofReceived
    );
}

#[tokio::test]
async fn test_divergent_given_up_write_stays_given_up_through_a_restore_and_a_resend() {
    let w = World::new();
    let (_base, mut shop, mut wallet, request, _record) = kept_at_the_shop(&w).await;
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    shop.receive(None).await.unwrap();
    assert_eq!(shop.notices().await.unwrap().len(), 2);
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let (_restored_store, mut restored) = restored_shop(&w, &backup).await;
    restored.receive(None).await.unwrap();
    sent_again(&mut restored, &mut wallet, w.alice_id(), &request).await;
    restored.receive(None).await.unwrap();
    // The messages stay processed: nothing is kept again, and no notice is raised twice.
    assert!(restored
        .app()
        .protocol_scan("paykit", b"dw/")
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        restored
            .notices()
            .await
            .unwrap()
            .iter()
            .filter(|notice| notice.kind == paykit_sdk::NoticeKind::MessageGivenUp)
            .count(),
        2
    );
    assert_eq!(
        sale(&restored, &request).await.status,
        PayeeStatus::Requested
    );
}

#[tokio::test]
async fn test_divergent_ended_mark_stays_ended_through_a_restore_and_a_listing() {
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let record = wallet.request(&request).await.unwrap().record;
    set_divergent(&base, &wallet, &record, true);
    confirm(&mut wallet, &record).await.unwrap();
    set_divergent(&base, &wallet, &record, false);
    wallet.receive(None).await.unwrap();
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"dv/")
        .await
        .unwrap()
        .is_empty());
    let backup = wallet.backup().await.unwrap();
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.reconcile().await.unwrap();
    restored.finish_restore().await.unwrap();
    restored.receive(None).await.unwrap();
    assert!(restored.divergent_records().await.unwrap().is_empty());
    assert!(restored
        .app()
        .protocol_scan("paykit", b"dv/")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn test_divergent_resume_records_a_payment_made_once_confirmed_over_a_divergent_view() {
    // The wallet stops right after the method's payment is journaled, before its acceptance
    // is released. The request record is then divergent: the resume holds the outcome, and
    // the acceptance with it, until the user confirms; then both go, the view still
    // divergent, so the payee gets the proof of the payment made.
    use pubky_dispatch_client::store::{Fault, FaultStore};
    for n in 1..96 {
        let w = World::new();
        let base = store();
        let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
        let app_id = wallet.app_id();
        let mut shop = w.shop().await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        let record = wallet.request(&request).await.unwrap().record;
        drop(wallet);
        let faulty: Arc<dyn StateStore> =
            Arc::new(FaultStore::new(Arc::clone(&base), Fault::StopAfter(n)));
        let mut crashing = w
            .load_on_clock(&w.alice, faulty, app_id, Arc::clone(&w.clock))
            .await;
        let _ = crashing
            .pay_request(&request, PayOptions::default())
            .await
            .outcome;
        drop(crashing);
        let mut wallet = w
            .load_on_clock(&w.alice, Arc::clone(&base), app_id, Arc::clone(&w.clock))
            .await;
        let stage = wallet.payments().await.unwrap().first().map(|p| p.stage);
        if stage != Some(paykit_sdk::Stage::RailPaid) {
            continue;
        }
        shop.receive(None).await.unwrap();
        if sale(&shop, &request).await.status != PayeeStatus::Requested {
            continue;
        }
        set_divergent(&base, &wallet, &record, true);
        let resumed = wallet.resume_payments().await.unwrap();
        assert!(
            matches!(resumed.as_slice(), [PayOutcome::RecordDivergent { .. }]),
            "{resumed:?}"
        );
        shop.receive(None).await.unwrap();
        assert_eq!(sale(&shop, &request).await.status, PayeeStatus::Requested);
        confirm(&mut wallet, &record).await.unwrap();
        let listed = wallet.divergent_records().await.unwrap();
        assert!(!listed[0].paused && listed[0].divergent, "{listed:?}");
        let resumed = wallet.resume_payments().await.unwrap();
        assert!(
            matches!(resumed.as_slice(), [PayOutcome::Paid { .. }]),
            "{resumed:?}"
        );
        shop.receive(None).await.unwrap();
        assert_eq!(
            sale(&shop, &request).await.status,
            PayeeStatus::ProofReceived
        );
        return;
    }
    panic!("no commit leaves the payment journaled before its acceptance");
}

#[tokio::test]
async fn test_divergent_mark_not_pointing_to_its_record_fails_no_receive() {
    // A mark whose recorded write is later than the record held isn't that record's: it
    // reads as paused and names nothing. The receives go on, a payment by hand is refused
    // as for any paused record, and the user's confirmation replaces the mark.
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let record = wallet.request(&request).await.unwrap().record;
    set_divergent(&base, &wallet, &record, true);
    assert!(wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .is_err());
    mark_past_its_record(&mut wallet).await;
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert!(wallet.request(&request).await.unwrap().divergent);
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused_records(&refused), vec![(record, true, true)]);
    confirm(&mut wallet, &record).await.unwrap();
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

#[tokio::test]
async fn test_divergent_mismatched_mark_lets_the_payers_cancel_go() {
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let record = wallet.request(&request).await.unwrap().record;
    set_divergent(&base, &wallet, &record, true);
    assert!(wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .is_err());
    mark_past_its_record(&mut wallet).await;
    // A stop goes over it, no mark written, and the payee gets it.
    wallet.cancel_request(&request, None).await.unwrap();
    wallet.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(sale(&shop, &request).await.status, PayeeStatus::Cancelled);
    assert!(wallet.divergent_records().await.unwrap()[0].paused);
}

#[tokio::test]
async fn test_divergent_mismatched_mark_takes_a_payees_cancellation() {
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let record = wallet.request(&request).await.unwrap().record;
    set_divergent(&base, &wallet, &record, true);
    assert!(wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .is_err());
    mark_past_its_record(&mut wallet).await;
    let sold = shop.payee_activity().await.unwrap()[0].record;
    shop.cancel_sent_request(&sold, None).await.unwrap();
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Cancelled
    );
}

#[tokio::test]
async fn test_divergent_mismatched_mark_lets_the_payees_cancel_go() {
    let w = World::new();
    let (_base, mut shop, mut wallet, request, record) = kept_at_the_shop(&w).await;
    mark_past_its_record(&mut shop).await;
    shop.cancel_sent_request(&record, None).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(sale(&shop, &request).await.status, PayeeStatus::Cancelled);
    wallet.receive(None).await.unwrap();
}

#[tokio::test]
async fn test_divergent_mismatched_mark_writes_a_payers_rejection_in_the_receive_step() {
    // The shop's record is seen divergent at a load, and its mark then names a later write
    // than the one held: the payer's rejection, a stop, is written over it at the step.
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet("wallet").await;
    let shop = shop_on(&w, Arc::clone(&base)).await;
    let app_id = shop.app_id();
    let mut shop = shop;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let record = sale(&shop, &request).await.record;
    set_divergent(&base, &shop, &record, true);
    drop(shop);
    let mut shop = w
        .load_on_clock(&w.bob, Arc::clone(&base), app_id, Arc::clone(&w.clock))
        .await;
    mark_past_its_record(&mut shop).await;
    wallet.receive(None).await.unwrap();
    wallet.reject_request(&request, None).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(sale(&shop, &request).await.status, PayeeStatus::Rejected);
}

#[tokio::test]
async fn test_divergent_mismatched_mark_beside_a_held_list_fails_no_receive() {
    // A list is held over a `payment_lists` record that doesn't read, and kept over it once
    // divergent; then the record's mark names a later write than the one held. Every receive
    // goes on, the list held.
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    let record = list_record(&w, &wallet, &shop);
    let target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PaymentLists.name(),
            Collection::PaymentLists.fixed_policy(),
        ),
        &natural_key::payment_list(&w.bob_id(), &shop.app_id()),
    );
    wallet
        .app_mut()
        .put_record(&target, b"{}", Vec::new())
        .await
        .unwrap();
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 3))
        .await;
    wallet.receive(None).await.unwrap();
    set_divergent(&base, &wallet, &record, true);
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 2))
        .await;
    wallet.receive(None).await.unwrap();
    mark_past_its_record(&mut wallet).await;
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.held_lists().await.unwrap()[0].version,
        list_version(1, 3)
    );
}

#[tokio::test]
async fn test_divergent_later_message_kept_is_reflected_once_written() {
    // A second acceptance over the divergent record is kept beside the first; once the user
    // confirms, the first goes into its role and the second is reflected, as at a first read.
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = shop_on(&w, Arc::clone(&base)).await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let record = sale(&shop, &request).await.record;
    set_divergent(&base, &shop, &record, true);
    wallet.receive(None).await.unwrap();
    let body = |label: Option<&str>| {
        serde_json::json!({ "label": label })
            .as_object()
            .cloned()
            .unwrap()
    };
    let first = w.inject(
        &w.alice,
        "wallet",
        &w.bob,
        &[shop.app_id()],
        "paykit.payment_request_acceptance",
        vec![request.request_hash],
        body(None),
    );
    w.clock.advance_ms(1_000);
    let second = w.inject(
        &w.alice,
        "wallet",
        &w.bob,
        &[shop.app_id()],
        "paykit.payment_request_acceptance",
        vec![request.request_hash],
        body(None),
    );
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.app()
            .protocol_scan("paykit", b"dw/")
            .await
            .unwrap()
            .len(),
        2
    );
    confirm(&mut shop, &record).await.unwrap();
    shop.receive(None).await.unwrap();
    assert!(shop
        .app()
        .protocol_scan("paykit", b"dw/")
        .await
        .unwrap()
        .is_empty());
    let held = shop.app().shared_record(&record).await.unwrap().unwrap();
    let value: serde_json::Value = serde_json::from_slice(held.content.value().unwrap()).unwrap();
    let ids: Vec<String> = value["msg_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap().to_owned())
        .collect();
    assert!(ids.contains(&first) && ids.contains(&second), "{value}");
    assert_eq!(sale(&shop, &request).await.status, PayeeStatus::Accepted);
}

#[tokio::test]
async fn test_divergent_kept_value_at_a_key_without_its_msg_id_holds_the_new_message() {
    // A value at a kept proof's key that names no `msg_id` doesn't read: the receive step
    // holds the proof, and once the value is removed and the user confirms, it is written.
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = shop_on(&w, Arc::clone(&base)).await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let record = sale(&shop, &request).await.record;
    set_divergent(&base, &shop, &record, true);
    let ns = pubky_dispatch_client::store::client_namespace(&shop.app_id());
    let kept = format!(
        "p/paykit/dw/{}/proof",
        pubky_dispatch_core::enc::b64(&record)
    );
    let mut batch = WriteBatch::new();
    batch
        .put(&ns, kept.clone().into_bytes(), b"not a kept write".to_vec())
        .unwrap();
    base.commit(batch).unwrap();
    wallet.receive(None).await.unwrap();
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(shop.receive(None).await.is_err());
    let mut batch = WriteBatch::new();
    batch.delete(&ns, kept.into_bytes()).unwrap();
    base.commit(batch).unwrap();
    confirm(&mut shop, &record).await.unwrap();
    shop.receive(None).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(
        sale(&shop, &request).await.status,
        PayeeStatus::ProofReceived
    );
}

#[tokio::test]
async fn test_divergent_outcome_waits_after_the_view_clears_until_confirmed() {
    // A payment made over a paused record: its outcome, acceptance and proof wait while the
    // record is paused, also once a newer write has cleared the view, and go once the user
    // confirms.
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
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
    let record = wallet.request(&request).await.unwrap().record;
    set_divergent(&base, &wallet, &record, true);
    w.rail.settle(&attempt_id, true);
    w.rail.set_declaration(
        RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true)
        .with_history(true),
    );
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::RecordDivergent { .. }]),
        "{resumed:?}"
    );
    set_divergent(&base, &wallet, &record, false);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::RecordDivergent { record: r, .. }] if *r == record),
        "{resumed:?}"
    );
    shop.receive(None).await.unwrap();
    assert_ne!(
        sale(&shop, &request).await.status,
        PayeeStatus::ProofReceived
    );
    confirm(&mut wallet, &record).await.unwrap();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Paid { .. }]),
        "{resumed:?}"
    );
    shop.receive(None).await.unwrap();
    assert_eq!(
        sale(&shop, &request).await.status,
        PayeeStatus::ProofReceived
    );
}

#[tokio::test]
async fn test_divergent_kept_list_written_before_a_payment_to_it() {
    // A newer list is kept over the divergent `payment_lists` record; the user confirms.
    // Until the next receive writes the kept list, no payment goes to the list: the
    // refusal shows its writes waiting. Then the payment goes.
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    let record = list_record(&w, &wallet, &shop);
    set_divergent(&base, &wallet, &record, true);
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 2))
        .await;
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"dw/")
            .await
            .unwrap()
            .len(),
        1
    );
    confirm(&mut wallet, &record).await.unwrap();
    let payment = || {
        UnrequestedPayment::new(w.bob_id(), btc("1"))
            .with_options(PayOptions::default().with_endpoint(endpoint("btc-lightning-bolt12")))
    };
    let refused = wallet
        .pay_without_request(payment())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused_records(&refused), vec![(record, false, true)]);
    let Some(Refusal::Divergent { records }) = refused.refusal() else {
        panic!("{refused:?}");
    };
    assert!(records[0].writes_waiting);
    assert!(w.rail.all_executions().is_empty());
    wallet.receive(None).await.unwrap();
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"dw/")
        .await
        .unwrap()
        .is_empty());
    let outcome = wallet.pay_without_request(payment()).await.outcome.unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

// A divergent record beside a receipt kept over a record that doesn't read, and beside an
// answer held while sends to its payee are held (Paykit spec 6; 8.1, "Blocked
// counterparties", "Replies before their record").

/// The app whose upload conflicts with the record's current write, in the flows below.
const OTHER_UPLOADER: [u8; 16] = [0x5b; 16];

/// Alice's wallet with bob's request paid and the payment left in flight, holding her payer
/// record of it as a value that doesn't read, which her phone wrote.
struct OverUnread {
    seen: Arc<crate::outcome_record::NoSeenMarks>,
    store: Arc<dyn StateStore>,
    wallet: Paykit,
    phone: Paykit,
    shop: Paykit,
    proof: paykit_lib::records::StoredMessage,
    request: RequestRef,
    attempt_id: paykit_lib::AttemptId,
    /// The payer record's key.
    record: [u8; 32],
    /// The record's value before the phone's write, one that reads.
    good: Vec<u8>,
}

/// [`OverUnread`]: the wallet keeps no mark of what it has seen in a record, so it holds the
/// value that doesn't read rather than refuse it as a regression. With `failed`, the method
/// reported the payment failed, `failed` is on its claim and in the record, and the money
/// went after all. The payer proof and the payee's receipt arrive later.
async fn over_unread(w: &World, failed: bool) -> OverUnread {
    let seen = Arc::new(crate::outcome_record::NoSeenMarks::default());
    let store = Arc::clone(&seen) as Arc<dyn StateStore>;
    let mut wallet = w.wallet_on("wallet", Arc::clone(&store)).await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let attempt_id = if failed {
        wallet.receive(None).await.unwrap();
        w.rail.next(Behaviour::Fail);
        let PayOutcome::Failed { attempt_id, .. } = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap()
        else {
            panic!("failed");
        };
        w.rail.complete_after_failure(&attempt_id);
        attempt_id
    } else {
        crate::stored::pending(w, &mut wallet, &request).await
    };
    phone.receive(None).await.unwrap();
    let target = crate::outcome_record::payer_record(&request);
    let record = phone.app().record_key(&target).unwrap();
    let good = phone
        .app()
        .shared_record(&record)
        .await
        .unwrap()
        .unwrap()
        .content
        .value()
        .unwrap()
        .to_vec();
    let proof = crate::receipts::requested_proof(w, &wallet, &shop, &request, attempt_id);
    seen.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    crate::outcome_record::phone_writes(&mut phone, &request, Some(crate::outcome_record::INVALID))
        .await;
    wallet.receive(None).await.unwrap();
    let held = wallet.app().shared_record(&record).await.unwrap().unwrap();
    assert_eq!(held.content.value(), Some(crate::outcome_record::INVALID));
    OverUnread {
        seen,
        store,
        wallet,
        phone,
        shop,
        proof,
        request,
        attempt_id,
        record,
        good,
    }
}

impl OverUnread {
    fn deliver_receipt(&self, w: &World) {
        let receipt = crate::receipts::signed_receipt(w, &self.shop, &self.request, &self.proof);
        w.deliver(
            &w.bob,
            "shop",
            &w.alice,
            &[self.wallet.app_id()],
            receipt.plaintext(),
        );
    }

    /// A receipt of the request for each of `attempts`, delivered a millisecond apart: its
    /// `msg_id` and when it was accepted.
    fn deliver_receipts(
        &self,
        w: &World,
        attempts: impl IntoIterator<Item = paykit_lib::AttemptId>,
    ) -> Vec<(String, u64)> {
        let mut sent = Vec::new();
        for attempt in attempts {
            w.clock.advance_ms(1);
            let proof = crate::receipts::requested_proof(
                w,
                &self.wallet,
                &self.shop,
                &self.request,
                attempt,
            );
            let receipt = crate::receipts::signed_receipt(w, &self.shop, &self.request, &proof);
            let wallet = [self.wallet.app_id()];
            w.deliver(&w.bob, "shop", &w.alice, &wallet, receipt.plaintext());
            sent.push((receipt.message().msg_id.clone(), w.clock.now_ms()));
        }
        sent
    }

    /// The phone writes the payer record again with the value that reads, and another app's
    /// upload conflicts with it.
    async fn phone_writes_back_divergent(&mut self, w: &World) {
        self.phone_writes_back().await;
        w.alice
            .dispatch()
            .make_divergent(OTHER_UPLOADER, self.record, [1; 32])
            .unwrap();
    }

    /// The phone writes the payer record again with the value that reads.
    async fn phone_writes_back(&mut self) {
        self.phone.receive(None).await.unwrap();
        crate::outcome_record::phone_writes(&mut self.phone, &self.request, Some(&self.good)).await;
    }

    /// The readable payer record now also holds the proof Bob's receipt names.
    async fn phone_writes_back_with_proof(&mut self) {
        self.phone.receive(None).await.unwrap();
        let value =
            crate::receipts::record_with_proof(&self.good, &self.wallet, self.proof.clone());
        crate::outcome_record::phone_writes(&mut self.phone, &self.request, Some(&value)).await;
    }

    /// The attempt's outcome on its claim, read from the dispatch.
    async fn outcome(&mut self) -> pubky_dispatch_core::claims::Outcome {
        let obligation = self
            .wallet
            .payments()
            .await
            .unwrap()
            .into_iter()
            .find(|payment| payment.attempt_id == self.attempt_id)
            .unwrap()
            .obligation;
        let read = self
            .wallet
            .app_mut()
            .read_claim(&obligation)
            .await
            .unwrap()
            .unwrap();
        read.view
            .attempt(&self.attempt_id.to_bytes())
            .unwrap()
            .outcome
    }

    /// Whether the wallet's latest view of the payer record shows it divergent.
    async fn divergent(&self) -> bool {
        self.wallet
            .app()
            .shared_record(&self.record)
            .await
            .unwrap()
            .unwrap()
            .divergent
    }

    /// The wallet's messages kept at `prefix`.
    async fn kept(&self, prefix: &str) -> usize {
        crate::stored::kept(&self.wallet, prefix).await.len()
    }
}

#[tokio::test]
async fn test_divergent_receipt_over_a_record_that_doesnt_read_kept_until_confirmed() {
    // Bob's receipt reaches alice's wallet while it holds her payer record paused as
    // divergent and can't read it. The pause comes first: the receipt is kept over the
    // divergent record, not as a reply before its record, and neither it nor the claim's
    // `done` goes once a newer write that reads clears the view: only once the user confirms.
    use pubky_dispatch_core::claims::Outcome;
    let w = World::new();
    let mut s = over_unread(&w, false).await;
    set_divergent(&s.store, &s.wallet, &s.record, true);
    s.deliver_receipt(&w);
    s.wallet.receive(None).await.unwrap();
    s.wallet.receive(None).await.unwrap();
    assert_eq!(s.kept("dw/").await, 1);
    assert_eq!(s.kept("pr/").await, 0);
    assert_eq!(s.outcome().await, Outcome::Open);
    // The record reads again and the newer write clears the view; the user hasn't confirmed.
    s.phone_writes_back_with_proof().await;
    s.wallet.receive(None).await.unwrap();
    s.wallet.receive(None).await.unwrap();
    assert!(!s.divergent().await);
    assert_eq!(s.kept("dw/").await, 1);
    assert_eq!(s.outcome().await, Outcome::Open);
    confirm(&mut s.wallet, &s.record).await.unwrap();
    s.wallet.receive(None).await.unwrap();
    assert_eq!(s.kept("dw/").await, 0);
    assert_eq!(s.kept("pr/").await, 0);
    assert_eq!(s.outcome().await, Outcome::Done);
    assert!(s.wallet.notices().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_divergent_receipt_over_a_record_that_doesnt_read_confirmed_waits_until_it_reads() {
    // The user confirms the record while it still doesn't read: the receipt kept over it stays
    // kept, the record shown with writes waiting, and a later receipt is kept beside it, not
    // as a reply before its record. Once the record reads both are written, in the order the
    // inbox accepted them, and the attempt is settled once; the pause then ends.
    use pubky_dispatch_core::claims::Outcome;
    let w = World::new();
    let mut s = over_unread(&w, false).await;
    set_divergent(&s.store, &s.wallet, &s.record, true);
    s.deliver_receipt(&w);
    s.wallet.receive(None).await.unwrap();
    assert_eq!(s.kept("dw/").await, 1);
    confirm(&mut s.wallet, &s.record).await.unwrap();
    s.wallet.receive(None).await.unwrap();
    assert_eq!(s.kept("dw/").await, 1);
    let shown = s.wallet.divergent_records().await.unwrap();
    assert!(
        shown
            .iter()
            .any(|r| r.record == s.record && !r.paused && r.writes_waiting),
        "{shown:?}"
    );
    assert_eq!(s.outcome().await, Outcome::Open);
    w.clock.advance_ms(1);
    s.deliver_receipt(&w);
    s.wallet.receive(None).await.unwrap();
    assert_eq!(s.kept("dw/").await, 2);
    assert_eq!(s.kept("pr/").await, 0);
    assert_eq!(s.outcome().await, Outcome::Open);
    s.phone_writes_back_with_proof().await;
    s.wallet.receive(None).await.unwrap();
    s.wallet.receive(None).await.unwrap();
    assert_eq!(s.kept("dw/").await, 0);
    assert_eq!(s.kept("pr/").await, 0);
    assert_eq!(s.outcome().await, Outcome::Done);
    assert!(s.wallet.notices().await.unwrap().is_empty());
    assert!(s
        .wallet
        .divergent_records()
        .await
        .unwrap()
        .iter()
        .all(|r| r.record != s.record));
}

#[tokio::test]
async fn test_divergent_receipt_kept_before_its_record_read_moves_over_it_once_it_reads_paused() {
    // A payment the method reported failed completed after all. Bob's receipt reaches alice's
    // wallet while it can't read her payer record, which isn't divergent: it is kept as a
    // reply before its record. The record then reads, divergent: the receipt counts as a
    // message kept over it and moves there. Neither a newer write that clears the view nor
    // the user's confirmation writes it: until the next receive does, a payment by hand is
    // refused as while kept messages wait, and once it is written the attempt is done.
    use pubky_dispatch_core::claims::Outcome;
    let w = World::new();
    let mut s = over_unread(&w, true).await;
    s.deliver_receipt(&w);
    s.wallet.receive(None).await.unwrap();
    assert_eq!(s.kept("pr/").await, 1);
    assert_eq!(s.kept("dw/").await, 0);
    assert_eq!(s.outcome().await, Outcome::Failed);
    s.phone_writes_back().await;
    w.alice
        .dispatch()
        .make_divergent(OTHER_UPLOADER, s.record, [1; 32])
        .unwrap();
    s.wallet.receive(None).await.unwrap();
    assert!(s.divergent().await);
    assert_eq!(s.kept("pr/").await, 0);
    assert_eq!(s.kept("dw/").await, 1);
    assert_eq!(s.outcome().await, Outcome::Failed);
    // A newer write clears the view; the user hasn't confirmed.
    s.phone_writes_back().await;
    s.wallet.receive(None).await.unwrap();
    s.wallet.receive(None).await.unwrap();
    assert!(!s.divergent().await);
    assert_eq!(s.kept("dw/").await, 1);
    assert_eq!(s.outcome().await, Outcome::Failed);
    confirm(&mut s.wallet, &s.record).await.unwrap();
    let executions = w.rail.all_executions().len();
    let refused = s
        .wallet
        .pay_request(&s.request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let Some(Refusal::Divergent { records }) = refused.refusal() else {
        panic!("{refused:?}");
    };
    assert!(
        records
            .iter()
            .any(|r| r.record == s.record && !r.paused && r.writes_waiting),
        "{records:?}"
    );
    assert_eq!(w.rail.all_executions().len(), executions);
    s.phone_writes_back_with_proof().await;
    s.wallet.receive(None).await.unwrap();
    assert_eq!(s.kept("dw/").await, 0);
    assert_eq!(s.kept("pr/").await, 0);
    assert_eq!(s.outcome().await, Outcome::Done);
    assert!(s.wallet.notices().await.unwrap().is_empty());
}

/// 19 receipts of one request reach alice's wallet over her payer record, the second for the
/// attempt her wallet made, the third for its attempt at another request, and every other for
/// an attempt it knows nothing of: taken over the record once it is paused, or, when `moved`,
/// kept before the record read, which now reads divergent, to be moved over it at the next
/// receive. Returns the receipts' `msg_id`s and acceptance times.
async fn nineteen_receipts(w: &World, moved: bool) -> (OverUnread, Vec<(String, u64)>) {
    let mut s = over_unread(w, true).await;
    let other = request_from(&mut s.shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    s.wallet.receive(None).await.unwrap();
    let paid = s.wallet.pay_request(&other, PayOptions::default()).await;
    let elsewhere = paid.outcome.unwrap().attempt_id();
    if !moved {
        set_divergent(&s.store, &s.wallet, &s.record, true);
    }
    let attempts = (0..19).map(|n| match n {
        1 => s.attempt_id,
        2 => elsewhere,
        _ => paykit_lib::AttemptId::from_bytes([100 + n; 16]),
    });
    let sent = s.deliver_receipts(w, attempts);
    s.wallet.receive(None).await.unwrap();
    if moved {
        assert_eq!(s.kept("pr/").await, 19);
        s.phone_writes_back_divergent(w).await;
    }
    (s, sent)
}

/// [`nineteen_receipts`] reach alice's wallet, and the bound on kept messages drops one.
async fn receipts_past_the_bound(moved: bool) {
    let w = World::new();
    let (mut s, sent) = nineteen_receipts(&w, moved).await;
    if moved {
        s.wallet.receive(None).await.unwrap();
        assert_eq!(s.kept("pr/").await, 0);
    }
    // The bound drops the earliest after the first of those naming no attempt at this request
    // that anything here shows, and never the first receipt of the wallet's own attempt at it.
    let kept = crate::stored::kept(&s.wallet, "dw/").await;
    let dropped: Vec<usize> = (0..sent.len())
        .filter(|n| !kept.iter().any(|key| key.ends_with(sent[*n].0.as_bytes())))
        .collect();
    assert_eq!(dropped, [2], "moved: {moved}");
    // Bob is asked, once, for what he sent from the one dropped on.
    s.wallet.receive(None).await.unwrap();
    assert_eq!(
        crate::common::asked(&s.wallet, &w.bob_id()).await,
        [(Some(sent[2].1), None)],
        "moved: {moved}"
    );
}

#[tokio::test]
async fn test_divergent_receipts_past_the_bound_keep_an_attempts_first_and_ask_for_the_dropped() {
    // The first receipt of an attempt settles it where the payer doesn't know its fate, so no
    // bound drops it, and a receipt the bound does drop is asked for again (Paykit spec 8.1,
    // "Stored entries"; 9, "Messages dropped for a bound").
    for moved in [false, true] {
        receipts_past_the_bound(moved).await;
    }
}

#[tokio::test]
async fn test_divergent_receipt_waits_to_move_while_a_drops_notice_has_no_room() {
    // Moving the last of 19 receipts over the record drops another, and the drop owes the host
    // a notice there is no room for. The receipt waits where it is, and the bound holds; once
    // the host acknowledged a notice, it moves (Paykit spec 8.1, "Stored entries"; 9).
    let w = World::new();
    let (mut s, _) = nineteen_receipts(&w, true).await;
    let before = w.clock.now_ms() - 1_000;
    let marks = paykit_sdk::MAX_DROPPED_MARKS;
    crate::common::seed_marks(&mut s.wallet, "pd/", marks, before).await;
    let peer = w.carol_id();
    let notices = (1..=64).map(|n| crate::replies::loss_notice(&peer, n, n));
    crate::replies::keep_loss_fixture(&mut s.wallet, notices.collect()).await;
    for _ in 0..2 {
        s.wallet.receive(None).await.unwrap();
        assert_eq!((s.kept("pr/").await, s.kept("dw/").await), (1, 18));
    }
    let notices = s.wallet.notices().await.unwrap();
    let told = notices.iter().find(|n| n.counterparty == Some(peer));
    s.wallet
        .acknowledge_notice(&told.unwrap().id)
        .await
        .unwrap();
    s.wallet.receive(None).await.unwrap();
    assert_eq!((s.kept("pr/").await, s.kept("dw/").await), (0, 18));
}

#[tokio::test]
async fn test_divergent_receipts_moved_past_the_bound_read_what_became_of_the_asks_once() {
    let w = World::new();
    let mut s = over_unread(&w, true).await;
    let attempts = (0..19).map(|n| paykit_lib::AttemptId::from_bytes([100 + n; 16]));
    let sent = s.deliver_receipts(&w, attempts);
    // Every mark is held, each from after the receipts and with an ask that can't be
    // delivered, so a drop's own mark goes at once and each drop needs room anew.
    let marks = paykit_sdk::MAX_DROPPED_MARKS;
    let first = w.clock.now_ms() + 1;
    crate::common::seed_marks(&mut s.wallet, "pd/", marks, first).await;
    w.clock.advance_ms(1000);
    s.wallet.receive(None).await.unwrap();
    assert_eq!((s.kept("pr/").await, s.kept("ra/").await), (19, marks));

    // Two receipts past the bound move over the record in one receive.
    s.phone_writes_back_divergent(&w).await;
    s.wallet.receive(None).await.unwrap();
    let over = crate::stored::kept(&s.wallet, "dw/").await;
    assert_eq!((over.len(), s.kept("pr/").await), (17, 0));
    let senders = crate::common::mark_senders(&s.wallet, "pd/").await;
    assert!(senders.len() == marks && !senders.contains(&w.bob_id()));
    // The second drop reads none of the deliveries again.
    let moved = [&sent[17].0, &sent[18].0].map(|msg_id| {
        let key = over.iter().find(|key| key.ends_with(msg_id.as_bytes()));
        String::from_utf8(key.unwrap().clone()).unwrap()
    });
    let read = s.seen.inner.read_between([&moved[0], &moved[1]]);
    assert!(!read.iter().any(|key| key.starts_with(b"out/")));
}

/// A receipt of a payment without a request names a record whose counterparty can't be read
/// while its value can't. Over such a record paused as divergent it is kept over the
/// divergent record only under the spam rule a reply before its record takes: from bob,
/// blocked, it is only counted, and nothing is kept. From carol, a `stranger` the spam rule
/// admits, it is kept; once the record reads again, naming bob, it goes at that receive,
/// never written.
async fn receipt_without_request_over_unread_paused(stranger: bool) {
    receipt_without_request_over_unread_paused_held(stranger, false).await;
}

#[tokio::test]
async fn test_divergent_receipt_from_another_identity_kept_while_a_batch_of_its_write_is_kept() {
    // As below, but the client still keeps a batch of the receipt's later write once the
    // record reads, naming bob: it may still land, so the receipt stays kept over the record
    // until the client drops the batch, then goes (Paykit spec 8.1, Stored entries, Kept
    // batch).
    receipt_without_request_over_unread_paused_held(true, true).await;
}

/// [`receipt_without_request_over_unread_paused`]; with `batch_held`, the client keeps a batch of
/// the stranger's receipt's later write once the record reads.
async fn receipt_without_request_over_unread_paused_held(stranger: bool, batch_held: bool) {
    let w = World::new();
    let seen = Arc::new(crate::outcome_record::NoSeenMarks::default());
    let base = Arc::clone(&seen) as Arc<dyn StateStore>;
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            Arc::clone(&base),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let _carol = w
        .join(
            &w.carol,
            "shop",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_without_request(
            UnrequestedPayment::new(w.bob_id(), btc("0.0015")).with_options(
                PayOptions::default().with_endpoint(endpoint("btc-lightning-bolt12")),
            ),
        )
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    let collection = Collection::PayerActivity;
    let target = RecordTarget::new(
        DispatchCollection::new(collection.name(), collection.policy(None)),
        &natural_key::payer_payment_record(&w.alice_id(), &attempt_id),
    );
    phone.receive(None).await.unwrap();
    let record = phone.app().record_key(&target).unwrap();
    let good = phone
        .app()
        .shared_record(&record)
        .await
        .unwrap()
        .unwrap()
        .content
        .value()
        .unwrap()
        .to_vec();
    seen.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let op = phone
        .app_mut()
        .record_op(&target, Some(crate::outcome_record::INVALID), Vec::new())
        .await
        .unwrap();
    phone
        .app_mut()
        .submit_batch(pubky_dispatch_client::app::OpBatch::for_protocol("paykit").entry(op))
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    let held = wallet.app().shared_record(&record).await.unwrap().unwrap();
    assert_eq!(held.content.value(), Some(crate::outcome_record::INVALID));
    set_divergent(&base, &wallet, &record, true);
    let body = paykit_lib::bodies::PaymentReceipt {
        attempt_id,
        billing_period: None,
        metadata: None,
        payment_reference: None,
    }
    .to_body(1)
    .unwrap();
    let from = if stranger { &w.carol } else { &w.bob };
    w.inject(
        from,
        "shop",
        &w.alice,
        &[wallet.app_id()],
        "paykit.payment_receipt",
        vec![[7; 32]],
        body,
    );
    if !stranger {
        wallet.block(&w.bob_id()).await.unwrap();
        wallet.receive(None).await.unwrap();
        assert!(crate::stored::kept(&wallet, "dw/").await.is_empty());
        assert!(crate::stored::kept(&wallet, "pr/").await.is_empty());
        assert_eq!(wallet.spam_count(&w.bob_id()).await.unwrap(), 1);
        return;
    }
    wallet.receive(None).await.unwrap();
    assert_eq!(crate::stored::kept(&wallet, "dw/").await.len(), 1);
    phone.receive(None).await.unwrap();
    let op = phone
        .app_mut()
        .record_op(&target, Some(&good), Vec::new())
        .await
        .unwrap();
    phone
        .app_mut()
        .submit_batch(pubky_dispatch_client::app::OpBatch::for_protocol("paykit").entry(op))
        .await
        .unwrap();
    if batch_held {
        let kept = crate::stored::kept(&wallet, "dw/").await;
        crate::common::hold_kept_write(&w.alice, &mut wallet, &kept[0]).await;
        wallet.receive(None).await.unwrap();
        assert_eq!(crate::stored::kept(&wallet, "dw/").await, kept);
        crate::common::resend_kept_batch(
            &w,
            &w.alice,
            pubky_dispatch_core::http::ErrorCode::PermissionMissing,
        );
        wallet.receive(None).await.unwrap();
    }
    wallet.receive(None).await.unwrap();
    assert!(crate::stored::kept(&wallet, "dw/").await.is_empty());
    let listed = wallet.divergent_records().await.unwrap();
    assert!(
        listed.iter().any(|r| r.record == record && r.paused),
        "{listed:?}"
    );
}

#[tokio::test]
async fn test_divergent_receipt_without_a_request_from_a_blocked_sender_only_counted() {
    receipt_without_request_over_unread_paused(false).await;
}

#[tokio::test]
async fn test_divergent_receipt_from_another_identity_kept_while_unread_goes_once_it_reads() {
    receipt_without_request_over_unread_paused(true).await;
}

#[tokio::test]
async fn test_divergent_kept_messages_of_two_senders_with_one_msg_id_both_kept() {
    // A `msg_id` is each sender's own. Over alice's payer record of a payment without a
    // request, paused as divergent while it doesn't read, carol's receipt comes first, then
    // bob's, the record's counterparty, under the same `msg_id`: both are kept. Once the
    // record reads naming bob, carol's goes; once the user confirms, bob's is written and the
    // attempt is done.
    use pubky_dispatch_core::claims::Outcome;
    let w = World::new();
    let seen = Arc::new(crate::outcome_record::NoSeenMarks::default());
    let base = Arc::clone(&seen) as Arc<dyn StateStore>;
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            Arc::clone(&base),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let _carol = w
        .join(
            &w.carol,
            "shop",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_without_request(
            UnrequestedPayment::new(w.bob_id(), btc("0.0015")).with_options(
                PayOptions::default().with_endpoint(endpoint("btc-lightning-bolt12")),
            ),
        )
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    let collection = Collection::PayerActivity;
    let target = RecordTarget::new(
        DispatchCollection::new(collection.name(), collection.policy(None)),
        &natural_key::payer_payment_record(&w.alice_id(), &attempt_id),
    );
    phone.receive(None).await.unwrap();
    let record = phone.app().record_key(&target).unwrap();
    let good = phone
        .app()
        .shared_record(&record)
        .await
        .unwrap()
        .unwrap()
        .content
        .value()
        .unwrap()
        .to_vec();
    seen.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let phone_writes = async |phone: &mut Paykit, value: &[u8]| {
        phone.receive(None).await.unwrap();
        let op = phone
            .app_mut()
            .record_op(&target, Some(value), Vec::new())
            .await
            .unwrap();
        phone
            .app_mut()
            .submit_batch(pubky_dispatch_client::app::OpBatch::for_protocol("paykit").entry(op))
            .await
            .unwrap();
    };
    phone_writes(&mut phone, crate::outcome_record::INVALID).await;
    wallet.receive(None).await.unwrap();
    set_divergent(&base, &wallet, &record, true);
    let body = paykit_lib::bodies::PaymentReceipt {
        attempt_id,
        billing_period: None,
        metadata: None,
        payment_reference: None,
    }
    .to_body(1)
    .unwrap();
    let msg_id = "123e4567-e89b-42d3-a456-426614174000";
    for from in [&w.carol, &w.bob] {
        let keys = from.identity().app_keys("shop");
        let mut message = pubky_dispatch_core::message::Message::new(
            "paykit.payment_receipt",
            pubky_dispatch_core::message::Sender::of_app(from.identity().public(), &keys),
            w.alice.identity().public(),
            w.clock.now_ms(),
            vec![[7; 32]],
            body.clone(),
        )
        .unwrap();
        message.msg_id = msg_id.into();
        let plaintext = message.sign(&keys).unwrap();
        w.deliver(from, "shop", &w.alice, &[wallet.app_id()], &plaintext);
        wallet.receive(None).await.unwrap();
    }
    let kept = crate::stored::kept(&wallet, "dw/").await;
    assert_eq!(kept.len(), 2, "{kept:?}");
    phone_writes(&mut phone, &good).await;
    wallet.receive(None).await.unwrap();
    let kept = crate::stored::kept(&wallet, "dw/").await;
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert!(String::from_utf8_lossy(&kept[0]).ends_with(&format!(
        "/{}/{msg_id}",
        pubky_dispatch_core::enc::b64(&w.bob_id())
    )));
    confirm(&mut wallet, &record).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert!(crate::stored::kept(&wallet, "dw/").await.is_empty());
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let read = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        read.view.attempt(&attempt_id.to_bytes()).unwrap().outcome,
        Outcome::Done
    );
}

#[tokio::test]
async fn test_divergent_held_rejection_recorded_over_a_paused_record_and_sent_once_unblocked() {
    // Alice rejects bob's request while her wallet holds its record paused as divergent and
    // bob is blocked. The rejection is a stop: it is recorded at once over the paused record,
    // its message held, nothing reaching bob. Once bob is unblocked it goes from the record,
    // once, and the record stays paused until the user confirms.
    let w = World::new();
    let base = store();
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            Arc::clone(&base),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let record = wallet.request(&request).await.unwrap().record;
    set_divergent(&base, &wallet, &record, true);
    wallet.block(&w.bob_id()).await.unwrap();
    let entries = w.bob.dispatch().entries_from(&w.alice_id());
    wallet.reject_request(&request, None).await.unwrap();
    wallet.flush().await.unwrap();
    let view = wallet.request(&request).await.unwrap();
    assert_eq!(view.status, RequestStatus::Rejected);
    assert!(view.divergent);
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"ha/")
            .await
            .unwrap()
            .len(),
        1
    );
    wallet.receive(None).await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), entries);
    let paused = |listed: &[paykit_sdk::DivergentRecord]| {
        listed.iter().any(|r| r.record == record && r.paused)
    };
    assert!(paused(&wallet.divergent_records().await.unwrap()));
    wallet.unblock(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    wallet.flush().await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), entries + 1);
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"ha/")
        .await
        .unwrap()
        .is_empty());
    assert!(wallet.notices().await.unwrap().is_empty());
    assert!(paused(&wallet.divergent_records().await.unwrap()));
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        PayeeStatus::Rejected
    );
}

/// A payer's acceptance of bob's `request`, under no label.
fn acceptance_body() -> serde_json::Map<String, serde_json::Value> {
    serde_json::json!({ "label": null })
        .as_object()
        .cloned()
        .unwrap()
}

#[tokio::test]
async fn test_divergent_acceptance_from_another_identity_never_kept_over_a_paused_record() {
    // Carol, who isn't the counterparty of bob's request to alice, sends the shop an
    // acceptance naming it while the shop's record of it, which reads, is paused as
    // divergent. The record names its counterparty: carol's message is never kept over it,
    // holds none of its gates and leaves the pause as it is. Alice's own acceptance is still
    // kept over it.
    let w = World::new();
    let base = store();
    let _wallet = w.wallet("wallet").await;
    let mut shop = shop_on(&w, Arc::clone(&base)).await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let record = sale(&shop, &request).await.record;
    set_divergent(&base, &shop, &record, true);
    w.inject(
        &w.carol,
        "wallet",
        &w.bob,
        &[shop.app_id()],
        "paykit.payment_request_acceptance",
        vec![request.request_hash],
        acceptance_body(),
    );
    shop.receive(None).await.unwrap();
    assert!(shop
        .app()
        .protocol_scan("paykit", b"dw/")
        .await
        .unwrap()
        .is_empty());
    let listed = shop.divergent_records().await.unwrap();
    assert!(
        listed
            .iter()
            .any(|r| r.record == record && r.paused && !r.writes_waiting),
        "{listed:?}"
    );
    assert_eq!(sale(&shop, &request).await.status, PayeeStatus::Requested);
    w.inject(
        &w.alice,
        "wallet",
        &w.bob,
        &[shop.app_id()],
        "paykit.payment_request_acceptance",
        vec![request.request_hash],
        acceptance_body(),
    );
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.app()
            .protocol_scan("paykit", b"dw/")
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn test_divergent_receipt_from_another_identity_never_kept_over_a_paused_record() {
    // Carol, who isn't the payee of alice's payment without a request, sends alice a
    // receipt naming its attempt while alice's record of the payment, which reads, is paused
    // as divergent. The record names its counterparty: the receipt does nothing, is never
    // kept over the record, holds none of its gates and leaves the pause as it is.
    use pubky_dispatch_core::claims::Outcome;
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    let _carol = w
        .join(
            &w.carol,
            "shop",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_without_request(
            UnrequestedPayment::new(w.bob_id(), btc("0.0015")).with_options(
                PayOptions::default().with_endpoint(endpoint("btc-lightning-bolt12")),
            ),
        )
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    let collection = Collection::PayerActivity;
    let target = RecordTarget::new(
        DispatchCollection::new(collection.name(), collection.policy(None)),
        &natural_key::payer_payment_record(&w.alice_id(), &attempt_id),
    );
    let record = wallet.app().record_key(&target).unwrap();
    set_divergent(&base, &wallet, &record, true);
    let body = paykit_lib::bodies::PaymentReceipt {
        attempt_id,
        billing_period: None,
        metadata: None,
        payment_reference: None,
    }
    .to_body(1)
    .unwrap();
    w.inject(
        &w.carol,
        "shop",
        &w.alice,
        &[wallet.app_id()],
        "paykit.payment_receipt",
        vec![[7; 32]],
        body,
    );
    wallet.receive(None).await.unwrap();
    assert!(crate::stored::kept(&wallet, "dw/").await.is_empty());
    assert!(crate::stored::kept(&wallet, "pr/").await.is_empty());
    let listed = wallet.divergent_records().await.unwrap();
    assert!(
        listed
            .iter()
            .any(|r| r.record == record && r.paused && !r.writes_waiting),
        "{listed:?}"
    );
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let read = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        read.view.attempt(&attempt_id.to_bytes()).unwrap().outcome,
        Outcome::Open
    );
}

/// The shop holds bob's request record as a value that doesn't read, paused as divergent, and
/// carol, who isn't the request's counterparty, sends it an acceptance naming the request. The shop
/// can't tell the record's counterparty, so the acceptance is kept as a reply before its record,
/// under the spam rule, never over the divergent record: with `paykit_contacts` and carol blocked,
/// it is only counted and nothing is kept. Without `paykit_contacts`, which gates nothing, it is
/// kept there; once the record reads again, naming alice, carol's reply is never written, holds
/// none of the record's gates, and leaves the pause as it was.
async fn acceptance_over_unread_paused(blocked: bool) {
    let w = World::new();
    let seen = Arc::new(crate::outcome_record::NoSeenMarks::default());
    let base = Arc::clone(&seen) as Arc<dyn StateStore>;
    let _wallet = w.wallet("wallet").await;
    let scopes = if blocked {
        AppScopes::new()
            .request()
            .manage_contacts()
            .build()
            .unwrap()
    } else {
        AppScopes::new().request().build().unwrap()
    };
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            scopes,
            PaykitConfig::default(),
            Arc::clone(&base),
        )
        .await;
    let mut seller_wallet = w
        .join(
            &w.bob,
            "seller-wallet",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let record = sale(&shop, &request).await.record;
    seller_wallet.receive(None).await.unwrap();
    let collection = Collection::PayeeActivity;
    let target = RecordTarget::new(
        DispatchCollection::new(collection.name(), collection.policy(None)),
        &natural_key::request_record(&w.bob_id(), &request.request_hash),
    );
    assert_eq!(seller_wallet.app().record_key(&target).unwrap(), record);
    let good = seller_wallet
        .app()
        .shared_record(&record)
        .await
        .unwrap()
        .unwrap()
        .content
        .value()
        .unwrap()
        .to_vec();
    seen.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let seller_wallet_writes = async |seller_wallet: &mut Paykit, value: &[u8]| {
        seller_wallet.receive(None).await.unwrap();
        let op = seller_wallet
            .app_mut()
            .record_op(&target, Some(value), Vec::new())
            .await
            .unwrap();
        seller_wallet
            .app_mut()
            .submit_batch(pubky_dispatch_client::app::OpBatch::for_protocol("paykit").entry(op))
            .await
            .unwrap();
    };
    seller_wallet_writes(&mut seller_wallet, crate::outcome_record::INVALID).await;
    shop.receive(None).await.unwrap();
    let held = shop.app().shared_record(&record).await.unwrap().unwrap();
    assert_eq!(held.content.value(), Some(crate::outcome_record::INVALID));
    set_divergent(&base, &shop, &record, true);
    w.inject(
        &w.carol,
        "wallet",
        &w.bob,
        &[shop.app_id()],
        "paykit.payment_request_acceptance",
        vec![request.request_hash],
        acceptance_body(),
    );
    if blocked {
        shop.block(&w.carol_id()).await.unwrap();
        shop.receive(None).await.unwrap();
        assert!(shop
            .app()
            .protocol_scan("paykit", b"dw/")
            .await
            .unwrap()
            .is_empty());
        assert!(shop
            .app()
            .protocol_scan("paykit", b"pr/")
            .await
            .unwrap()
            .is_empty());
        assert_eq!(shop.spam_count(&w.carol_id()).await.unwrap(), 1);
        return;
    }
    shop.receive(None).await.unwrap();
    assert!(shop
        .app()
        .protocol_scan("paykit", b"dw/")
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        shop.app()
            .protocol_scan("paykit", b"pr/")
            .await
            .unwrap()
            .len(),
        1
    );
    seller_wallet_writes(&mut seller_wallet, &good).await;
    shop.receive(None).await.unwrap();
    assert!(shop
        .app()
        .protocol_scan("paykit", b"dw/")
        .await
        .unwrap()
        .is_empty());
    let listed = shop.divergent_records().await.unwrap();
    assert!(
        listed
            .iter()
            .any(|r| r.record == record && r.paused && !r.writes_waiting),
        "{listed:?}"
    );
    assert_eq!(sale(&shop, &request).await.status, PayeeStatus::Requested);
}

#[tokio::test]
async fn test_divergent_acceptance_over_a_paused_record_that_doesnt_read_only_counted_when_blocked()
{
    acceptance_over_unread_paused(true).await;
}

#[tokio::test]
async fn test_divergent_acceptance_from_another_identity_kept_while_unread_never_written() {
    acceptance_over_unread_paused(false).await;
}

/// Alice rejects bob's request while bob is blocked: recorded, its message held. A newer write
/// of the request record that lacks the rejection then comes, with a `divergent` view or
/// not. Nothing is decided on a view paused as divergent: the held answer stays, nothing is
/// sent and nothing told, also after bob is unblocked. Once the user has confirmed the
/// record, or at once for a record never seen divergent, the write lacking the rejection
/// gives the answer up with the host told, never silently, and the user can reject again.
async fn held_answer_lacking_in_its_record(divergent: bool) {
    let w = World::new();
    let seen = Arc::new(crate::outcome_record::NoSeenMarks::default());
    let base = Arc::clone(&seen) as Arc<dyn StateStore>;
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            Arc::clone(&base),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    let record = wallet.request(&request).await.unwrap().record;
    let good = phone
        .app()
        .shared_record(&record)
        .await
        .unwrap()
        .unwrap()
        .content
        .value()
        .unwrap()
        .to_vec();
    wallet.block(&w.bob_id()).await.unwrap();
    let entries = w.bob.dispatch().entries_from(&w.alice_id());
    let rejection = wallet.reject_request(&request, None).await.unwrap();
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"ha/")
            .await
            .unwrap()
            .len(),
        1
    );
    seen.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    phone.receive(None).await.unwrap();
    crate::outcome_record::phone_writes(&mut phone, &request, Some(&good)).await;
    if divergent {
        w.alice
            .dispatch()
            .make_divergent(OTHER_UPLOADER, record, [1; 32])
            .unwrap();
    }
    wallet.receive(None).await.unwrap();
    let view = wallet.request(&request).await.unwrap();
    assert_eq!(view.divergent, divergent, "{view:?}");
    assert_ne!(view.status, RequestStatus::Rejected, "{view:?}");
    let sent = |w: &World| w.bob.dispatch().entries_from(&w.alice_id()) - entries;
    if divergent {
        let held = wallet
            .app()
            .protocol_scan("paykit", b"ha/")
            .await
            .unwrap()
            .len();
        let notices = wallet.notices().await.unwrap().len();
        wallet.unblock(&w.bob_id()).await.unwrap();
        wallet.receive(None).await.unwrap();
        wallet.flush().await.unwrap();
        assert_eq!(
            (held, notices, sent(&w)),
            (1, 0, 0),
            "(held answers kept, notices, sent to bob) while the record is paused"
        );
        assert_eq!(
            wallet
                .app()
                .protocol_scan("paykit", b"ha/")
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(wallet.notices().await.unwrap().is_empty());
        confirm(&mut wallet, &record).await.unwrap();
        wallet.receive(None).await.unwrap();
    } else {
        wallet.unblock(&w.bob_id()).await.unwrap();
        wallet.receive(None).await.unwrap();
        wallet.flush().await.unwrap();
    }
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"ha/")
        .await
        .unwrap()
        .is_empty());
    let notices = wallet.notices().await.unwrap();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].kind, NoticeKind::MessageGivenUp);
    assert_eq!(notices[0].counterparty, Some(w.bob_id()));
    assert_eq!(notices[0].msg_id.as_deref(), Some(rejection.as_str()));
    assert_eq!(sent(&w), 0);
    // The user rejects the request again: it goes.
    wallet.reject_request(&request, None).await.unwrap();
    wallet.flush().await.unwrap();
    assert_eq!(sent(&w), 1);
}

#[tokio::test]
async fn test_divergent_held_answer_kept_while_its_paused_record_lacks_it() {
    held_answer_lacking_in_its_record(true).await;
}

#[tokio::test]
async fn test_divergent_held_answer_lacking_in_a_record_never_paused_given_up_with_a_notice() {
    held_answer_lacking_in_its_record(false).await;
}

/// The client's durable divergence report: `AppEvent::RecordDivergent { id, key }` is a duty
/// event, delivered until acknowledged, kept through a restart and a cleared flag, and raised
/// again under a new ID after a restore; `ScriptedDispatch::make_divergent` makes a record
/// divergent at the Dispatch, as a conflicting upload does.
mod durable_event {
    use super::*;

    /// The app whose upload conflicts with the record's current write.
    const UPLOADER: [u8; 16] = [0x5a; 16];

    #[tokio::test]
    async fn test_divergent_event_pauses_through_a_restart_and_a_cleared_flag() {
        // The client reads the record divergent and keeps the duty event; Paykit stops before
        // taking it. The flag then clears, as a newer write the client takes does, and the
        // app starts again: the load sees no flag, and the duty event alone pauses the record.
        let w = World::new();
        let base = store();
        let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
        let app_id = wallet.app_id();
        let mut shop = w.shop().await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        let record = wallet.request(&request).await.unwrap().record;
        w.alice
            .dispatch()
            .make_divergent(UPLOADER, record, [1; 32])
            .unwrap();
        wallet.app_mut().receive_and_look_up(None).await.unwrap();
        assert!(
            wallet
                .app()
                .shared_record(&record)
                .await
                .unwrap()
                .unwrap()
                .divergent
        );
        set_divergent(&base, &wallet, &record, false);
        drop(wallet);
        let mut wallet = w
            .load_on_clock(&w.alice, Arc::clone(&base), app_id, Arc::clone(&w.clock))
            .await;
        assert!(wallet
            .app()
            .protocol_scan("paykit", b"dv/")
            .await
            .unwrap()
            .is_empty());
        let summary = wallet.receive(None).await.unwrap();
        assert!(
            summary.divergent.iter().any(|r| r.record == record),
            "{summary:?}"
        );
        let refused = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap_err();
        let named = refused_records(&refused);
        assert!(
            named.len() == 1 && named[0].0 == record && named[0].1,
            "{named:?}"
        );
    }

    #[tokio::test]
    async fn test_divergent_event_pauses_a_record_cleared_after_the_read() {
        // The receive that reads the record divergent takes the event; the flag clears right
        // after. No view the app takes later shows it divergent: the event's mark alone keeps
        // the pause, until the user confirms.
        let w = World::new();
        let base = store();
        let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
        let mut shop = w.shop().await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        let record = wallet.request(&request).await.unwrap().record;
        w.alice
            .dispatch()
            .make_divergent(UPLOADER, record, [1; 32])
            .unwrap();
        let summary = wallet.receive(None).await.unwrap();
        assert!(
            summary.divergent.iter().any(|r| r.record == record),
            "{summary:?}"
        );
        set_divergent(&base, &wallet, &record, false);
        let refused = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap_err();
        assert_eq!(refused_records(&refused), vec![(record, true, false)]);
        confirm(&mut wallet, &record).await.unwrap();
        let outcome = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap();
        assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    }

    /// After the user confirmed `record`, held by `app` on `base`, its record turns divergent
    /// again at `signer`'s dispatch: the client reads it so and keeps its report untaken. Then
    /// `other`, another own app, writes the record at `target` again, a newer write that
    /// clears the view, before `app` takes the report, at its next receive.
    async fn divergent_again_cleared(
        base: &Arc<dyn StateStore>,
        app: &mut Paykit,
        other: &mut Paykit,
        signer: &pubky_dispatch_client::testing::TestSigner,
        target: &RecordTarget,
        record: &[u8; 32],
    ) {
        // The client's flag goes as a write clears it, so the next divergent view is a change.
        set_divergent(base, app, record, false);
        signer
            .dispatch()
            .make_divergent(UPLOADER, *record, [2; 32])
            .unwrap();
        app.app_mut().receive_and_look_up(None).await.unwrap();
        assert!(
            app.app()
                .shared_record(record)
                .await
                .unwrap()
                .unwrap()
                .divergent
        );
        other.receive(None).await.unwrap();
        let value = other
            .app()
            .shared_record(record)
            .await
            .unwrap()
            .unwrap()
            .content
            .value()
            .unwrap()
            .to_vec();
        let op = other
            .app_mut()
            .record_op(target, Some(&value), Vec::new())
            .await
            .unwrap();
        other
            .app_mut()
            .submit_batch(pubky_dispatch_client::app::OpBatch::for_protocol("paykit").entry(op))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_divergent_event_after_a_confirmation_pauses_again_over_a_cleared_view() {
        // The user confirmed the record's first divergence. A second divergence's report is
        // taken only after a newer write has cleared the view: the earlier confirmation
        // confirms nothing for it, the record is paused again, and a payment by hand waits
        // for the user's new confirmation.
        let w = World::new();
        let base = store();
        let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
        let mut phone = w.wallet("phone").await;
        let mut shop = w.shop().await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        let record = wallet.request(&request).await.unwrap().record;
        w.alice
            .dispatch()
            .make_divergent(UPLOADER, record, [1; 32])
            .unwrap();
        wallet.receive(None).await.unwrap();
        confirm(&mut wallet, &record).await.unwrap();
        let target = crate::outcome_record::payer_record(&request);
        divergent_again_cleared(&base, &mut wallet, &mut phone, &w.alice, &target, &record).await;
        wallet.receive(None).await.unwrap();
        assert!(
            !wallet
                .app()
                .shared_record(&record)
                .await
                .unwrap()
                .unwrap()
                .divergent
        );
        let listed = wallet.divergent_records().await.unwrap();
        assert!(
            listed.iter().any(|r| r.record == record && r.paused),
            "{listed:?}"
        );
        let refused = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap_err();
        assert_eq!(refused_records(&refused), vec![(record, true, false)]);
        confirm(&mut wallet, &record).await.unwrap();
        let outcome = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap();
        assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    }

    #[tokio::test]
    async fn test_divergent_event_after_a_confirmation_pauses_again_over_the_same_write() {
        // The user confirmed the record's divergent write. A new divergence report comes
        // while the view still shows that same write divergent: a report always asks again,
        // the record is paused, and a payment by hand waits for the user's new confirmation.
        let w = World::new();
        let base = store();
        let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
        let mut shop = w.shop().await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        let record = wallet.request(&request).await.unwrap().record;
        w.alice
            .dispatch()
            .make_divergent(UPLOADER, record, [1; 32])
            .unwrap();
        wallet.receive(None).await.unwrap();
        confirm(&mut wallet, &record).await.unwrap();
        let version = wallet
            .app()
            .shared_record(&record)
            .await
            .unwrap()
            .unwrap()
            .version;
        // The client's flag goes, so the next divergent view of the same write is a change.
        set_divergent(&base, &wallet, &record, false);
        w.alice
            .dispatch()
            .make_divergent(UPLOADER, record, [2; 32])
            .unwrap();
        wallet.receive(None).await.unwrap();
        let held = wallet.app().shared_record(&record).await.unwrap().unwrap();
        assert!(held.divergent);
        assert_eq!(held.version, version);
        let refused = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap_err();
        assert_eq!(refused_records(&refused), vec![(record, true, true)]);
        confirm(&mut wallet, &record).await.unwrap();
        let outcome = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap();
        assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    }

    #[tokio::test]
    async fn test_divergent_event_after_a_confirmation_withholds_the_repeat_again() {
        // As above, with a payment in flight: its repeat is withheld again until the user's
        // new confirmation.
        let w = World::new();
        let base = store();
        let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
        let mut phone = w.wallet("phone").await;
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
        w.rail.set_declaration(idempotent_without_history());
        let record = wallet.request(&request).await.unwrap().record;
        w.alice
            .dispatch()
            .make_divergent(UPLOADER, record, [1; 32])
            .unwrap();
        wallet.receive(None).await.unwrap();
        confirm(&mut wallet, &record).await.unwrap();
        let target = crate::outcome_record::payer_record(&request);
        divergent_again_cleared(&base, &mut wallet, &mut phone, &w.alice, &target, &record).await;
        wallet.receive(None).await.unwrap();
        assert!(
            !wallet
                .app()
                .shared_record(&record)
                .await
                .unwrap()
                .unwrap()
                .divergent
        );
        let resumed = wallet.resume_payments().await.unwrap();
        assert!(
            matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
            "{resumed:?}"
        );
        assert_eq!(w.rail.pay_calls(&attempt_id), 1);
        confirm(&mut wallet, &record).await.unwrap();
        wallet.resume_payments().await.unwrap();
        assert_eq!(w.rail.pay_calls(&attempt_id), 2);
    }

    #[tokio::test]
    async fn test_divergent_event_after_a_credit_confirmation_needs_a_new_one() {
        // The shop's user confirmed its record shown for a credit. A second divergence's
        // report comes after a newer write cleared the view: the credit waits for a new
        // confirmation shown for a credit, then goes.
        let w = World::new();
        let base = store();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = shop_on(&w, Arc::clone(&base)).await;
        let mut seller_wallet = w
            .join(
                &w.bob,
                "seller-wallet",
                AppScopes::new().request().build().unwrap(),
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
        let paid = sale(&shop, &request).await.record;
        w.bob
            .dispatch()
            .make_divergent(UPLOADER, paid, [1; 32])
            .unwrap();
        shop.receive(None).await.unwrap();
        let refused = shop.confirm_payment(&paid).await.unwrap_err();
        assert!(shown_for_a_credit(&refused));
        confirm_refused(&mut shop, &refused).await;
        let collection = Collection::PayeeActivity;
        let target = RecordTarget::new(
            DispatchCollection::new(collection.name(), collection.policy(None)),
            &natural_key::request_record(&w.bob_id(), &request.request_hash),
        );
        divergent_again_cleared(&base, &mut shop, &mut seller_wallet, &w.bob, &target, &paid).await;
        shop.receive(None).await.unwrap();
        assert!(
            !shop
                .app()
                .shared_record(&paid)
                .await
                .unwrap()
                .unwrap()
                .divergent
        );
        let refused = shop.confirm_payment(&paid).await.unwrap_err();
        assert_eq!(refused_records(&refused), vec![(paid, true, false)]);
        assert!(shown_for_a_credit(&refused));
        confirm_refused(&mut shop, &refused).await;
        assert!(shop.confirm_payment(&paid).await.unwrap().is_some());
    }

    /// A store whose next commit that counts a duty event taken (`p/dt/`) fails once armed:
    /// the app stops between a report's mark and the commit that counts it taken, so the
    /// client delivers the report again.
    #[derive(Default)]
    struct FailsTaken {
        inner: pubky_dispatch_client::store::MemoryStore,
        armed: std::sync::atomic::AtomicBool,
    }

    impl StateStore for FailsTaken {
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
        ) -> Result<
            Vec<pubky_dispatch_client::store::KeyValue>,
            pubky_dispatch_client::error::StoreError,
        > {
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
        ) -> Result<
            pubky_dispatch_client::store::CommitOutcome,
            pubky_dispatch_client::error::StoreError,
        > {
            self.commit_with(batch, |batch| self.inner.commit_if(ns, owner, batch))
        }
    }
    impl FailsTaken {
        fn commit_with(
            &self,
            batch: pubky_dispatch_client::store::WriteBatch,
            apply: impl FnOnce(
                pubky_dispatch_client::store::WriteBatch,
            ) -> Result<
                pubky_dispatch_client::store::CommitOutcome,
                pubky_dispatch_client::error::StoreError,
            >,
        ) -> Result<
            pubky_dispatch_client::store::CommitOutcome,
            pubky_dispatch_client::error::StoreError,
        > {
            let taken = batch.writes().iter().any(|write| {
                matches!(write, pubky_dispatch_client::store::Write::Put { key, .. } if key.starts_with(b"p/paykit/dt/"))
            });
            if taken && self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
                return Err(pubky_dispatch_client::error::StoreError::Unavailable);
            }
            apply(batch)
        }
    }

    #[tokio::test]
    async fn test_divergent_event_taken_again_after_a_restart_pauses_nothing_confirmed_since() {
        // The app keeps a report's mark and stops before the commit that counts the report
        // taken. It starts again, its user confirms the record, and a newer write clears the
        // view. The client delivers the same report again, by its ID: the mark has taken it,
        // and the confirmation, given after it, stands; the payment goes.
        let w = World::new();
        let failing = Arc::new(FailsTaken::default());
        let base = Arc::clone(&failing) as Arc<dyn StateStore>;
        let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
        let app_id = wallet.app_id();
        let mut shop = w.shop().await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        let record = wallet.request(&request).await.unwrap().record;
        w.alice
            .dispatch()
            .make_divergent(UPLOADER, record, [1; 32])
            .unwrap();
        failing
            .armed
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(wallet.receive(None).await.is_err());
        drop(wallet);
        let mut wallet = w
            .load_on_clock(&w.alice, Arc::clone(&base), app_id, Arc::clone(&w.clock))
            .await;
        confirm(&mut wallet, &record).await.unwrap();
        set_divergent(&base, &wallet, &record, false);
        wallet.receive(None).await.unwrap();
        assert!(wallet
            .divergent_records()
            .await
            .unwrap()
            .iter()
            .all(|r| r.record != record));
        let outcome = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap();
        assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    }

    #[tokio::test]
    async fn test_divergent_repeat_withheld_when_its_fresh_read_shows_the_record_divergent() {
        // The wallet's own copy shows the request record clear; the Dispatch holds it
        // divergent. The repeat's fresh read of the record is the first view that shows it:
        // the repeat is withheld on that view.
        let w = World::new();
        let base = store();
        let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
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
        w.rail.set_declaration(idempotent_without_history());
        let record = wallet.request(&request).await.unwrap().record;
        w.alice
            .dispatch()
            .make_divergent(UPLOADER, record, [1; 32])
            .unwrap();
        assert!(
            !wallet
                .app()
                .shared_record(&record)
                .await
                .unwrap()
                .unwrap()
                .divergent
        );
        let resumed = wallet.resume_payments().await.unwrap();
        assert!(
            matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
            "{resumed:?}"
        );
        assert_eq!(w.rail.pay_calls(&attempt_id), 1);
        assert!(wallet.divergent_records().await.unwrap()[0].paused);
    }
}

/// The `msg_id` of the message the shop's record at `record` holds in its role `role`.
async fn in_role(shop: &Paykit, record: &[u8; 32], role: &str) -> Option<String> {
    let held = shop.app().shared_record(record).await.unwrap().unwrap();
    let value = held.content.value().unwrap();
    let read =
        paykit_lib::records::ActivityRecord::read(value, &shop.identity(), ActivitySide::Payee)
            .unwrap();
    let stored = match role {
        "response" => read.response,
        "proof" => read.proof,
        _ => panic!("a role"),
    };
    stored.map(|stored| stored.message().msg_id.clone())
}

#[tokio::test]
async fn test_divergent_acceptance_after_a_confirmation_written_after_the_kept_one() {
    // An acceptance is kept over the divergent record; the user confirms; a second one comes
    // in the next read, whose step runs before the kept messages are written. It waits behind
    // the kept one, which goes into its role first, in the order the inbox accepted them
    // (Paykit spec 8.1, "Stored entries").
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = shop_on(&w, Arc::clone(&base)).await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let record = sale(&shop, &request).await.record;
    set_divergent(&base, &shop, &record, true);
    wallet.receive(None).await.unwrap();
    let body = || {
        serde_json::json!({ "label": null })
            .as_object()
            .cloned()
            .unwrap()
    };
    let shop_app = shop.app_id();
    let acceptance = |w: &World| {
        w.inject(
            &w.alice,
            "wallet",
            &w.bob,
            &[shop_app],
            "paykit.payment_request_acceptance",
            vec![request.request_hash],
            body(),
        )
    };
    let first = acceptance(&w);
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.app()
            .protocol_scan("paykit", b"dw/")
            .await
            .unwrap()
            .len(),
        1
    );
    confirm(&mut shop, &record).await.unwrap();
    w.clock.advance_ms(1_000);
    let second = acceptance(&w);
    shop.receive(None).await.unwrap();
    assert_eq!(in_role(&shop, &record, "response").await, Some(first));
    let held = shop.app().shared_record(&record).await.unwrap().unwrap();
    let value: serde_json::Value = serde_json::from_slice(held.content.value().unwrap()).unwrap();
    assert!(value["msg_ids"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!(second)));
    assert!(shop
        .app()
        .protocol_scan("paykit", b"dw/")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn test_divergent_proof_after_a_confirmation_leaves_the_kept_one_credited() {
    // The acceptance and the proof of a payment are kept over the divergent record; the user
    // confirms; a second proof comes in the next read. The kept proof takes the role, and is
    // the one credited.
    let w = World::new();
    let (_base, mut shop, wallet, request, record) = kept_at_the_shop(&w).await;
    let sent = wallet
        .app()
        .sent_to(&w.bob_id(), 0, u64::MAX)
        .await
        .unwrap()
        .into_iter()
        .find(|sent| sent.kind == "paykit.payment_proof")
        .unwrap();
    let message = pubky_dispatch_core::message::Message::parse(
        sent.plaintext.json(),
        paykit_lib::kinds::OPAQUE_MEMBERS,
    )
    .unwrap();
    confirm(&mut shop, &record).await.unwrap();
    w.clock.advance_ms(1_000);
    let again = w.inject(
        &w.alice,
        "wallet",
        &w.bob,
        &[shop.app_id()],
        "paykit.payment_proof",
        vec![request.request_hash],
        message.body.clone(),
    );
    assert_ne!(again, message.msg_id);
    shop.receive(None).await.unwrap();
    assert_eq!(
        in_role(&shop, &record, "proof").await,
        Some(message.msg_id.clone())
    );
    assert_eq!(
        sale(&shop, &request).await.status,
        PayeeStatus::ProofReceived
    );
}

#[tokio::test]
async fn test_divergent_second_payment_kept_is_told_once_it_is_written() {
    // The proof of a payment is kept over the divergent record, and so is one of a second
    // payment. Once the user confirms, both are written: the record keeps the first, and the
    // shop's host is told of the second (Paykit spec 6, "One message per role").
    let w = World::new();
    let (_base, mut shop, wallet, request, record) = kept_at_the_shop(&w).await;
    let sent = wallet
        .app()
        .sent_to(&w.bob_id(), 0, u64::MAX)
        .await
        .unwrap()
        .into_iter()
        .find(|sent| sent.kind == "paykit.payment_proof")
        .unwrap();
    let message = pubky_dispatch_core::message::Message::parse(
        sent.plaintext.json(),
        paykit_lib::kinds::OPAQUE_MEMBERS,
    )
    .unwrap();
    let mut body = message.body.clone();
    let attempt = paykit_lib::AttemptId::from_bytes([9; 16]).to_text();
    body.insert("attempt_id".into(), attempt.into());
    body.insert("proof".into(), serde_json::json!({ "tx": "another" }));
    w.clock.advance_ms(1_000);
    w.inject(
        &w.alice,
        "wallet",
        &w.bob,
        &[shop.app_id()],
        "paykit.payment_proof",
        vec![request.request_hash],
        body,
    );
    shop.receive(None).await.unwrap();
    assert!(!told_paid_twice(&shop, &record).await);
    confirm(&mut shop, &record).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(
        in_role(&shop, &record, "proof").await,
        Some(message.msg_id.clone())
    );
    assert!(told_paid_twice(&shop, &record).await);
}

/// Whether `shop`'s host is told that the occurrence of `record` was paid twice.
async fn told_paid_twice(shop: &Paykit, record: &[u8; 32]) -> bool {
    let subject = paykit_sdk::SettlementSubject::DuplicateProof { record: *record };
    let notices = shop.notices().await.unwrap();
    notices.iter().any(|n| n.settlement == Some(subject))
}

#[tokio::test]
async fn test_divergent_later_write_waits_behind_a_kept_one_not_written_yet() {
    // The kept acceptance can't be written at the receive after the confirmation: its write
    // meets the quota. A later acceptance in that read waits behind it, kept, and the kept
    // one goes first once the Dispatch takes it.
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = shop_on(&w, Arc::clone(&base)).await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let record = sale(&shop, &request).await.record;
    set_divergent(&base, &shop, &record, true);
    wallet.receive(None).await.unwrap();
    let body = || {
        serde_json::json!({ "label": null })
            .as_object()
            .cloned()
            .unwrap()
    };
    let shop_app = shop.app_id();
    let acceptance = |w: &World| {
        w.inject(
            &w.alice,
            "wallet",
            &w.bob,
            &[shop_app],
            "paykit.payment_request_acceptance",
            vec![request.request_hash],
            body(),
        )
    };
    let first = acceptance(&w);
    shop.receive(None).await.unwrap();
    confirm(&mut shop, &record).await.unwrap();
    w.clock.advance_ms(1_000);
    let second = acceptance(&w);
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::QuotaExceeded,
            current: serde_json::Value::Null,
        });
    shop.receive(None).await.unwrap();
    assert_eq!(in_role(&shop, &record, "response").await, None);
    assert_eq!(
        shop.app()
            .protocol_scan("paykit", b"dw/")
            .await
            .unwrap()
            .len(),
        2
    );
    shop.receive(None).await.unwrap();
    assert_eq!(in_role(&shop, &record, "response").await, Some(first));
    let held = shop.app().shared_record(&record).await.unwrap().unwrap();
    let value: serde_json::Value = serde_json::from_slice(held.content.value().unwrap()).unwrap();
    assert!(value["msg_ids"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!(second)));
}

#[tokio::test]
async fn test_divergent_credit_flag_set_by_the_host_credits_nothing() {
    // The host takes a record never shown for a credit and sets its flag itself before the
    // confirmation: the app keeps no showing of it, so the credit stays refused. The refusal
    // then shows it so, and a confirmation of that lets the credit go.
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = shop_on(&w, Arc::clone(&base)).await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    shop.receive(None).await.unwrap();
    let paid = sale(&shop, &request).await.record;
    set_divergent(&base, &shop, &paid, true);
    let mut shown = shop
        .divergent_records()
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.record == paid)
        .unwrap();
    assert!(!shown.may_hold_credit);
    shown.may_hold_credit = true;
    shop.confirm_divergent(&shown, UserConfirmed::new())
        .await
        .unwrap();
    let refused = shop.confirm_payment(&paid).await.unwrap_err();
    assert_eq!(refused_records(&refused), vec![(paid, false, true)]);
    assert!(shown_for_a_credit(&refused));
    confirm_refused(&mut shop, &refused).await;
    assert!(shop.confirm_payment(&paid).await.unwrap().is_some());
}

#[tokio::test]
async fn test_divergent_mark_with_a_credit_confirmation_no_writer_leaves_credits_nothing() {
    // The shop's user confirmed the paid record plainly, never shown for a credit. Its stored
    // mark is then made to hold a credit's confirmation with no showing, one of another
    // write than its showing, or one newer than the plain confirmation: the mark reads as a
    // corrupt store and the credit is refused, never let go. Put back, the mark still holds
    // the credit for a confirmation shown for one.
    for case in [
        "missing_showing",
        "mismatched_showing",
        "newer_than_confirmed",
    ] {
        let w = World::new();
        let base = store();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = shop_on(&w, Arc::clone(&base)).await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap();
        shop.receive(None).await.unwrap();
        let paid = sale(&shop, &request).await.record;
        set_divergent(&base, &shop, &paid, true);
        confirm(&mut shop, &paid).await.unwrap();
        let stored = shop.app().protocol_scan("paykit", b"dv/").await.unwrap();
        assert_eq!(stored.len(), 1, "{case}");
        let (key, value) = stored[0].clone();
        let mut mark: serde_json::Value = serde_json::from_slice(&value).unwrap();
        let confirmed = mark["d"]["confirmed"].clone();
        let mut newer = confirmed.clone();
        newer["version"] = serde_json::json!(confirmed["version"].as_u64().unwrap() + 1);
        let (shown, credit) = match case {
            "missing_showing" => (serde_json::Value::Null, confirmed),
            "mismatched_showing" => (newer, confirmed),
            _ => (newer.clone(), newer),
        };
        mark["d"]["credit_shown"] = shown;
        mark["d"]["credit_confirmed"] = credit;
        let put = |value: Vec<u8>| pubky_dispatch_client::app::LocalWrite::Put {
            key: key.clone(),
            value,
        };
        shop.app_mut()
            .protocol_commit("paykit", &[put(serde_json::to_vec(&mark).unwrap())])
            .await
            .unwrap();
        let refused = shop.confirm_payment(&paid).await.unwrap_err();
        assert!(
            matches!(
                refused,
                paykit_sdk::PaykitError::Client(pubky_dispatch_client::app::AppError::Store(
                    pubky_dispatch_client::error::StoreError::Corrupt
                ))
            ),
            "{case}: {refused:?}"
        );
        assert!(shop.divergent_records().await.is_err(), "{case}");
        shop.app_mut()
            .protocol_commit("paykit", &[put(value)])
            .await
            .unwrap();
        let refused = shop.confirm_payment(&paid).await.unwrap_err();
        assert_eq!(
            refused_records(&refused),
            vec![(paid, false, true)],
            "{case}"
        );
        assert!(shown_for_a_credit(&refused), "{case}");
    }
}

/// The publishing apps `wallet` asked bob for a list of, one per list request it sent.
async fn list_asks(w: &World, wallet: &Paykit) -> Vec<Option<[u8; 16]>> {
    let sent = wallet
        .app()
        .sent_to(&w.bob_id(), 0, u64::MAX)
        .await
        .unwrap();
    sent.iter()
        .filter(|sent| sent.kind == "paykit.private_payment_list_request")
        .map(|sent| {
            let message = pubky_dispatch_core::message::Message::parse(
                sent.plaintext.json(),
                paykit_lib::kinds::OPAQUE_MEMBERS,
            )
            .unwrap();
            match paykit_lib::Body::parse(&message).unwrap() {
                paykit_lib::Body::PrivatePaymentListRequest(asked) => asked.app_id,
                other => panic!("a list request: {other:?}"),
            }
        })
        .collect()
}

#[tokio::test]
async fn test_divergent_paused_list_asks_the_app_whose_list_expired() {
    // Bob's shop's list is paused as divergent; his other wallet's list has merely expired. The
    // payment waits for the user's confirmation of the shop's list, the seller wallet is asked for its
    // current list, and the shop isn't (Paykit spec 8.4).
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    let mut seller_wallet = w
        .join_with(
            &w.bob,
            "seller-wallet",
            AppScopes::new().request().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    seller_wallet.app_mut().invite(&w.alice_id()).await.unwrap();
    let mut endpoints = std::collections::BTreeMap::new();
    endpoints.insert(
        endpoint("btc-lightning-bolt12"),
        paykit_lib::bodies::ListEndpoint {
            payload: paykit_lib::PaymentEndpointPayload::new("lno1wallet").unwrap(),
            single_use: false,
        },
    );
    let body = paykit_lib::bodies::PrivatePaymentList {
        version: list_version(1, 1),
        payment_endpoints: endpoints,
        expires_at: w.clock.now_ms() + HOUR_MS,
    }
    .to_body()
    .unwrap();
    w.inject(
        &w.bob,
        "seller-wallet",
        &w.alice,
        &[wallet.app_id()],
        "paykit.private_payment_list",
        Vec::new(),
        body,
    );
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(2 * HOUR_MS);
    let record = list_record(&w, &wallet, &shop);
    set_divergent(&base, &wallet, &record, true);
    let payment = UnrequestedPayment::new(w.bob_id(), btc("1"))
        .with_options(PayOptions::default().with_endpoint(endpoint("btc-lightning-bolt12")));
    let refused = wallet
        .pay_without_request(payment)
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused_records(&refused), vec![(record, true, true)]);
    assert!(w.rail.all_executions().is_empty());
    assert_eq!(
        list_asks(&w, &wallet).await,
        vec![Some(seller_wallet.app_id())]
    );
}

/// Bob's wallet, joined, sends alice's `wallet` a Private Payment List of version 1 offering
/// `btc-lightning-bolt12`, used until `expires_at`.
async fn seller_wallet_list(w: &World, wallet: &Paykit, expires_at: u64) -> Paykit {
    let mut seller_wallet = w
        .join(
            &w.bob,
            "seller-wallet",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    seller_wallet.app_mut().invite(&w.alice_id()).await.unwrap();
    let mut endpoints = std::collections::BTreeMap::new();
    endpoints.insert(
        endpoint("btc-lightning-bolt12"),
        paykit_lib::bodies::ListEndpoint {
            payload: paykit_lib::PaymentEndpointPayload::new("lno1wallet").unwrap(),
            single_use: false,
        },
    );
    w.offered_to_alice(
        &mut seller_wallet,
        list_version(1, 1),
        &endpoints,
        expires_at,
    )
    .await;
    let body = paykit_lib::bodies::PrivatePaymentList {
        version: list_version(1, 1),
        payment_endpoints: endpoints,
        expires_at,
    }
    .to_body()
    .unwrap();
    w.inject(
        &w.bob,
        "seller-wallet",
        &w.alice,
        &[wallet.app_id()],
        "paykit.private_payment_list",
        Vec::new(),
        body,
    );
    seller_wallet
}

/// Bob's signer removes `app` from his `identity.json`, and the payer's copy of it is let
/// grow older than 10 minutes, so the next payment reads the new one.
fn remove_from_bob(w: &World, app: [u8; 16]) {
    let now = w.clock.now_ms();
    w.bob
        .next_doc(|body| {
            body.apps.retain(|a| a.app_id != app);
            body.removed.push(pubky_dispatch_core::records::RemovedApp {
                app_id: app,
                distrust_from: now,
            });
        })
        .unwrap();
    w.clock.advance_ms(11 * 60_000);
}

#[tokio::test]
async fn test_divergent_list_of_a_removed_app_waits_for_a_current_list() {
    // Bob's shop's list is paused as divergent, and Bob's signer then removes the shop,
    // leaving his seller wallet, which has sent no list. The shop's list can't be paid, whatever its
    // upload holds, so it pauses nothing: the payment takes the path of no usable list,
    // asking bob's current apps for a list and waiting for it, and asks no confirmation of
    // the shop's record (Paykit spec 8.4, 7.2).
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    let mut seller_wallet = w
        .join(
            &w.bob,
            "seller-wallet",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    seller_wallet.app_mut().invite(&w.alice_id()).await.unwrap();
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    let record = list_record(&w, &wallet, &shop);
    set_divergent(&base, &wallet, &record, true);
    remove_from_bob(&w, shop.app_id());
    let payment = UnrequestedPayment::new(w.bob_id(), btc("1"))
        .with_options(PayOptions::default().with_endpoint(endpoint("btc-lightning-bolt12")));
    let refused = wallet
        .pay_without_request(payment)
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::WaitingForList { .. })),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    assert_eq!(list_asks(&w, &wallet).await, vec![None]);
    // The record's mark stays, shown to the host until its user confirms it (Paykit spec 6).
    assert!(wallet
        .divergent_records()
        .await
        .unwrap()
        .iter()
        .any(|shown| shown.record == record && shown.paused));
}

#[tokio::test]
async fn test_divergent_list_of_a_removed_app_leaves_an_expired_current_list_asked_for() {
    // Bob's shop's list is paused as divergent and the shop removed; his other wallet's list has
    // merely expired. The seller wallet is asked for its current list and the payment waits for it,
    // asking no confirmation of the shop's record (Paykit spec 8.4).
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    let seller_wallet = seller_wallet_list(&w, &wallet, w.clock.now_ms() + HOUR_MS).await;
    wallet.receive(None).await.unwrap();
    let record = list_record(&w, &wallet, &shop);
    set_divergent(&base, &wallet, &record, true);
    w.clock.advance_ms(2 * HOUR_MS);
    remove_from_bob(&w, shop.app_id());
    let payment = UnrequestedPayment::new(w.bob_id(), btc("1"))
        .with_options(PayOptions::default().with_endpoint(endpoint("btc-lightning-bolt12")));
    let refused = wallet
        .pay_without_request(payment)
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::WaitingForList { .. })),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    assert_eq!(
        list_asks(&w, &wallet).await,
        vec![Some(seller_wallet.app_id())]
    );
}

#[tokio::test]
async fn test_divergent_list_of_a_removed_app_leaves_a_current_list_paid() {
    // Bob's shop's list is paused as divergent and the shop removed; his other wallet's list is in
    // use. The seller wallet's list is paid, with no refusal (Paykit spec 8.4).
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    let mut seller_wallet =
        seller_wallet_list(&w, &wallet, w.clock.now_ms() + 30 * 24 * HOUR_MS).await;
    wallet.receive(None).await.unwrap();
    let record = list_record(&w, &wallet, &shop);
    set_divergent(&base, &wallet, &record, true);
    remove_from_bob(&w, shop.app_id());
    let payment = UnrequestedPayment::new(w.bob_id(), btc("1"))
        .with_options(PayOptions::default().with_endpoint(endpoint("btc-lightning-bolt12")));
    let outcome = wallet.pay_without_request(payment).await.outcome.unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(w.rail.all_executions().len(), 1);
    seller_wallet.receive(None).await.unwrap();
    assert_eq!(seller_wallet.payee_activity().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_divergent_paused_list_unjudged_while_the_payees_identity_is_unreadable() {
    // Bob's shop's list is paused as divergent, and bob's identity.json can be read neither
    // from his Homeserver nor from his Dispatch, the copy held more than 10 minutes old. Whether
    // the shop is still current can't be told: the payment is refused for that, neither
    // naming the shop's record for a confirmation nor asking for a newer list.
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    let record = list_record(&w, &wallet, &shop);
    set_divergent(&base, &wallet, &record, true);
    w.homeserver
        .remove(w.bob_id(), pubky_dispatch_core::records::IDENTITY_PATH);
    w.router.remove(crate::common::BOB_ORIGIN);
    w.clock.advance_ms(11 * 60_000);
    let payment = UnrequestedPayment::new(w.bob_id(), btc("1"))
        .with_options(PayOptions::default().with_endpoint(endpoint("btc-lightning-bolt12")));
    let refused = wallet
        .pay_without_request(payment)
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::IdentityUnavailable(_))),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    assert!(list_asks(&w, &wallet).await.is_empty());
}

#[tokio::test]
async fn test_divergent_paused_list_of_a_current_app_pauses_whatever_its_certificate() {
    // Bob's shop's list is paused as divergent, and Bob's signer then lists the shop with
    // another certificate, renewing none: the certificate the held list was signed under
    // counts for nothing now. The shop is still current, and the upload may hold a newer
    // list signed under the certificate it is listed with, so the list still pauses the
    // payment, naming its record, and the shop isn't asked for a newer one (Paykit spec 6,
    // 8.4).
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    let record = list_record(&w, &wallet, &shop);
    set_divergent(&base, &wallet, &record, true);
    let shop_id = shop.app_id();
    w.bob
        .next_doc(|body| {
            for app in body.apps.iter_mut().filter(|a| a.app_id == shop_id) {
                app.cert = [9; 32];
            }
            body.renewed.retain(|r| r.app_id != shop_id);
        })
        .unwrap();
    w.clock.advance_ms(11 * 60_000);
    let payment = UnrequestedPayment::new(w.bob_id(), btc("1"))
        .with_options(PayOptions::default().with_endpoint(endpoint("btc-lightning-bolt12")));
    let refused = wallet
        .pay_without_request(payment)
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused_records(&refused), vec![(record, true, true)]);
    assert!(w.rail.all_executions().is_empty());
    assert!(list_asks(&w, &wallet).await.is_empty());
}

#[tokio::test]
async fn test_divergent_acceptance_dropped_for_the_bound_taken_again_from_a_resend() {
    // Eighteen acceptances come over the divergent record: the earliest and the 16 latest are
    // kept, and the second is dropped as one never processed. Once the user confirms and the
    // kept ones are written, the payer's re-send of the second is taken, not a duplicate.
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = shop_on(&w, Arc::clone(&base)).await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let record = sale(&shop, &request).await.record;
    set_divergent(&base, &shop, &record, true);
    wallet.receive(None).await.unwrap();
    let body = serde_json::json!({ "label": null })
        .as_object()
        .cloned()
        .unwrap();
    let mut sent = Vec::new();
    for _ in 0..18 {
        w.clock.advance_ms(1);
        let plaintext = w.sign_as(
            &w.alice,
            "wallet",
            &w.bob,
            "paykit.payment_request_acceptance",
            vec![request.request_hash],
            body.clone(),
        );
        w.deliver(&w.alice, "wallet", &w.bob, &[shop.app_id()], &plaintext);
        sent.push(plaintext);
    }
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.app()
            .protocol_scan("paykit", b"dw/")
            .await
            .unwrap()
            .len(),
        17
    );
    let msg_id = |plaintext: &pubky_dispatch_core::message::MessagePlaintext| {
        pubky_dispatch_core::message::Message::parse(
            plaintext.json(),
            paykit_lib::kinds::OPAQUE_MEMBERS,
        )
        .unwrap()
        .msg_id
    };
    let dropped = msg_id(&sent[1]);
    confirm(&mut shop, &record).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(
        in_role(&shop, &record, "response").await,
        Some(msg_id(&sent[0]))
    );
    w.clock.advance_ms(1);
    w.deliver(&w.alice, "wallet", &w.bob, &[shop.app_id()], &sent[1]);
    let got = shop.receive(None).await.unwrap();
    assert!(got.applied.contains(&dropped), "{got:?}");
}

#[tokio::test]
async fn test_divergent_failure_goes_on_the_claim_alone_while_divergent() {
    // A payment handed off before the record turned divergent fails: its `failed` goes on the
    // claim at once, alone, and the payer's record, divergent and unconfirmed, is left as it
    // is (Paykit spec 7.2 step 4, 6).
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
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
    let record = wallet.request(&request).await.unwrap().record;
    set_divergent(&base, &wallet, &record, true);
    let before = wallet.app().shared_record(&record).await.unwrap().unwrap();
    w.rail.settle(&attempt_id, false);
    w.rail.set_declaration(
        RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true)
        .with_history(true),
    );
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Failed { .. }]),
        "{resumed:?}"
    );
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let claim = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view;
    assert_ne!(claim.status, ClaimStatus::Attempting, "{claim:?}");
    let after = wallet.app().shared_record(&record).await.unwrap().unwrap();
    assert_eq!(after.version, before.version);
    assert!(wallet.divergent_records().await.unwrap()[0].paused);
}

#[tokio::test]
async fn test_divergent_messages_of_one_millisecond_kept_dropped_and_written_in_acceptance_order() {
    // 18 acceptances accepted in one millisecond, delivered highest `msg_id` first: the
    // inbox's order is the delivery's, not the `msg_id`'s. Over the paused record the first
    // delivered is kept as the role's first and the second delivered is the one past the
    // bound, dropped as never processed so its re-send is taken; once the user confirms, the
    // first delivered goes into the role and the others are reflected in delivery order.
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = shop_on(&w, Arc::clone(&base)).await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let record = sale(&shop, &request).await.record;
    set_divergent(&base, &shop, &record, true);
    wallet.receive(None).await.unwrap();
    let body = serde_json::json!({ "label": null })
        .as_object()
        .cloned()
        .unwrap();
    let sign = |w: &World| {
        w.sign_as(
            &w.alice,
            "wallet",
            &w.bob,
            "paykit.payment_request_acceptance",
            vec![request.request_hash],
            body.clone(),
        )
    };
    let msg_id = |plaintext: &pubky_dispatch_core::message::MessagePlaintext| {
        pubky_dispatch_core::message::Message::parse(
            plaintext.json(),
            paykit_lib::kinds::OPAQUE_MEMBERS,
        )
        .unwrap()
        .msg_id
    };
    w.clock.advance_ms(1);
    let mut same_time: Vec<_> = (0..18).map(|_| sign(&w)).collect();
    same_time.sort_by_key(|plaintext| std::cmp::Reverse(msg_id(plaintext)));
    for plaintext in &same_time {
        w.deliver(&w.alice, "wallet", &w.bob, &[shop.app_id()], plaintext);
    }
    shop.receive(None).await.unwrap();
    let ids: Vec<String> = same_time.iter().map(msg_id).collect();
    let kept = shop.app().protocol_scan("paykit", b"dw/").await.unwrap();
    let named = |id: &str| {
        kept.iter()
            .any(|(key, _)| String::from_utf8_lossy(key).ends_with(id))
    };
    assert_eq!(kept.len(), 17);
    assert!(named(&ids[0]) && !named(&ids[1]));
    assert!(ids[2..].iter().all(|id| named(id)));
    confirm(&mut shop, &record).await.unwrap();
    shop.receive(None).await.unwrap();
    shop.receive(None).await.unwrap();
    assert!(shop
        .app()
        .protocol_scan("paykit", b"dw/")
        .await
        .unwrap()
        .is_empty());
    let held = shop.app().shared_record(&record).await.unwrap().unwrap();
    let value: serde_json::Value = serde_json::from_slice(held.content.value().unwrap()).unwrap();
    let reflected: Vec<String> = value["msg_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap().to_owned())
        .collect();
    let stored = reflected.len() - (ids.len() - 2);
    assert!(reflected[..stored].contains(&ids[0]), "{reflected:?}");
    assert_eq!(reflected[stored..], ids[2..], "{reflected:?}");
    // The one dropped for the bound was never processed: its re-send is taken.
    w.clock.advance_ms(1);
    w.deliver(&w.alice, "wallet", &w.bob, &[shop.app_id()], &same_time[1]);
    let got = shop.receive(None).await.unwrap();
    assert!(got.applied.contains(&ids[1]), "{got:?}");
}

#[tokio::test]
async fn test_divergent_paused_list_above_the_payees_generation_pauses_nothing() {
    // Bob's shop's list is of a generation his identity hasn't reached, and its record is
    // paused as divergent. It plays no part in the payment, paused or not: the payment
    // waits for a list, asking the shop with the pair held, and asks no confirmation of the
    // record (Paykit spec 8.4; wire 4.13, 4.14).
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    let generation = w.homeserver.identity_doc(&w.bob_id()).unwrap().generation();
    let ahead = list_version(generation + 1, 1);
    w.list_to_alice(&mut shop, &[wallet.app_id()], ahead).await;
    wallet.receive(None).await.unwrap();
    let record = list_record(&w, &wallet, &shop);
    set_divergent(&base, &wallet, &record, true);
    let payment = UnrequestedPayment::new(w.bob_id(), btc("1"))
        .with_options(PayOptions::default().with_endpoint(endpoint("btc-lightning-bolt12")));
    let refused = wallet
        .pay_without_request(payment)
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::WaitingForList { .. })),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    assert_eq!(list_asks(&w, &wallet).await, vec![Some(shop.app_id())]);
    assert_eq!(
        crate::destinations::held_versions(&w, &wallet).await,
        vec![Some(ahead)]
    );
}

#[tokio::test]
async fn test_divergent_request_to_an_app_whose_list_certificate_no_longer_counts_names_its_pair() {
    // Bob's signer lists his shop with another certificate, renewing none: the shop's list
    // can't be paid, and a payment naming the shop asks it for a list, naming the pair the
    // wallet holds of it, not none (Paykit wire 4.14).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    let shop_id = shop.app_id();
    w.bob
        .next_doc(|body| {
            for app in body.apps.iter_mut().filter(|a| a.app_id == shop_id) {
                app.cert = [9; 32];
            }
            body.renewed.retain(|r| r.app_id != shop_id);
        })
        .unwrap();
    w.clock.advance_ms(11 * 60_000);
    let payment = UnrequestedPayment::new(w.bob_id(), btc("1")).with_options(
        PayOptions::default()
            .with_endpoint(endpoint("btc-lightning-bolt12"))
            .with_list_app(shop_id),
    );
    let refused = wallet
        .pay_without_request(payment)
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::WaitingForList { .. })),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    // The request queued names the pair: its mark keeps what it named.
    let key = format!(
        "lq/{}/{}",
        pubky_dispatch_core::enc::b64(&w.bob_id()),
        pubky_dispatch_core::enc::b64(&shop_id)
    );
    let mark = wallet
        .app()
        .protocol_get("paykit", key.as_bytes())
        .await
        .unwrap()
        .unwrap();
    let mark: serde_json::Value = serde_json::from_slice(&mark).unwrap();
    assert_eq!(
        mark["d"]["held_version"],
        serde_json::to_value(list_version(1, 1)).unwrap()
    );
}

#[tokio::test]
async fn test_divergent_unrequested_credit_waits_for_the_view_whatever_the_user_confirms() {
    // Alice paid bob's request, and paid bob without a request. Her request's record is
    // divergent: the user confirms it, shown that it may hold a credit, which a credit of
    // the request may then take. The payment without a request is never credited by hand: while that
    // record's view shows it divergent it credits nothing, whatever the user confirmed, and
    // it is credited once the view no longer does (Paykit spec 6, "Divergent records"; 8.1
    // step 4).
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = shop_on(&w, Arc::clone(&base)).await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let payment = UnrequestedPayment::new(w.bob_id(), btc("0.0015"))
        .with_options(PayOptions::default().with_endpoint(endpoint("btc-lightning-bolt12")));
    let outcome = wallet.pay_without_request(payment).await.outcome.unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    shop.receive(None).await.unwrap();
    let requested = sale(&shop, &request).await.record;
    let unrequested = shop
        .payee_activity()
        .await
        .unwrap()
        .into_iter()
        .find(|a| a.request_hash.is_none())
        .unwrap()
        .record;

    set_divergent(&base, &shop, &requested, true);
    let refused = shop.confirm_payment(&requested).await.unwrap_err();
    assert!(shown_for_a_credit(&refused));
    confirm_refused(&mut shop, &refused).await;
    assert_eq!(shop.confirm_payment(&unrequested).await.unwrap(), None);
    assert!(shop
        .payee_activity()
        .await
        .unwrap()
        .iter()
        .all(|a| a.record != unrequested || a.status != PayeeStatus::Receipted));

    set_divergent(&base, &shop, &requested, false);
    assert!(shop.confirm_payment(&unrequested).await.unwrap().is_some());
    assert!(shop.confirm_payment(&requested).await.unwrap().is_some());
}

#[tokio::test]
async fn test_divergent_unrequested_credit_asks_for_no_confirmation_once_the_view_cleared() {
    // Alice paid bob's request, and paid bob without a request. Her request's record was shown
    // divergent, and a newer write has cleared the view, but the user hasn't confirmed the
    // record. A credit of the request asks for that confirmation. A credit of the payment
    // without a request is never made by hand: it waits, with no refusal the user could
    // confirm, a plain confirmation of the record changes nothing, and it is made once the
    // record holds no credit any more (Paykit spec 6, "Divergent records"; 8.1 step 4).
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = shop_on(&w, Arc::clone(&base)).await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    crate::waiting_proofs::paid(&w, &mut wallet, &mut shop).await;
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    shop.receive(None).await.unwrap();
    let requested = sale(&shop, &request).await.record;
    let unrequested = unrequested_sale(&shop).await;

    set_divergent(&base, &shop, &requested, true);
    assert_eq!(shop.confirm_payment(&unrequested).await.unwrap(), None);
    set_divergent(&base, &shop, &requested, false);
    assert_eq!(shop.confirm_payment(&unrequested).await.unwrap(), None);
    confirm(&mut shop, &requested).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(shop.confirm_payment(&unrequested).await.unwrap(), None);
    assert!(shop.retained_payee_receipts().await.unwrap().is_empty());

    let refused = shop.confirm_payment(&requested).await.unwrap_err();
    assert!(shown_for_a_credit(&refused));
    confirm_refused(&mut shop, &refused).await;
    assert!(shop.confirm_payment(&unrequested).await.unwrap().is_some());
}

/// The key of `shop`'s one record of a payment without a request.
async fn unrequested_sale(shop: &Paykit) -> [u8; 32] {
    let sales = shop.payee_activity().await.unwrap();
    let sale = sales.iter().find(|a| a.request_hash.is_none());
    sale.unwrap().record
}

#[tokio::test]
async fn test_divergent_unrequested_proof_kept_over_its_record_goes_if_its_sender_did_not_pay() {
    // The shop's record of alice's payment without a request is shown divergent, and another
    // proof of it comes from her: it is kept over the record. Once the method states that she
    // didn't pay, nothing is kept of it, with no notice then or 30 days later (Paykit spec 8.4,
    // "Who paid"). While the method states that she did, it is written once the user has
    // confirmed the record.
    for paid in [false, true] {
        let w = World::new();
        let base = store();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = shop_on(&w, Arc::clone(&base)).await;
        let attempt = crate::waiting_proofs::paid(&w, &mut wallet, &mut shop).await;
        shop.receive(None).await.unwrap();
        let record = unrequested_sale(&shop).await;
        set_divergent(&base, &shop, &record, true);
        let again = "123e4567-e89b-42d3-a456-426614174000";
        crate::waiting_proofs::copy_with_msg_id(&w, &shop, attempt, &w.alice, again).await;
        if !paid {
            w.rail.state_payer(&attempt, w.carol_id());
        }
        shop.receive(None).await.unwrap();
        let kept = crate::stored::kept(&shop, "dw/").await.len();
        assert_eq!(kept, usize::from(paid));
        if paid {
            confirm(&mut shop, &record).await.unwrap();
            shop.receive(None).await.unwrap();
        } else {
            w.clock.advance_ms(31 * 24 * HOUR_MS);
            shop.receive(None).await.unwrap();
        }
        assert!(crate::stored::kept(&shop, "dw/").await.is_empty());
        assert!(shop.notices().await.unwrap().is_empty(), "{paid}");
    }
}
