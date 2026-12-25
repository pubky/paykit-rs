//! Contacts whose Dispatch answers nothing, whichever request of a send it is asked: only their
//! own messages wait (Dispatch spec 11).

use super::*;
use pubky_dispatch_client::transport::{FirstSend, Request, Response, Transport};
use std::collections::{BTreeMap, BTreeSet};
use tokio::sync::watch;

/// The requests a send makes of a contact's Dispatch, in that order.
const ROUTES: [&str; 3] = ["peers", "directory", "inbox"];

/// A host's transport over which some contacts leave the requests to one route unanswered.
struct Dispatches {
    inner: Arc<dyn Transport>,
    contacts: Mutex<BTreeSet<String>>,
    route: watch::Sender<&'static str>,
    /// How often they were asked, by route.
    asked: Mutex<BTreeMap<String, usize>>,
    /// The requests left unanswered now.
    waiting: AtomicUsize,
}

impl Dispatches {
    /// Wait while `request` is left unanswered.
    async fn answer(&self, request: &Request) {
        let mut path = request.path_and_query.split(['/', '?']).skip(2);
        let (Some(whom), Some(asked)) = (path.next(), path.next()) else {
            return;
        };
        if !self.contacts.lock().unwrap().contains(whom) {
            return;
        }
        *self.asked.lock().unwrap().entry(asked.into()).or_default() += 1;
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let _waiting = Waiting(&self.waiting);
        let mut route = self.route.subscribe();
        let _ = route.wait_for(|silent| *silent != asked).await;
    }

    fn silence(&self, route: &'static str) {
        self.route.send_replace(route);
    }

    fn count(&self, route: &str) -> usize {
        let asked = self.asked.lock().unwrap();
        asked.get(route).copied().unwrap_or_default()
    }

    /// Wait until `route` was asked `times` in all.
    async fn asked(&self, route: &str, times: usize) {
        soon(async {
            while self.count(route) < times {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        assert_eq!(self.count(route), times, "{route}");
    }

    /// Wait until no request is left unanswered.
    async fn left(&self) {
        soon(async {
            while self.waiting.load(Ordering::SeqCst) > 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
    }
}

impl Transport for Dispatches {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            self.answer(&request).await;
            self.inner.send(request).await
        })
    }

    fn send_before<'a>(
        &'a self,
        request: Request,
        first: &'a FirstSend,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        Box::pin(async move {
            self.answer(&request).await;
            self.inner.send_before(request, first).await
        })
    }
}

/// A wallet, and `count` contacts who take its messages, whose Dispatch it asks through what is
/// returned.
async fn with_contacts(
    world: &World,
    root: &Path,
    count: usize,
) -> TestResult<(
    Arc<NativeWallet>,
    Arc<Dispatches>,
    Arc<crate::WalletHost>,
    Vec<[u8; 32]>,
)> {
    let account = Arc::new(Account::open(root, world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        request: true,
        ..Default::default()
    };
    let enrolled = enrolled_wallet(world, root, account.clone(), scopes, None);
    let (_, wallet, app_id, _) = Box::pin(enrolled).await?;
    let own = crate::fixed(wallet.identity().await?, "identity")?;
    wallet.shutdown().await?;
    let mut host = Arc::into_inner(configured_host(world, root, account, None)).unwrap();
    let dispatches = Arc::new(Dispatches {
        inner: host.transport.clone(),
        contacts: Mutex::default(),
        route: watch::Sender::new(""),
        asked: Mutex::default(),
        waiting: AtomicUsize::new(0),
    });
    host.transport = dispatches.clone();
    let host = Arc::new(host);
    let wallet = host.load(app_id).await?;
    while Box::pin(wallet.receive()).await?.more {}
    let mut contacts = Vec::new();
    for n in 0..count {
        let (name, scopes) = (format!("contact-{n}"), AppScopes::new().pay());
        let contact = joined(world, &host, &name, scopes, Default::default());
        let (contact, mut app) = Box::pin(contact).await?;
        Box::pin(app.allow_connect(&own)).await?;
        contacts.push(contact.public());
    }
    let ids = contacts.iter().map(pubky_id);
    dispatches.contacts.lock().unwrap().extend(ids);
    Ok((wallet, dispatches, host, contacts))
}

/// `count` contacts leave each request of a send unanswered, one after the other. Meanwhile the
/// wallet receives a request, shows what it would pay and pays it, resumes its payments and asks
/// another contact for a payment, and nobody is asked again. Once they answer, each has its list.
async fn silent_dispatches_hold_up_no_call(world: &World, count: usize) -> TestResult {
    let root = tempfile::tempdir()?;
    let opened = with_contacts(world, root.path(), count);
    let (wallet, dispatches, host, contacts) = Box::pin(opened).await?;
    let mut seller = Box::pin(shop(world, &host, &wallet)).await?;
    let (peer, mut payer) = Box::pin(contact(world, &host, &wallet)).await?;
    for contact in &contacts {
        soon(wallet.publish_list_to((*contact).into(), list("lno1away"))).await?;
    }
    dispatches.silence(ROUTES[0]);
    let (flushing, places) = (flush(&wallet), count.min(32));
    for (paid, route) in ROUTES.into_iter().enumerate() {
        dispatches.silence(route);
        dispatches.asked(route, places).await;

        let request = Box::pin(requested(&mut seller, &wallet, route)).await?;
        let shown = wallet.request_destination_preview(request.clone(), Default::default());
        assert_eq!(soon(Box::pin(shown)).await?.len(), 1);
        pay(wallet.clone(), request).await;
        assert_eq!(soon(wallet.payments()).await?.len(), paid + 1);
        soon(wallet.resume_payments()).await?;
        let sent = soon(ask(&wallet, peer, route)).await??;
        assert!(matches!(sent.delivery, MessageDelivery::Accepted { .. }));
        received(&mut payer, "paykit.payment_request", 1).await?;

        assert!(!flushing.is_finished());
        dispatches.asked(route, places).await;
    }
    dispatches.silence("");
    soon(flushing).await??;
    for route in ROUTES {
        dispatches.asked(route, count).await;
    }
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_silent_dispatches_hold_up_no_call() {
    run(Backend::Scripted, async |world: &World| {
        silent_dispatches_hold_up_no_call(world, 47).await
    });
    run(Backend::Service, async |world: &World| {
        silent_dispatches_hold_up_no_call(world, 2).await
    });
}

/// A wallet that shuts down, or leaves, while a contact's Dispatch leaves a request unanswered
/// ends it at once. After a shutdown the message is still queued, and goes once with the first
/// flush after the wallet is opened again.
async fn requests_end_with_the_wallet(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let opened = with_contacts(world, root.path(), 1);
    let (mut wallet, dispatches, host, contacts) = Box::pin(opened).await?;
    let app_id = wallet.app_id().await?;
    soon(wallet.publish_list_to(contacts[0].into(), list("lno1first"))).await?;
    for route in ROUTES {
        dispatches.silence(route);
        let asked = dispatches.count(route);
        let flushing = flush(&wallet);
        dispatches.asked(route, asked + 1).await;
        soon(wallet.shutdown()).await?;
        let ended = soon(flushing).await?;
        assert!(matches!(ended, Err(WalletError::Closed)), "{ended:?}");
        dispatches.left().await;
        wallet = host.load(app_id.clone()).await?;
    }
    dispatches.silence("");
    let asked = dispatches.count("inbox");
    for _ in 0..2 {
        soon(wallet.flush()).await?;
        dispatches.asked("inbox", asked + 1).await;
    }

    soon(wallet.publish_list_to(contacts[0].into(), list("lno1second"))).await?;
    dispatches.silence("inbox");
    let flushing = flush(&wallet);
    dispatches.asked("inbox", asked + 2).await;
    soon(wallet.clone().leave_dispatch(1_000)).await?;
    let ended = soon(flushing).await?;
    assert!(matches!(ended, Err(WalletError::Closed)), "{ended:?}");
    dispatches.left().await;
    Ok(())
}

#[test]
fn test_lookups_silent_dispatch_ends_with_the_wallet() {
    run(Backend::Scripted, requests_end_with_the_wallet);
    run(Backend::Service, requests_end_with_the_wallet);
}
