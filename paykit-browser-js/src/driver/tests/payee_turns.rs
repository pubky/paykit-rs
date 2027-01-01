//! Calls of the SDK's own wallet that ask a payee's Homeserver, which answers when the test says.

use super::payments::Payer;
use super::*;
use paykit_sdk::{AppEnv, PayOptions, RequestStatus, ShownDestination};
use pubky_dispatch_client::app::{HomeserverReader, DOC_CACHE_MS};
use pubky_dispatch_client::transport::TransportError;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Homeservers that answer no read of the payee's files while they are held.
struct Slow {
    inner: Arc<dyn HomeserverReader>,
    payee: [u8; 32],
    held: AtomicBool,
    asked: AtomicUsize,
}

impl HomeserverReader for Slow {
    fn get(
        &self,
        identity: [u8; 32],
        path: String,
        limit_ms: Option<u64>,
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        Box::pin(async move {
            if identity == self.payee {
                self.asked.fetch_add(1, Ordering::SeqCst);
                while self.held.load(Ordering::SeqCst) {
                    tokio::task::yield_now().await;
                }
            }
            self.inner.get(identity, path, limit_ms).await
        })
    }
}

/// A payer whose copy of the payee's `identity.json` is too old to pay by, and the Homeserver that
/// has the newer one.
async fn payer() -> (Payer, Arc<Slow>) {
    let mut p = Payer::new().await;
    let env = p.world.env();
    let slow = Arc::new(Slow {
        inner: Arc::clone(&env.homeserver),
        payee: p.world.request.payee,
        held: AtomicBool::new(true),
        asked: AtomicUsize::new(0),
    });
    let homeserver = Arc::clone(&slow) as Arc<_>;
    p.reopen_on(AppEnv { homeserver, ..env }).await;
    p.world.clock().advance_ms(DOC_CACHE_MS);
    (p, slow)
}

impl Slow {
    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }

    fn answer(&self) {
        self.held.store(false, Ordering::SeqCst);
    }
}

fn preview(p: &Payer) -> JoinHandle<Result<Vec<ShownDestination>, WalletError>> {
    let request = p.world.request;
    let preview = p.driver.with_payee(move |wallet| {
        Box::pin(async move {
            let options = PayOptions::default();
            Ok(wallet
                .request_destination_preview(&request, options)
                .await?)
        })
    });
    tokio::spawn(preview)
}

/// A call that is done by now, with no time passed.
async fn status_at_once(p: &Payer) -> RequestStatus {
    let request = p.world.request;
    let read = p
        .driver
        .read(move |wallet| Box::pin(async move { Ok(wallet.request(&request).await?) }));
    let read = tokio::spawn(read);
    p.host.runtime.settled().await;
    assert!(read.is_finished(), "the payee holds up the call");
    read.await.unwrap().unwrap().status
}

#[tokio::test]
async fn test_driver_slow_payee_holds_up_no_other_call() {
    let (p, slow) = payer().await;
    let shown = preview(&p);
    p.host.runtime.settled().await;
    assert_eq!(slow.asked(), 1);
    assert_eq!(status_at_once(&p).await, RequestStatus::Open);
    let paying = p.pay().await;
    assert_eq!(status_at_once(&p).await, RequestStatus::Open);
    assert!(!shown.is_finished() && !paying.is_finished());
    assert_eq!(p.host.method.paid_for(), []);

    slow.answer();
    p.host.runtime.settled().await;
    assert_eq!(shown.await.unwrap().unwrap().len(), 1);
    p.host.answer(Ok(paid())).await;
    let outcome = told(paying).await;
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

#[tokio::test]
async fn test_driver_two_payments_of_one_request_hand_off_once() {
    let (p, slow) = payer().await;
    let payments = [p.pay().await, p.pay().await];
    assert!(payments.iter().all(|paying| !paying.is_finished()));
    slow.answer();
    p.host.runtime.settled().await;
    p.host.answer(Ok(paid())).await;
    let mut made = 0;
    for paying in payments {
        let outcome = paying.await.unwrap().unwrap().outcome;
        made += usize::from(matches!(outcome, Ok(PayOutcome::Paid { .. })));
    }
    assert_eq!((made, p.host.method.paid_for().len()), (1, 1));
    assert_eq!(p.status().await, RequestStatus::Paid);
}

#[tokio::test]
async fn test_driver_payment_ended_while_its_payee_is_asked_writes_nothing() {
    let (mut p, slow) = payer().await;
    let dropped = p.pay().await;
    dropped.abort();
    assert!(dropped.await.unwrap_err().is_cancelled());
    let closed = p.pay().await;
    let shown = preview(&p);
    p.host.runtime.settled().await;
    assert_eq!(slow.asked(), 2);
    p.reopen_on(p.world.env()).await;
    assert_eq!(refused(closed.await.unwrap()), "Closed");
    assert_eq!(refused(shown.await.unwrap()), "Closed");
    let held = p
        .driver
        .read(|wallet| Box::pin(async move { Ok(wallet.payments().await?.len()) }));
    assert_eq!(held.await.unwrap(), 0);
    assert_eq!(p.host.method.paid_for(), []);
    assert_eq!(p.status().await, RequestStatus::Open);
}

#[tokio::test]
async fn test_driver_payment_of_an_app_removed_while_its_payee_is_asked_is_refused() {
    let (p, slow) = payer().await;
    let paying = p.pay().await;
    p.world.remove(p.app);
    let met = p.driver.call(|wallet| {
        Box::pin(async move {
            wallet.app_mut().invite(&[9; 32]).await?;
            Ok(())
        })
    });
    assert!(met.await.is_err());
    slow.answer();
    let refusal = paying.await.unwrap().unwrap().outcome.unwrap_err();
    assert_eq!(refusal.failure().unwrap().code, "app_removed");
    assert_eq!(p.host.method.paid_for(), []);
}
