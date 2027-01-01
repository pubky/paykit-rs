//! The tasks of the SDK's own wallet, at the Dispatch client's scripted Dispatch. The wallet sends
//! nothing inside its calls here ([`Paykit::send_apart`]), so what arrives was sent by a task.

use super::*;
use crate::driver::Driver;
use crate::test_world::{ask_to_pay, kinds, received, send_request, World};
use crate::testing::{TestHost, TestRuntime};
use paykit_sdk::{PayOptions, PayeeLookUp, PayeeTurn, Refusal, RequestRef, RequestStatus};
use pubky_dispatch_client::app::DOC_CACHE_MS;
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport, TransportError};
use pubky_dispatch_core::records::IDENTITY_PATH;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::task::JoinHandle;

const REJECTION: &str = "paykit.payment_request_rejection";
const REQUEST: &str = "paykit.payment_request";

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
    runtime: TestRuntime,
    world: World,
    /// The Dispatch of the first payee.
    slow: Arc<Slow>,
    other_shop: Paykit,
    other_request: RequestRef,
    id: [u8; 32],
    driver: Driver,
}

impl Payer {
    async fn new() -> Self {
        let host = TestHost::default();
        let (rail, runtime) = (host.rail(), host.runtime);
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
            runtime,
            world,
            slow,
            other_shop,
            other_request,
            id: wallet.identity(),
            driver: Driver::start(wallet, rail),
        }
    }

    fn hold(&self, held: bool) {
        self.slow.held.store(held, Ordering::SeqCst);
    }

    fn asked(&self) -> usize {
        self.slow.asked.load(Ordering::SeqCst)
    }

    /// Reject `request`, which leaves a message to its payee. Returns the message's ID.
    async fn reject(&self, request: RequestRef) -> Result<String, WalletError> {
        let call = self.driver.call(move |wallet| {
            Box::pin(async move { Ok(wallet.reject_request(&request, None).await?) })
        });
        call.await
    }

    /// Reject the first payee's request, and let the tasks run as far as they get.
    async fn rejected(&self) -> String {
        let msg_id = self.reject(self.world.request).await.unwrap();
        self.runtime.settled().await;
        msg_id
    }

    async fn status(&self, request: RequestRef) -> RequestStatus {
        let read = self
            .driver
            .read(move |wallet| Box::pin(async move { Ok(wallet.request(&request).await?) }));
        read.await.unwrap().status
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
        let preview = self.driver.call(move |wallet| {
            Box::pin(async move {
                let mut look_up = PayeeLookUp::default();
                loop {
                    let turn = wallet.payee_turn(look_up, move |app| {
                        let options = PayOptions::default();
                        Box::pin(
                            async move { app.request_destination_preview(&request, options).await },
                        )
                    });
                    look_up = match turn.await {
                        PayeeTurn::Ask(ask) => ask.ask().await,
                        PayeeTurn::Done(Ok(_)) => return Ok(false),
                        PayeeTurn::Done(Err(error)) => {
                            let refusal = error.refusal();
                            assert!(
                                matches!(refusal, Some(Refusal::Destination(_))),
                                "{error:?}"
                            );
                            return Ok(true);
                        }
                    };
                }
            })
        });
        preview.await.unwrap()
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
        // The wallet's copy of the sender's `identity.json` is too old to judge by.
        p.world.payee.clock().advance_ms(DOC_CACHE_MS);
        send_request(&mut p.world.shop, p.id).await;
        let (payee, homeserver) = (p.world.request.payee, p.world.payee.homeserver());
        let reads = homeserver.identity_reads(&payee);
        homeserver.set_down(down);
        let first = p.driver.receive().await.unwrap().report;
        assert_eq!((kinds(first.events).len(), first.senders_awaited), (0, 1));
        p.runtime.settled().await;
        assert_eq!(homeserver.identity_reads(&payee), reads + 1);
        let next = p.driver.receive().await.unwrap().report;
        let expected: &[&str] = if down { &[] } else { &[REQUEST] };
        assert_eq!(kinds(next.events), expected, "down: {down}");
    }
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
    let send = task(&tasks, TaskKind::Sends);
    let finished = finish(&tasks);
    // However long it takes.
    runtime.pass(10 * DEFAULT_CALL_BUDGET_MS).await;
    assert!(!finished.is_finished());
    let _later = task(&tasks, TaskKind::Sends);
    send.send(()).unwrap();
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
    runtime.settled().await;
    assert!(!finished.is_finished());
    tasks.close();
    finished.await.unwrap();
    // A call under way at the close may still ask for these.
    assert!(tasks.tried(["message".to_owned()].into()).await.is_err());
    assert!(tasks.delivery("message".to_owned()).await.is_err());
    let never = task(&tasks, TaskKind::Sends);
    assert!(never.is_canceled());
}
