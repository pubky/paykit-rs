//! A message whose outcome the host waits for (`message_delivery_after_try`) goes before other
//! messages, and between the calls that can wait: those that save contacts, flushes and reads. No
//! other call waits for it, and none that takes back a message comes too late for it (Dispatch
//! spec 11).

use super::super::after_try::{is_accepted, waits, REQUEST};
use super::*;
use crate::tests::swap::{provider_desk, QID};
use crate::ListCall;
use pubky_dispatch_core::enc::unb64;
use serde_json::Value;
use swap_protocol::SwapProtocol;

/// How many calls that can wait stand in the queue, each with a request of its own.
const SAVED: usize = 5;

/// Where the wallet's worker stops until the test lets it go on.
struct Stops {
    /// Lets the worker on once for each permit, and always once it is closed.
    gate: Semaphore,
    /// The bodies of the batches it stopped at, and an empty one for each call that stopped.
    came: Mutex<Vec<Vec<u8>>>,
}

impl Stops {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            gate: Semaphore::new(0),
            came: Mutex::default(),
        })
    }

    async fn stop(&self, body: Vec<u8>) {
        self.came.lock().unwrap().push(body);
        if let Ok(permit) = self.gate.acquire().await {
            permit.forget();
        }
    }

    fn go_on(&self) {
        self.gate.add_permits(1);
    }

    /// Let the worker on, now and at each later stop.
    fn let_go(&self) {
        self.gate.close();
    }

    /// Whether the worker stopped at a batch that names `peer`.
    fn saw(&self, peer: &[u8; 32]) -> bool {
        let peer = pubky_id(peer);
        let came = self.came.lock().unwrap();
        let ops = came.iter().flat_map(|body| {
            let batch: Value = serde_json::from_slice(body).unwrap_or_default();
            batch["ops"].as_array().cloned().unwrap_or_default()
        });
        let mut ops = ops.filter_map(|op| unb64(op["body"].as_str()?).ok());
        ops.any(|op| String::from_utf8_lossy(&op).contains(&peer))
    }

    /// Wait until it stopped `times` in all.
    #[track_caller]
    fn came(&self, times: usize) -> impl Future<Output = ()> + '_ {
        soon(async move {
            while self.came.lock().unwrap().len() < times {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            assert_eq!(self.came.lock().unwrap().len(), times);
        })
    }
}

/// A host's transport at which the wallet's worker stops with each batch, once they are `held`.
struct Batches {
    inner: Arc<dyn Transport>,
    held: AtomicBool,
    stops: Arc<Stops>,
}

impl Batches {
    async fn pass(&self, request: &Request) {
        let is_batch = request.method == "POST" && request.path_and_query.ends_with("/ops");
        if is_batch && self.held.load(Ordering::SeqCst) {
            self.stops.stop(request.body.clone()).await;
        }
    }
}

impl Transport for Batches {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            self.pass(&request).await;
            self.inner.send(request).await
        })
    }

    fn send_before<'a>(
        &'a self,
        request: Request,
        first: &'a FirstSend,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        Box::pin(async move {
            self.pass(&request).await;
            self.inner.send_before(request, first).await
        })
    }
}

/// Look at `call` once, by which it takes its place in the wallet's queue.
async fn queued<T>(call: impl Future<Output = T> + Send + 'static) -> JoinHandle<T>
where
    T: Send + 'static,
{
    let mut call = Box::pin(call);
    assert!(!ended(&mut call).await);
    tokio::spawn(call)
}

/// Queue a call that can wait, which stops the wallet's worker.
async fn stop(
    wallet: &Arc<NativeWallet>,
    stops: &Arc<Stops>,
) -> JoinHandle<Result<(), WalletError>> {
    let (wallet, stops) = (wallet.clone(), stops.clone());
    queued(async move {
        let call = wallet.with_wallet_behind_sends(move |_| {
            Box::pin(async move {
                stops.stop(Vec::new()).await;
                Ok(())
            })
        });
        call.await
    })
    .await
}

/// How many turns the sends of `wallet` asked for so far.
fn turns(wallet: &NativeWallet) -> usize {
    wallet.senders.turns_asked.load(Ordering::SeqCst)
}

/// Wait until they asked for `count` in all.
#[track_caller]
fn turns_asked(wallet: &NativeWallet, count: usize) -> impl Future<Output = ()> + '_ {
    soon(async move {
        while turns(wallet) < count {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
}

/// A wallet whose worker the test stops, and contacts who leave its requests unanswered.
struct Busy {
    wallet: Arc<NativeWallet>,
    app_id: Vec<u8>,
    host: crate::WalletHost,
    dispatches: Arc<Dispatches>,
    batches: Arc<Batches>,
    stops: Arc<Stops>,
    contacts: Vec<[u8; 32]>,
    _root: tempfile::TempDir,
}

type Told = Pin<Box<dyn Future<Output = Result<Option<MessageDelivery>, WalletError>>>>;

impl Busy {
    async fn new(world: &World, count: usize) -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        let opened = with_contacts(world, root.path(), count);
        let (wallet, dispatches, host, contacts) = Box::pin(opened).await?;
        let app_id = wallet.app_id().await?;
        wallet.shutdown().await?;
        let mut host = crate::WalletHost::clone(&host);
        let stops = Stops::new();
        let batches = Arc::new(Batches {
            inner: host.transport,
            held: AtomicBool::new(false),
            stops: stops.clone(),
        });
        host.transport = batches.clone();
        let wallet = host.load(app_id.clone()).await?;
        Ok(Self {
            wallet,
            app_id,
            host,
            dispatches,
            batches,
            stops,
            contacts,
            _root: root,
        })
    }

    /// Send a request, up to the one at `route` of the contact's Dispatch, which stays
    /// unanswered.
    async fn sent_up_to(&self, route: &'static str, to: [u8; 32]) -> TestResult<String> {
        self.dispatches.silence(route);
        let before = self.dispatches.count(route);
        let sent = soon(ask(&self.wallet, to, "awaited")).await??;
        self.dispatches.asked(route, before + 1).await;
        Ok(sent.msg_id)
    }

    /// Wait for the outcome of `msg_id`, whose try is under way.
    async fn told(&self, msg_id: String) -> TestResult<Told> {
        let mut told = self.asking(msg_id);
        waits(&self.wallet, &mut told).await?;
        Ok(told)
    }

    fn asking(&self, msg_id: String) -> Told {
        let wallet = self.wallet.clone();
        Box::pin(async move { wallet.message_delivery_after_try(msg_id).await })
    }

    /// The contacts answer up to the request at `route`, and a turn waits for each of `count`
    /// answers.
    async fn answer_up_to(&self, route: &'static str, count: usize) {
        let before = turns(&self.wallet);
        self.dispatches.silence(route);
        turns_asked(&self.wallet, before + count).await;
    }

    /// Queue calls that save a contact each. Their batches stop the worker.
    async fn save_contacts(
        &self,
        world: &World,
    ) -> TestResult<Vec<JoinHandle<Result<(), WalletError>>>> {
        self.batches.held.store(true, Ordering::SeqCst);
        let mut calls = Vec::new();
        for n in 0..SAVED {
            let peer = world.identity(&format!("saved {n}"))?.public();
            let wallet = self.wallet.clone();
            calls.push(queued(async move { wallet.keep_peer(peer.into()).await }).await);
        }
        Ok(calls)
    }
}

/// While the wallet has other work, each answer of the contact's Dispatch is taken between two
/// calls that can wait, and so is the outcome of the try: the host has it before the first of the
/// contacts saved meanwhile. A read behind those, which had to wait for them, changes nothing.
/// This fails if a turn goes only while no call waits, if a read keeps it from going, or if the
/// outcome is read by a call of its own.
async fn goes_between_calls_that_can_wait(world: &World) -> TestResult {
    let b = Box::pin(Busy::new(world, 1)).await?;
    let msg_id = b.sent_up_to(ROUTES[0], b.contacts[0]).await?;
    let told = b.told(msg_id).await?;

    let mut before = stop(&b.wallet, &b.stops).await;
    b.stops.came(1).await;
    for (n, next) in [ROUTES[1], ROUTES[2]].into_iter().enumerate() {
        b.answer_up_to(next, 1).await;
        let behind = stop(&b.wallet, &b.stops).await;
        b.stops.go_on();
        soon(before).await??;
        // The call behind has begun, and the contact is asked meanwhile.
        b.stops.came(n + 2).await;
        b.dispatches.asked(next, 1).await;
        before = behind;
    }
    b.answer_up_to("", 1).await;
    let saved = b.save_contacts(world).await?;
    let reads = b.wallet.clone();
    let read = queued(async move { reads.payments().await }).await;
    b.stops.go_on();
    soon(before).await??;
    let told = soon(told).await?;
    assert!(is_accepted(&told), "{told:?}");
    b.stops.came(4).await;
    b.stops.let_go();
    for call in saved {
        soon(call).await??;
    }
    soon(read).await??;
    b.wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_awaited_send_goes_between_calls_that_can_wait() {
    run(Backend::Scripted, goes_between_calls_that_can_wait);
    run(Backend::Service, goes_between_calls_that_can_wait);
}

/// A payment at the end of the same queue has only the calls before it to wait for: no turn of the
/// send goes in between, until the payment has had its first. This fails if a turn goes before a
/// call without a look at what else waits.
async fn payment_waits_for_no_send(world: &World) -> TestResult {
    let b = Box::pin(Busy::new(world, 1)).await?;
    let mut seller = Box::pin(shop(world, &b.host, &b.wallet)).await?;
    let request = Box::pin(requested(&mut seller, &b.wallet, "to pay")).await?;
    let msg_id = b.sent_up_to(ROUTES[0], b.contacts[0]).await?;
    let mut told = b.told(msg_id).await?;

    let stopped = stop(&b.wallet, &b.stops).await;
    b.stops.came(1).await;
    b.answer_up_to(ROUTES[1], 1).await;
    let saved = b.save_contacts(world).await?;
    let paying = queued(pay(b.wallet.clone(), request)).await;
    for n in 0..SAVED {
        b.stops.go_on();
        b.stops.came(n + 2).await;
        assert_eq!(b.dispatches.count(ROUTES[1]), 0, "before call {n}");
    }
    // The next batch is one of the payment's: the contacts are saved.
    b.stops.go_on();
    b.stops.came(SAVED + 2).await;
    soon(stopped).await??;
    for call in saved {
        soon(call).await??;
    }
    assert!(!ended(&mut told).await);
    b.stops.let_go();
    soon(paying).await?;
    b.dispatches.silence("");
    let told = soon(told).await?;
    assert!(is_accepted(&told), "{told:?}");
    b.wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_awaited_send_holds_up_no_payment() {
    run(Backend::Scripted, payment_waits_for_no_send);
    run(Backend::Service, payment_waits_for_no_send);
}

/// The host waits for a request to a contact whose Dispatch answers nothing, whichever request it
/// is asked. A payment made meanwhile starts at once and ends, and the host still waits. This fails
/// if the wallet waits for the contact before it takes the next call.
async fn payment_starts_beside_a_silent_contact(world: &World) -> TestResult {
    let b = Box::pin(Busy::new(world, 1)).await?;
    let mut seller = Box::pin(shop(world, &b.host, &b.wallet)).await?;
    let mut requests = Vec::new();
    for route in ROUTES {
        requests.push(Box::pin(requested(&mut seller, &b.wallet, route)).await?);
    }
    let msg_id = b.sent_up_to(ROUTES[0], b.contacts[0]).await?;
    let mut told = b.told(msg_id).await?;
    for (request, route) in requests.into_iter().zip(ROUTES) {
        b.dispatches.silence(route);
        b.dispatches.asked(route, 1).await;
        pay(b.wallet.clone(), request).await;
        waits(&b.wallet, &mut told).await?;
        b.dispatches.asked(route, 1).await;
    }
    b.dispatches.silence("");
    let told = soon(told).await?;
    assert!(is_accepted(&told), "{told:?}");
    b.wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_awaited_send_to_a_silent_contact_holds_up_no_payment() {
    run(Backend::Scripted, payment_starts_beside_a_silent_contact);
    run(Backend::Service, payment_starts_beside_a_silent_contact);
}

/// The host waits for a request to each of four contacts, and their answers come at once. It has
/// every outcome before the first contact saved meanwhile is. Those calls and a send nobody waits
/// for go on all the same. This fails if the turns go only once no call waits, or keep going
/// first.
async fn many_go_between_calls_that_can_wait(world: &World) -> TestResult {
    let b = Box::pin(Busy::new(world, 5)).await?;
    let mut sent = Vec::new();
    for contact in &b.contacts {
        sent.push(b.sent_up_to(ROUTES[2], *contact).await?);
    }
    let unawaited = sent.pop().ok_or("no request")?;
    let mut waiting = Vec::new();
    for msg_id in sent {
        waiting.push(b.told(msg_id).await?);
    }

    let stopped = stop(&b.wallet, &b.stops).await;
    b.stops.came(1).await;
    b.answer_up_to("", 5).await;
    let saved = b.save_contacts(world).await?;
    b.stops.go_on();
    for told in waiting {
        let told = soon(told).await?;
        assert!(is_accepted(&told), "{told:?}");
    }
    b.stops.came(2).await;
    b.stops.let_go();
    soon(stopped).await??;
    for call in saved {
        soon(call).await??;
    }
    let recorded = async {
        while !is_accepted(&b.wallet.message_delivery(unawaited.clone()).await?) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        TestResult::Ok(())
    };
    soon(recorded).await?;
    b.wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_awaited_sends_at_once_starve_no_call_and_no_send() {
    run(Backend::Scripted, many_go_between_calls_that_can_wait);
    run(Backend::Service, many_go_between_calls_that_can_wait);
}

/// Of three requests to one contact the host waits for the last: they arrive in the order they
/// were made, also with other calls to go before. It guards that a contact goes first with all of
/// its messages, and not the one message.
async fn requests_to_a_contact_keep_their_order(world: &World) -> TestResult {
    let b = Box::pin(Busy::new(world, 0)).await?;
    let (peer, mut payer) = Box::pin(contact(world, &b.host, &b.wallet)).await?;
    let known = pubky_id(&peer);
    b.dispatches.contacts.lock().unwrap().insert(known);
    let mut sent = vec![b.sent_up_to(ROUTES[0], peer).await?];
    for reference in ["second", "third"] {
        sent.push(soon(ask(&b.wallet, peer, reference)).await??.msg_id);
    }
    let told = b.told(sent[2].clone()).await?;
    let stopped = stop(&b.wallet, &b.stops).await;
    b.stops.came(1).await;
    b.answer_up_to("", 1).await;
    let saved = b.save_contacts(world).await?;
    b.stops.let_go();
    let told = soon(told).await?;
    assert!(is_accepted(&told), "{told:?}");
    soon(stopped).await??;
    for call in saved {
        soon(call).await??;
    }

    let mut brought = Vec::new();
    let read = async {
        while brought.len() < sent.len() {
            let read = Box::pin(payer.receive(None)).await?.report;
            brought.extend(read.events.into_iter().filter_map(|event| match event {
                AppEvent::MessageReceived { kind, msg_id, .. } if kind == REQUEST => Some(msg_id),
                _ => None,
            }));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        TestResult::Ok(())
    };
    soon(read).await?;
    assert_eq!(brought, sent);
    b.wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_awaited_send_keeps_the_order_of_a_contact() {
    run(Backend::Scripted, requests_to_a_contact_keep_their_order);
    run(Backend::Service, requests_to_a_contact_keep_their_order);
}

/// The wallet shuts down, or leaves, while the turn of a send somebody waits for stands before a
/// call that can wait. It has only the calls before it to wait for, the host's wait ends, and the
/// contact is asked nothing more. After a shutdown the request goes once with the first flush. It
/// guards the turns the worker holds beside their queue: none goes once the wallet closes.
async fn closing_waits_for_no_send(world: &World, leaves: bool) -> TestResult {
    let b = Box::pin(Busy::new(world, 1)).await?;
    let msg_id = b.sent_up_to(ROUTES[0], b.contacts[0]).await?;
    let told = b.told(msg_id).await?;
    let stopped = stop(&b.wallet, &b.stops).await;
    b.stops.came(1).await;
    b.answer_up_to("", 1).await;
    let saved = b.save_contacts(world).await?;
    let wallet = b.wallet.clone();
    let closing = queued(async move {
        if leaves {
            wallet.leave_dispatch(5_000).await.map(drop)
        } else {
            wallet.shutdown().await
        }
    });
    let closing = closing.await;
    b.stops.let_go();
    soon(closing).await??;
    let told = soon(told).await;
    assert!(matches!(told, Err(WalletError::Closed)), "{told:?}");
    // They had their turn before it.
    soon(stopped).await??;
    for call in saved {
        soon(call).await??;
    }
    b.dispatches.left().await;
    b.dispatches.asked(ROUTES[1], 0).await;
    if !leaves {
        let wallet = b.host.load(b.app_id.clone()).await?;
        for _ in 0..2 {
            soon(wallet.flush()).await?;
            b.dispatches.asked(ROUTES[2], 1).await;
        }
        wallet.shutdown().await?;
    }
    Ok(())
}

#[test]
fn test_awaited_send_holds_up_no_shutdown_or_leave() {
    for leaves in [false, true] {
        for backend in [Backend::Scripted, Backend::Service] {
            run(backend, async move |world: &World| {
                closing_waits_for_no_send(world, leaves).await
            });
        }
    }
}

/// What the user does with a list on its way.
#[derive(Clone, Copy)]
enum Change {
    Withdraw,
    WithdrawAmongMany,
    Replace,
}

/// The host waits for a list that is one step from the contact's inbox when the user takes it
/// back or replaces it, while the wallet has other work. The list doesn't leave any more: the
/// contact gets nothing, or the new one alone (Paykit spec 8.4). This fails if the change is a call
/// that can wait.
async fn change_comes_before_the_list(world: &World, change: Change) -> TestResult {
    let b = Box::pin(Busy::new(world, 1)).await?;
    let to = b.contacts[0];
    let publish = |to: [u8; 32], payload: &str| ListCall::Publish {
        recipient: to.into(),
        endpoints: list(payload),
    };
    let answers = soon(b.wallet.queue_lists(vec![publish(to, "lno1first")])).await?;
    let msg_id = answers[0].msg_id.clone().ok_or("no list")?;
    b.dispatches.silence(ROUTES[1]);
    let flushing = flush(&b.wallet);
    b.dispatches.asked(ROUTES[1], 1).await;
    let told = b.told(msg_id.clone()).await?;

    let stopped = stop(&b.wallet, &b.stops).await;
    b.stops.came(1).await;
    b.answer_up_to("", 1).await;
    let wallet = b.wallet.clone();
    let withdraw = ListCall::Withdraw {
        recipient: to.into(),
    };
    let calls = match change {
        Change::Withdraw => None,
        Change::WithdrawAmongMany => {
            let other = world.identity("other")?.public();
            Some(vec![publish(other, "lno1other"), withdraw])
        }
        Change::Replace => Some(vec![publish(to, "lno1second")]),
    };
    let changing = queued(async move {
        match calls {
            None => wallet.withdraw_list_from(to.into()).await.map(|()| None),
            Some(calls) => wallet.queue_lists(calls).await.map(|mut made| made.pop()),
        }
    });
    let changing = changing.await;
    b.stops.let_go();
    soon(stopped).await??;
    let changed = soon(changing).await??;
    soon(told).await?;
    soon(flushing).await??;
    soon(b.wallet.flush()).await?;
    let replaced = matches!(change, Change::Replace);
    b.dispatches.asked(ROUTES[2], usize::from(replaced)).await;
    let old = b.wallet.message_delivery(msg_id).await?;
    assert!(!is_accepted(&old), "{old:?}");
    if let Some(changed) = changed {
        assert!(changed.error.is_none(), "{:?}", changed.error);
        if replaced {
            let new = changed.msg_id.ok_or("no replacement")?;
            let new = b.wallet.message_delivery(new).await?;
            assert!(is_accepted(&new), "{new:?}");
        }
    }
    b.wallet.shutdown().await?;
    Ok(())
}

fn run_change(backend: Backend, change: Change) {
    run(backend, async move |world: &World| {
        change_comes_before_the_list(world, change).await
    });
}

#[test]
fn test_awaited_list_withdrawn_meanwhile_never_leaves() {
    run_change(Backend::Scripted, Change::Withdraw);
    run_change(Backend::Service, Change::Withdraw);
}

#[test]
fn test_awaited_list_withdrawn_among_many_meanwhile_never_leaves() {
    run_change(Backend::Scripted, Change::WithdrawAmongMany);
}

#[test]
fn test_awaited_list_replaced_meanwhile_never_leaves() {
    run_change(Backend::Scripted, Change::Replace);
}

/// The host waits for a swap request that is one step from the provider's inbox when it gives the
/// request up, while the wallet has other work. The provider gets nothing. This fails if a call
/// that forgets something counts as a read.
async fn release_comes_before_the_request(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, ..) = Box::pin(opened(world, root.path(), account)).await?;
    let owner = crate::fixed(wallet.identity().await?, "identity")?;
    let _desk = provider_desk(world, owner, Arc::new(SwapProtocol::new())).await?;
    let provider = world.identity("provider")?.public();
    let tries = tries_to(world, provider);
    let sent = soon(wallet.swap_request_status(pubky_id(&provider), QID.into())).await?;
    world.hold_back("GET", &format!("/{}/directory", pubky_id(&provider)));
    let flushing = flush(&wallet);
    held_back(world, 1).await;
    let asking = wallet.clone();
    let mut told = Box::pin(async move { asking.message_delivery_after_try(sent.msg_id).await });
    waits(&wallet, &mut told).await?;

    let stops = Stops::new();
    let stopped = stop(&wallet, &stops).await;
    stops.came(1).await;
    let before = turns(&wallet);
    world.let_go();
    turns_asked(&wallet, before + 1).await;
    let releases = wallet.clone();
    let release = queued(async move { releases.swap_release(sent.hash).await }).await;
    stops.go_on();
    soon(stopped).await??;
    soon(release).await??;
    soon(told).await?;
    soon(flushing).await??;
    soon(wallet.flush()).await?;
    assert_eq!(tries.load(Ordering::SeqCst), 0);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_awaited_swap_request_released_meanwhile_never_leaves() {
    run(Backend::Scripted, release_comes_before_the_request);
    run(Backend::Service, release_comes_before_the_request);
}

/// What a receive did about the turns.
struct AfterReceive {
    /// Whether a send nobody waits for had its turn before the call behind the receive.
    others_went: bool,
    /// The tries to send to a contact the user blocked behind the receive.
    tries: usize,
}

/// A receive begins while two turns wait: one of a send nobody waits for, and one of an awaited
/// send. During that one, the answer to another awaited send comes, to a contact whose block
/// waits behind the receive.
async fn receive_beside_an_answer(world: &World) -> TestResult<AfterReceive> {
    let b = Box::pin(Busy::new(world, 1)).await?;
    let blocked = b.contacts[0];
    let (awaited, _payer) = Box::pin(contact_named(world, &b.host, &b.wallet, "awaited")).await?;
    let (other, _other) = Box::pin(contact_named(world, &b.host, &b.wallet, "other")).await?;
    let msg_id = b.sent_up_to(ROUTES[1], blocked).await?;
    let told = b.told(msg_id).await?;
    let publish = |to: [u8; 32]| ListCall::Publish {
        recipient: to.into(),
        endpoints: list("lno1"),
    };
    let lists = vec![publish(other), publish(awaited)];
    let lists = soon(b.wallet.queue_lists(lists)).await?;
    let list = lists[1].msg_id.clone().ok_or("no list")?;

    // The first step to each writes their reply grant, at which the worker stops. None goes before
    // the second stop: it waits behind the flush already when that begins.
    let before = turns(&b.wallet);
    let first = stop(&b.wallet, &b.stops).await;
    b.stops.came(1).await;
    let wallet = b.wallet.clone();
    let flushing = queued(async move { wallet.flush().await }).await;
    let mut list = b.asking(list);
    assert!(!ended(&mut list).await);
    let stopped = stop(&b.wallet, &b.stops).await;
    b.stops.go_on();
    soon(first).await??;
    b.stops.came(2).await;
    turns_asked(&b.wallet, before + 2).await;
    b.batches.held.store(true, Ordering::SeqCst);
    let wallet = b.wallet.clone();
    let reading = queued(async move { wallet.receive().await }).await;
    let (wallet, stops) = (b.wallet.clone(), b.stops.clone());
    let behind = queued(async move {
        let call = wallet.with_wallet(move |_| Box::pin(async move { Ok(stops.saw(&other)) }));
        call.await
    });
    let behind = behind.await;
    let wallet = b.wallet.clone();
    let blocking = queued(async move { wallet.block(blocked.into()).await }).await;
    b.stops.go_on();
    b.stops.came(3).await;
    assert!(b.stops.saw(&awaited));
    b.answer_up_to("", 1).await;
    b.stops.let_go();

    soon(stopped).await??;
    soon(reading).await??;
    let others_went = soon(behind).await??;
    soon(blocking).await??;
    soon(told).await?;
    soon(list).await?;
    soon(flushing).await??;
    let tries = b.dispatches.count(ROUTES[2]);
    b.wallet.shutdown().await?;
    Ok(AfterReceive { others_went, tries })
}

/// This fails if a receive takes the turns that come while it does, up to their count at first.
#[test]
fn test_awaited_send_goes_before_no_block_behind_a_receive() {
    for backend in [Backend::Scripted, Backend::Service] {
        run(backend, async |world: &World| {
            let after = Box::pin(receive_beside_an_answer(world)).await?;
            assert_eq!(after.tries, 0);
            Ok(())
        });
    }
}

/// This fails if the turns of awaited sends can take the places of the others at a receive.
#[test]
fn test_awaited_sends_leave_the_others_their_turn_at_each_receive() {
    for backend in [Backend::Scripted, Backend::Service] {
        run(backend, async |world: &World| {
            let after = Box::pin(receive_beside_an_answer(world)).await?;
            assert!(after.others_went);
            Ok(())
        });
    }
}
