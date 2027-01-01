//! A contact whose Homeserver doesn't answer holds up no other wallet call while it is looked
//! up (Dispatch spec 4.3, 11).

use super::{
    delivered,
    method::Account,
    signer::serving,
    wallet::{configured_host, enrolled_wallet, joined, joined_with_signer, receive, run},
};
use crate::{
    wallet::current_app, Amount, FeedWake, ListEndpoint, MessageDelivery, NativeWallet,
    PayeeStatus, PaymentDecision, PaymentOptions, PaymentOutcome, PrivateListEndpoint,
    ReconciliationFinish, RequestDestination, RequestDraft, RequestId, SentRequest, WalletError,
    WalletScopes,
};
use paykit_sdk::{AppScopes, PayOutcome, Paykit, RequestRef, LISTS_REFRESH_MS};
use pubky_dispatch_client::{
    app::{AppConfig, AppEvent, HomeserverReader, DOC_CACHE_MS, PEERS_ASKED_AT_ONCE},
    clock::{Clock, TestClock},
    transport::{BoxFuture, TransportError},
};
use pubky_dispatch_core::{enc::pubky_id, records::DAY_MS};
use pubky_dispatch_harness::{Backend, World};
use pubky_dispatch_signer::Signer;
use std::{
    collections::BTreeSet,
    error::Error,
    future::{poll_fn, Future},
    panic::Location,
    path::Path,
    pin::{pin, Pin},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    task::Poll,
    time::Duration,
};
use tokio::{
    sync::{watch, Notify, Semaphore},
    task::JoinHandle,
};

mod after_try;
mod ended;
mod own_writes;
pub(super) mod payee;
mod resume;
mod silent;
mod stall;
mod swaps;
mod unanswered;
mod waiting;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// Homeservers of which those of `silent` answer nothing until the test lets them, or the read is
/// over its limit.
struct Homes {
    inner: Arc<dyn HomeserverReader>,
    clock: Arc<TestClock>,
    silent: Mutex<Vec<[u8; 32]>>,
    /// Whether the host's reads of the silent ones panic.
    panics: AtomicBool,
    /// Whom the silent ones were asked for, in that order.
    asked: Mutex<Vec<[u8; 32]>>,
    /// Whom a turn on the wallet's worker asked for.
    asked_in_turns: Mutex<Vec<[u8; 32]>>,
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
        limit_ms: Option<u64>,
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        if current_app().is_some() {
            self.asked_in_turns.lock().unwrap().push(identity);
        }
        Box::pin(async move {
            if self.silent.lock().unwrap().contains(&identity) {
                self.waiting.fetch_add(1, Ordering::SeqCst);
                let _waiting = Waiting(&self.waiting);
                self.asked.lock().unwrap().push(identity);
                assert!(!self.panics.load(Ordering::SeqCst), "the host panics");
                tokio::select! {
                    permit = self.gate.acquire() => if let Ok(permit) = permit {
                        permit.forget();
                    },
                    () = self.passed(limit_ms) => return Err(TransportError::Timeout),
                }
            }
            self.inner.get(identity, path, limit_ms).await
        })
    }
}

impl Homes {
    /// Wait until `limit_ms` passed, without one for good.
    async fn passed(&self, limit_ms: Option<u64>) {
        let ends_ms = limit_ms.map_or(u64::MAX, |limit_ms| self.clock.now_ms() + limit_ms);
        while self.clock.now_ms() < ends_ms {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// The Homeserver of `identity` answers nothing from now on, and the wallet has to read it
    /// again.
    fn silence(&self, world: &World, identity: [u8; 32]) {
        self.silent.lock().unwrap().push(identity);
        world.advance_ms(DOC_CACHE_MS);
    }

    /// As [`Self::silence`], and the Dispatch of `identity` gives out no copy of its
    /// `identity.json` either until [`World::let_go`]. For a payee just paid: the payment leaves
    /// a look-up there that begins at any time after it, and a copy it brings is as fresh as
    /// one of the Homeserver (Dispatch spec 4.3), which then isn't asked.
    fn silence_with_dispatch(&self, world: &World, identity: [u8; 32]) {
        world.hold_back("GET", &copy_of(&identity));
        self.silence(world, identity);
    }

    /// Wait until the silent Homeservers were asked `times` in all.
    #[track_caller]
    fn asked(&self, times: usize) -> impl Future<Output = ()> + '_ {
        soon(async move {
            while self.asked.lock().unwrap().len() < times {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            assert_eq!(self.asked.lock().unwrap().len(), times);
        })
    }

    /// Wait until no read of a silent Homeserver is under way.
    #[track_caller]
    fn left(&self) -> impl Future<Output = ()> + '_ {
        soon(async {
            while self.waiting.load(Ordering::SeqCst) > 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
    }
}

/// The request of a payee's Dispatch for its copy of their `identity.json`.
fn copy_of(payee: &[u8; 32]) -> String {
    format!("/{}/identity", pubky_id(payee))
}

/// Await `call`, failing the test instead of hanging when it doesn't end. The failure names the
/// line that waited.
#[track_caller]
pub(super) fn soon<T>(call: impl Future<Output = T>) -> impl Future<Output = T> {
    let step = Location::caller();
    async move {
        let ended = tokio::time::timeout(Duration::from_secs(60), call).await;
        ended.unwrap_or_else(|_| panic!("the wait at {step} didn't end"))
    }
}

/// Await `call` while the test's clock goes on, by which the scripted Dispatch holds a wait.
#[track_caller]
pub(super) fn as_time_passes<'a, T: 'a>(
    world: &'a World,
    call: impl Future<Output = T> + 'a,
) -> impl Future<Output = T> + 'a {
    let call = soon(call);
    async move {
        let mut call = pin!(call);
        loop {
            tokio::select! {
                ended = &mut call => return ended,
                () = tokio::time::sleep(Duration::from_millis(20)) => world.advance_ms(1_000),
            }
        }
    }
}

/// A wallet that pays, requests and swaps, opened on `root`, its host's Homeservers, and a
/// contact whose one is silent.
async fn opened(
    world: &World,
    root: &Path,
    account: Arc<Account>,
) -> TestResult<(
    Arc<NativeWallet>,
    Arc<Homes>,
    Arc<crate::WalletHost>,
    [u8; 32],
)> {
    let scopes = WalletScopes {
        pay: true,
        request: true,
        swap: true,
        ..Default::default()
    };
    opened_with(world, root, account, scopes).await
}

/// [`opened`], with these scopes.
async fn opened_with(
    world: &World,
    root: &Path,
    account: Arc<Account>,
    scopes: WalletScopes,
) -> TestResult<(
    Arc<NativeWallet>,
    Arc<Homes>,
    Arc<crate::WalletHost>,
    [u8; 32],
)> {
    let silent = world.identity("silent")?.public();
    let enrolled = enrolled_wallet(world, root, account.clone(), scopes, None);
    let (_, wallet, app_id, _) = Box::pin(enrolled).await?;
    wallet.shutdown().await?;
    let mut host = Arc::into_inner(configured_host(world, root, account, None)).unwrap();
    let homes = Arc::new(Homes {
        inner: host.home.clone(),
        clock: world.clock().clone(),
        silent: Mutex::new(vec![silent]),
        panics: AtomicBool::new(false),
        asked: Mutex::default(),
        asked_in_turns: Mutex::default(),
        waiting: AtomicUsize::new(0),
        gate: Semaphore::new(0),
    });
    host.home = homes.clone();
    let host = Arc::new(host);
    let wallet = host.load(app_id).await?;
    while Box::pin(wallet.receive()).await?.more {}
    Ok((wallet, homes, host, silent))
}

fn list(payload: &str) -> Vec<PrivateListEndpoint> {
    vec![PrivateListEndpoint {
        identifier: "btc-lightning-bolt12".into(),
        payload: payload.into(),
        single_use: false,
    }]
}

/// Start a flush and leave it under way.
fn flush(wallet: &Arc<NativeWallet>) -> JoinHandle<Result<(), WalletError>> {
    let wallet = wallet.clone();
    tokio::spawn(async move { wallet.flush().await })
}

/// A shop that sells to the wallet.
pub(super) async fn shop(
    world: &World,
    host: &crate::WalletHost,
    wallet: &NativeWallet,
) -> TestResult<Paykit> {
    Ok(Box::pin(shop_of(world, host, wallet, "shop")).await?.0)
}

/// The shop of the identity `name`, which sells to the wallet, and the identity's signer.
async fn shop_of(
    world: &World,
    host: &crate::WalletHost,
    wallet: &NativeWallet,
    name: &str,
) -> TestResult<(Paykit, Signer)> {
    let scopes = AppScopes::new().request();
    let config = paykit_sdk::PaykitConfig::default().with_app(AppConfig {
        publishes_record: true,
        ..AppConfig::default()
    });
    let seller = joined_with_signer(world, host, name, scopes, config);
    let (shop, mut seller, signer) = Box::pin(seller).await?;
    let buyer = world.identity("buyer")?.public();
    Box::pin(receive(&mut seller)).await?;
    seller.app_mut().allow_connect(&buyer).await?;
    wallet.allow_connect(shop.public().into()).await?;
    Ok((seller, signer))
}

/// The identity `peer` with a wallet that takes messages from this one.
async fn contact(
    world: &World,
    host: &crate::WalletHost,
    wallet: &NativeWallet,
) -> TestResult<([u8; 32], Paykit)> {
    contact_named(world, host, wallet, "peer").await
}

/// As [`contact`], the identity `name`.
async fn contact_named(
    world: &World,
    host: &crate::WalletHost,
    wallet: &NativeWallet,
    name: &str,
) -> TestResult<([u8; 32], Paykit)> {
    let scopes = AppScopes::new().pay();
    let peer = joined(world, host, name, scopes, Default::default());
    let (peer, mut contact) = Box::pin(peer).await?;
    let own = crate::fixed(wallet.identity().await?, "identity")?;
    Box::pin(contact.allow_connect(&own)).await?;
    Box::pin(receive(&mut contact)).await?;
    Ok((peer.public(), contact))
}

/// A one-time request to pay one invoice.
pub(super) fn draft(reference: &str) -> RequestDraft {
    RequestDraft {
        amount: Amount {
            asset: "btc".into(),
            value: "7".into(),
        },
        destination: RequestDestination::Endpoints {
            endpoints: vec![ListEndpoint {
                identifier: "btc-lightning-bolt11".into(),
                payload: "lnbc1meanwhile".into(),
            }],
        },
        payment_reference: reference.into(),
        proposal_expires_at_ms: None,
        payment_deadline_ms: None,
        accepted_endpoint_identifiers: None,
        conversion: None,
        recurrence: None,
        period_deadline_s: None,
        per_period_endpoints: false,
        metadata_json: None,
        invite_code: None,
    }
}

/// Ask `to` for a payment and leave the call under way.
fn ask(
    wallet: &Arc<NativeWallet>,
    to: [u8; 32],
    reference: &str,
) -> JoinHandle<Result<SentRequest, WalletError>> {
    let (wallet, draft) = (wallet.clone(), draft(reference));
    tokio::spawn(async move { wallet.send_request(to.into(), draft).await })
}

/// The seller asks for a payment, and the wallet receives the request.
async fn requested(
    seller: &mut Paykit,
    wallet: &NativeWallet,
    reference: &str,
) -> TestResult<RequestId> {
    Box::pin(received_request(
        seller,
        wallet,
        draft(reference).try_into()?,
    ))
    .await
}

/// The seller sends `draft`, and the wallet receives the request.
async fn received_request(
    seller: &mut Paykit,
    wallet: &NativeWallet,
    draft: paykit_sdk::RequestDraft,
) -> TestResult<RequestId> {
    let buyer = crate::fixed(wallet.identity().await?, "identity")?;
    let sent = Box::pin(seller.send_request(buyer, draft)).await?;
    loop {
        let report = soon(Box::pin(wallet.receive())).await?;
        if report.applied.contains(&sent.msg_id) {
            break;
        }
        if report.senders_awaited > 0 {
            assert!(matches!(soon(wallet.feed_wait(25)).await?, FeedWake::Ready));
        }
    }
    Ok(sent.request.ok_or("missing request")?.into())
}

/// Pay `request`.
async fn pay(wallet: Arc<NativeWallet>, request: RequestId) {
    let paying = Box::pin(wallet.pay_request(request, PaymentOptions::default()));
    let answer = soon(paying).await.unwrap().decision;
    assert!(matches!(
        answer,
        PaymentDecision::Outcome {
            outcome: PaymentOutcome::Paid { .. }
        }
    ));
}

/// Counts the tries to send a message to `to` from now on.
fn tries_to(world: &World, to: [u8; 32]) -> Arc<AtomicUsize> {
    tries_to_any(world, &[to])
}

/// As [`tries_to`], those to all of `to` together.
fn tries_to_any(world: &World, to: &[[u8; 32]]) -> Arc<AtomicUsize> {
    let tries = Arc::new(AtomicUsize::new(0));
    let count = tries.clone();
    let inboxes: Vec<String> = to
        .iter()
        .map(|to| format!("/{}/inbox", pubky_id(to)))
        .collect();
    world.distort(move |request, _| {
        let url = request.url();
        if request.method == "POST" && inboxes.iter().any(|inbox| url.contains(inbox)) {
            count.fetch_add(1, Ordering::SeqCst);
        }
    });
    tries
}

/// Read `app`'s feed until it brought `count` messages of `kind`.
async fn received(app: &mut Paykit, kind: &str, count: usize) -> TestResult {
    let mut brought = 0;
    let read = async {
        while brought < count {
            let read = Box::pin(app.receive(None)).await?.report;
            let messages = read.events.iter().filter(|event| {
                matches!(event, AppEvent::MessageReceived { kind: read, .. } if read == kind)
            });
            brought += messages.count();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Ok(())
    };
    let read: TestResult = soon(read).await;
    assert_eq!(brought, count);
    read
}

/// The identities of `count` contacts whose Homeservers are silent.
fn silent_contacts(world: &World, homes: &Homes, count: usize) -> TestResult<Vec<[u8; 32]>> {
    let mut away = Vec::new();
    for n in 0..count {
        away.push(world.identity(&format!("away{n}"))?.public());
    }
    homes.silent.lock().unwrap().extend(&away);
    Ok(away)
}

/// Sharing a list with a contact whose Homeserver is silent asks nothing of it. While a flush
/// looks `count` such contacts up, the wallet shows its payments, changes its lists, receives
/// a request and pays it, resumes its payments and asks another contact for a payment.
async fn contact_lookups_hold_up_no_call(world: &World, count: usize) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, _) = Box::pin(opened(world, root.path(), account)).await?;
    let mut seller = Box::pin(shop(world, &host, &wallet)).await?;
    Box::pin(requested(&mut seller, &wallet, "before")).await?;

    let (peer, mut payer) = Box::pin(contact(world, &host, &wallet)).await?;
    for away in silent_contacts(world, &homes, count)? {
        soon(wallet.publish_list_to(away.into(), list("lno1away"))).await?;
    }
    homes.asked(0).await;
    let (flushing, places) = (flush(&wallet), count.min(PEERS_ASKED_AT_ONCE));
    homes.asked(places).await;

    assert!(soon(wallet.payments()).await?.is_empty());
    // A contact whose look-up is under way: one whose list is withdrawn before its first turn
    // has nothing left to send, and isn't looked up at all.
    let asked = homes.asked.lock().unwrap()[0];
    soon(wallet.publish_list_to(asked.into(), list("lno1second"))).await?;
    soon(wallet.withdraw_list_from(asked.into())).await?;
    let request = Box::pin(requested(&mut seller, &wallet, "meanwhile")).await?;
    pay(wallet.clone(), request).await;
    assert_eq!(soon(wallet.payments()).await?.len(), 1);
    soon(wallet.resume_payments()).await?;
    let sent = soon(ask(&wallet, peer, "meanwhile")).await??;
    soon(delivered(&wallet, sent.msg_id)).await?;
    received(&mut payer, "paykit.payment_request", 1).await?;
    assert!(!flushing.is_finished());
    homes.asked(places).await;
    // The Homeservers answer: there are no such contacts. The flush ends.
    homes.gate.close();
    soon(flushing).await??;
    homes.asked(count).await;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_hold_up_no_other_call() {
    run(Backend::Scripted, async |world: &World| {
        contact_lookups_hold_up_no_call(world, 47).await
    });
    run(Backend::Service, async |world: &World| {
        contact_lookups_hold_up_no_call(world, 2).await
    });
}

/// A receive renews the lists of contacts whose Homeservers are silent, and asks nothing of
/// them.
async fn renewals_wait_for_no_contact(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, _, _) = Box::pin(opened(world, root.path(), account)).await?;
    for away in silent_contacts(world, &homes, 3)? {
        soon(wallet.publish_list_to(away.into(), list("lno1away"))).await?;
    }
    let queued = || {
        wallet.with_wallet(|app| {
            Box::pin(async move {
                let queued = app.app().queued_messages("paykit").await?;
                Ok(queued
                    .into_iter()
                    .map(|list| list.msg_id)
                    .collect::<Vec<_>>())
            })
        })
    };
    let shared = queued().await?;
    assert_eq!(shared.len(), 3);
    // Half of the lists' 30 days has passed. A newer version is queued in the place of each.
    world.advance_ms(15 * DAY_MS + 1);
    while soon(wallet.receive()).await?.more {}
    let renewed = queued().await?;
    assert_eq!(renewed.len(), 3);
    assert!(renewed.iter().all(|list| !shared.contains(list)));
    homes.asked(0).await;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_hold_up_no_renewal_of_lists() {
    run(Backend::Scripted, renewals_wait_for_no_contact);
    run(Backend::Service, renewals_wait_for_no_contact);
}

/// A call goes before a contact's next turn, also when both wait for the call before them.
async fn calls_go_before_the_sends(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, _, silent) = Box::pin(opened(world, root.path(), account)).await?;
    soon(wallet.publish_list_to(silent.into(), list("lno1first"))).await?;
    let flushing = flush(&wallet);
    homes.asked(1).await;

    let (running, end) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let first = tokio::spawn({
        let (wallet, running, end) = (wallet.clone(), running.clone(), end.clone());
        async move {
            let call = wallet.with_wallet(move |_| {
                Box::pin(async move {
                    running.notify_one();
                    end.notified().await;
                    Ok(())
                })
            });
            call.await
        }
    });
    soon(running.notified()).await;
    // The contact's answer is there, so its task waits for a turn.
    homes.gate.add_permits(1);
    homes.left().await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    let second = wallet.with_wallet(|app| {
        Box::pin(async move {
            let mut tries = Vec::new();
            for queued in app.app().queued_messages("paykit").await? {
                let delivery = app.app().outbox_delivery(&queued.msg_id).await?;
                tries.extend(delivery.map(|delivery| delivery.tries));
            }
            Ok(tries)
        })
    });
    let (tries, ()) = soon(async { tokio::join!(second, async { end.notify_one() }) }).await;
    assert_eq!(tries?, [0]);
    soon(first).await??;
    soon(flushing).await??;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_calls_go_before_the_sends() {
    run(Backend::Scripted, calls_go_before_the_sends);
    run(Backend::Service, calls_go_before_the_sends);
}

/// A contact whose Homeserver was silent before holds up no message to another: while one flush
/// looks it up again, the next one sends a new contact's first list at once. Each flush ends
/// once the sends under way have.
async fn contact_lookups_hold_up_no_message(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, silent) = Box::pin(opened(world, root.path(), account)).await?;
    let (peer, mut payer) = Box::pin(contact(world, &host, &wallet)).await?;
    soon(wallet.publish_list_to(silent.into(), list("lno1away"))).await?;
    homes.gate.add_permits(1);
    soon(wallet.flush()).await?;
    homes.asked(1).await;

    let first = flush(&wallet);
    homes.asked(2).await;
    soon(wallet.publish_list_to(peer.into(), list("lno1new"))).await?;
    let second = flush(&wallet);
    received(&mut payer, "paykit.private_payment_list", 1).await?;
    assert!(!first.is_finished() && !second.is_finished());

    homes.gate.close();
    soon(first).await??;
    soon(second).await??;
    homes.asked(2).await;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_hold_up_no_message_to_another() {
    run(Backend::Scripted, contact_lookups_hold_up_no_message);
    run(Backend::Service, contact_lookups_hold_up_no_message);
}

/// How far `call` is, looked at once.
async fn looked_at<F: Future + Unpin>(call: &mut F) -> Poll<F::Output> {
    poll_fn(|cx| Poll::Ready(Pin::new(&mut *call).poll(cx))).await
}

/// Whether `call` ended, looked at once.
async fn ended<F: Future + Unpin>(call: &mut F) -> bool {
    looked_at(call).await.is_ready()
}

/// Wait until `count` requests are held back on their way.
pub(super) async fn held_back(world: &World, count: usize) {
    soon(async {
        while world.held_back_now() < count {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    assert_eq!(world.held_back_now(), count);
}

/// Wait until each of `tasks` ([`crate::senders::Senders::under_way`]) ended. Another call that
/// waits for the same end may be woken a moment later: look at it with [`soon`], not once.
async fn all_ended(tasks: Vec<watch::Receiver<()>>) {
    for mut task in tasks {
        while soon(task.changed()).await.is_ok() {}
    }
}

/// The provider of a swap request that waits for its reply grant is looked up in the same way,
/// once for two flushes under way.
async fn provider_lookups_hold_up_no_call(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, _, silent) = Box::pin(opened(world, root.path(), account)).await?;
    let provider = pubky_id(&silent);
    wallet
        .swap_request_list(provider, None, None, false)
        .await?;
    homes.asked(0).await;
    let flushing = flush(&wallet);
    homes.asked(1).await;
    // The first look asks for its turn, before the one of the next call; by the second look it
    // had that turn.
    let mut also = Box::pin(wallet.flush());
    assert!(!ended(&mut also).await);
    assert!(soon(wallet.payments()).await?.is_empty());
    assert!(!ended(&mut also).await);
    assert!(!flushing.is_finished());
    homes.gate.close();
    soon(flushing).await??;
    soon(also).await?;
    homes.asked(1).await;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_of_swap_providers_hold_up_no_call() {
    run(Backend::Scripted, provider_lookups_hold_up_no_call);
    run(Backend::Service, provider_lookups_hold_up_no_call);
}

/// A swap provider whose offers are read is looked up in the same way.
async fn offers_hold_up_no_call(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, _, silent) = Box::pin(opened(world, root.path(), account)).await?;
    let asking = tokio::spawn(wallet.clone().swap_offers(pubky_id(&silent)));
    homes.asked(1).await;
    assert!(soon(wallet.payments()).await?.is_empty());
    assert!(!asking.is_finished());
    homes.gate.close();
    // It has no identity.json.
    let unanswered = soon(asking).await?;
    assert!(matches!(unanswered, Err(WalletError::RetryLater { .. })));
    homes.asked(1).await;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_of_swap_offers_hold_up_no_call() {
    run(Backend::Scripted, offers_hold_up_no_call);
    run(Backend::Service, offers_hold_up_no_call);
}

/// A call that works the outbox while a provider is looked up leaves the request its turn.
async fn provider_request_keeps_its_turn(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, ..) = Box::pin(opened(world, root.path(), account)).await?;
    serving(world, "provider").await?;
    let provider = world.identity("provider")?.public();
    homes.silence(world, provider);
    let sent = wallet
        .swap_request_list(pubky_id(&provider), None, None, false)
        .await?;
    let flushing = flush(&wallet);
    homes.asked(1).await;
    assert!(soon(wallet.resume_payments()).await?.is_empty());
    assert!(!flushing.is_finished());
    homes.gate.close();
    soon(flushing).await??;
    // It went to the provider's Dispatch, which doesn't admit the wallet.
    let delivery = wallet.message_delivery(sent.msg_id).await?;
    let refused = matches!(
        delivery,
        Some(MessageDelivery::WaitingForAdmission { tries: 1, .. })
    );
    assert!(refused, "{delivery:?}");
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_provider_request_keeps_its_turn_past_another_call() {
    run(Backend::Scripted, provider_request_keeps_its_turn);
}

/// How many times the queued message `msg_id` was tried.
async fn tries(wallet: &NativeWallet, msg_id: String) -> TestResult<u64> {
    match soon(wallet.message_delivery(msg_id)).await? {
        Some(MessageDelivery::Queued { tries, .. }) => Ok(tries),
        delivery => Err(format!("not queued: {delivery:?}").into()),
    }
}

/// The scopes of a wallet that swaps and blocks contacts.
fn swaps_and_blocks() -> WalletScopes {
    WalletScopes {
        pay: true,
        swap: true,
        manage_contacts: true,
        ..Default::default()
    }
}

/// The copy of the deny list gets too old while a swap provider is looked up: it is read again
/// before the request goes, which waits for a copy that can tell.
async fn provider_is_judged_when_its_request_goes(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let opened = opened_with(world, root.path(), account, swaps_and_blocks());
    let (wallet, homes, _, silent) = Box::pin(opened).await?;
    let provider = pubky_id(&silent);
    let sent = wallet
        .swap_request_list(provider, None, None, false)
        .await?;
    assert!(!soon(wallet.receive()).await?.more);
    world.advance_ms(LISTS_REFRESH_MS - 60_000);
    let flushing = flush(&wallet);
    homes.asked(1).await;
    world.advance_ms(120_000);
    homes.gate.close();
    soon(flushing).await??;
    assert_eq!(tries(&wallet, sent.msg_id).await?, 1);
    homes.asked(1).await;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_provider_is_judged_when_its_request_goes() {
    run(Backend::Scripted, provider_is_judged_when_its_request_goes);
    run(Backend::Service, provider_is_judged_when_its_request_goes);
}

/// A swap request that a restore brought back goes to a provider the user blocked too, with no
/// grant (`specs/swap/spec.md` Section 9.3): that provider is looked up like any other.
async fn blocked_provider_holds_up_no_call(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let opened = opened_with(world, root.path(), account, swaps_and_blocks());
    let (wallet, homes, _, silent) = Box::pin(opened).await?;
    let provider = pubky_id(&silent);
    let sent = wallet
        .swap_request_list(provider, None, None, false)
        .await?;
    let (app_id, backup) = (wallet.app_id().await?, wallet.backup().await?);
    wallet.shutdown().await?;

    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let host = configured_host(world, root.path(), account, None);
    let mut host = Arc::into_inner(host).unwrap();
    host.home = homes.clone();
    let wallet = Arc::new(host).restore(app_id, backup).await?;
    while Box::pin(wallet.receive()).await?.more {}
    wallet.block(silent.into()).await?;
    let finished = wallet.finish_swap_reconciliation().await?;
    assert!(matches!(finished, ReconciliationFinish::Done { .. }));
    homes.asked(0).await;

    let flushing = flush(&wallet);
    homes.asked(1).await;
    assert!(soon(wallet.payments()).await?.is_empty());
    assert!(!flushing.is_finished());
    homes.gate.close();
    soon(flushing).await??;
    assert_eq!(tries(&wallet, sent.msg_id).await?, 1);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_of_a_blocked_provider_hold_up_no_call() {
    run(Backend::Scripted, blocked_provider_holds_up_no_call);
    run(Backend::Service, blocked_provider_holds_up_no_call);
}

/// The wallet answers a payment before its proof is out, whose payee has to be looked up. The
/// proof goes once the payee's Homeserver answers. A shutdown right after the payment leaves it
/// queued, and it goes once, with the first flush after the wallet is opened again.
async fn payment_waits_for_no_lookup(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, _) = Box::pin(opened(world, root.path(), account.clone())).await?;
    let mut seller = Box::pin(shop(world, &host, &wallet)).await?;
    // The payment looks its payee up too, so the payee is silent only from the call to the
    // method on, which takes so long that the proof needs another lookup.
    account.park.store(true, Ordering::SeqCst);
    let pay_slowly = async |seller: &mut Paykit, reference: &str| {
        homes.silent.lock().unwrap().clear();
        world.let_go();
        let request = Box::pin(requested(seller, &wallet, reference)).await?;
        let paying = tokio::spawn(pay(wallet.clone(), request));
        soon(account.entered.notified()).await;
        homes.silence_with_dispatch(world, seller.identity());
        account.finish.notify_one();
        TestResult::Ok(soon(paying).await?)
    };
    pay_slowly(&mut seller, "first").await?;
    homes.asked(1).await;
    assert_eq!(soon(wallet.payments()).await?.len(), 1);
    homes.gate.add_permits(1);
    received(&mut seller, "paykit.payment_proof", 1).await?;
    homes.asked(1).await;

    let app_id = wallet.app_id().await?;
    pay_slowly(&mut seller, "second").await?;
    soon(wallet.shutdown()).await?;
    homes.left().await;
    let wallet = host.load(app_id).await?;
    homes.gate.close();
    // The acceptance and the proof, each in one try.
    let tries = tries_to(world, seller.identity());
    for _ in 0..2 {
        soon(wallet.flush()).await?;
        assert_eq!(tries.load(Ordering::SeqCst), 2);
    }
    received(&mut seller, "paykit.payment_proof", 1).await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_payment_answers_before_its_proof_is_out() {
    run(Backend::Scripted, payment_waits_for_no_lookup);
    run(Backend::Service, payment_waits_for_no_lookup);
}

/// A payment made while an earlier message to its payee waits for the payee's lookup: its proof
/// goes with that message, after the one lookup, and once.
async fn proof_goes_with_the_message_before_it(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, _) = Box::pin(opened(world, root.path(), account)).await?;
    let mut seller = Box::pin(shop(world, &host, &wallet)).await?;
    let payee = seller.identity();
    let earlier = Box::pin(requested(&mut seller, &wallet, "earlier")).await?;
    let request = Box::pin(requested(&mut seller, &wallet, "meanwhile")).await?;
    homes.silence(world, payee);
    soon(wallet.reject_request(earlier, None)).await?;
    homes.asked(1).await;

    // The payment waits for that lookup too, and asks for none of its own.
    let tries = tries_to(world, payee);
    let mut paying = Box::pin(pay(wallet.clone(), request));
    // In line now, so it has its turn before the one that takes the lookup's answer.
    assert!(!ended(&mut paying).await);
    let paying = tokio::spawn(paying);
    // It leaves the wallet free meanwhile.
    for _ in 0..5 {
        assert!(soon(wallet.payments()).await?.is_empty());
    }
    homes.asked(1).await;
    assert!(!paying.is_finished());
    assert_eq!(tries.load(Ordering::SeqCst), 0);
    homes.gate.close();
    soon(paying).await?;
    // The rejection, the acceptance and the proof, each in one try.
    for _ in 0..2 {
        soon(wallet.flush()).await?;
        assert_eq!(tries.load(Ordering::SeqCst), 3);
    }
    homes.asked(1).await;
    received(&mut seller, "paykit.payment_proof", 1).await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_proof_goes_with_an_earlier_message_to_its_payee() {
    run(Backend::Scripted, proof_goes_with_the_message_before_it);
    run(Backend::Service, proof_goes_with_the_message_before_it);
}

/// Requests to a contact that doesn't admit the wallet: each flush tries every one of them once,
/// and looks the provider of a swap request up once.
async fn flush_tries_every_message_once(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, silent) = Box::pin(opened(world, root.path(), account)).await?;
    soon(wallet.flush()).await?;
    let scopes = AppScopes::new().pay();
    let peer = joined(world, &host, "peer", scopes, Default::default());
    let (peer, _) = Box::pin(peer).await?;
    let mut requests = Vec::new();
    for n in 0..5 {
        let sent = soon(ask(&wallet, peer.public(), &format!("invoice-{n}"))).await??;
        soon(wallet.message_delivery_after_try(sent.msg_id.clone())).await?;
        requests.push(sent.msg_id);
    }
    homes.gate.close();
    wallet
        .swap_request_list(pubky_id(&silent), None, None, false)
        .await?;
    for flushes in 1..3 {
        soon(wallet.flush()).await?;
        homes.asked(flushes).await;
        let each = u64::try_from(1 + flushes)?;
        for request in &requests {
            let delivery = soon(wallet.message_delivery(request.clone())).await?;
            assert!(
                matches!(delivery, Some(MessageDelivery::WaitingForAdmission { tries, .. }) if tries == each),
                "{delivery:?}"
            );
        }
    }
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_flush_tries_every_message_once() {
    run(Backend::Scripted, flush_tries_every_message_once);
    run(Backend::Service, flush_tries_every_message_once);
}

/// Contacts that couldn't be reached are asked at every place that is free, and give half of them
/// back after a first turn: the list for another contact goes then, though nobody answered. What
/// the user sends waits for no place.
async fn unreached_contacts_give_places_back(world: &World) -> TestResult {
    const PLACES: usize = PEERS_ASKED_AT_ONCE;
    /// How long a first turn is.
    const TURN_MS: u64 = 2_000;
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, _) = Box::pin(opened(world, root.path(), account)).await?;
    let (peer, mut payer) = Box::pin(contact(world, &host, &wallet)).await?;
    let away = silent_contacts(world, &homes, PLACES + 2)?;
    for to in &away {
        soon(wallet.publish_list_to((*to).into(), list("lno1away"))).await?;
    }
    homes.gate.add_permits(PLACES + 2);
    soon(wallet.flush()).await?;
    homes.asked.lock().unwrap().clear();
    world.advance_ms(DOC_CACHE_MS);

    let flushing = flush(&wallet);
    homes.asked(PLACES).await;
    let waits = {
        let asked = homes.asked.lock().unwrap();
        *away.iter().find(|to| !asked.contains(to)).unwrap()
    };
    soon(ask(&wallet, waits, "sent at once")).await??;
    homes.asked(PLACES + 1).await;
    soon(wallet.publish_list_to(peer.into(), list("lno1new"))).await?;
    let also = flush(&wallet);
    world.advance_ms(TURN_MS);
    received(&mut payer, "paykit.private_payment_list", 1).await?;
    assert!(!flushing.is_finished() && !also.is_finished());

    homes.gate.close();
    soon(flushing).await??;
    soon(also).await??;
    let asked = BTreeSet::from_iter(homes.asked.lock().unwrap().iter().copied());
    assert_eq!(asked, BTreeSet::from_iter(away));
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_of_unreached_contacts_give_places_back() {
    run(Backend::Scripted, unreached_contacts_give_places_back);
}

/// Lookups that fail at once, or panic in the host, end: each flush makes one for each contact,
/// a panicked one maybe a second, and no other call makes any.
async fn lookups_that_fail_at_once_end(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, _, _) = Box::pin(opened(world, root.path(), account)).await?;
    homes.gate.close();
    let contacts = silent_contacts(world, &homes, 47)?;
    for to in &contacts {
        soon(wallet.publish_list_to((*to).into(), list("lno1away"))).await?;
    }
    for panics in [false, true, false] {
        homes.panics.store(panics, Ordering::SeqCst);
        let before = homes.asked.lock().unwrap().len();
        soon(wallet.flush()).await?;
        while soon(wallet.receive()).await?.more {}
        soon(wallet.payments()).await?;
        all_ended(wallet.senders.under_way()).await;
        let made = homes.asked.lock().unwrap()[before..].to_vec();
        assert!(contacts.iter().all(|to| made.contains(to)));
        // A panicked request is due again until its task put it off: a call that finishes
        // meanwhile may start a second one, which does no harm.
        let most = contacts.len() * if panics { 2 } else { 1 };
        assert!(
            made.len() <= most,
            "{} requests, panics: {panics}",
            made.len()
        );
    }
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_that_fail_at_once_end() {
    run(Backend::Scripted, lookups_that_fail_at_once_end);
}

/// The App ID and the identity are read once, when the wallet opens: both answer while a call
/// holds the wallet's worker, and after a shutdown.
async fn own_ids_wait_for_nothing(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, ..) = Box::pin(opened(world, root.path(), account)).await?;
    let ids = async || -> TestResult<(Vec<u8>, Vec<u8>)> {
        Ok((soon(wallet.app_id()).await?, soon(wallet.identity()).await?))
    };
    // Lending the SDK value holds the worker, as a long call does.
    let (own, held) = wallet
        .lend(async |app| ((app.app_id().into(), app.identity().into()), ids().await))
        .await?;
    assert_eq!(held?, own);
    wallet.shutdown().await?;
    assert_eq!(ids().await?, own);
    Ok(())
}

#[test]
fn test_lookups_own_ids_wait_for_nothing() {
    run(Backend::Scripted, own_ids_wait_for_nothing);
}

/// A flush whose host stops waiting leaves the sends going, one for each contact. They end with
/// the wallet that shuts down or leaves.
async fn lookups_end_with_the_wallet(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, silent) = Box::pin(opened(world, root.path(), account)).await?;
    soon(wallet.publish_list_to(silent.into(), list("lno1example"))).await?;
    let flushing = flush(&wallet);
    homes.asked(1).await;
    // A host that stops waiting, as a cancelled coroutine does.
    flushing.abort();
    assert!(flushing.await.unwrap_err().is_cancelled());
    // The next flush waits for the same lookup.
    let flushing = flush(&wallet);
    let app_id = wallet.app_id().await?;
    soon(wallet.payments()).await?;
    homes.asked(1).await;
    assert!(!flushing.is_finished());
    soon(wallet.shutdown()).await?;
    let ended = soon(flushing).await?;
    assert!(matches!(ended, Err(WalletError::Closed)), "{ended:?}");
    homes.left().await;
    // The list is still queued once the wallet is opened again.
    let wallet = host.load(app_id).await?;
    let flushing = flush(&wallet);
    homes.asked(2).await;
    soon(wallet.clone().leave_dispatch(1_000)).await?;
    let ended = soon(flushing).await?;
    assert!(matches!(ended, Err(WalletError::Closed)), "{ended:?}");
    homes.left().await;
    Ok(())
}

#[test]
fn test_lookups_end_with_the_wallet() {
    run(Backend::Scripted, lookups_end_with_the_wallet);
    run(Backend::Service, lookups_end_with_the_wallet);
}

/// The requests of `wallet` whose payment's proof arrived.
async fn proven(wallet: &NativeWallet) -> TestResult<Vec<Vec<u8>>> {
    let rows = wallet.payee_activity().await?.entries;
    let proven = rows
        .into_iter()
        .filter(|row| row.status == PayeeStatus::ProofReceived);
    Ok(proven.filter_map(|row| row.request_hash).collect())
}

/// Read the wallet's feed as a host does, until `count` payments are proven. It waits on the
/// feed only while contacts are being looked up.
async fn until_proven(wallet: &NativeWallet, count: usize) -> TestResult {
    let read = async {
        loop {
            let report = Box::pin(wallet.receive()).await?;
            if proven(wallet).await?.len() == count {
                return Ok(());
            }
            if !report.more {
                assert!(report.senders_awaited > 0, "nothing more to come");
                assert!(matches!(wallet.feed_wait(25).await?, FeedWake::Ready));
            }
        }
    };
    soon(read).await
}

/// Eleven buyers pay a shop that has to look each of them up again, and the Homeserver of the
/// first doesn't answer. The payments of the ten others arrive all the same, and the shop pays
/// a request by hand meanwhile. Once the Homeserver answers, the wait for the feed ends and
/// the last payment arrives. Nobody is asked twice.
async fn silent_buyer_holds_up_no_other(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, _) = Box::pin(opened(world, root.path(), account)).await?;
    let mut seller = Box::pin(shop(world, &host, &wallet)).await?;
    let own = crate::fixed(wallet.identity().await?, "identity")?;
    let mut buyers = Vec::new();
    for n in 0..11 {
        let (name, scopes) = (format!("buyer-{n}"), AppScopes::new().pay());
        let buyer = joined(world, &host, &name, scopes, Default::default());
        let (buyer, mut app) = Box::pin(buyer).await?;
        Box::pin(app.allow_connect(&own)).await?;
        Box::pin(receive(&mut app)).await?;
        wallet.allow_connect(buyer.public().into()).await?;
        let sent = soon(wallet.send_request(buyer.public().into(), draft(&name))).await?;
        soon(delivered(&wallet, sent.msg_id)).await?;
        Box::pin(receive(&mut app)).await?;
        let request: RequestRef = sent.request.ok_or("no request")?.try_into()?;
        buyers.push((app, request));
    }
    let by_hand = Box::pin(requested(&mut seller, &wallet, "by hand")).await?;
    let silent = buyers[0].0.identity();
    homes.silence(world, silent);
    for (app, request) in &mut buyers {
        let paid = Box::pin(app.pay_request(request, Default::default())).await;
        assert!(matches!(paid.outcome?, PayOutcome::Paid { .. }));
    }

    until_proven(&wallet, 10).await?;
    let last = buyers[0].1.request_hash.to_vec();
    assert!(!proven(&wallet).await?.contains(&last));
    homes.asked(1).await;
    pay(wallet.clone(), by_hand).await;
    assert_eq!(homes.waiting.load(Ordering::SeqCst), 1, "still silent");

    homes.gate.close();
    until_proven(&wallet, 11).await?;
    homes.asked(1).await;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_of_a_silent_buyer_hold_up_no_other_payment() {
    run(Backend::Scripted, silent_buyer_holds_up_no_other);
    run(Backend::Service, silent_buyer_holds_up_no_other);
}

/// An app that a push woke for a moment: `flush` waits for the look-up its receive left, so the
/// next receive has the message.
async fn flush_waits_for_the_senders(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, _) = Box::pin(opened(world, root.path(), account)).await?;
    let mut seller = Box::pin(shop(world, &host, &wallet)).await?;
    let own = crate::fixed(wallet.identity().await?, "identity")?;
    homes.silence(world, seller.identity());
    let sent = Box::pin(seller.send_request(own, draft("woken").try_into()?)).await?;
    let report = soon(Box::pin(wallet.receive())).await?;
    assert_eq!(report.senders_awaited, 1);
    assert!(!report.applied.contains(&sent.msg_id));
    let flushing = flush(&wallet);
    homes.asked(1).await;
    assert!(!flushing.is_finished());
    homes.gate.close();
    soon(flush(&wallet)).await??;
    let report = soon(Box::pin(wallet.receive())).await?;
    assert_eq!(
        (report.applied, report.senders_awaited),
        (vec![sent.msg_id], 0)
    );
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_of_senders_end_before_a_flush_does() {
    run(Backend::Scripted, flush_waits_for_the_senders);
    run(Backend::Service, flush_waits_for_the_senders);
}

/// `count` contacts that sell to the wallet and can pay it, whose Homeservers are silent from
/// now on.
async fn silent_sellers(
    world: &World,
    host: &crate::WalletHost,
    homes: &Homes,
    wallet: &NativeWallet,
    count: usize,
) -> TestResult<Vec<Paykit>> {
    let own = crate::fixed(wallet.identity().await?, "identity")?;
    let mut sellers = Vec::new();
    for n in 0..count {
        let (name, scopes) = (format!("seller-{n}"), AppScopes::new().pay().request());
        let seller = joined(world, host, &name, scopes, Default::default());
        let (seller, mut app) = Box::pin(seller).await?;
        Box::pin(app.allow_connect(&own)).await?;
        Box::pin(receive(&mut app)).await?;
        wallet.allow_connect(seller.public().into()).await?;
        sellers.push(app);
    }
    let silent = sellers.iter().map(Paykit::identity);
    homes.silent.lock().unwrap().extend(silent);
    world.advance_ms(DOC_CACHE_MS);
    Ok(sellers)
}

/// The seller's request is on the wallet's feed, and the wallet looks the seller up: the
/// look-up `asked` of a silent Homeserver.
async fn looked_up(
    seller: &mut Paykit,
    wallet: &NativeWallet,
    homes: &Homes,
    asked: usize,
) -> TestResult {
    let own = crate::fixed(wallet.identity().await?, "identity")?;
    Box::pin(seller.send_request(own, draft("looked up").try_into()?)).await?;
    soon(Box::pin(wallet.receive())).await?;
    homes.asked(asked).await;
    Ok(())
}

/// A message to a contact whose servers are silent begins to go while a flush waits for a
/// look-up. The flush ends with the look-up.
async fn flush_waits_for_no_later_send(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, silent) = Box::pin(opened(world, root.path(), account)).await?;
    let mut sellers = Box::pin(silent_sellers(world, &host, &homes, &wallet, 1)).await?;
    Box::pin(looked_up(&mut sellers[0], &wallet, &homes, 1)).await?;
    let first = wallet.senders.under_way();
    // The flush had its turn once the next call has answered.
    let mut flushing = Box::pin(wallet.flush());
    assert!(!ended(&mut flushing).await);
    assert!(soon(wallet.payments()).await?.is_empty());
    assert!(!ended(&mut flushing).await);
    soon(ask(&wallet, silent, "later")).await??;
    homes.asked(2).await;
    homes.gate.add_permits(1);
    all_ended(first).await;
    soon(flushing).await?;
    assert_eq!(
        homes.waiting.load(Ordering::SeqCst),
        1,
        "the message goes on"
    );
    homes.gate.close();
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_flush_waits_for_no_message_that_begins_later() {
    run(Backend::Scripted, flush_waits_for_no_later_send);
    run(Backend::Service, flush_waits_for_no_later_send);
}

/// The user writes to the very contact a received message has looked up. The call answers while
/// the look-up is still open, the message goes in a task of its own beside the look-up's, and
/// both take the answer of one request.
async fn send_goes_beside_the_look_up(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, _) = Box::pin(opened(world, root.path(), account)).await?;
    let mut sellers = Box::pin(silent_sellers(world, &host, &homes, &wallet, 1)).await?;
    Box::pin(looked_up(&mut sellers[0], &wallet, &homes, 1)).await?;
    let look_up = wallet.senders.under_way();
    assert_eq!(look_up.len(), 2, "the look-up's task and its request's");
    let sent = soon(ask(&wallet, sellers[0].identity(), "beside")).await??;
    assert_eq!(sent.delivery, super::QUEUED);
    soon(async {
        while wallet.senders.under_way().len() < 4 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    homes.asked(1).await;
    let mut told = Box::pin(delivered(&wallet, sent.msg_id));
    assert!(!ended(&mut told).await);
    homes.gate.add_permits(1);
    all_ended(look_up).await;
    soon(told).await?;
    homes.asked(1).await;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_send_to_a_sender_looked_up_has_its_own_task() {
    run(Backend::Scripted, send_goes_beside_the_look_up);
    run(Backend::Service, send_goes_beside_the_look_up);
}

/// A sender is looked up while a wait for another's look-up goes on. Once the time of the wait
/// is over it ends with the first one.
async fn wait_ends_with_its_time(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, _) = Box::pin(opened(world, root.path(), account)).await?;
    let mut sellers = Box::pin(silent_sellers(world, &host, &homes, &wallet, 2)).await?;
    Box::pin(looked_up(&mut sellers[0], &wallet, &homes, 1)).await?;
    let first = wallet.senders.under_way();
    let mut waiting = Box::pin(wallet.senders.finish_all(Duration::ZERO));
    assert!(!ended(&mut waiting).await);
    Box::pin(looked_up(&mut sellers[1], &wallet, &homes, 2)).await?;
    assert!(!ended(&mut waiting).await);
    homes.gate.add_permits(1);
    all_ended(first).await;
    soon(waiting).await;
    assert_eq!(
        homes.waiting.load(Ordering::SeqCst),
        1,
        "the second goes on"
    );
    homes.gate.close();
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_that_keep_coming_hold_no_flush_past_its_time() {
    run(Backend::Scripted, wait_ends_with_its_time);
    run(Backend::Service, wait_ends_with_its_time);
}

/// More senders wrote than are looked up at once. One flush waits for them all, also for those
/// whose look-up began only as another's ended.
async fn flush_waits_for_the_senders_past_the_places(world: &World) -> TestResult {
    const PLACES: usize = PEERS_ASKED_AT_ONCE;
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, _) = Box::pin(opened(world, root.path(), account)).await?;
    let own = crate::fixed(wallet.identity().await?, "identity")?;
    let sellers = silent_sellers(world, &host, &homes, &wallet, PLACES + 2);
    let mut sellers = Box::pin(sellers).await?;
    let mut sent = BTreeSet::new();
    for seller in &mut sellers {
        let draft = draft("many").try_into()?;
        sent.insert(Box::pin(seller.send_request(own, draft)).await?.msg_id);
    }
    let report = soon(Box::pin(wallet.receive())).await?;
    assert_eq!(report.senders_awaited as usize, sent.len());
    homes.asked(PLACES).await;
    // For each sender a task that goes on with the look-up, and one for its request.
    let first = wallet.senders.under_way();
    assert_eq!(first.len(), 2 * PLACES);
    // The first look asks for its turn, before the one of the next call; at the second look it
    // had that turn, and waits for the first ones.
    let mut flushing = Box::pin(wallet.flush());
    assert!(!ended(&mut flushing).await);
    assert!(soon(wallet.payments()).await?.is_empty());
    assert!(!ended(&mut flushing).await);
    // They answer and end, and the last two begin.
    homes.gate.add_permits(PLACES);
    all_ended(first).await;
    homes.asked(sent.len()).await;
    assert!(!ended(&mut flushing).await, "it waits for the last two");
    homes.gate.close();
    soon(flushing).await?;
    assert_eq!(homes.waiting.load(Ordering::SeqCst), 0, "none is left out");
    let mut applied = BTreeSet::new();
    loop {
        let report = soon(Box::pin(wallet.receive())).await?;
        applied.extend(report.applied);
        if !report.more {
            break;
        }
    }
    assert_eq!(applied, sent);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_of_more_senders_than_places_end_before_a_flush_does() {
    run(
        Backend::Scripted,
        flush_waits_for_the_senders_past_the_places,
    );
}

/// A turn that receives asks no other identity's Homeserver, neither for a sender new to the
/// wallet nor for one whose copy aged.
async fn receive_asks_no_other_homeserver(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, _) = Box::pin(opened(world, root.path(), account)).await?;
    let mut seller = Box::pin(shop(world, &host, &wallet)).await?;
    let own = crate::fixed(wallet.identity().await?, "identity")?;
    homes.asked_in_turns.lock().unwrap().clear();
    for reference in ["new", "aged"] {
        Box::pin(requested(&mut seller, &wallet, reference)).await?;
        world.advance_ms(DOC_CACHE_MS);
    }
    let asked = homes.asked_in_turns.lock().unwrap().clone();
    assert!(asked.iter().all(|asked| *asked == own));
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_receive_asks_no_other_homeserver() {
    run(Backend::Scripted, receive_asks_no_other_homeserver);
    run(Backend::Service, receive_asks_no_other_homeserver);
}
