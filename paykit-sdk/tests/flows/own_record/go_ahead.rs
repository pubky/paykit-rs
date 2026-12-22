//! After a restore over an entry of the app at its own Dispatch that doesn't verify, the user
//! may go on from the record the installation holds. The go-ahead answers the
//! `RecordBaseUnread` event told for that entry (Dispatch spec 4.2, 12.4).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use paykit_sdk::{PayOutcome, Paykit, PaykitConfig, PaykitError};
use pubky_dispatch_client::app::{
    AppError, AppEvent, EventId, RecordBaseCause, Refusal, UserConfirmed,
};
use pubky_dispatch_client::error::TransportError;
use pubky_dispatch_client::testing::TestSigner;
use pubky_dispatch_client::transport::{BoxFuture, FirstSend, Request, Response, Transport};
use pubky_dispatch_core::enc::{b64, zbase32_encode};
use pubky_dispatch_core::http::{
    header, sign_response, BodyField, ReceivedHeaders, ReceivedRequest, ResponseParts,
};
use pubky_dispatch_core::keys::IdentityKey;
use pubky_dispatch_core::ops::OpKind;
use serde_json::{json, Value};

use super::{payload, publishing, publishing_shop};
use crate::common::{endpoint, store, World};
use crate::finish_reconcile::{finish_after_refusals, finish_refused, not_listed};
use crate::restore_hold::backed_up_with_requests;

/// A transport that shows the app's entry in its own identity's directory with a receive key
/// record that doesn't verify, so the entry doesn't either (Dispatch spec 8.1), and signs
/// that answer again with the service key, as an authentic answer of the Dispatch would be
/// (Dispatch wire 7.4.10). The client reads every entry of its own app through that one
/// call, so this one change is what each read sees, until `verifies` is set.
struct UnverifiableEntry {
    inner: Arc<dyn Transport>,
    service_secret: [u8; 32],
    directory_path: String,
    app_id: String,
    verifies: AtomicBool,
}

/// An [`UnverifiableEntry`] over the world's router, for `signer`'s app `app_id`.
fn unverifiable_entry(w: &World, signer: &TestSigner, app_id: [u8; 16]) -> Arc<UnverifiableEntry> {
    let identity = signer.identity();
    Arc::new(UnverifiableEntry {
        inner: Arc::clone(&w.router) as Arc<dyn Transport>,
        service_secret: identity.service_secret(),
        directory_path: format!("/v1/{}/directory", zbase32_encode(&identity.public())),
        app_id: zbase32_encode(&app_id),
        verifies: AtomicBool::new(false),
    })
}

impl UnverifiableEntry {
    /// Show the app's entry in `response` to `request` with the receive key record that
    /// doesn't verify, and sign the answer again.
    fn rewrite(&self, request: &Request, response: &mut Response) {
        let mut answer: Value = serde_json::from_slice(&response.body).unwrap();
        let entry = answer["apps"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|entry| entry["app_id"] == self.app_id.as_str())
            .unwrap();
        entry["receive_key"] = json!({ "body": "e30", "sig": "AA" });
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
            && request.path_and_query == self.directory_path
            && !self.verifies.load(Ordering::SeqCst))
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

    fn send_before<'a>(
        &'a self,
        request: Request,
        first: &'a FirstSend,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        self.inner.send_before(request, first)
    }
}

/// Bob's publishing shop, backed up and dropped, then restored through an
/// [`UnverifiableEntry`].
async fn restored_through(w: &World) -> Paykit {
    let mut shop = publishing_shop(w).await;
    shop.receive(None).await.unwrap();
    let backup = shop.backup().await.unwrap();
    let entry = unverifiable_entry(w, &w.bob, shop.app_id());
    drop(shop);
    Paykit::restore(
        w.bob.env_with(store(), entry),
        publishing(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap()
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

#[tokio::test]
async fn test_own_record_unverified_entry_refuses_the_finish_until_it_verifies() {
    // No read lists the shared records while the app's own entry doesn't verify, so none
    // gets to the feed. The finish waits for a few reads, then is refused for now rather than
    // tell the host to read on for good: it asks nothing and ends nothing, and no payment
    // goes, as the unread feed may show one made since the backup. Once the entry verifies
    // the reads go on, the finish ends the mode by itself, and the request is paid once
    // (Dispatch spec 4.2, 12.4; Paykit spec 7.3).
    let w = World::new();
    let (_shop, [first, _], backup, wallet, _) = backed_up_with_requests(&w).await;
    let entry = unverifiable_entry(&w, &w.alice, wallet);
    let mut app = Paykit::restore(
        w.alice
            .env_with(store(), Arc::clone(&entry) as Arc<dyn Transport>),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let refused = finish_refused(&w, &mut app).await;
    assert_eq!(refused, not_listed());
    for _ in 0..4 {
        app.receive(None).await.unwrap();
        w.clock.advance_ms(1_000);
        let refused = app.finish_reconcile().await.unwrap_err();
        assert_eq!(refused.refusal(), Some(&not_listed()));
        let options = crate::common::over_hold(&app, &first).await;
        let unpaid = app.pay_request(&first, options).await.outcome;
        assert!(unpaid.is_err(), "{unpaid:?}");
        assert!(app.app().reconcile_mode());
    }
    // The confirmed end waits for the same listing: the user can't end the mode over it.
    let ended = app.end_reconcile(UserConfirmed::new()).await.unwrap_err();
    assert!(
        matches!(
            ended.refusal(),
            Some(paykit_sdk::Refusal::NotNow(
                paykit_sdk::NotNowReason::RecordsUnlisted { .. }
            ))
        ),
        "{ended:?}"
    );
    assert!(app.app().reconcile_mode());
    assert!(w.rail.all_executions().is_empty());

    entry.verifies.store(true, Ordering::SeqCst);
    finish_after_refusals(&w, &mut app).await;
    assert!(!app.app().reconcile_mode());
    let options = crate::common::over_hold(&app, &first).await;
    let paid = app.pay_request(&first, options).await.outcome.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_own_record_go_ahead_with_the_told_event_builds_on_the_held_record() {
    // The restore's read can't take the entry the Dispatch shows as the base: the event that
    // tells it is the one the user answers, and its ID lets the next change replace the
    // entry (Dispatch spec 4.2, 12.4).
    let w = World::new();
    let mut shop = restored_through(&w).await;
    read_through(&w, &mut shop).await;
    let told = entry_unverified_told(&mut shop).await;
    assert_eq!(told.len(), 1, "{told:?}");

    // Until the user goes on from the record held, a change of the record is refused and
    // nothing is sent. Paykit's own gates refuse as `PaykitError::Refused`, so this variant
    // is the client's refusal.
    let puts = app_puts(&w);
    let refused = shop
        .set_public_endpoint(endpoint("btc-lightning-bolt12"), payload("lno1tips"))
        .await;
    assert!(
        matches!(
            refused,
            Err(PaykitError::Client(AppError::Refused(Refusal::NotNow(_))))
        ),
        "{refused:?}"
    );
    assert_eq!(app_puts(&w), puts);

    // With the go-ahead the same change goes out, and bob's Dispatch holds the record it
    // signed.
    shop.app_mut().build_on_held_record(told[0]).await.unwrap();
    shop.set_public_endpoint(endpoint("btc-lightning-bolt12"), payload("lno1tips"))
        .await
        .unwrap();
    assert_eq!(app_puts(&w), puts + 1);
    assert_eq!(
        w.bob.dispatch().app(&shop.app_id()).record.as_ref(),
        Some(shop.app().record())
    );
}
