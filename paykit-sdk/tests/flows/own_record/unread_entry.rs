//! After a restore over an entry of the app at its own Dispatch that doesn't verify, the app
//! goes on by itself from the record the installation holds, with nothing asked of the user
//! (Dispatch spec 4.2, 12.4).

use std::sync::Arc;

use paykit_sdk::{PayOutcome, Paykit, PaykitConfig};
use pubky_dispatch_client::app::{AppEvent, RecordBaseCause};
use pubky_dispatch_client::error::TransportError;
use pubky_dispatch_client::testing::TestSigner;
use pubky_dispatch_client::transport::{BoxFuture, FirstSend, Request, Response, Transport};
use pubky_dispatch_core::enc::zbase32_encode;
use serde_json::{json, Value};

use super::{payload, publishing, publishing_shop};
use crate::common::{endpoint, sign_again, store, World};
use crate::finish_reconcile::finish_after_refusals;
use crate::restore_hold::backed_up_with_requests;

/// A transport that shows the app's entry in its own identity's directory with a receive key
/// record that doesn't verify, so the entry doesn't either (Dispatch spec 8.1), and signs
/// that answer again with the service key, as an authentic answer of the Dispatch would be
/// (Dispatch wire 7.4.10). The client reads every entry of its own app through that one
/// call, so this one change is what each read sees.
struct UnverifiableEntry {
    inner: Arc<dyn Transport>,
    service_secret: [u8; 32],
    directory_path: String,
    app_id: String,
}

/// An [`UnverifiableEntry`] over the world's router, for `signer`'s app `app_id`.
fn unverifiable_entry(w: &World, signer: &TestSigner, app_id: [u8; 16]) -> Arc<UnverifiableEntry> {
    let identity = signer.identity();
    Arc::new(UnverifiableEntry {
        inner: Arc::clone(&w.router) as Arc<dyn Transport>,
        service_secret: identity.service_secret(),
        directory_path: format!("/v1/{}/directory", zbase32_encode(&identity.public())),
        app_id: zbase32_encode(&app_id),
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
        sign_again(self.service_secret, request, response);
    }
}

impl Transport for UnverifiableEntry {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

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

#[tokio::test]
async fn test_own_record_unverified_entry_does_not_hold_the_finish() {
    // The app's own entry never verifies. The restored wallet goes on without it, so its
    // reads get to the end of the feed, the finish ends reconcile mode by itself, and the
    // request is paid once (Dispatch spec 4.2, 12.4; Paykit spec 7.3).
    let w = World::new();
    let (_shop, [first, _], backup, wallet, _) = backed_up_with_requests(&w).await;
    let entry = unverifiable_entry(&w, &w.alice, wallet);
    let mut app = Paykit::restore(
        w.alice.env_with(store(), entry),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    finish_after_refusals(&w, &mut app).await;
    assert!(!app.app().reconcile_mode());
    let options = crate::common::over_hold(&app, &first).await;
    let paid = app.pay_request(&first, options).await.outcome.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_own_record_unverified_entry_is_told_and_replaced_by_itself() {
    // The restore's read can't take the entry the Dispatch shows as the base. The app is told
    // once, as information, and with nothing answered a change of the record goes out, built
    // on the record this installation holds (Dispatch spec 4.2, 12.4).
    let w = World::new();
    let mut shop = restored_through(&w).await;
    read_through(&w, &mut shop).await;
    let told: Vec<_> = shop
        .app_mut()
        .unacknowledged_events()
        .await
        .unwrap()
        .into_iter()
        .filter(|event| {
            matches!(
                event,
                AppEvent::RecordBaseUnread {
                    cause: RecordBaseCause::EntryUnverified,
                    ..
                }
            )
        })
        .collect();
    assert_eq!(told.len(), 1, "{told:?}");

    shop.set_public_endpoint(endpoint("btc-lightning-bolt12"), payload("lno1tips"))
        .await
        .unwrap();
    assert!(shop
        .own_public_endpoints()
        .unwrap()
        .contains_key(&endpoint("btc-lightning-bolt12")));
    assert_eq!(
        w.bob.dispatch().app(&shop.app_id()).record.as_ref(),
        Some(shop.app().record())
    );
}
