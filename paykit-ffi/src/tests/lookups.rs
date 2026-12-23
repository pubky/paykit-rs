//! A contact whose Homeserver doesn't answer holds up no other wallet call while it is looked
//! up (Dispatch spec 4.3, 11).

use super::{
    method::Account,
    wallet::{configured_host, configured_shop_seller, enrolled_wallet, joined, receive, run},
    TestResult,
};
use crate::{
    NativeWallet, PaymentDecision, PaymentOptions, PaymentOutcome, PrivateListEndpoint, RequestId,
    WalletError, WalletScopes,
};
use paykit_lib::{
    Asset, Decimal, PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload,
    PaymentReference,
};
use paykit_sdk::{AppScopes, RequestDestination, RequestDraft};
use pubky_dispatch_client::{
    app::{AppEvent, HomeserverReader},
    transport::{BoxFuture, TransportError},
};
use pubky_dispatch_harness::{Backend, World};
use std::{
    collections::BTreeMap,
    future::Future,
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{sync::Semaphore, task::JoinHandle};

/// Homeservers of which those of `silent` answer nothing until the test lets them.
struct Homes {
    inner: Arc<dyn HomeserverReader>,
    silent: [[u8; 32]; 2],
    asked: AtomicUsize,
    /// The reads under way at the silent ones.
    waiting: AtomicUsize,
    /// Lets one read through for each permit, and every one once it is closed.
    gate: Semaphore,
}

/// Notes the end of a read, also of one that is dropped.
struct Waiting<'a>(&'a AtomicUsize);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl HomeserverReader for Homes {
    fn get(
        &self,
        identity: [u8; 32],
        path: String,
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        Box::pin(async move {
            if self.silent.contains(&identity) {
                self.waiting.fetch_add(1, Ordering::SeqCst);
                let _waiting = Waiting(&self.waiting);
                self.asked.fetch_add(1, Ordering::SeqCst);
                if let Ok(permit) = self.gate.acquire().await {
                    permit.forget();
                }
            }
            self.inner.get(identity, path).await
        })
    }
}

impl Homes {
    /// Wait until the silent Homeservers were asked `times` in all.
    async fn asked(&self, times: usize) {
        soon(async {
            while self.asked.load(Ordering::SeqCst) < times {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        assert_eq!(self.asked.load(Ordering::SeqCst), times);
    }

    /// Wait until no read of a silent Homeserver is under way.
    async fn left(&self) {
        soon(async {
            while self.waiting.load(Ordering::SeqCst) > 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
    }
}

/// Await `call`, failing the test instead of hanging when it waits for a silent Homeserver.
async fn soon<T>(call: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), call)
        .await
        .expect("the call waited for a silent Homeserver")
}

/// A wallet that pays, requests and swaps, opened on `root`, and two contacts with silent
/// Homeservers.
async fn opened(
    world: &World,
    root: &Path,
) -> Result<(Arc<NativeWallet>, Arc<Homes>, Arc<crate::WalletHost>), Box<dyn std::error::Error>> {
    let silent = [
        world.identity("silent")?.public(),
        world.identity("silent too")?.public(),
    ];
    let account = Arc::new(Account::open(root, world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        request: true,
        swap: true,
        ..Default::default()
    };
    let enrolled = enrolled_wallet(world, root, account.clone(), scopes, None);
    let (_, wallet, app_id, _) = Box::pin(enrolled).await?;
    wallet.shutdown().await?;
    let mut host = Arc::into_inner(configured_host(world, root, account, None)).unwrap();
    let homes = Arc::new(Homes {
        inner: host.home.clone(),
        silent,
        asked: AtomicUsize::new(0),
        waiting: AtomicUsize::new(0),
        gate: Semaphore::new(0),
    });
    host.home = homes.clone();
    let host = Arc::new(host);
    let wallet = host.load(app_id).await?;
    while Box::pin(wallet.receive()).await?.more {}
    Ok((wallet, homes, host))
}

fn list(payload: &str) -> Vec<PrivateListEndpoint> {
    vec![PrivateListEndpoint {
        identifier: "btc-lightning-bolt12".into(),
        payload: payload.into(),
        single_use: false,
    }]
}

/// Start a flush and leave it under way.
fn flush(wallet: &Arc<NativeWallet>) -> JoinHandle<Result<bool, WalletError>> {
    let wallet = wallet.clone();
    tokio::spawn(async move { wallet.flush().await })
}

/// Sharing a list with a contact whose Homeserver is silent asks nothing of it. While a flush
/// looks the contact up, the wallet shows its payments, changes its lists, receives a request
/// and pays it, and so it does while the same flush looks up a contact added meanwhile.
async fn contact_lookups_hold_up_no_call(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, homes, host) = Box::pin(opened(world, root.path())).await?;
    let seller = configured_shop_seller(world, &host, Default::default());
    let (shop, mut seller) = Box::pin(seller).await?;
    let buyer = world.identity("buyer")?.public();
    Box::pin(receive(&mut seller)).await?;
    seller.app_mut().allow_connect(&buyer).await?;
    wallet.allow_connect(shop.public().into()).await?;

    let to = || Vec::from(homes.silent[0]);
    soon(wallet.publish_list_to(to(), list("lno1first"))).await?;
    homes.asked(0).await;
    let flushing = flush(&wallet);
    homes.asked(1).await;

    assert!(soon(wallet.payments()).await?.is_empty());
    soon(wallet.publish_list_to(to(), list("lno1second"))).await?;
    soon(wallet.withdraw_list_from(to())).await?;
    let draft = RequestDraft::new(
        PaymentAmount {
            asset: Asset::new("btc")?,
            value: Decimal::new("7")?,
        },
        PaymentReference::new("meanwhile")?,
        RequestDestination::Endpoints(BTreeMap::from([(
            PaymentEndpointIdentifier::new("btc-lightning-bolt11")?,
            PaymentEndpointPayload::new("lnbc1meanwhile")?,
        )])),
    );
    let sent = Box::pin(seller.send_request(buyer, draft)).await?;
    let request: RequestId = sent.request.ok_or("missing request")?.into();
    while soon(Box::pin(wallet.receive())).await?.more {}
    let paying = Box::pin(wallet.pay_request(request, PaymentOptions::default()));
    let PaymentDecision::Outcome { outcome } = soon(paying).await?.decision else {
        return Err("the request was not paid".into());
    };
    assert!(matches!(outcome, PaymentOutcome::Paid { .. }));
    assert_eq!(soon(wallet.payments()).await?.len(), 1);
    assert!(!flushing.is_finished());
    homes.asked(1).await;

    // The first Homeserver answers: there is no such contact. The flush looks up the contact
    // added meanwhile, and nobody waits for that either.
    let added = homes.silent[1].into();
    soon(wallet.publish_list_to(added, list("lno1third"))).await?;
    homes.gate.add_permits(1);
    homes.asked(2).await;
    assert_eq!(soon(wallet.payments()).await?.len(), 1);
    assert!(!flushing.is_finished());
    // It ends its pass once that one answers, and asks neither again.
    homes.gate.close();
    assert!(!soon(flushing).await??);
    homes.asked(2).await;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_hold_up_no_other_call() {
    run(Backend::Scripted, contact_lookups_hold_up_no_call);
    run(Backend::Service, contact_lookups_hold_up_no_call);
}

/// A contact whose Homeserver was silent before holds up no other flush: while one looks it up
/// again, another sends a new contact's first list at once, and says that a list is left. The
/// first flush then ends the pass.
async fn contact_lookups_hold_up_no_flush(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, homes, host) = Box::pin(opened(world, root.path())).await?;
    let payer = joined(
        world,
        &host,
        "payer",
        AppScopes::new().pay(),
        Default::default(),
    );
    let (peer, mut payer) = Box::pin(payer).await?;
    let publisher = crate::fixed(wallet.identity().await?, "identity")?;
    Box::pin(payer.allow_connect(&publisher)).await?;
    Box::pin(receive(&mut payer)).await?;
    soon(wallet.publish_list_to(homes.silent[0].into(), list("lno1away"))).await?;
    homes.gate.add_permits(1);
    while soon(wallet.flush()).await? {}
    homes.asked(1).await;

    let flushing = flush(&wallet);
    homes.asked(2).await;
    soon(wallet.publish_list_to(peer.public().into(), list("lno1new"))).await?;
    assert!(soon(wallet.flush()).await?);
    homes.asked(2).await;
    assert!(!flushing.is_finished());
    let read = Box::pin(payer.receive(None)).await?.report;
    let lists = read.events.iter().filter(|event| {
        matches!(event, AppEvent::MessageReceived { kind, .. } if kind == "paykit.private_payment_list")
    });
    assert_eq!(lists.count(), 1);

    homes.gate.close();
    assert!(!soon(flushing).await??);
    homes.asked(2).await;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_hold_up_no_other_flush() {
    run(Backend::Scripted, contact_lookups_hold_up_no_flush);
    run(Backend::Service, contact_lookups_hold_up_no_flush);
}

/// The provider of a swap request that waits for its reply grant is looked up in the same way.
async fn provider_lookups_hold_up_no_call(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, homes, _) = Box::pin(opened(world, root.path())).await?;
    let provider = pubky_dispatch_core::enc::pubky_id(&homes.silent[0]);
    wallet
        .swap_request_list(provider, None, None, false)
        .await?;
    homes.asked(0).await;
    let flushing = flush(&wallet);
    homes.asked(1).await;
    assert!(soon(wallet.payments()).await?.is_empty());
    assert!(!flushing.is_finished());
    homes.gate.close();
    assert!(!soon(flushing).await??);
    homes.asked(1).await;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_of_swap_providers_hold_up_no_call() {
    run(Backend::Scripted, provider_lookups_hold_up_no_call);
    run(Backend::Service, provider_lookups_hold_up_no_call);
}

/// A lookup ends with the host that stops waiting for it, and with the wallet that shuts down
/// or leaves.
async fn lookups_end_with_their_call(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, homes, host) = Box::pin(opened(world, root.path())).await?;
    let to = homes.silent[0].into();
    soon(wallet.publish_list_to(to, list("lno1example"))).await?;
    let flushing = flush(&wallet);
    homes.asked(1).await;
    // A host that stops waiting, as a cancelled coroutine does.
    flushing.abort();
    assert!(flushing.await.unwrap_err().is_cancelled());
    homes.left().await;
    // The list is still queued, and the next flush looks its recipient up again.
    let flushing = flush(&wallet);
    homes.asked(2).await;
    let app_id = wallet.app_id().await?;
    soon(wallet.shutdown()).await?;
    let ended = soon(flushing).await?;
    assert!(matches!(ended, Err(WalletError::Closed)), "{ended:?}");
    homes.left().await;
    // So it is once the wallet is opened again.
    let wallet = host.load(app_id).await?;
    let flushing = flush(&wallet);
    homes.asked(3).await;
    soon(wallet.clone().leave_dispatch(1_000)).await?;
    let ended = soon(flushing).await?;
    assert!(matches!(ended, Err(WalletError::Closed)), "{ended:?}");
    homes.left().await;
    Ok(())
}

#[test]
fn test_lookups_end_with_their_call() {
    run(Backend::Scripted, lookups_end_with_their_call);
    run(Backend::Service, lookups_end_with_their_call);
}
