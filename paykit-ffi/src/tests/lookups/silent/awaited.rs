//! A request whose outcome the host waits for (`message_delivery_after_try`) goes before other
//! sends, and before the calls that can wait: lists, saved contacts, flushes and reads. No other
//! call waits for it (Dispatch spec 11).

use super::super::after_try::{is_accepted, waits, REQUEST};
use super::*;

/// How many calls that can wait stand in the queue, each with a request of its own.
const QUEUED_CALLS: usize = 5;

type Call = Pin<Box<dyn Future<Output = Result<(), WalletError>> + Send>>;

/// A host's transport over which the wallet's batches wait for the test while they are `held`.
struct Batches {
    inner: Arc<dyn Transport>,
    held: AtomicBool,
    /// Lets one batch through for each permit.
    gate: Semaphore,
    /// How many came while they were held.
    came: AtomicUsize,
}

impl Batches {
    async fn pass(&self, request: &Request) {
        let is_batch = request.method == "POST" && request.path_and_query.ends_with("/ops");
        if is_batch && self.held.load(Ordering::SeqCst) {
            self.came.fetch_add(1, Ordering::SeqCst);
            self.gate.acquire().await.unwrap().forget();
        }
    }

    fn let_one_through(&self) {
        self.gate.add_permits(1);
    }

    /// Let those that wait through, and each later one.
    fn let_all_through(&self) {
        self.held.store(false, Ordering::SeqCst);
        self.gate.add_permits(100);
    }

    /// Wait until `times` came in all.
    #[track_caller]
    fn came(&self, times: usize) -> impl Future<Output = ()> + '_ {
        soon(async move {
            while self.came.load(Ordering::SeqCst) < times {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            assert_eq!(self.came.load(Ordering::SeqCst), times);
        })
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

/// A wallet whose requests to its own Dispatch and to its contacts' the test holds.
struct Busy {
    wallet: Arc<NativeWallet>,
    app_id: Vec<u8>,
    host: crate::WalletHost,
    dispatches: Arc<Dispatches>,
    batches: Arc<Batches>,
    contacts: Vec<[u8; 32]>,
    _root: tempfile::TempDir,
}

impl Busy {
    async fn new(world: &World, count: usize) -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        let opened = with_contacts(world, root.path(), count);
        let (wallet, dispatches, host, contacts) = Box::pin(opened).await?;
        let app_id = wallet.app_id().await?;
        wallet.shutdown().await?;
        let mut host = crate::WalletHost::clone(&host);
        let batches = Arc::new(Batches {
            inner: host.transport,
            held: AtomicBool::new(false),
            gate: Semaphore::new(0),
            came: AtomicUsize::new(0),
        });
        host.transport = batches.clone();
        let wallet = host.load(app_id.clone()).await?;
        Ok(Self {
            wallet,
            app_id,
            host,
            dispatches,
            batches,
            contacts,
            _root: root,
        })
    }

    /// Send a request whose first question to the contact's Dispatch stays unanswered.
    async fn asked(&self, to: [u8; 32], reference: &str) -> TestResult<String> {
        self.dispatches.silence(ROUTES[0]);
        let before = self.dispatches.count(ROUTES[0]);
        let sent = soon(ask(&self.wallet, to, reference)).await??;
        self.dispatches.asked(ROUTES[0], before + 1).await;
        Ok(sent.msg_id)
    }

    /// Share a list, which the Dispatch holds: until it is let through, each call and each turn
    /// of a send waits. `held` counts the batches held so far, this one included.
    async fn hold(&self, world: &World, held: usize) -> TestResult<Call> {
        self.batches.held.store(true, Ordering::SeqCst);
        let to = world.identity(&format!("held {held}"))?.public();
        let wallet = self.wallet.clone();
        let mut call: Call =
            Box::pin(async move { wallet.publish_list_to(to.into(), list("lno1")).await });
        assert!(!ended(&mut call).await);
        self.batches.came(held).await;
        Ok(call)
    }

    /// Wait until a turn of a send waits behind the held call, with no other call there.
    async fn turn_waits(&self) {
        soon(async {
            while !self.wallet.any_waits() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
    }

    /// Queue calls that save a contact each.
    async fn queue_contacts(&self, world: &World) -> TestResult<Vec<Call>> {
        let mut calls = Vec::new();
        for n in 0..QUEUED_CALLS {
            let peer = world.identity(&format!("saved {n}"))?.public();
            let wallet = self.wallet.clone();
            let mut call: Call = Box::pin(async move { wallet.keep_peer(peer.into()).await });
            assert!(!ended(&mut call).await);
            calls.push(call);
        }
        Ok(calls)
    }
}

/// While the wallet has other work, each answer of the contact's Dispatch is taken between two
/// calls that can wait, and so is the outcome of the try: the host has it before the first of the
/// contacts saved meanwhile. A read behind those, which had to wait for them, changes nothing.
/// This fails if a turn goes only while no call waits, if a read keeps it from going, or if the
/// outcome is read by a call of its own.
async fn goes_before_calls_that_can_wait(world: &World) -> TestResult {
    let b = Box::pin(Busy::new(world, 1)).await?;
    let msg_id = b.asked(b.contacts[0], "awaited").await?;
    let asking = b.wallet.clone();
    let mut told = Box::pin(async move { asking.message_delivery_after_try(msg_id).await });
    waits(&b.wallet, &mut told).await?;

    let mut held = b.hold(world, 1).await?;
    for (n, next) in [ROUTES[1], ROUTES[2]].into_iter().enumerate() {
        b.dispatches.silence(next);
        b.turn_waits().await;
        let behind = b.wallet.clone();
        let to = world.identity(&format!("behind {n}"))?.public();
        let mut behind: Call =
            Box::pin(async move { behind.publish_list_to(to.into(), list("lno1")).await });
        assert!(!ended(&mut behind).await);
        b.batches.let_one_through();
        soon(held).await?;
        // The call behind has begun, and the contact is asked meanwhile.
        b.batches.came(n + 2).await;
        b.dispatches.asked(next, 1).await;
        held = behind;
    }
    b.dispatches.silence("");
    b.turn_waits().await;
    let saved = b.queue_contacts(world).await?;
    let reads = b.wallet.clone();
    let mut read = Box::pin(async move { reads.payments().await });
    assert!(!ended(&mut read).await);
    b.batches.let_one_through();
    soon(held).await?;
    let told = soon(told).await?;
    assert!(is_accepted(&told), "{told:?}");
    b.batches.came(4).await;
    b.batches.let_all_through();
    for call in saved {
        soon(call).await?;
    }
    soon(read).await?;
    b.wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_awaited_send_goes_before_calls_that_can_wait() {
    run(Backend::Scripted, goes_before_calls_that_can_wait);
    run(Backend::Service, goes_before_calls_that_can_wait);
}

/// A payment at the end of the same queue has only the calls before it to wait for: no turn of the
/// send goes in between, until the payment has had its first. This fails if a turn goes before a
/// call without a look at what else waits.
async fn payment_waits_for_no_send(world: &World) -> TestResult {
    let b = Box::pin(Busy::new(world, 1)).await?;
    let mut seller = Box::pin(shop(world, &b.host, &b.wallet)).await?;
    let request = Box::pin(requested(&mut seller, &b.wallet, "to pay")).await?;
    let msg_id = b.asked(b.contacts[0], "awaited").await?;
    let mut told = Box::pin(b.wallet.message_delivery_after_try(msg_id));
    waits(&b.wallet, &mut told).await?;

    let held = b.hold(world, 1).await?;
    b.dispatches.silence(ROUTES[1]);
    b.turn_waits().await;
    let saved = b.queue_contacts(world).await?;
    let mut paying = Box::pin(pay(b.wallet.clone(), request));
    assert!(!ended(&mut paying).await);
    let paying = tokio::spawn(paying);
    for n in 0..QUEUED_CALLS {
        b.batches.let_one_through();
        b.batches.came(n + 2).await;
        assert_eq!(b.dispatches.count(ROUTES[1]), 0, "before call {n}");
    }
    // The next batch is one of the payment's: the contacts are saved.
    b.batches.let_one_through();
    b.batches.came(QUEUED_CALLS + 2).await;
    soon(held).await?;
    for call in saved {
        soon(call).await?;
    }
    assert!(!ended(&mut told).await);
    b.batches.let_all_through();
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
    let msg_id = b.asked(b.contacts[0], "awaited").await?;
    let mut told = Box::pin(b.wallet.message_delivery_after_try(msg_id));
    waits(&b.wallet, &mut told).await?;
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
/// every outcome before the contacts saved meanwhile are, and those and a send nobody waits for
/// go on all the same. This fails if the turns go only once no call waits, or keep going first.
async fn many_go_before_calls_that_can_wait(world: &World) -> TestResult {
    let b = Box::pin(Busy::new(world, 5)).await?;
    let mut sent = Vec::new();
    for contact in &b.contacts {
        sent.push(b.asked(*contact, "one of many").await?);
    }
    let unawaited = sent.pop().ok_or("no request")?;
    b.dispatches.silence(ROUTES[2]);
    b.dispatches.asked(ROUTES[2], 5).await;
    let mut waiting = Vec::new();
    for msg_id in sent {
        let mut told = Box::pin(b.wallet.message_delivery_after_try(msg_id));
        waits(&b.wallet, &mut told).await?;
        waiting.push(told);
    }

    let held = b.hold(world, 1).await?;
    b.dispatches.silence("");
    b.turn_waits().await;
    let saved = b.queue_contacts(world).await?;
    // An answer that comes late, on a loaded machine, has its turn after the next contact.
    for n in 0..QUEUED_CALLS - 1 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        b.batches.let_one_through();
        b.batches.came(n + 2).await;
    }
    for told in waiting {
        let told = soon(told).await?;
        assert!(is_accepted(&told), "{told:?}");
    }
    b.batches.came(QUEUED_CALLS).await;
    b.batches.let_all_through();
    soon(held).await?;
    for call in saved {
        soon(call).await?;
    }
    soon(delivered(&b.wallet, unawaited)).await?;
    b.wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_awaited_sends_at_once_starve_no_call() {
    run(Backend::Scripted, many_go_before_calls_that_can_wait);
    run(Backend::Service, many_go_before_calls_that_can_wait);
}

/// Of three requests to one contact the host waits for the last: they arrive in the order they
/// were made, also with other calls to go before. It guards that a contact goes
/// first with all of its messages, and not the one message.
async fn requests_to_a_contact_keep_their_order(world: &World) -> TestResult {
    let b = Box::pin(Busy::new(world, 0)).await?;
    let (peer, mut payer) = Box::pin(contact(world, &b.host, &b.wallet)).await?;
    let known = pubky_id(&peer);
    b.dispatches.contacts.lock().unwrap().insert(known);
    let mut sent = vec![b.asked(peer, "first").await?];
    for reference in ["second", "third"] {
        sent.push(soon(ask(&b.wallet, peer, reference)).await??.msg_id);
    }
    let mut told = Box::pin(b.wallet.message_delivery_after_try(sent[2].clone()));
    waits(&b.wallet, &mut told).await?;
    let held = b.hold(world, 1).await?;
    b.dispatches.silence("");
    b.turn_waits().await;
    let saved = b.queue_contacts(world).await?;
    b.batches.let_all_through();
    let told = soon(told).await?;
    assert!(is_accepted(&told), "{told:?}");
    soon(held).await?;
    for call in saved {
        soon(call).await?;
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
    let msg_id = b.asked(b.contacts[0], "awaited").await?;
    let mut told = Box::pin(b.wallet.message_delivery_after_try(msg_id));
    waits(&b.wallet, &mut told).await?;
    let held = b.hold(world, 1).await?;
    b.dispatches.silence("");
    b.turn_waits().await;
    let saved = b.queue_contacts(world).await?;
    let wallet = b.wallet.clone();
    let mut closing = Box::pin(async move {
        if leaves {
            wallet.leave_dispatch(5_000).await.map(drop)
        } else {
            wallet.shutdown().await
        }
    });
    assert!(!ended(&mut closing).await);
    b.batches.let_all_through();
    soon(closing).await?;
    let told = soon(told).await;
    assert!(matches!(told, Err(WalletError::Closed)), "{told:?}");
    // They had their turn before it.
    soon(held).await?;
    for call in saved {
        soon(call).await?;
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
