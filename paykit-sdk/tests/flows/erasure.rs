//! An own account that may have been erased (Dispatch spec 12.7): the Dispatch answers as for an
//! account it doesn't host, unsigned, and the identity publishes no `identity.json`. The
//! client waits 24 hours before it takes the account as gone; meanwhile the Dispatch counts as
//! not answering, and once gone the user is told, nothing is done by itself and the journal
//! stays for the recovery.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use paykit_sdk::{PayOptions, PayOutcome, Refusal};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::Router;
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport};

use crate::common::{draft, request_from, store, World, ALICE_ORIGIN, HOUR_MS};

/// A transport whose requests to alice's Dispatch are answered, once armed, as an erased
/// account answers: `404`, signed with no key the app pins. Every other request goes through
/// the world's router.
pub(crate) struct ErasedDispatch {
    pub(crate) inner: Arc<Router>,
    pub(crate) erased: AtomicBool,
}

impl Transport for ErasedDispatch {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(
        &self,
        request: Request,
    ) -> BoxFuture<'_, Result<Response, pubky_dispatch_client::error::TransportError>> {
        if request.origin == ALICE_ORIGIN && self.erased.load(Ordering::SeqCst) {
            return Box::pin(async {
                Ok(Response {
                    status: 404,
                    headers: Vec::new(),
                    body: br#"{"error":{"code":"not_found","message":"no such account"}}"#.to_vec(),
                })
            });
        }
        self.inner.send(request)
    }
}

#[tokio::test]
async fn test_erasure_wait_is_the_dispatch_not_answering_then_the_account_gone() {
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let wallet_id = wallet.app_id();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    drop(wallet);
    let transport = Arc::new(ErasedDispatch {
        inner: Arc::clone(&w.router),
        erased: AtomicBool::new(false),
    });
    let mut wallet = w
        .load_with_transport(
            &w.alice,
            Arc::clone(&base),
            wallet_id,
            Arc::clone(&transport) as Arc<dyn Transport>,
        )
        .await;
    // The signer erased the account and deleted its identity.json from the Homeserver.
    transport.erased.store(true, Ordering::SeqCst);
    w.homeserver
        .remove(w.alice_id(), pubky_dispatch_core::records::IDENTITY_PATH);
    // Until the wait ends, every read is the Dispatch not answering.
    for _ in 0..4 {
        let error = wallet.receive(None).await.unwrap_err();
        assert!(
            matches!(error.refusal(), Some(Refusal::DispatchUnavailable(_))),
            "{error:?}"
        );
        w.clock.advance_ms(6 * HOUR_MS);
    }
    // The last try, 24 hours on: the account is gone at this Dispatch, and the user is told.
    let summary = wallet.receive(None).await.unwrap();
    assert!(summary.account_gone, "{summary:?}");
    assert!(summary.report.stopped);
    // Told again until the host acknowledges it; the journal stays for the recovery.
    let again = wallet.receive(None).await.unwrap();
    assert!(again.account_gone, "{again:?}");
    assert_eq!(wallet.payments().await.unwrap().len(), 1);
    assert_eq!(w.rail.all_executions().len(), 1);
    // Acknowledged, the read is stopped with nothing more to tell, and a call that writes
    // is refused by the client cleanly.
    let gone = wallet
        .app_mut()
        .unacknowledged_events()
        .await
        .unwrap()
        .into_iter()
        .find_map(|event| match event {
            pubky_dispatch_client::app::AppEvent::AccountGone { id, .. } => Some(id),
            _ => None,
        })
        .unwrap();
    wallet.app_mut().ack_events(gone).await.unwrap();
    let after = wallet.receive(None).await.unwrap();
    assert!(after.report.stopped && !after.account_gone, "{after:?}");
    let refused = wallet.flush().await.unwrap_err();
    assert!(
        matches!(
            refused,
            paykit_sdk::PaykitError::Client(pubky_dispatch_client::app::AppError::Refused(_))
        ),
        "{refused:?}"
    );
    assert_eq!(w.rail.all_executions().len(), 1);
}
