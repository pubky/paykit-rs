//! The loop with the SDK's own wallet, at the Dispatch client's scripted Dispatch. Time passes only
//! as a test says.

use super::*;
use crate::test_world::{kinds, received, send_request, World};
use crate::testing::{TestHost, TestRuntime};
use futures_channel::oneshot;
use paykit_sdk::{MessageDelivery, PaykitConfig, RequestStatus};
use pubky_dispatch_client::app::{AppEvent, MAX_PAUSE_MS, MIN_PAUSE_MS};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use tokio::task::JoinHandle;

const REJECTION: &str = "paykit.payment_request_rejection";
const REQUEST: &str = "paykit.payment_request";
const WAIT_MS: u64 = MAX_WAIT_SECONDS as u64 * 1_000;

/// A wallet whose feed is read to its end.
struct Payer {
    host: TestHost,
    world: World,
    id: [u8; 32],
    app: [u8; 16],
    driver: Driver,
}

/// A loop on the wallet, and the host it hands its reads to.
struct Follower {
    runtime: TestRuntime,
    reads: Arc<Mutex<Vec<FeedRead>>>,
    /// Whether the host takes them.
    takes: Arc<AtomicBool>,
    stop: oneshot::Sender<()>,
    ended: JoinHandle<Result<FeedEnd, WalletError>>,
}

impl Payer {
    /// Its Dispatch holds the waits on the feed, or ends each at once.
    async fn new(holds: bool) -> Self {
        let host = TestHost::default();
        let rail = host.rail();
        let timer = Arc::new(host.runtime.clone());
        let (world, mut wallet) = World::new(Arc::clone(&rail) as Arc<_>, timer).await;
        if holds {
            world.hold_feed_waits();
        }
        wallet.send_apart(true);
        Self {
            host,
            world,
            id: wallet.identity(),
            app: wallet.app_id(),
            driver: Driver::start(wallet, rail),
        }
    }

    /// Load the wallet again from its store.
    async fn reopen(&mut self) {
        self.driver.close().await.unwrap();
        let rail = self.host.rail();
        let loaded = Paykit::load(
            self.world.env(),
            PaykitConfig::default(),
            self.app,
            Arc::clone(&rail) as Arc<_>,
            Arc::new(self.host.runtime.clone()),
        );
        self.driver = Driver::start(Box::pin(loaded).await.unwrap(), rail);
    }

    /// Start the loop, and let it run as far as it gets.
    async fn follow(&self) -> Follower {
        let follower = self.start();
        self.host.runtime.settled().await;
        follower
    }

    fn start(&self) -> Follower {
        let reads = Arc::new(Mutex::new(Vec::new()));
        let takes = Arc::new(AtomicBool::new(true));
        let (stop, stopped) = oneshot::channel();
        let (given, taken) = (Arc::clone(&reads), Arc::clone(&takes));
        let followed = self.driver.follow_feed(
            async move {
                // A test that drops it never stops the loop.
                if stopped.await.is_err() {
                    std::future::pending::<()>().await;
                }
            },
            move |read| {
                given.lock().unwrap().push(read);
                let taken = taken.load(Ordering::SeqCst);
                async move { taken }
            },
        );
        Follower {
            runtime: self.host.runtime.clone(),
            reads,
            takes,
            stop,
            ended: tokio::spawn(followed),
        }
    }

    /// How many waits on the feed the Dispatch was asked for.
    fn waits(&self) -> usize {
        let log = self.world.router.log();
        log.iter().filter(|made| made.contains("wait=")).count()
    }

    fn held(&self) -> usize {
        self.world.own_dispatch().held_reads()
    }

    async fn status(&self) -> RequestStatus {
        let request = self.world.request;
        let read = self
            .driver
            .read(move |wallet| Box::pin(async move { Ok(wallet.request(&request).await?) }));
        read.await.unwrap().status
    }

    async fn unacknowledged(&self) -> Vec<AppEvent> {
        let listed = self
            .driver
            .tidy(|wallet| Box::pin(async move { Ok(wallet.unacknowledged_events().await?) }));
        listed.await.unwrap()
    }
}

impl Follower {
    /// Which reads failed since the last look.
    fn failed(&self) -> Vec<bool> {
        let reads = std::mem::take(&mut *self.reads.lock().unwrap());
        reads.iter().map(Result::is_err).collect()
    }

    /// The events of each read since the last look.
    fn events(&self) -> Vec<Vec<AppEvent>> {
        let reads = std::mem::take(&mut *self.reads.lock().unwrap());
        let events = reads.into_iter().map(|read| read.unwrap().report.events);
        events.collect()
    }

    /// How the loop ended, with no further time.
    async fn end(self) -> Result<FeedEnd, WalletError> {
        self.runtime.settled().await;
        assert!(self.ended.is_finished(), "the loop goes on");
        self.ended.await.unwrap()
    }
}

#[tokio::test]
async fn test_feed_calls_and_peer_tasks_go_on_while_a_wait_is_held() {
    let mut p = Payer::new(true).await;
    let follower = p.follow().await;
    assert_eq!((follower.failed(), p.held()), (vec![false], 1));
    // No time passes here.
    assert_eq!(p.status().await, RequestStatus::Open);
    assert_eq!((p.waits(), p.held()), (1, 1));
    let request = p.world.request;
    let reject = p.driver.call(move |wallet| {
        Box::pin(async move { Ok(wallet.reject_request(&request, None).await?) })
    });
    let msg_id = reject.await.unwrap();
    let told = p.driver.message_delivery_after_try(msg_id).await.unwrap();
    assert!(
        matches!(told, Some(MessageDelivery::Accepted { .. })),
        "{told:?}"
    );
    assert_eq!(received(&mut p.world.shop).await, [REJECTION]);
    assert!(!follower.ended.is_finished());
}

#[tokio::test]
async fn test_feed_message_ends_the_wait_and_is_handed_over() {
    let mut p = Payer::new(true).await;
    let follower = p.follow().await;
    follower.failed();
    send_request(&mut p.world.shop, p.id).await;
    p.host.runtime.settled().await;
    let read: Vec<String> = follower.events().into_iter().flat_map(kinds).collect();
    assert_eq!(read, [REQUEST]);
    assert_eq!(p.held(), 1);
}

#[tokio::test]
async fn test_feed_read_cut_short_by_a_call_goes_on_with_no_wait() {
    let mut p = Payer::new(true).await;
    for _ in 0..2 {
        send_request(&mut p.world.shop, p.id).await;
    }
    let (release, released) = oneshot::channel();
    let held = p.driver.call(|_| {
        Box::pin(async {
            let _ = released.await;
            Ok(())
        })
    });
    // The first read waits for the wallet, and the call behind it.
    let follower = p.follow().await;
    let behind = p.driver.call(|_| Box::pin(async { Ok(()) }));
    release.send(()).unwrap();
    held.await.unwrap();
    behind.await.unwrap();
    p.host.runtime.settled().await;
    let read: Vec<Vec<String>> = follower.events().into_iter().map(kinds).collect();
    // The first ended for the call, before the last message.
    assert_eq!(read.len(), 2, "{read:?}");
    assert_eq!(read.concat(), [REQUEST; 2]);
    assert_eq!(p.waits(), 1);
}

#[tokio::test]
async fn test_feed_dispatch_that_ends_every_wait_at_once_gets_growing_pauses() {
    let p = Payer::new(false).await;
    let _follower = p.follow().await;
    assert_eq!(p.waits(), 1);
    let (mut waits, mut pause_ms) = (1, MIN_PAUSE_MS);
    for _ in 0..8 {
        p.host.runtime.pass(pause_ms - 1).await;
        assert_eq!(p.waits(), waits, "{pause_ms}");
        p.host.runtime.pass(1).await;
        waits += 1;
        assert_eq!(p.waits(), waits, "{pause_ms}");
        pause_ms = (pause_ms * 2).min(MAX_PAUSE_MS);
    }
    assert_eq!(pause_ms, MAX_PAUSE_MS);
}

#[tokio::test]
async fn test_feed_wait_held_to_its_end_is_followed_by_the_next_with_no_pause() {
    let p = Payer::new(true).await;
    let _follower = p.follow().await;
    for waits in 1..4 {
        assert_eq!((p.waits(), p.held()), (waits, 1));
        p.world.clock().advance_ms(WAIT_MS);
        p.host.runtime.pass(WAIT_MS).await;
        p.world.own_dispatch().release_held_reads();
        p.host.runtime.settled().await;
    }
}

#[tokio::test]
async fn test_feed_failed_read_is_handed_over_and_tried_again_after_a_pause() {
    let p = Payer::new(true).await;
    p.world.lose_own_dispatch();
    let follower = p.follow().await;
    assert_eq!(follower.failed(), [true]);
    for pause_ms in [MIN_PAUSE_MS, 2 * MIN_PAUSE_MS] {
        p.host.runtime.pass(pause_ms - 1).await;
        assert_eq!(follower.failed(), [false; 0]);
        p.host.runtime.pass(1).await;
        assert_eq!(follower.failed(), [true]);
    }
    p.world.hold_feed_waits();
    p.host.runtime.pass(4 * MIN_PAUSE_MS).await;
    assert_eq!((follower.failed(), p.held()), (vec![false], 1));
}

#[tokio::test]
async fn test_feed_event_comes_again_until_the_host_acknowledges_it() {
    let mut p = Payer::new(true).await;
    let request = p.world.request;
    // The end of a message given up before it was sent waits for an acknowledgement.
    let given_up = p.driver.call(move |wallet| {
        Box::pin(async move {
            wallet.app_mut().hold_queued(&request.payee).await?;
            wallet.reject_request(&request, None).await?;
            Ok(wallet.app_mut().withdraw_queued(&request.payee).await?)
        })
    });
    given_up.await.unwrap();
    let duties = |follower: &Follower| {
        let events = follower.events().into_iter().flatten();
        events.filter(AppEvent::is_duty).collect::<Vec<_>>()
    };
    let waiting = p.unacknowledged().await;
    assert_eq!(waiting.len(), 1);
    for _ in 0..2 {
        p.reopen().await;
        let follower = p.follow().await;
        assert_eq!(duties(&follower), waiting);
        assert_eq!(p.unacknowledged().await, waiting);
    }
    let last = waiting[0].id().unwrap();
    let acknowledged = p.driver.tidy(move |wallet| {
        Box::pin(async move { Ok(wallet.app_mut().ack_events_for("paykit", last).await?) })
    });
    acknowledged.await.unwrap();
    p.reopen().await;
    let follower = p.follow().await;
    assert_eq!(duties(&follower), []);
}

#[tokio::test]
async fn test_feed_read_the_host_does_not_take_ends_the_loop() {
    let p = Payer::new(true).await;
    let follower = p.start();
    follower.takes.store(false, Ordering::SeqCst);
    let reads = Arc::clone(&follower.reads);
    assert_eq!(follower.end().await.unwrap(), FeedEnd::NotTaken);
    assert_eq!((reads.lock().unwrap().len(), p.waits()), (1, 0));
}

#[tokio::test]
async fn test_feed_stop_ends_a_held_wait_and_a_pause() {
    for holds in [true, false] {
        let p = Payer::new(holds).await;
        let follower = p.follow().await;
        assert_eq!((p.waits(), p.held()), (1, usize::from(holds)));
        follower.stop.send(()).unwrap();
        p.host.runtime.settled().await;
        assert!(follower.ended.is_finished(), "holds: {holds}");
        assert_eq!(follower.ended.await.unwrap().unwrap(), FeedEnd::Stopped);
        // The wallet stays open, and another loop can follow.
        assert_eq!(p.held(), 0);
        let again = p.follow().await;
        assert_eq!(again.failed(), [false]);
    }
}

#[tokio::test]
async fn test_feed_stop_before_the_start_reads_nothing() {
    let p = Payer::new(true).await;
    let never = p
        .driver
        .follow_feed(async {}, |_| async { panic!("it read") });
    assert_eq!(never.await.unwrap(), FeedEnd::Stopped);
}

#[tokio::test]
async fn test_feed_stop_and_close_wait_for_no_host_that_never_takes_a_read() {
    for closes in [true, false] {
        let p = Payer::new(true).await;
        let (stop, stopped) = oneshot::channel::<()>();
        let stopped = async {
            let _ = stopped.await;
        };
        let followed = p
            .driver
            .follow_feed(stopped, |_| std::future::pending::<bool>());
        let followed = tokio::spawn(followed);
        p.host.runtime.settled().await;
        assert!(!followed.is_finished());
        if closes {
            p.driver.close().await.unwrap();
        } else {
            stop.send(()).unwrap();
        }
        p.host.runtime.settled().await;
        assert!(followed.is_finished(), "closes: {closes}");
        match followed.await.unwrap() {
            Err(WalletError::Closed) => assert!(closes),
            end => assert!(!closes && end.unwrap() == FeedEnd::Stopped),
        }
    }
}

#[tokio::test]
async fn test_feed_close_ends_a_held_wait_and_a_pause() {
    for holds in [true, false] {
        let p = Payer::new(holds).await;
        let follower = p.follow().await;
        assert_eq!((p.waits(), p.held()), (1, usize::from(holds)));
        p.driver.close().await.unwrap();
        let end = follower.end().await;
        assert!(matches!(end, Err(WalletError::Closed)), "{end:?}");
        assert_eq!(p.held(), 0);
        // So does one started later.
        let late = p.follow().await.end().await;
        assert!(matches!(late, Err(WalletError::Closed)), "{late:?}");
    }
}

#[tokio::test]
async fn test_feed_removed_app_ends_the_loop() {
    let p = Payer::new(true).await;
    p.world.remove(p.app);
    let follower = p.follow().await;
    let reads = Arc::clone(&follower.reads);
    let end = follower.end().await.unwrap_err();
    assert_eq!(end.failure().unwrap().code, "app_removed");
    assert!(reads.lock().unwrap().is_empty());
}
