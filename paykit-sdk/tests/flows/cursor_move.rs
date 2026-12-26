//! `Paykit::flush` sends a cursor move a read deferred (Dispatch spec 8.2).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use paykit_sdk::{AppScopes, Paykit, PaykitConfig};
use pubky_dispatch_client::app::HeldCursor;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::error::TransportError;
use pubky_dispatch_client::testing::{Fault, Router};
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport};
use pubky_dispatch_core::http::ErrorCode;

use crate::common::{draft, request_from, send_request_again, store, World};

/// The world's services, counting every request.
struct Counted {
    inner: Arc<Router>,
    requests: AtomicUsize,
}

impl Transport for Counted {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        self.inner.send(request)
    }
}

/// Where the Dispatch holds `wallet`'s cursor.
fn held_at(w: &World, wallet: &Paykit) -> u64 {
    w.alice.dispatch().app(&wallet.app_id()).cursor
}

/// Alice's wallet after it read a request a second time, which moves its cursor only: the
/// move is deferred. `before_again` runs between the two reads, the first one flushed.
async fn deferred<T>(
    w: &World,
    before_again: impl AsyncFnOnce(&mut Paykit) -> T,
) -> (Paykit, Arc<Counted>, T) {
    let counted = Arc::new(Counted {
        inner: Arc::clone(&w.router),
        requests: AtomicUsize::new(0),
    });
    let mut wallet = w
        .join_through(
            &w.alice,
            "wallet",
            AppScopes::new().pay().build().unwrap(),
            PaykitConfig::default(),
            store(),
            Arc::clone(&counted) as Arc<dyn Transport>,
        )
        .await;
    let mut shop = w.shop().await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let request = request_from(&mut shop, w.alice_id(), draft("0.0004", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.flush().await.unwrap();
    let kept = before_again(&mut wallet).await;
    send_request_again(w, &mut shop, &request).await;
    let held = held_at(w, &wallet);
    wallet.receive(None).await.unwrap();
    assert_eq!(held_at(w, &wallet), held, "the move is deferred");
    (wallet, counted, kept)
}

#[tokio::test]
async fn test_flush_sends_a_deferred_cursor_move() {
    let w = World::new();
    let (mut wallet, counted, ()) = deferred(&w, async |_| ()).await;
    let held = held_at(&w, &wallet);
    wallet.flush().await.unwrap();
    assert!(held_at(&w, &wallet) > held);
    // With no move owed any more, a flush asks nothing.
    let sent = counted.requests.load(Ordering::SeqCst);
    wallet.flush().await.unwrap();
    assert_eq!(counted.requests.load(Ordering::SeqCst), sent);
}

#[tokio::test]
async fn test_flush_keeps_a_cursor_move_it_cannot_send_owed() {
    let w = World::new();
    let (mut wallet, _, ()) = deferred(&w, async |_| ()).await;
    let held = held_at(&w, &wallet);
    w.alice.dispatch().fail_next(Fault::Unreachable {
        path: "/ops".into(),
        after: 0,
    });
    wallet.flush().await.unwrap();
    assert_eq!(held_at(&w, &wallet), held);
    wallet.flush().await.unwrap();
    assert!(held_at(&w, &wallet) > held);
}

#[tokio::test]
async fn test_flush_returns_a_stop_of_the_wallet_met_by_its_cursor_move() {
    let w = World::new();
    let (mut wallet, _, ()) = deferred(&w, async |_| ()).await;
    w.alice.dispatch().fail_next(Fault::Error {
        path: "/ops".into(),
        code: ErrorCode::CertExpired,
        current: serde_json::Value::Null,
    });
    let stopped = wallet.flush().await.unwrap_err();
    assert_eq!(stopped.code(), Some(ErrorCode::CertExpired), "{stopped:?}");
}

#[tokio::test]
async fn test_flush_shows_a_later_restore_how_far_the_wallet_read() {
    // The restore of a backup taken before the last read: with the move sent, the Dispatch
    // shows that the wallet read past it (Dispatch spec 12.4, "The held cursor").
    let w = World::new();
    let (mut wallet, _, backup) = deferred(&w, async |wallet| wallet.backup().await.unwrap()).await;
    wallet.flush().await.unwrap();
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    let verdict = restored.app().restore_held_cursor();
    assert!(
        matches!(verdict, Some(HeldCursor::Ahead { .. })),
        "{verdict:?}"
    );
}
