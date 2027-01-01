//! The tasks of the SDK's own wallet, at the Dispatch client's scripted Dispatch. The wallet sends
//! nothing inside its calls here ([`Paykit::send_apart`]), so what arrives was sent by a task.

use super::*;
use crate::driver::Driver;
use crate::test_world::{
    self, ask_to_pay, kinds, received, send_request, World, REJECTION, REQUEST,
};
use crate::testing::{SlowHomeserver, TestHost, TestRuntime};
use paykit_sdk::{AppEnv, PayOptions, Refusal, RequestRef, RequestStatus};
use pubky_dispatch_client::app::DOC_CACHE_MS;
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport, TransportError};
use pubky_dispatch_core::records::IDENTITY_PATH;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::task::JoinHandle;

/// A payee's Dispatch that answers nothing while it is held.
struct Slow {
    inner: Arc<dyn Transport>,
    held: AtomicBool,
    /// Whether a request panics, as one of the host's code may.
    panics: AtomicBool,
    asked: AtomicUsize,
    under_way: AtomicUsize,
}

/// Notes the end of a request, also of one that is dropped.
struct UnderWay<'a>(&'a AtomicUsize);

impl Drop for UnderWay<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Transport for Slow {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            self.asked.fetch_add(1, Ordering::SeqCst);
            self.under_way.fetch_add(1, Ordering::SeqCst);
            let _under_way = UnderWay(&self.under_way);
            assert!(!self.panics.load(Ordering::SeqCst), "the host panics");
            while self.held.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
            self.inner.send(request).await
        })
    }
}

/// A wallet with the requests of two payees.
struct Payer {
    host: TestHost,
    runtime: TestRuntime,
    world: World,
    /// The Dispatch of the first payee.
    slow: Arc<Slow>,
    other_shop: Paykit,
    other_request: RequestRef,
    id: [u8; 32],
    app: [u8; 16],
    driver: Driver,
}

impl Payer {
    async fn new() -> Self {
        let host = TestHost::default();
        let (rail, runtime) = (host.rail(), host.runtime.clone());
        let timer = Arc::new(runtime.clone());
        let (world, mut wallet) = World::new(Arc::clone(&rail) as Arc<_>, timer.clone()).await;
        let mut other_shop = world.another_shop("other", timer).await;
        let other_request = ask_to_pay(&mut other_shop, &mut wallet).await;
        let slow = Arc::new(Slow {
            inner: world.payee.dispatch().transport(),
            held: AtomicBool::new(false),
            panics: AtomicBool::new(false),
            asked: AtomicUsize::new(0),
            under_way: AtomicUsize::new(0),
        });
        let origin = world.payee.origin();
        world.router.add(origin, Arc::clone(&slow) as Arc<_>);
        wallet.send_apart(true);
        Self {
            host,
            runtime,
            world,
            slow,
            other_shop,
            other_request,
            id: wallet.identity(),
            app: wallet.app_id(),
            driver: Driver::start(wallet, rail),
        }
    }

    /// Load the wallet again from its store, on `env`.
    async fn reopen_on(&mut self, env: AppEnv) {
        self.driver.close().await.unwrap();
        self.driver = self.host.load(env, self.app).await;
        let apart = self.driver.call(|wallet| {
            wallet.send_apart(true);
            Box::pin(async { Ok(()) })
        });
        apart.await.unwrap();
    }

    fn hold(&self, held: bool) {
        self.slow.held.store(held, Ordering::SeqCst);
    }

    fn asked(&self) -> usize {
        self.slow.asked.load(Ordering::SeqCst)
    }

    /// Reject `request`, which leaves a message to its payee. Returns the message's ID.
    async fn reject(&self, request: RequestRef) -> Result<String, WalletError> {
        test_world::reject(&self.driver, request).await
    }

    /// Have the first payee send a message, by which the wallet's copy of their `identity.json`
    /// is too old to judge.
    async fn send_to_look_up(&mut self) {
        self.world.payee.clock().advance_ms(DOC_CACHE_MS);
        send_request(&mut self.world.shop, self.id).await;
    }

    /// Receive that message, which then waits for its sender to be looked up.
    async fn receive_waiting(&self) {
        let first = self.driver.receive().await.unwrap().report;
        assert_eq!((kinds(first.events).len(), first.senders_awaited), (0, 1));
    }

    /// Reject the first payee's request, and let the tasks run as far as they get.
    async fn rejected(&self) -> String {
        let msg_id = self.reject(self.world.request).await.unwrap();
        self.runtime.settled().await;
        msg_id
    }

    async fn status(&self, request: RequestRef) -> RequestStatus {
        test_world::status(&self.driver, request).await
    }

    async fn delivery(&self, msg_id: &str) -> Option<MessageDelivery> {
        let msg_id = msg_id.to_owned();
        let read = self.driver.read(move |wallet| {
            Box::pin(async move { Ok(wallet.message_delivery(&msg_id).await?) })
        });
        read.await.unwrap()
    }

    /// Whether a preview of the first request finds that its payee can't be paid.
    async fn preview_is_refused(&self) -> bool {
        let request = self.world.request;
        let preview = self.driver.with_payee(move |wallet| {
            Box::pin(async move {
                let options = PayOptions::default();
                Ok(wallet
                    .request_destination_preview(&request, options)
                    .await?)
            })
        });
        let Err(error) = preview.await else {
            return false;
        };
        let refusal = error.failure().and_then(|failure| failure.refusal.as_ref());
        assert!(
            matches!(refusal.map(|r| r.sdk()), Some(Refusal::Destination(_))),
            "{error:?}"
        );
        true
    }

    /// [`Driver::flush`] and [`Driver::message_delivery_after_try`], as far as they get.
    async fn waits(&self, msg_id: &str) -> (Wait<()>, Wait<Option<MessageDelivery>>) {
        let delivery = self.driver.message_delivery_after_try(msg_id.to_owned());
        let waits = (tokio::spawn(self.driver.flush()), tokio::spawn(delivery));
        self.runtime.settled().await;
        waits
    }
}

type Wait<T> = JoinHandle<Result<T, WalletError>>;

#[tokio::test]
async fn test_peer_work_message_goes_with_no_further_call() {
    let mut p = Payer::new().await;
    let msg_id = p.rejected().await;
    assert_eq!(received(&mut p.world.shop).await, [REJECTION]);
    let told = p.delivery(&msg_id).await;
    assert!(
        matches!(told, Some(MessageDelivery::Accepted { .. })),
        "{told:?}"
    );
}

#[tokio::test]
async fn test_peer_work_message_of_a_call_that_fails_after_it_goes_too() {
    let mut p = Payer::new().await;
    let request = p.world.request;
    let call = p.driver.call(move |wallet| {
        Box::pin(async move {
            wallet.reject_request(&request, None).await?;
            // It is rejected already.
            wallet.reject_request(&request, None).await?;
            Ok(())
        })
    });
    let failed = call.await;
    assert!(failed.is_err(), "{failed:?}");
    p.runtime.settled().await;
    assert_eq!(received(&mut p.world.shop).await, [REJECTION]);
}

#[tokio::test]
async fn test_peer_work_message_to_an_unreachable_contact_waits_for_the_next_flush() {
    let mut p = Payer::new().await;
    let origin = p.world.payee.origin().to_owned();
    p.world.router.remove(&origin);
    let msg_id = p.rejected().await;
    let asked = || {
        let log = p.world.router.log();
        log.iter().filter(|made| made.contains(&origin)).count()
    };
    let once = asked();
    let told = p.delivery(&msg_id).await;
    assert!(
        matches!(told, Some(MessageDelivery::Queued { tries: 1, .. })),
        "{told:?}"
    );
    p.runtime.settled().await;
    assert_eq!(asked(), once);
    p.world.router.add(&origin, Arc::clone(&p.slow) as Arc<_>);
    p.driver.flush().await.unwrap();
    assert_eq!(received(&mut p.world.shop).await, [REJECTION]);
}

#[tokio::test]
async fn test_peer_work_flush_sends_also_when_its_caller_stops_waiting() {
    let mut p = Payer::new().await;
    let origin = p.world.payee.origin().to_owned();
    p.world.router.remove(&origin);
    p.rejected().await;
    p.world.router.add(&origin, Arc::clone(&p.slow) as Arc<_>);
    drop(p.driver.flush());
    p.runtime.settled().await;
    assert_eq!(received(&mut p.world.shop).await, [REJECTION]);
}

#[tokio::test]
async fn test_peer_work_slow_contact_holds_up_no_call_and_no_other_message() {
    let mut p = Payer::new().await;
    p.hold(true);
    let slow = p.rejected().await;
    assert_eq!(p.slow.under_way.load(Ordering::SeqCst), 1);
    // No time passes here.
    assert_eq!(p.status(p.other_request).await, RequestStatus::Open);
    p.driver.receive().await.unwrap();
    p.reject(p.other_request).await.unwrap();
    p.runtime.settled().await;
    assert_eq!(received(&mut p.other_shop).await, [REJECTION]);
    // It has one task, which still waits for its first answer.
    assert_eq!(p.asked(), 1);
    let told = p.delivery(&slow).await;
    assert!(
        matches!(told, Some(MessageDelivery::Queued { tries: 0, .. })),
        "{told:?}"
    );
    p.hold(false);
    p.runtime.settled().await;
    assert_eq!(received(&mut p.world.shop).await, [REJECTION]);
}

#[tokio::test]
async fn test_peer_work_sender_of_a_waiting_message_is_looked_up() {
    for down in [false, true] {
        let mut p = Payer::new().await;
        p.send_to_look_up().await;
        let (payee, homeserver) = (p.world.request.payee, p.world.payee.homeserver());
        let reads = homeserver.identity_reads(&payee);
        homeserver.set_down(down);
        p.receive_waiting().await;
        p.runtime.settled().await;
        assert_eq!(homeserver.identity_reads(&payee), reads + 1);
        let next = p.driver.receive().await.unwrap().report;
        let expected: &[&str] = if down { &[] } else { &[REQUEST] };
        assert_eq!(kinds(next.events), expected, "down: {down}");
    }
}

#[tokio::test]
async fn test_peer_work_sender_is_looked_up_with_no_call_in_a_wallet_opened_again() {
    let mut p = Payer::new().await;
    p.send_to_look_up().await;
    let (payee, homeserver) = (p.world.request.payee, p.world.payee.homeserver());
    homeserver.set_down(true);
    p.receive_waiting().await;
    p.runtime.settled().await;
    p.driver.close().await.unwrap();
    homeserver.set_down(false);
    let reads = homeserver.identity_reads(&payee);
    p.driver = p.host.load(p.world.env(), p.app).await;
    p.runtime.settled().await;
    assert_eq!(homeserver.identity_reads(&payee), reads + 1);
    let next = p.driver.receive().await.unwrap().report;
    assert_eq!(
        (kinds(next.events), next.senders_awaited),
        (vec![REQUEST.to_owned()], 0)
    );
}

#[tokio::test]
async fn test_peer_work_flush_waits_for_the_look_up_of_a_sender() {
    let mut p = Payer::new().await;
    let (slow, env) = SlowHomeserver::before(p.world.env(), p.world.request.payee);
    p.reopen_on(env).await;
    p.send_to_look_up().await;
    p.receive_waiting().await;
    p.runtime.settled().await;
    assert_eq!(slow.asked(), 1);
    let flush = tokio::spawn(p.driver.flush());
    p.runtime.settled().await;
    assert!(!flush.is_finished());
    slow.answer();
    flush.await.unwrap().unwrap();
}

#[tokio::test]
async fn test_peer_work_flush_waits_for_a_look_up_that_starts_meanwhile() {
    let mut p = Payer::new().await;
    let (slow, env) = SlowHomeserver::before(p.world.env(), p.world.request.payee);
    let (slow_too, env) = SlowHomeserver::before(env, p.other_shop.identity());
    p.reopen_on(env).await;
    p.send_to_look_up().await;
    p.receive_waiting().await;
    let flush = tokio::spawn(p.driver.flush());
    p.runtime.settled().await;
    send_request(&mut p.other_shop, p.id).await;
    p.driver.receive().await.unwrap();
    p.runtime.settled().await;
    assert_eq!((slow.asked(), slow_too.asked()), (1, 1));
    slow.answer();
    p.runtime.settled().await;
    assert!(!flush.is_finished());
    slow_too.answer();
    flush.await.unwrap().unwrap();
}

#[tokio::test]
async fn test_peer_work_flush_waits_for_no_send_that_starts_meanwhile() {
    let mut p = Payer::new().await;
    let (slow, env) = SlowHomeserver::before(p.world.env(), p.other_shop.identity());
    p.reopen_on(env).await;
    p.world.clock().advance_ms(DOC_CACHE_MS);
    send_request(&mut p.other_shop, p.id).await;
    p.receive_waiting().await;
    let flush = tokio::spawn(p.driver.flush());
    p.runtime.settled().await;
    assert!(!flush.is_finished());
    p.hold(true);
    p.rejected().await;
    slow.answer();
    p.runtime.settled().await;
    assert!(flush.is_finished(), "it waits for the send");
    flush.await.unwrap().unwrap();
    assert_eq!(p.slow.under_way.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn test_peer_work_flush_waits_for_no_ask_to_a_newly_added_contact() {
    let mut p = Payer::new().await;
    let payee = p.world.request.payee;
    p.hold(true);
    let added = p.driver.call(move |wallet| {
        Box::pin(async move {
            // Only a contact that wasn't admitted before is asked.
            wallet.app_mut().remove_reply(&payee).await?;
            Ok(wallet.keep_peer(&payee).await?)
        })
    });
    added.await.unwrap();
    p.runtime.settled().await;
    assert_eq!(p.slow.under_way.load(Ordering::SeqCst), 1);
    let flush = tokio::spawn(p.driver.flush());
    p.runtime.settled().await;
    assert!(flush.is_finished(), "it waits for the ask");
    flush.await.unwrap().unwrap();
    assert_eq!(p.slow.under_way.load(Ordering::SeqCst), 1);
    // But it waits for a message that goes behind the ask.
    p.rejected().await;
    let flush = tokio::spawn(p.driver.flush());
    p.runtime.settled().await;
    assert!(!flush.is_finished());
    p.hold(false);
    flush.await.unwrap().unwrap();
    assert!(received(&mut p.world.shop)
        .await
        .contains(&REJECTION.to_owned()));
}

#[tokio::test]
async fn test_peer_work_flush_waits_for_no_look_up_of_a_payee() {
    let p = Payer::new().await;
    p.world.clock().advance_ms(DOC_CACHE_MS);
    p.hold(true);
    assert!(!p.preview_is_refused().await);
    p.runtime.settled().await;
    assert_eq!(p.slow.under_way.load(Ordering::SeqCst), 1);
    let flush = tokio::spawn(p.driver.flush());
    p.runtime.settled().await;
    assert!(flush.is_finished(), "it waits for the look-up");
    flush.await.unwrap().unwrap();
    assert_eq!(p.slow.under_way.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn test_peer_work_late_look_up_of_a_payee_is_applied() {
    for away in [false, true] {
        let p = Payer::new().await;
        let (payee, request) = (&p.world.payee, p.world.request);
        // The payee has removed the app that asked. Its Homeserver still has the older document.
        let older = payee.homeserver().file(request.payee, IDENTITY_PATH);
        let shop = p.world.shop.app_id();
        let removed = payee.next_doc(|body| body.apps.retain(|app| app.app_id != shop));
        removed.unwrap();
        let homeserver = payee.homeserver();
        homeserver.put(request.payee, IDENTITY_PATH, older.unwrap());
        payee.clock().advance_ms(DOC_CACHE_MS);
        if away {
            p.world.router.remove(payee.origin());
        }
        // A preview doesn't wait for the Dispatch.
        assert!(!p.preview_is_refused().await, "away: {away}");
        p.runtime.settled().await;
        // What the wallet holds of the payee, which can't be read any more.
        p.world.router.remove(payee.origin());
        homeserver.set_down(true);
        let held = p.driver.call(move |wallet| {
            Box::pin(async move {
                let held = wallet.app_mut().identity_of(&request.payee, false).await?;
                Ok(held.doc.body().apps.iter().any(|app| app.app_id == shop))
            })
        });
        assert_eq!(held.await.unwrap(), away);
        assert_eq!(p.preview_is_refused().await, !away);
    }
}

#[tokio::test]
async fn test_peer_work_step_that_fails_is_put_off_until_the_next_flush() {
    for panics in [true, false] {
        let mut p = Payer::new().await;
        p.slow.panics.store(panics, Ordering::SeqCst);
        p.hold(true);
        let msg_id = p.rejected().await;
        if !panics {
            // The step that takes the answer can't write.
            p.world.store.fail_put_once(b"");
        }
        p.hold(false);
        p.runtime.settled().await;
        p.runtime.settled().await;
        assert_eq!(p.asked(), 1, "panics: {panics}");
        let told = p.delivery(&msg_id).await;
        assert!(
            matches!(told, Some(MessageDelivery::Queued { .. })),
            "{told:?}"
        );
        // That call started no other task.
        p.runtime.settled().await;
        assert_eq!(p.asked(), 1, "panics: {panics}");
        p.slow.panics.store(false, Ordering::SeqCst);
        p.driver.flush().await.unwrap();
        assert_eq!(received(&mut p.world.shop).await, [REJECTION]);
    }
}

#[tokio::test]
async fn test_peer_work_saved_writes_go_with_no_further_call() {
    let mut p = Payer::new().await;
    // The own Dispatch doesn't answer the first write. The second is saved behind it.
    p.world.own_dispatch().fail_next(Fault::Unanswered {
        path: "/ops".into(),
        after: 0,
    });
    let first = p.reject(p.world.request).await;
    assert!(first.is_err(), "{first:?}");
    p.runtime.settled().await;
    assert_eq!(received(&mut p.world.shop).await, [""; 0]);
    let _ = p.reject(p.other_request).await;
    p.runtime.settled().await;
    assert_eq!(received(&mut p.world.shop).await, [REJECTION]);
    assert_eq!(received(&mut p.other_shop).await, [REJECTION]);
}

#[tokio::test]
async fn test_peer_work_waits_end_once_the_message_was_tried() {
    let p = Payer::new().await;
    p.hold(true);
    let msg_id = p.rejected().await;
    let (flush, delivery) = p.waits(&msg_id).await;
    assert!(!flush.is_finished() && !delivery.is_finished());
    // One that no try is due for.
    let unknown = p.driver.message_delivery_after_try("unknown".into());
    assert_eq!(unknown.await.unwrap(), None);
    p.hold(false);
    flush.await.unwrap().unwrap();
    let told = delivery.await.unwrap().unwrap();
    assert!(
        matches!(told, Some(MessageDelivery::Accepted { .. })),
        "{told:?}"
    );
}

#[tokio::test]
async fn test_peer_work_waits_end_also_for_a_message_that_was_not_delivered() {
    let p = Payer::new().await;
    p.hold(true);
    let msg_id = p.rejected().await;
    let (flush, delivery) = p.waits(&msg_id).await;
    let unreachable = Fault::Unreachable {
        path: String::new(),
        after: 0,
    };
    p.world.payee.dispatch().fail_next(unreachable);
    p.hold(false);
    flush.await.unwrap().unwrap();
    let told = delivery.await.unwrap().unwrap();
    assert!(
        matches!(told, Some(MessageDelivery::Queued { tries: 1, .. })),
        "{told:?}"
    );
}

#[tokio::test]
async fn test_peer_work_ends_with_the_wallet() {
    let mut p = Payer::new().await;
    p.hold(true);
    let msg_id = p.rejected().await;
    let (flush, delivery) = p.waits(&msg_id).await;
    assert_eq!(p.slow.under_way.load(Ordering::SeqCst), 1);
    p.driver.close().await.unwrap();
    let flushed = flush.await.unwrap();
    assert!(matches!(flushed, Err(WalletError::Closed)), "{flushed:?}");
    let told = delivery.await.unwrap();
    assert!(matches!(told, Err(WalletError::Closed)), "{told:?}");
    p.runtime.settled().await;
    assert_eq!(p.slow.under_way.load(Ordering::SeqCst), 0);
    p.hold(false);
    p.runtime.settled().await;
    assert_eq!(p.asked(), 1);
    assert_eq!(received(&mut p.world.shop).await, [""; 0]);
}

#[tokio::test]
async fn test_peer_work_waits_for_an_unsent_message_end_in_a_removed_app() {
    let p = Payer::new().await;
    p.hold(true);
    let msg_id = p.rejected().await;
    let (flush, delivery) = p.waits(&msg_id).await;
    p.world.remove(p.app);
    // A read that finds the removal leaves nothing to send.
    let read = p.driver.receive().await;
    assert!(read.unwrap_err().is_app_removed());
    p.runtime.settled().await;
    assert!(delivery.is_finished(), "it waits for the send");
    let told = delivery.await.unwrap().unwrap();
    assert!(
        matches!(told, Some(MessageDelivery::Queued { .. })),
        "{told:?}"
    );
    // The request under way still ends first.
    assert!(!flush.is_finished());
    p.hold(false);
    p.runtime.settled().await;
    assert!(flush.is_finished(), "the flush goes on");
    flush.await.unwrap().unwrap();
    assert_eq!(p.asked(), 1);
}

/// The tasks alone, and the time their budget goes by.
fn tasks() -> (Arc<Tasks>, TestRuntime) {
    let runtime = TestRuntime::default();
    (Arc::new(Tasks::new(Arc::new(runtime.clone()))), runtime)
}

/// A task that ends as the test says.
fn task(tasks: &Arc<Tasks>, kind: TaskKind) -> oneshot::Sender<()> {
    let (end, ended) = oneshot::channel();
    tasks.spawn(kind, async move {
        let _ = ended.await;
    });
    end
}

fn finish(tasks: &Arc<Tasks>) -> JoinHandle<()> {
    let tasks = Arc::clone(tasks);
    tokio::spawn(async move { tasks.finish().await })
}

#[tokio::test]
async fn test_peer_work_finish_waits_for_the_tasks_there_are_but_no_unawaited_one() {
    let (tasks, runtime) = tasks();
    let _unawaited = task(&tasks, TaskKind::Unawaited);
    finish(&tasks).await.unwrap();
    let [first, send] = [(); 2].map(|()| task(&tasks, TaskKind::Sends));
    let finished = finish(&tasks);
    runtime.settled().await;
    first.send(()).unwrap();
    // However long it takes.
    runtime.pass(10 * DEFAULT_CALL_BUDGET_MS).await;
    assert!(!finished.is_finished());
    let _later = task(&tasks, TaskKind::Sends);
    send.send(()).unwrap();
    finished.await.unwrap();
}

#[tokio::test]
async fn test_peer_work_finish_waits_for_no_send_that_starts_meanwhile() {
    let (tasks, runtime) = tasks();
    let send = task(&tasks, TaskKind::Sends);
    let finished = finish(&tasks);
    runtime.settled().await;
    let _later = task(&tasks, TaskKind::Sends);
    send.send(()).unwrap();
    finished.await.unwrap();
}

#[tokio::test]
async fn test_peer_work_finish_counts_its_budget_from_its_start() {
    let (tasks, runtime) = tasks();
    let look_up = task(&tasks, TaskKind::LooksUp);
    let finished = finish(&tasks);
    runtime.pass(DEFAULT_CALL_BUDGET_MS).await;
    assert!(!finished.is_finished());
    let _next = task(&tasks, TaskKind::LooksUp);
    look_up.send(()).unwrap();
    finished.await.unwrap();
}

#[tokio::test]
async fn test_peer_work_finish_waits_for_further_look_ups_within_its_budget() {
    let (tasks, runtime) = tasks();
    let mut look_up = task(&tasks, TaskKind::LooksUp);
    let finished = finish(&tasks);
    for ms in [0, DEFAULT_CALL_BUDGET_MS - 1] {
        runtime.pass(ms).await;
        let next = task(&tasks, TaskKind::LooksUp);
        look_up.send(()).unwrap();
        look_up = next;
        runtime.settled().await;
        assert!(!finished.is_finished());
    }
    runtime.pass(1).await;
    assert!(!finished.is_finished());
    let _next = task(&tasks, TaskKind::LooksUp);
    look_up.send(()).unwrap();
    finished.await.unwrap();
}

#[tokio::test]
async fn test_peer_work_waits_end_with_the_messages_left_to_try() {
    let (tasks, _) = tasks();
    let names = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
    let mut tried = tasks.tried(names(&["one", "two"]));
    let _told = tasks.delivery("one".to_owned());
    // Its caller has gone.
    drop(tasks.delivery("two".to_owned()));
    let ended = |left: &[&str]| {
        let ended = tasks.end_waits(&names(left));
        ended.into_iter().map(|(msg_id, _)| msg_id).collect()
    };
    let none: Vec<String> = ended(&["one", "two", "three"]);
    assert!(none.is_empty());
    assert_eq!(ended(&["two", "three"]), ["one"]);
    assert_eq!(tried.try_recv(), Ok(None));
    assert!(ended(&["three"]).is_empty());
    // It is dropped.
    assert!(tried.try_recv().is_err());
    assert!(!tasks.has_waits());
}

#[tokio::test]
async fn test_peer_work_closed_begins_no_task_and_no_wait() {
    let (tasks, runtime) = tasks();
    let _running = task(&tasks, TaskKind::Sends);
    let finished = finish(&tasks);
    let tried = tasks.tried(["message".to_owned()].into());
    runtime.settled().await;
    assert!(!finished.is_finished());
    tasks.close();
    finished.await.unwrap();
    assert!(tried.await.is_err());
    // A call under way at the close may still ask for these.
    assert!(tasks.tried(["message".to_owned()].into()).await.is_err());
    assert!(tasks.delivery("message".to_owned()).await.is_err());
    let never = task(&tasks, TaskKind::Sends);
    assert!(never.is_canceled());
    let asked = tasks.unless_closed(async { panic!("it asks") }).await;
    assert!(matches!(asked, Err::<(), _>(WalletError::Closed)));
}
