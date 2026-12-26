//! A newer version of a Private Payment List takes the place of the one before it, which is
//! never sent then. One that never left doesn't stay queued; one that may have left does, until
//! the client gives it up (Paykit spec 8.4, Dispatch spec 11).

use crate::common::{receive_and_send, store, World};
use crate::list_reads::ReadStore;
use crate::publishing::{
    contacts_shop, lists_signed_to, offered, pays, queued, target, version, HALF_LIFETIME_MS,
};
use paykit_sdk::{AppScopes, PaykitConfig};
use pubky_dispatch_client::app::{AppEvent, SENT_RETENTION_MS};
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport};
use pubky_dispatch_client::TransportError;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Whether `events` tell the end of a message's delivery.
fn tells_an_end(events: &[AppEvent]) -> bool {
    events.iter().any(|event| {
        matches!(
            event,
            AppEvent::MessageUndelivered { .. } | AppEvent::DeliveryUnknown { .. }
        )
    })
}

/// A contact whose messages the host holds, and one whose servers can't be found.
#[tokio::test]
async fn test_lists_replaced_before_they_left_dont_stay_queued() {
    for held in [true, false] {
        let w = World::new();
        let mut buyer = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let payer = if held {
            shop.app_mut().invite(&buyer.identity()).await.unwrap();
            shop.app_mut().hold_queued(&buyer.identity()).await.unwrap();
            buyer.identity()
        } else {
            let gone = w.signer("gone", "https://gone.example");
            gone.identity().public()
        };
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap();
        let record = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
        for signed in 2..=4 {
            w.clock.advance_ms(HALF_LIFETIME_MS + 1);
            let read = receive_and_send(&mut shop).await;
            assert!(!tells_an_end(&read.report.events), "held {held}");
            assert_eq!(w.record_writes(&w.bob, &record), signed, "held {held}");
            assert_eq!(queued(&shop).await, 1, "held {held}, version {signed}");
        }
        shop.publish_list_to(payer, offered("lno1changed"))
            .await
            .unwrap();
        assert_eq!(queued(&shop).await, 1, "held {held}");
        assert!(!tells_an_end(
            &receive_and_send(&mut shop).await.report.events
        ));
        if held {
            // The one that stays is the newest, which the contact then gets alone.
            shop.app_mut().release_queued(&payer).await.unwrap();
            receive_and_send(&mut shop).await;
            assert_eq!(
                lists_signed_to(&shop, &payer).await,
                [(version(5), vec!["lno1changed".to_owned()])]
            );
            buyer.receive(None).await.unwrap();
            assert!(pays(&w, &mut buyer).await);
        }
    }
}

/// A host queues new lists for many contacts before it sends them. Each reads the store as
/// often as the first, however many are queued by then.
#[tokio::test]
async fn test_lists_replaced_after_delivery_read_no_more_for_a_longer_queue() {
    let w = World::new();
    let reads = Arc::new(ReadStore::default());
    let mut shop = contacts_shop(&w, reads.clone()).await;
    let mut contacts = Vec::new();
    for n in 0..8 {
        let name = format!("contact{n}");
        let signer = w.signer(&name, &format!("https://{name}.example"));
        let scopes = AppScopes::new().pay().build().unwrap();
        let mut wallet = w.join(&signer, "wallet", scopes).await;
        wallet.app_mut().invite(&shop.identity()).await.unwrap();
        let payer = wallet.identity();
        shop.app_mut().invite(&payer).await.unwrap();
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap();
        contacts.push(payer);
    }
    assert_eq!(queued(&shop).await, 0);
    shop.send_apart(true);
    let mut counts = Vec::new();
    for payer in &contacts {
        reads.take();
        shop.publish_list_to(*payer, offered("lno1changed"))
            .await
            .unwrap();
        counts.push(reads.take().len());
    }
    assert_eq!(queued(&shop).await, contacts.len());
    let first = counts[0];
    assert!(
        first > 0 && counts.iter().all(|count| *count == first),
        "{counts:?}"
    );
}

/// The app's requests, of which a message to a contact never gets an answer.
struct SilentInbox {
    inner: Arc<dyn Transport>,
    asked: AtomicBool,
}

impl SilentInbox {
    /// Wait until a message was handed over.
    async fn asked(&self) {
        while !self.asked.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    }
}

impl Transport for SilentInbox {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        if request.path_and_query.contains("/inbox?") {
            self.asked.store(true, Ordering::SeqCst);
            return Box::pin(std::future::pending());
        }
        self.inner.send(request)
    }
}

/// The contact may hold a version that was tried without an answer, or was being sent when the
/// app was closed. It stays queued beside the newer one, is never tried again, and is told as
/// unknown when the client gives it up.
#[tokio::test]
async fn test_lists_replaced_after_they_may_have_left_keep_their_delivery() {
    for being_sent in [true, false] {
        Box::pin(list_that_may_have_left(being_sent)).await;
    }
}

async fn list_that_may_have_left(being_sent: bool) {
    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let storage = store();
    let router = Arc::clone(&w.router) as Arc<dyn Transport>;
    let silent = Arc::new(SilentInbox {
        inner: Arc::clone(&router),
        asked: AtomicBool::new(false),
    });
    let transport = if being_sent {
        Arc::clone(&silent) as Arc<dyn Transport>
    } else {
        router
    };
    let scopes = AppScopes::new().request().build().unwrap();
    let config = PaykitConfig::default();
    let mut shop = w
        .join_through(&w.bob, "shop", scopes, config, storage.clone(), transport)
        .await;
    shop.app_mut().invite(&payer).await.unwrap();
    if being_sent {
        tokio::select! {
            answered = shop.publish_list_to(payer, offered("lno1first")) => {
                panic!("its message gets no answer: {answered:?}")
            }
            () = silent.asked() => {}
        }
        let app_id = shop.app_id();
        drop(shop);
        let clock = Arc::clone(&w.clock);
        shop = w.load_on_clock(&w.bob, storage, app_id, clock).await;
    } else {
        w.alice.dispatch().fail_next(Fault::Unanswered {
            path: "/inbox".into(),
            after: 0,
        });
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap();
    }
    let tried = shop.app().queued_messages("paykit").await.unwrap();
    let [tried] = tried.as_slice() else {
        panic!("expected the tried list: {tried:?}")
    };
    let stays = async |shop: &paykit_sdk::Paykit| {
        let queued = shop.app().queued_messages("paykit").await.unwrap();
        queued.iter().any(|q| q.msg_id == tried.msg_id)
    };
    shop.publish_list_to(payer, offered("lno1second"))
        .await
        .unwrap();
    let read = receive_and_send(&mut shop).await;
    assert!(!tells_an_end(&read.report.events));
    assert!(stays(&shop).await, "being sent {being_sent}");
    assert_eq!(
        lists_signed_to(&shop, &payer).await,
        [(version(2), vec!["lno1second".to_owned()])]
    );
    w.clock.advance_ms(SENT_RETENTION_MS + 1);
    receive_and_send(&mut shop).await;
    assert!(!stays(&shop).await);
    let next = shop.receive(None).await.unwrap();
    assert!(next.report.events.iter().any(|event| matches!(
        event,
        AppEvent::DeliveryUnknown { msg_id, .. } if *msg_id == tried.msg_id
    )));
}
