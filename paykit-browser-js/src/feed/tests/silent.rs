//! The reads of the feed while the user's own Dispatch doesn't answer.

use super::*;
use crate::testing::SlowHomeserver;
use pubky_dispatch_client::app::{OpBatch, DOC_CACHE_MS};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::{Fault, ScriptedDispatch, Seeds, TestIdentity};
use pubky_dispatch_client::transport::{Transport, TransportError};
use pubky_dispatch_core::admission::PeerReason;
use pubky_dispatch_core::http::ErrorCode;
use pubky_dispatch_core::ops::OpKind;
use serde_json::Value;

/// The time limit of a request here.
const LIMIT_MS: u64 = 41_000;

/// The feed reads of the loop: a read, its question, which the Dispatch may hold for a second, and a
/// wait.
const READ: &str = "read";
const ASK: &str = "ask";
const WAIT: &str = "wait";

/// A wallet whose Dispatch falls silent as a test says.
struct Silent {
    p: Payer,
    dispatch: Arc<SlowDispatch>,
    /// How many requests [`Self::feed_reads`] has given.
    seen: usize,
}

impl Silent {
    /// Its Dispatch holds no wait.
    async fn new() -> Self {
        Self::over(|dispatch| dispatch.transport()).await
    }

    async fn over(way: fn(&Arc<ScriptedDispatch>) -> Arc<dyn Transport>) -> Self {
        let p = Payer::new(false).await;
        let (signer, router) = (&p.world.payer, &p.world.router);
        let dispatch = SlowDispatch::over(way(signer.dispatch()), signer, router);
        dispatch.times_out_after(&p.host.runtime, LIMIT_MS);
        let seen = p.world.router.log().len();
        Self { p, dispatch, seen }
    }

    fn silence(&self, silent: bool) {
        self.dispatch.held.store(silent, Ordering::SeqCst);
    }

    /// The Dispatch is silent, and the loop began with a read, which got no answer, and then asked.
    async fn asked() -> (Self, Follower) {
        let mut s = Self::new().await;
        let follower = s.until_asked().await;
        (s, follower)
    }

    async fn until_asked(&mut self) -> Follower {
        self.silence(true);
        self.feed_reads();
        let follower = self.p.follow().await;
        self.pass(LIMIT_MS).await;
        assert_eq!(follower.failed(), [true]);
        assert_eq!(self.feed_reads(), [READ]);
        self.pass(MIN_PAUSE_MS).await;
        assert_eq!((self.feed_reads(), self.under_way()), (vec![ASK], 1));
        follower
    }

    async fn pass(&self, ms: u64) {
        self.p.host.runtime.pass(ms).await;
    }

    fn under_way(&self) -> usize {
        self.dispatch.under_way.load(Ordering::SeqCst)
    }

    /// The reads of the user's feed that were sent since the last look.
    fn feed_reads(&mut self) -> Vec<&'static str> {
        let log = self.p.world.router.log();
        let new = log[self.seen..]
            .iter()
            .filter(|sent| sent.contains(self.p.world.payer.origin()) && sent.contains("/feed"));
        let kind = |sent: &String| match sent.split_once("wait=") {
            None => READ,
            Some((_, "1")) => ASK,
            Some(_) => WAIT,
        };
        let reads = new.map(kind).collect();
        self.seen = log.len();
        reads
    }

    /// Have the last request of the wallet be one without an answer.
    async fn unanswered_call(&self) {
        self.p.world.own_dispatch().fail_next(unanswered_write());
        assert!(invite(&self.p.driver).await.is_err());
        let noted = self.p.driver.shared.own_dispatch.unanswered();
        assert_eq!(noted, Some(TransportError::Timeout));
    }
}

fn unanswered_write() -> Fault {
    Fault::Unanswered {
        path: "/ops".into(),
        after: 0,
    }
}

/// The case and the code of each failed read since the last look.
fn errors(follower: &Follower) -> Vec<(&'static str, String)> {
    let reads = std::mem::take(&mut *follower.reads.lock().unwrap());
    let errors = reads.into_iter().map(|read| {
        let error = read.unwrap_err();
        (error.case(), error.failure().unwrap().code.clone())
    });
    errors.collect()
}

#[tokio::test]
async fn test_feed_silent_dispatch_is_asked_while_the_calls_go_on() {
    let (mut s, follower) = Silent::asked().await;
    for pause_ms in [2 * MIN_PAUSE_MS, 4 * MIN_PAUSE_MS] {
        // No time passes for them.
        let call = s.p.driver.call(|_| Box::pin(async { Ok(()) }));
        call.await.unwrap();
        assert_eq!(s.p.status().await, RequestStatus::Open);
        assert_eq!((s.under_way(), follower.failed().len()), (1, 0));

        s.pass(LIMIT_MS - 1).await;
        assert_eq!(follower.failed().len(), 0);
        s.pass(1).await;
        let told = [("OutcomeUnknown", "transport_no_answer".to_owned())];
        assert_eq!(errors(&follower), told);
        s.pass(pause_ms - 1).await;
        assert_eq!(s.feed_reads(), [""; 0], "{pause_ms}");
        s.pass(1).await;
        assert_eq!(s.feed_reads(), [ASK], "{pause_ms}");
    }
}

#[tokio::test]
async fn test_feed_dispatch_that_answers_again_is_read_as_before() {
    let mut s = Silent::new().await;
    send_request(&mut s.p.world.shop, s.p.id).await;
    let follower = s.until_asked().await;
    s.silence(false);
    s.p.host.runtime.settled().await;
    let read: Vec<Vec<String>> = follower.events().into_iter().map(kinds).collect();
    assert_eq!(read, [[REQUEST]]);
    assert_eq!(s.feed_reads(), [READ, WAIT]);
    // Nor is it asked before the read after that.
    send_request(&mut s.p.world.shop, s.p.id).await;
    s.pass(MIN_PAUSE_MS).await;
    s.pass(2 * MIN_PAUSE_MS).await;
    let read: Vec<String> = follower.events().into_iter().flat_map(kinds).collect();
    assert_eq!(read, [REQUEST]);
    let reads = s.feed_reads();
    assert!(reads.contains(&READ) && !reads.contains(&ASK), "{reads:?}");
}

#[tokio::test]
async fn test_feed_silence_that_begins_during_a_wait_never_holds_the_wallet() {
    let mut s = Silent::over(ScriptedDispatch::holding_transport).await;
    let follower = s.p.follow().await;
    assert_eq!(follower.failed(), [false]);
    assert_eq!((s.feed_reads(), s.under_way()), (vec![READ, WAIT], 1));
    s.silence(true);
    // The wait gets no answer, and then the question doesn't.
    s.pass(LIMIT_MS).await;
    assert_eq!((s.feed_reads(), s.under_way()), (vec![ASK], 1));
    assert_eq!(s.p.status().await, RequestStatus::Open);
    s.pass(LIMIT_MS).await;
    assert_eq!(follower.failed(), [true]);
    assert_eq!(s.feed_reads(), [""; 0]);
}

#[tokio::test]
async fn test_feed_loop_asks_first_after_a_call_without_an_answer() {
    let mut s = Silent::new().await;
    s.unanswered_call().await;
    s.feed_reads();
    let follower = s.p.follow().await;
    assert_eq!(follower.failed(), [false]);
    assert_eq!(s.feed_reads()[..2], [ASK, READ]);
}

#[tokio::test]
async fn test_feed_question_ends_no_read_of_the_host() {
    let s = Silent::new().await;
    s.unanswered_call().await;
    let (release, released) = oneshot::channel::<()>();
    let read = s.p.driver.shared.read_feed(|_, waiting| {
        Box::pin(async move {
            let _ = released.await;
            Ok(waiting.any())
        })
    });
    let _follower = s.p.follow().await;
    release.send(()).unwrap();
    assert!(!read.await.unwrap(), "the read would end for the question");
}

#[tokio::test]
async fn test_feed_dispatch_that_refuses_has_answered() {
    let (mut s, follower) = Silent::asked().await;
    s.p.world.own_dispatch().fail_next(Fault::Error {
        path: "wait=1".into(),
        code: ErrorCode::RateLimited,
        current: Value::Null,
    });
    s.silence(false);
    s.p.host.runtime.settled().await;
    assert_eq!(follower.failed(), [false]);
    assert_eq!(s.feed_reads(), [READ, WAIT]);
}

#[tokio::test]
async fn test_feed_question_tells_its_own_error() {
    let s = Silent::new().await;
    s.unanswered_call().await;
    s.p.world.lose_own_dispatch();
    let follower = s.p.follow().await;
    assert_eq!(errors(&follower), [("RetryLater", "transport".to_owned())]);
}

#[tokio::test]
async fn test_feed_paused_wallet_is_read_without_a_question() {
    let mut s = Silent::new().await;
    let mut copy = s.p.copy().await;
    received(&mut copy).await;
    assert!(s.p.driver.receive().await.unwrap().report.stopped);
    let own_dispatch = &s.p.driver.shared.own_dispatch;
    own_dispatch.set_unanswered(TransportError::Timeout);
    s.feed_reads();
    s.silence(true);
    let follower = s.p.follow().await;
    assert_eq!(errors(&follower), [("Recovery", "paused".to_owned())]);
    assert_eq!(s.feed_reads(), [""; 0]);
}

#[tokio::test]
async fn test_feed_removed_app_is_not_asked_for() {
    let mut s = Silent::new().await;
    s.p.world.remove(s.p.app);
    assert!(invite(&s.p.driver).await.unwrap_err().is_app_removed());
    let own_dispatch = &s.p.driver.shared.own_dispatch;
    own_dispatch.set_unanswered(TransportError::Timeout);
    s.feed_reads();
    s.silence(true);
    let follower = s.p.follow().await;
    assert!(follower.reads.lock().unwrap().is_empty());
    assert!(follower.end().await.unwrap_err().is_app_removed());
    assert_eq!(s.feed_reads(), [""; 0]);
}

#[tokio::test]
async fn test_feed_wallet_whose_state_fails_to_load_is_read_without_a_question() {
    let mut s = Silent::new().await;
    s.silence(true);
    let follower = s.p.follow().await;
    s.pass(LIMIT_MS).await;
    assert_eq!(follower.failed(), [true]);
    s.feed_reads();
    s.silence(false);
    s.p.world.store.fail_scan(b"scope/", 0);
    s.pass(MIN_PAUSE_MS).await;
    assert_eq!(follower.failed(), [false]);
    assert_eq!(s.feed_reads()[0], READ);
}

#[tokio::test]
async fn test_feed_account_that_left_its_dispatch_is_read_without_its_answer() {
    for (left, reads) in [(true, vec![READ]), (false, vec![])] {
        let (mut s, _follower) = Silent::asked().await;
        let signed = s.p.world.payer.sign_next(|doc| {
            if left {
                doc.generation += 1;
            }
        });
        signed.unwrap();
        s.pass(LIMIT_MS).await;
        assert_eq!(s.feed_reads(), reads, "left: {left}");
    }
}

#[tokio::test]
async fn test_feed_document_that_does_not_verify_ends_no_question() {
    let (mut s, follower) = Silent::asked().await;
    let other = s.p.world.payee.sign_next(|doc| doc.generation += 1);
    let other = serde_json::to_vec(other.unwrap().signed()).unwrap();
    let homeserver = Arc::clone(s.p.world.payer.homeserver());
    for (file, pause_ms) in [(other, 2 * MIN_PAUSE_MS), (b"{".to_vec(), 4 * MIN_PAUSE_MS)] {
        homeserver.put(s.p.id, IDENTITY_PATH, file);
        s.pass(LIMIT_MS).await;
        assert_eq!(follower.failed(), [true]);
        s.pass(pause_ms).await;
        assert_eq!(s.feed_reads(), [ASK]);
    }
}

#[tokio::test]
async fn test_feed_stop_and_close_end_the_question_at_once() {
    for closes in [true, false] {
        let (mut s, follower) = Silent::asked().await;
        let reads = Arc::clone(&follower.reads);
        let Follower { stop, ended, .. } = follower;
        if closes {
            s.p.driver.close().await.unwrap();
        } else {
            stop.send(()).unwrap();
        }
        s.p.host.runtime.settled().await;
        assert!(ended.is_finished(), "closes: {closes}");
        match ended.await.unwrap() {
            Err(WalletError::Closed) => assert!(closes),
            end => assert!(!closes && end.unwrap() == FeedEnd::Stopped),
        }
        assert_eq!(s.under_way(), 0);
        assert!(reads.lock().unwrap().is_empty());
        assert_eq!(s.feed_reads(), [""; 0]);
    }
}

#[tokio::test]
async fn test_feed_stop_as_the_answer_comes_reads_nothing() {
    let (mut s, follower) = Silent::asked().await;
    let reads = Arc::clone(&follower.reads);
    let Follower { stop, ended, .. } = follower;
    stop.send(()).unwrap();
    s.silence(false);
    s.p.host.runtime.settled().await;
    assert_eq!(ended.await.unwrap().unwrap(), FeedEnd::Stopped);
    assert!(reads.lock().unwrap().is_empty());
    assert_eq!(s.feed_reads(), [""; 0]);
}

#[tokio::test]
async fn test_feed_write_with_a_deadline_is_noted_as_any_request() {
    for answered in [true, false] {
        // A `SlowDispatch` takes no such write.
        let p = Payer::new(false).await;
        if !answered {
            p.world.own_dispatch().fail_next(unanswered_write());
        }
        let pubky = TestIdentity::new(&Seeds::default(), "another").public();
        let before_ms = p.world.clock().now_ms() + 600_000;
        let written = p.driver.call(move |wallet| {
            Box::pin(async move {
                let reason = PeerReason::Kept;
                let batch = OpBatch::new().op(OpKind::AllowPut { pubky, reason });
                let batch = batch.first_send_before(before_ms);
                wallet.app_mut().submit_batch(batch).await?;
                Ok(())
            })
        });
        assert_eq!(written.await.is_ok(), answered);
        let noted = p.driver.shared.own_dispatch.unanswered();
        assert_eq!(noted.is_none(), answered, "{noted:?}");
    }
}

#[tokio::test]
async fn test_feed_question_ends_for_a_message_that_can_be_judged() {
    let mut s = Silent::new().await;
    let (slow, env) = SlowHomeserver::before(s.p.world.env(), s.p.world.request.payee);
    s.p.driver.close().await.unwrap();
    s.p.driver = s.p.host.load(env, s.p.app).await;
    // The sender has to be looked up again.
    s.p.world.clock().advance_ms(DOC_CACHE_MS);
    send_request(&mut s.p.world.shop, s.p.id).await;
    let report = s.p.driver.receive().await.unwrap().report;
    assert_eq!(report.senders_awaited, 1);
    s.p.host.runtime.settled().await;
    assert_eq!(slow.asked(), 1);

    let own_dispatch = &s.p.driver.shared.own_dispatch;
    own_dispatch.set_unanswered(TransportError::Timeout);
    s.feed_reads();
    s.silence(true);
    let follower = s.p.follow().await;
    assert_eq!(s.feed_reads(), [ASK]);
    slow.answer();
    s.p.host.runtime.settled().await;
    // The read is under way.
    assert_eq!((follower.failed().len(), s.under_way()), (0, 1));
    s.silence(false);
    s.p.host.runtime.settled().await;
    let read: Vec<String> = follower.events().into_iter().flat_map(kinds).collect();
    assert_eq!(read, [REQUEST]);
}

#[tokio::test]
async fn test_feed_receive_asks_a_silent_dispatch_while_the_calls_go_on() {
    let mut s = Silent::new().await;
    s.unanswered_call().await;
    s.feed_reads();
    s.silence(true);
    let read = tokio::spawn(s.p.driver.receive());
    s.p.host.runtime.settled().await;
    assert_eq!((s.feed_reads(), s.under_way()), (vec![ASK], 1));
    // No time passes for them.
    let call = s.p.driver.call(|_| Box::pin(async { Ok(()) }));
    call.await.unwrap();
    assert_eq!(s.p.status().await, RequestStatus::Open);
    s.pass(LIMIT_MS - 1).await;
    assert!(!read.is_finished());
    s.pass(1).await;
    assert!(read.is_finished());
    let error = read.await.unwrap().unwrap_err();
    assert_eq!(error.case(), "OutcomeUnknown");
    assert_eq!(error.failure().unwrap().code, "transport_no_answer");
    assert_eq!(s.feed_reads(), [""; 0]);
}

#[tokio::test]
async fn test_feed_receive_reads_once_the_dispatch_answers_again() {
    let mut s = Silent::new().await;
    send_request(&mut s.p.world.shop, s.p.id).await;
    s.unanswered_call().await;
    s.feed_reads();
    s.silence(true);
    let read = tokio::spawn(s.p.driver.receive());
    s.p.host.runtime.settled().await;
    assert_eq!(s.feed_reads(), [ASK]);
    s.silence(false);
    let read = read.await.unwrap().unwrap();
    assert_eq!(kinds(read.report.events), [REQUEST]);
    assert!(!s.feed_reads().contains(&ASK));
    // The next one asks nothing either.
    s.p.driver.receive().await.unwrap();
    assert!(!s.feed_reads().contains(&ASK));
}

#[tokio::test]
async fn test_feed_receive_is_queued_at_once_unless_it_asks() {
    for asks in [false, true] {
        let mut s = Silent::new().await;
        if asks {
            s.unanswered_call().await;
        }
        s.feed_reads();
        drop(s.p.driver.receive());
        s.p.host.runtime.settled().await;
        let reads: &[&str] = if asks { &[] } else { &[READ] };
        assert_eq!(s.feed_reads(), reads);
    }
}

#[tokio::test]
async fn test_feed_receive_that_asks_ends_as_the_wallet_closes() {
    let mut s = Silent::new().await;
    s.unanswered_call().await;
    s.feed_reads();
    s.silence(true);
    let read = tokio::spawn(s.p.driver.receive());
    s.p.host.runtime.settled().await;
    assert_eq!((s.feed_reads(), s.under_way()), (vec![ASK], 1));
    s.p.driver.close().await.unwrap();
    s.p.host.runtime.settled().await;
    assert!(read.is_finished());
    assert!(matches!(read.await.unwrap(), Err(WalletError::Closed)));
    assert_eq!((s.feed_reads(), s.under_way()), (vec![], 0));
}

#[tokio::test]
async fn test_feed_receive_from_inside_a_callback_asks_nothing() {
    let mut s = Silent::new().await;
    s.unanswered_call().await;
    s.feed_reads();
    let read = in_callback(|| s.p.driver.receive());
    assert!(matches!(read.await, Err(WalletError::Reentrant)));
    assert_eq!(s.feed_reads(), [""; 0]);
}
