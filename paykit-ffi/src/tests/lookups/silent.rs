//! Contacts whose Dispatch answers nothing, whichever request of a send it is asked: only their
//! own messages wait (Dispatch spec 11).

use super::*;
use crate::tests::QUEUED;
use pubky_dispatch_client::transport::{FirstSend, Request, Response, Transport};
use std::collections::{BTreeMap, BTreeSet};
use tokio::sync::watch;

mod awaited;

/// The requests a send makes of a contact's Dispatch, in that order.
const ROUTES: [&str; 3] = ["peers", "directory", "inbox"];

/// The requests to contacts whose servers are gone, to their Homeservers and Dispatches.
const GONE: [&str; 2] = ["gone homeserver", "gone dispatch"];

/// A host's transport over which some contacts leave the requests to one route unanswered, and
/// its Homeserver reads.
struct Dispatches {
    inner: Arc<dyn Transport>,
    homes: Arc<dyn HomeserverReader>,
    contacts: Mutex<BTreeSet<String>>,
    route: watch::Sender<&'static str>,
    /// Whether the contacts' servers are gone, those of their Homeservers included: each request
    /// to them ends by its time limit.
    gone: AtomicBool,
    /// Ends the time limit of one such request for each permit.
    time_limits: Semaphore,
    /// How often they were asked, by route.
    asked: Mutex<BTreeMap<String, usize>>,
    /// The requests left unanswered now.
    waiting: AtomicUsize,
}

impl Dispatches {
    /// Wait while `request` is left unanswered.
    async fn answer(&self, request: &Request) -> Result<(), TransportError> {
        let mut path = request.path_and_query.split(['/', '?']).skip(2);
        let (Some(whom), Some(asked)) = (path.next(), path.next()) else {
            return Ok(());
        };
        if !self.contacts.lock().unwrap().contains(whom) {
            return Ok(());
        }
        self.reach(GONE[1]).await?;
        self.count_one(asked);
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let _waiting = Waiting(&self.waiting);
        let mut route = self.route.subscribe();
        let _ = route.wait_for(|silent| *silent != asked).await;
        Ok(())
    }

    /// Reach a contact's server, or wait for the time limit of a request to one that is `gone`.
    async fn reach(&self, gone: &str) -> Result<(), TransportError> {
        if !self.gone.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.count_one(gone);
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let _waiting = Waiting(&self.waiting);
        self.time_limits.acquire().await.unwrap().forget();
        Err(TransportError::Timeout)
    }

    fn count_one(&self, route: &str) {
        *self.asked.lock().unwrap().entry(route.into()).or_default() += 1;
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
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            self.answer(&request).await?;
            self.inner.send(request).await
        })
    }

    fn send_before<'a>(
        &'a self,
        request: Request,
        first: &'a FirstSend,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        Box::pin(async move {
            self.answer(&request).await?;
            self.inner.send_before(request, first).await
        })
    }
}

impl HomeserverReader for Dispatches {
    fn get(
        &self,
        identity: [u8; 32],
        path: String,
        limit_ms: Option<u64>,
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        let of_contact = self.contacts.lock().unwrap().contains(&pubky_id(&identity));
        Box::pin(async move {
            if of_contact {
                self.reach(GONE[0]).await?;
            }
            self.homes.get(identity, path, limit_ms).await
        })
    }
}

/// A wallet, and `count` contacts who take its messages, whose servers it asks through what is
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
        manage_contacts: true,
        ..Default::default()
    };
    let enrolled = enrolled_wallet(world, root, account.clone(), scopes, None);
    let (_, wallet, app_id, _) = Box::pin(enrolled).await?;
    let own = crate::fixed(wallet.identity().await?, "identity")?;
    wallet.shutdown().await?;
    let mut host = Arc::into_inner(configured_host(world, root, account, None)).unwrap();
    let dispatches = Arc::new(Dispatches {
        inner: host.transport.clone(),
        homes: host.home.clone(),
        contacts: Mutex::default(),
        route: watch::Sender::new(""),
        gone: AtomicBool::new(false),
        time_limits: Semaphore::new(0),
        asked: Mutex::default(),
        waiting: AtomicUsize::new(0),
    });
    host.transport = dispatches.clone();
    host.home = dispatches.clone();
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
    let (flushing, places) = (flush(&wallet), count.min(PEERS_ASKED_AT_ONCE));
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
        soon(delivered(&wallet, sent.msg_id)).await?;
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

/// The user adds more contacts than are asked at a time to send again, and none answers. A flush
/// ends all the same, and so does one with a message to another contact. Once they answer, each
/// was asked once.
async fn asks_to_new_contacts_hold_up_no_flush(world: &World) -> TestResult {
    const ADDED: usize = PEERS_ASKED_AT_ONCE / 2 + 4;
    let root = tempfile::tempdir()?;
    let opened = with_contacts(world, root.path(), ADDED);
    let (wallet, dispatches, host, contacts) = Box::pin(opened).await?;
    let (peer, mut payer) = Box::pin(contact(world, &host, &wallet)).await?;
    dispatches.silence(ROUTES[0]);
    for contact in &contacts {
        soon(wallet.keep_peer((*contact).into())).await?;
    }
    dispatches.asked(ROUTES[0], PEERS_ASKED_AT_ONCE / 2).await;
    soon(wallet.flush()).await?;
    soon(wallet.publish_list_to(peer.into(), list("lno1peer"))).await?;
    soon(wallet.flush()).await?;
    received(&mut payer, "paykit.private_payment_list", 1).await?;
    dispatches.asked(ROUTES[0], PEERS_ASKED_AT_ONCE / 2).await;

    dispatches.silence("");
    for route in ROUTES {
        dispatches.asked(route, ADDED).await;
    }
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_asks_to_new_contacts_hold_up_no_flush() {
    run(Backend::Scripted, asks_to_new_contacts_hold_up_no_flush);
}

/// While a new contact's Dispatch leaves the ask to send again unanswered, a request to that
/// contact answers with its batch accepted, and goes once they answer.
async fn ask_to_a_new_contact_holds_up_no_request(
    world: &World,
    route: &'static str,
) -> TestResult {
    let root = tempfile::tempdir()?;
    let opened = with_contacts(world, root.path(), 1);
    let (wallet, dispatches, _host, contacts) = Box::pin(opened).await?;
    dispatches.silence(route);
    soon(wallet.keep_peer(contacts[0].into())).await?;
    dispatches.asked(route, 1).await;
    let sent = soon(ask(&wallet, contacts[0], "meanwhile")).await??;
    assert_eq!(sent.delivery, QUEUED);
    assert!(sent.request.is_some());
    dispatches.asked(route, 1).await;

    dispatches.silence("");
    soon(delivered(&wallet, sent.msg_id)).await?;
    dispatches.asked("inbox", 2).await;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_ask_to_a_new_contact_holds_up_no_request_to_them() {
    for route in ROUTES {
        run(Backend::Scripted, async move |world: &World| {
            ask_to_a_new_contact_holds_up_no_request(world, route).await
        });
    }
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

/// A flush to 47 contacts whose servers are gone, as an earlier one found, makes two requests to
/// each, to its Homeserver and then to its Dispatch, those to all of them at once: it ends once
/// two time limits went by, one after the other. The sends of a flush that is cancelled go on
/// the same way. Before the first of these limits is over, another contact has the request the
/// user sends it and the list of a second flush. A shutdown ends the requests under way at once.
/// Once the contacts are back, each gets its list, once.
async fn gone_contacts_end_a_flush(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let opened = with_contacts(world, root.path(), 47);
    let (mut wallet, servers, host, contacts) = Box::pin(opened).await?;
    let app_id = wallet.app_id().await?;
    let (peer, mut payer) = Box::pin(contact(world, &host, &wallet)).await?;
    for payload in ["lno1first", "lno1second"] {
        for contact in &contacts {
            soon(wallet.publish_list_to((*contact).into(), list(payload))).await?;
        }
        if payload == "lno1first" {
            soon(wallet.flush()).await?;
            servers.asked("inbox", 47).await;
        }
    }
    world.advance_ms(DOC_CACHE_MS);
    servers.gone.store(true, Ordering::SeqCst);
    servers.time_limits.add_permits(2 * 47);
    soon(wallet.flush()).await?;

    for (earlier, cancelled) in [(47, false), (2 * 47, true)] {
        let flushing = flush(&wallet);
        for (route, gone) in GONE.into_iter().enumerate() {
            servers.asked(gone, earlier + 47).await;
            if (cancelled, route) == (false, 0) {
                let began = world.now_ms();
                let sent = soon(ask(&wallet, peer, "meanwhile")).await??;
                soon(delivered(&wallet, sent.msg_id)).await?;
                soon(wallet.publish_list_to(peer.into(), list("lno1peer"))).await?;
                let _going_on = flush(&wallet);
                received(&mut payer, "paykit.private_payment_list", 1).await?;
                assert_eq!(world.now_ms(), began);
                servers.asked(gone, earlier + 47).await;
            }
            if cancelled {
                flushing.abort();
            } else {
                assert!(!flushing.is_finished());
            }
            servers.time_limits.add_permits(47);
        }
        match soon(flushing).await {
            Ok(ended) => ended?,
            Err(error) => assert!(cancelled && error.is_cancelled(), "{error}"),
        }
        soon(all_ended(wallet.senders.under_way())).await;
    }

    let flushing = flush(&wallet);
    servers.asked(GONE[0], 4 * 47).await;
    soon(wallet.shutdown()).await?;
    let ended = soon(flushing).await?;
    assert!(matches!(ended, Err(WalletError::Closed)), "{ended:?}");
    servers.left().await;
    wallet = host.load(app_id).await?;

    servers.gone.store(false, Ordering::SeqCst);
    for _ in 0..2 {
        soon(wallet.flush()).await?;
        servers.asked("inbox", 2 * 47).await;
        servers.asked(GONE[1], 3 * 47).await;
    }
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_gone_contacts_end_a_flush_after_two_requests_each() {
    run(Backend::Scripted, gone_contacts_end_a_flush);
}
