//! The loop with the SDK's own wallet, at the Dispatch client's scripted Dispatch. Time passes only
//! as a test says.

use super::*;
use crate::runtime::in_callback;
use crate::test_world::{
    self, acknowledge, give_up_a_message, invite, kinds, received, send_request, unacknowledged,
    World, REJECTION, REQUEST,
};
use crate::testing::{SlowDispatch, TestHost, TestRuntime};
use futures_channel::oneshot;
use paykit_sdk::rail::FakeRail;
use paykit_sdk::{AppEnv, MessageDelivery, PaykitConfig, RequestStatus};
use pubky_dispatch_client::app::{AppEvent, MAX_PAUSE_MS, MIN_PAUSE_MS};
use pubky_dispatch_client::store::{MemoryStore, StoreHandle};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use tokio::task::JoinHandle;

mod silent;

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
        let (id, app) = (wallet.identity(), wallet.app_id());
        let driver = Driver::start(wallet, rail, Arc::clone(&world.own_dispatch));
        Self {
            host,
            world,
            id,
            app,
            driver,
        }
    }

    /// Load the wallet again from its store.
    async fn reopen(&mut self) {
        self.driver.close().await.unwrap();
        self.driver = self.host.load(self.world.env(), self.app).await;
    }

    /// Another copy of the wallet, on a store of its own. It takes over with its first read.
    async fn copy(&self) -> Paykit {
        let backup = self
            .driver
            .call(|wallet| Box::pin(async move { Ok(wallet.backup().await?) }));
        let backup = backup.await.unwrap();
        let env = AppEnv {
            store: StoreHandle::inline(Arc::new(MemoryStore::new())),
            ..self.world.env()
        };
        let (rail, timer) = (FakeRail::new(), self.host.runtime.clone());
        let config = PaykitConfig::default();
        let copy = Paykit::restore(env, config, &backup, Arc::new(rail), Arc::new(timer));
        Box::pin(copy).await.unwrap()
    }

    /// A call that holds the wallet until the sender is used, in a removed app too.
    fn hold(&self) -> (oneshot::Sender<()>, BoxFuture<'_, Result<(), WalletError>>) {
        let (release, released) = oneshot::channel();
        let held = self.driver.read(|_| {
            Box::pin(async {
                let _ = released.await;
                Ok(())
            })
        });
        (release, Box::pin(held))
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
        test_world::status(&self.driver, self.world.request).await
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
    let rejected = p.driver.reject_request(p.world.request, None);
    let msg_id = rejected.await.unwrap();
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
    let (release, held) = p.hold();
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
async fn test_feed_wait_ends_no_read_of_the_host() {
    let p = Payer::new(true).await;
    let (release, _held) = p.hold();
    let _follower = p.follow().await;
    // It goes on until the loop, whose own read comes first, has asked for its wait.
    let runtime = p.host.runtime.clone();
    let read = p.driver.shared.read_feed(|_, waiting| {
        Box::pin(async move {
            runtime.settled().await;
            Ok(waiting.any())
        })
    });
    release.send(()).unwrap();
    assert!(!read.await.unwrap(), "the read would end for the wait");
    p.host.runtime.settled().await;
    assert_eq!(p.waits(), 1);
}

#[tokio::test]
async fn test_feed_wallet_that_another_copy_took_over_is_read_after_growing_pauses() {
    let p = Payer::new(true).await;
    let mut copy = p.copy().await;
    received(&mut copy).await;
    let follower = p.follow().await;
    let first = std::mem::take(&mut *follower.reads.lock().unwrap());
    assert!(
        matches!(&first[..], [Ok(read)] if read.report.stopped),
        "{first:?}"
    );
    // The wait asks the Dispatch nothing.
    for pause_ms in [MIN_PAUSE_MS, 2 * MIN_PAUSE_MS] {
        p.host.runtime.pass(pause_ms - 1).await;
        assert_eq!(follower.failed().len(), 0, "{pause_ms}");
        p.host.runtime.pass(1).await;
        assert_eq!(follower.failed().len(), 1, "{pause_ms}");
    }
    assert_eq!(p.waits(), 0);
}

#[tokio::test]
async fn test_feed_wallet_paused_after_a_read_that_says_more_is_read_after_a_pause() {
    let mut p = Payer::new(true).await;
    for _ in 0..2 {
        send_request(&mut p.world.shop, p.id).await;
    }
    let mut copy = p.copy().await;
    let (release, _held) = p.hold();
    // The first read ends for the call behind it, which finds that the copy took over.
    let follower = p.follow().await;
    let paused = p.driver.call(|wallet| {
        Box::pin(async move {
            received(&mut copy).await;
            while wallet.paused().is_none() {
                wallet.app_mut().receive(None).await?;
            }
            Ok(wallet.reads_on())
        })
    });
    release.send(()).unwrap();
    assert!(paused.await.unwrap());
    p.host.runtime.pass(MIN_PAUSE_MS - 1).await;
    assert_eq!(follower.failed(), [false]);
    p.host.runtime.pass(1).await;
    assert_eq!((follower.failed().len(), p.waits()), (1, 0));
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
    let follower = p.follow().await;
    // A read is due after the first wait, and none after a quiet one.
    for (waits, reads) in [(1, 1), (2, 1), (3, 0), (4, 0)] {
        assert_eq!((p.waits(), p.held()), (waits, 1));
        assert_eq!(follower.failed(), vec![false; reads], "{waits}");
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
    give_up_a_message(&p.driver, p.world.request).await;
    let duties = |follower: &Follower| {
        let events = follower.events().into_iter().flatten();
        events.filter(AppEvent::is_duty).collect::<Vec<_>>()
    };
    let waiting = unacknowledged(&p.driver).await;
    assert_eq!(waiting.len(), 1);
    for _ in 0..2 {
        p.reopen().await;
        let follower = p.follow().await;
        assert_eq!(duties(&follower), waiting);
        assert_eq!(unacknowledged(&p.driver).await, waiting);
    }
    let last = waiting[0].id().unwrap();
    acknowledge(&p.driver, last).await;
    p.reopen().await;
    let follower = p.follow().await;
    assert_eq!(duties(&follower), []);
}

#[tokio::test]
async fn test_feed_event_listed_before_a_read_that_brings_none_is_acknowledged_after_it() {
    let mut p = Payer::new(true).await;
    give_up_a_message(&p.driver, p.world.request).await;
    p.reopen().await;
    let listed = unacknowledged(&p.driver).await;
    let [event] = &listed[..] else {
        panic!("{listed:?}");
    };
    let report = p.driver.receive().await.unwrap().report;
    assert!(
        report.events.iter().all(|event| event.id().is_none()),
        "{report:?}"
    );
    assert_eq!(unacknowledged(&p.driver).await, listed);
    acknowledge(&p.driver, event.id().unwrap()).await;
    assert_eq!(unacknowledged(&p.driver).await, []);
    p.reopen().await;
    assert_eq!(unacknowledged(&p.driver).await, []);
}

#[tokio::test]
async fn test_feed_second_loop_reads_nothing_until_the_first_has_ended() {
    let mut p = Payer::new(true).await;
    let first = p.follow().await;
    assert_eq!(first.failed(), [false]);
    let second = p.follow().await;
    assert_eq!(second.failed(), [false; 0]);
    assert_eq!(second.end().await.unwrap(), FeedEnd::AlreadyFollowed);
    // The first goes on.
    send_request(&mut p.world.shop, p.id).await;
    p.host.runtime.settled().await;
    assert_eq!(first.failed(), [false]);
    first.stop.send(()).unwrap();
    p.host.runtime.settled().await;
    assert_eq!(first.ended.await.unwrap().unwrap(), FeedEnd::Stopped);
    assert_eq!(p.follow().await.failed(), [false]);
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
async fn test_feed_stop_while_a_read_waits_for_the_wallet_hands_it_over_first() {
    let mut p = Payer::new(true).await;
    send_request(&mut p.world.shop, p.id).await;
    let (release, held) = p.hold();
    let Follower {
        reads, stop, ended, ..
    } = p.follow().await;
    stop.send(()).unwrap();
    p.host.runtime.settled().await;
    assert!(!ended.is_finished());
    assert!(reads.lock().unwrap().is_empty());
    release.send(()).unwrap();
    held.await.unwrap();
    p.host.runtime.settled().await;
    assert!(ended.is_finished(), "the loop goes on");
    assert_eq!(ended.await.unwrap().unwrap(), FeedEnd::Stopped);
    let read = std::mem::take(&mut *reads.lock().unwrap()).into_iter();
    let read: Vec<_> = read
        .map(|read| kinds(read.unwrap().report.events))
        .collect();
    assert_eq!(read, [[REQUEST]]);
    assert_eq!(p.waits(), 0);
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
async fn test_feed_close_while_a_read_is_under_way_hands_it_over_first() {
    let p = Payer::new(true).await;
    let slow = SlowDispatch::before(&p.world.payer, &p.world.router);
    slow.held.store(true, Ordering::SeqCst);
    let follower = p.follow().await;
    assert_eq!(slow.under_way.load(Ordering::SeqCst), 1);
    let closed = tokio::spawn(p.driver.close());
    p.host.runtime.settled().await;
    assert!(!closed.is_finished() && !follower.ended.is_finished());
    assert!(follower.reads.lock().unwrap().is_empty());
    slow.held.store(false, Ordering::SeqCst);
    p.host.runtime.settled().await;
    assert_eq!(follower.failed(), [false]);
    let end = follower.end().await;
    assert!(matches!(end, Err(WalletError::Closed)), "{end:?}");
    closed.await.unwrap().unwrap();
}

#[tokio::test]
async fn test_feed_read_that_finds_the_wallet_closed_is_not_handed_over() {
    let p = Payer::new(true).await;
    let (_release, _held) = p.hold();
    let follower = p.follow().await;
    let reads = Arc::clone(&follower.reads);
    drop(p.driver.close());
    let end = follower.end().await;
    assert!(matches!(end, Err(WalletError::Closed)), "{end:?}");
    assert!(reads.lock().unwrap().is_empty());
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

/// Check that the loop ended for the removal, and handed over no more than its first read.
async fn ended_by_removal(follower: Follower) {
    assert_eq!(follower.failed(), [false]);
    let end = follower.end().await.unwrap_err();
    assert_eq!(end.failure().unwrap().code, "app_removed");
}

#[tokio::test]
async fn test_feed_removal_found_while_a_wait_is_held_ends_the_loop() {
    let p = Payer::new(true).await;
    let follower = p.follow().await;
    assert_eq!((follower.reads.lock().unwrap().len(), p.held()), (1, 1));
    p.world.remove(p.app);
    assert!(invite(&p.driver).await.unwrap_err().is_app_removed());
    p.world.own_dispatch().release_held_reads();
    p.host.runtime.pass(MIN_PAUSE_MS).await;
    assert_eq!(p.held(), 0);
    ended_by_removal(follower).await;
}

#[tokio::test]
async fn test_feed_removal_found_before_the_next_wait_ends_the_loop() {
    let p = Payer::new(true).await;
    let (first, _held) = p.hold();
    // The first read waits for the wallet.
    let follower = p.follow().await;
    // So does the call that will find the removal, behind another that waits for the test.
    let (second, _held) = p.hold();
    let met = invite(&p.driver);
    first.send(()).unwrap();
    p.host.runtime.settled().await;
    p.world.remove(p.app);
    // The loop has read, and takes its next wait behind that call. A further read would have to
    // wait for the wallet again.
    let (_third, _held) = p.hold();
    second.send(()).unwrap();
    assert!(met.await.unwrap_err().is_app_removed());
    p.host.runtime.settled().await;
    assert_eq!(p.waits(), 0);
    ended_by_removal(follower).await;
}

#[tokio::test]
async fn test_feed_dropped_loop_ends_its_wait_and_another_can_follow() {
    let p = Payer::new(true).await;
    let follower = p.follow().await;
    assert_eq!((follower.failed(), p.held()), (vec![false], 1));
    follower.ended.abort();
    p.host.runtime.settled().await;
    assert_eq!(p.held(), 0);
    let again = p.follow().await;
    assert_eq!((again.failed(), p.held()), (vec![false], 1));
}

#[tokio::test]
async fn test_feed_loop_from_inside_a_callback_is_refused() {
    let p = Payer::new(true).await;
    let refused = in_callback(|| p.start());
    p.host.runtime.settled().await;
    assert!(refused.ended.is_finished());
    let ended = refused.ended.await.unwrap();
    assert!(matches!(ended, Err(WalletError::Reentrant)), "{ended:?}");
    assert!(refused.reads.lock().unwrap().is_empty());
}
