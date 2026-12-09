//! After a restore over an entry of the app at its own Dispatch that doesn't verify, the user
//! may go on from the record the installation holds. The go-ahead answers one event: the
//! newest `RecordBaseUnread` told for that entry, and holds for that entry only (Dispatch
//! spec 4.2, 12.4).

use std::sync::{Arc, Mutex};

use paykit_sdk::{Paykit, PaykitError};
use pubky_dispatch_client::app::{AppError, AppEvent, EventId, RecordBaseCause, Refusal};
use pubky_dispatch_client::error::TransportError;
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport};
use pubky_dispatch_core::enc::{b64, zbase32_encode};
use pubky_dispatch_core::http::{
    header, sign_response, BodyField, ReceivedHeaders, ReceivedRequest, ResponseParts,
};
use pubky_dispatch_core::keys::IdentityKey;
use pubky_dispatch_core::ops::OpKind;
use serde_json::{json, Value};

use super::{payload, publishing, publishing_shop};
use crate::common::{endpoint, store, World};

/// A receive key record that doesn't verify: the entry it is shown in doesn't either
/// (Dispatch spec 8.1).
fn unverifiable_key_a() -> Value {
    json!({ "body": "e30", "sig": "AA" })
}

/// Another receive key record that doesn't verify, so the entry it is shown in is another
/// one than [`unverifiable_key_a`]'s.
fn unverifiable_key_b() -> Value {
    json!({ "body": "e30", "sig": "AQ" })
}

/// The bytes of a store's event epoch at the start of [`EventId::to_bytes`].
const EPOCH_BYTES: usize = 16;

/// A transport that shows the app's entry in its own identity's directory with
/// `receive_key` in place of the receive key record the Dispatch holds, and signs that
/// answer again with the service key, as an authentic answer of the Dispatch would be
/// (Dispatch wire 7.4.10). The client reads every entry of its own app through that one
/// call, so this one change is what each read sees.
struct UnverifiableEntry {
    inner: Arc<dyn Transport>,
    service_secret: [u8; 32],
    directory_path: String,
    app_id: String,
    receive_key: Mutex<Value>,
}

impl UnverifiableEntry {
    fn new(w: &World, shop: &Paykit, receive_key: Value) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::clone(&w.router) as Arc<dyn Transport>,
            service_secret: w.bob.identity().service_secret(),
            directory_path: format!("/v1/{}/directory", zbase32_encode(&w.bob_id())),
            app_id: zbase32_encode(&shop.app_id()),
            receive_key: Mutex::new(receive_key),
        })
    }

    /// Show `receive_key` from the next read on.
    fn show(&self, receive_key: Value) {
        *self.receive_key.lock().unwrap() = receive_key;
    }

    /// Show the app's entry in `response` to `request` with the receive key record set, and
    /// sign the answer again.
    fn rewrite(&self, request: &Request, response: &mut Response) {
        let mut answer: Value = serde_json::from_slice(&response.body).unwrap();
        let entry = answer["apps"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|entry| entry["app_id"] == self.app_id.as_str())
            .unwrap();
        entry["receive_key"] = self.receive_key.lock().unwrap().clone();
        response.body = serde_json::to_vec(&answer).unwrap();
        let headers = ReceivedHeaders::of(
            request
                .headers
                .iter()
                .map(|h| (h.name.as_str(), h.value.as_bytes())),
        );
        let server_time = response.header(header::SERVER_TIME).unwrap().to_owned();
        let head = response.header(header::HEAD).map(str::to_owned);
        let sig = sign_response(
            &IdentityKey::from_secret(self.service_secret),
            &ResponseParts {
                status: response.status,
                request: ReceivedRequest {
                    method: &request.method,
                    path_and_query: &request.path_and_query,
                    body: BodyField::read(&request.body),
                    origin: &request.origin,
                    headers: &headers,
                },
                server_time: &server_time,
                head: head.as_deref(),
                body: &response.body,
            },
        );
        let signature = response
            .headers
            .iter_mut()
            .find(|h| h.name.eq_ignore_ascii_case(header::SERVICE_SIGNATURE))
            .unwrap();
        signature.value = b64(&sig);
    }
}

impl Transport for UnverifiableEntry {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        let own_directory = (request.method == "GET"
            && request.path_and_query == self.directory_path)
            .then(|| request.clone());
        Box::pin(async move {
            let mut response = self.inner.send(request).await?;
            if let Some(request) = own_directory {
                if response.status == 200 {
                    self.rewrite(&request, &mut response);
                }
            }
            Ok(response)
        })
    }
}

/// Bob's publishing shop, backed up and dropped, then restored through a transport that
/// shows its entry with [`unverifiable_key_a`]. Returns the restored shop and that transport.
async fn restored_through(w: &World) -> (Paykit, Arc<UnverifiableEntry>) {
    let mut shop = publishing_shop(w).await;
    shop.receive(None).await.unwrap();
    let backup = shop.backup().await.unwrap();
    let entry = UnverifiableEntry::new(w, &shop, unverifiable_key_a());
    drop(shop);
    let restored = Paykit::restore(
        w.bob
            .env_with(store(), Arc::clone(&entry) as Arc<dyn Transport>),
        publishing(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    (restored, entry)
}

/// Receive until the restore's first read is done: the restore reads the feed and the
/// listings over several receives before its held-cursor verdict, and changes of the record
/// wait for it (Dispatch spec 12.4).
async fn read_through(w: &World, shop: &mut Paykit) {
    for _ in 0..4 {
        shop.receive(None).await.unwrap();
        w.clock.advance_ms(1_000);
        if shop.app().restore_held_cursor().is_some() {
            return;
        }
    }
    panic!("the restore's first read isn't done");
}

/// The IDs of the `RecordBaseUnread` events for an entry that doesn't verify among the
/// app's unacknowledged events, oldest first.
async fn entry_unverified_told(shop: &mut Paykit) -> Vec<EventId> {
    shop.app_mut()
        .unacknowledged_events()
        .await
        .unwrap()
        .into_iter()
        .filter_map(|event| match event {
            AppEvent::RecordBaseUnread {
                id,
                cause: RecordBaseCause::EntryUnverified,
                ..
            } => Some(id),
            _ => None,
        })
        .collect()
}

/// The `app.put` operations bob's Dispatch applied so far.
fn app_puts(w: &World) -> usize {
    w.bob
        .dispatch()
        .applied()
        .iter()
        .filter(|op| matches!(op.body().kind, OpKind::AppPut { .. }))
        .count()
}

/// `refused` is the client's refusal for now, saying `part`.
fn assert_not_now(refused: &AppError, part: &str) {
    assert!(
        matches!(refused, AppError::Refused(Refusal::NotNow(how)) if how.contains(part)),
        "not a refusal for now naming `{part}`: {refused:?}"
    );
}

/// A change of the shop's record is refused until the user goes on from the record held,
/// and nothing is sent.
async fn assert_change_waits_for_the_go_ahead(w: &World, shop: &mut Paykit) {
    let puts = app_puts(w);
    let refused = shop
        .set_public_endpoint(endpoint("btc-lightning-bolt12"), payload("lno1tips"))
        .await
        .unwrap_err();
    let PaykitError::Client(refused) = refused else {
        panic!("{refused:?}");
    };
    assert_not_now(&refused, "build_on_held_record");
    assert_eq!(app_puts(w), puts);
}

/// A change of the shop's record goes out, and bob's Dispatch holds the record it signed.
async fn assert_change_goes_out(w: &World, shop: &mut Paykit) {
    let puts = app_puts(w);
    shop.set_public_endpoint(endpoint("btc-lightning-bolt12"), payload("lno1tips"))
        .await
        .unwrap();
    assert_eq!(app_puts(w), puts + 1);
    assert_eq!(
        w.bob.dispatch().app(&shop.app_id()).record.as_ref(),
        Some(shop.app().record())
    );
}

#[tokio::test]
async fn test_own_record_go_ahead_with_the_told_event_builds_on_the_held_record() {
    // The restore's read can't take the entry the Dispatch shows as the base: the event that
    // tells it is the one the user answers, and its ID lets the next change replace the
    // entry (Dispatch spec 4.2, 12.4).
    let w = World::new();
    let (mut shop, _entry) = restored_through(&w).await;
    read_through(&w, &mut shop).await;
    let told = entry_unverified_told(&mut shop).await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert_change_waits_for_the_go_ahead(&w, &mut shop).await;

    shop.app_mut().build_on_held_record(told[0]).await.unwrap();
    assert_change_goes_out(&w, &mut shop).await;
}

#[tokio::test]
async fn test_own_record_go_ahead_for_another_entry_is_refused_and_told_again() {
    // The go-ahead was for the first entry. A read then shows another entry that doesn't
    // verify: the go-ahead ends, a new event tells that entry, and only its ID opens the way
    // again. The first event's ID and an ID of another store are refused (Dispatch spec 4.2,
    // 12.4).
    let w = World::new();
    let (mut shop, entry) = restored_through(&w).await;
    read_through(&w, &mut shop).await;
    let first = entry_unverified_told(&mut shop).await[0];
    shop.app_mut().build_on_held_record(first).await.unwrap();
    let puts = app_puts(&w);

    entry.show(unverifiable_key_b());
    shop.receive(None).await.unwrap();
    // The first event stays unacknowledged; the newest one tells the entry shown now.
    let told = entry_unverified_told(&mut shop).await;
    assert_eq!(told.len(), 2, "{told:?}");
    assert_eq!(told[0], first);
    let second = told[1];
    assert!(second.counter() > first.counter(), "{told:?}");
    assert_change_waits_for_the_go_ahead(&w, &mut shop).await;
    let refused = shop
        .app_mut()
        .build_on_held_record(first)
        .await
        .unwrap_err();
    assert_not_now(&refused, "newest");
    let mut other_store = first.to_bytes();
    for byte in &mut other_store[..EPOCH_BYTES] {
        *byte = !*byte;
    }
    let other_store = EventId::from_bytes(&other_store).unwrap();
    let refused = shop.app_mut().build_on_held_record(other_store).await;
    assert!(
        matches!(refused, Err(AppError::Refused(Refusal::Usage(_)))),
        "{refused:?}"
    );
    assert_change_waits_for_the_go_ahead(&w, &mut shop).await;
    assert_eq!(app_puts(&w), puts);

    shop.app_mut().build_on_held_record(second).await.unwrap();
    assert_change_goes_out(&w, &mut shop).await;
}
