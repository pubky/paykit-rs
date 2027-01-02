//! The reads of the feed while the user's own Dispatch doesn't answer.

use super::*;
use crate::own_dispatch::READ_INTERVAL_MS;
use crate::testing::SlowHomeserver;
use paykit_sdk::PayOptions;
use pubky_dispatch_client::app::{OpBatch, DOC_CACHE_MS};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::{Fault, ScriptedDispatch, Seeds, TestIdentity, START_MS};
use pubky_dispatch_client::transport::{Transport, TransportError};
use pubky_dispatch_core::admission::PeerReason;
use pubky_dispatch_core::http::ErrorCode;
use pubky_dispatch_core::ops::OpKind;
use pubky_dispatch_core::records::{Inbox, RemovedApp};
use serde_json::Value;

/// The time limit of a request here.
const LIMIT_MS: u64 = 41_000;

/// How much time passes at once where a test waits for something.
const STEP_MS: u64 = 5_000;

/// The feed reads of the loop: a read, its question, which the Dispatch may hold for a second, and a
/// wait.
const READ: &str = "read";
const ASK: &str = "ask";
const WAIT: &str = "wait";

/// How long it takes at most, after the client looked for the own `identity.json` in vain, until a read
/// has it look again and ends. A pause and a question may come before that read.
const FOLLOWED_MS: u64 = DOC_CACHE_MS + READ_INTERVAL_MS + MAX_PAUSE_MS + 2 * LIMIT_MS;

/// Where the account goes on after the loss of its Dispatch.
const NEXT: &str = "https://next-dispatch.example";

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

    /// Let `ms` pass on the worker's timers. The wall clock stands still, by which the client counts
    /// its ten minutes, and the Dispatch ends a wait it holds.
    async fn pass(&self, ms: u64) {
        self.p.host.runtime.pass(ms).await;
    }

    /// Let `ms` pass on the wall clock too.
    async fn pass_for_all(&self, ms: u64) {
        self.p.world.clock().advance_ms(ms);
        self.pass(ms).await;
    }

    /// Let time pass for all until `done`, and tell how much did.
    ///
    /// # Panics
    ///
    /// Once more than `latest_ms` passed.
    async fn pass_until(&mut self, latest_ms: u64, mut done: impl FnMut(&mut Self) -> bool) -> u64 {
        let mut passed_ms = 0;
        while !done(self) {
            passed_ms += STEP_MS;
            assert!(passed_ms <= latest_ms, "not within {latest_ms} ms");
            self.pass_for_all(STEP_MS).await;
        }
        passed_ms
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

    /// The Dispatch falls silent while it holds the wait of the loop, so no request of the wallet
    /// itself was left without an answer yet.
    async fn during_a_wait() -> (Self, Follower) {
        let mut s = Self::over(ScriptedDispatch::holding_transport).await;
        let follower = s.p.follow().await;
        assert_eq!(follower.failed(), [false]);
        assert_eq!(s.feed_reads(), [READ, WAIT]);
        s.silence(true);
        (s, follower)
    }

    /// The user's account goes on at another Dispatch.
    fn leave(&self) {
        let signer = &self.p.world.payer;
        let (key, clock) = (signer.identity().key(), Arc::clone(signer.clock()));
        let next = ScriptedDispatch::recovering(key, [9; 32], clock, 2, 1).unwrap();
        self.p.world.router.add_dispatch(NEXT, &next);
        let doc = signer.sign_next(|doc| {
            doc.generation = 2;
            doc.inbox = Inbox::new(NEXT, next.service_key());
            doc.recovery_from = Some(1);
        });
        next.deliver_identity(&doc.unwrap()).unwrap();
    }

    /// The signer removes the app, and can't reach the Dispatch either.
    fn remove(&self) {
        let app_id = self.p.app;
        let removed = self.p.world.payer.sign_next(|doc| {
            doc.apps.retain(|listed| listed.app_id != app_id);
            let distrust_from = START_MS;
            doc.removed.push(RemovedApp {
                app_id,
                distrust_from,
            });
            doc.data_epoch += 1;
        });
        removed.unwrap();
    }

    /// A `receive`, whose requests without an answer all reach their time limit.
    async fn receive(&self) -> FeedRead {
        let read = tokio::spawn(self.p.driver.receive());
        for _ in 0..3 {
            self.pass(LIMIT_MS).await;
        }
        assert!(read.is_finished());
        read.await.unwrap()
    }

    /// How often the user's own `identity.json` was read.
    fn looks(&self) -> u64 {
        let homeserver = self.p.world.payer.homeserver();
        homeserver.identity_reads(&self.p.id)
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

/// Whether the wallet went on at the next Dispatch of the account.
fn followed<'a>(events: impl IntoIterator<Item = &'a AppEvent>) -> bool {
    let followed = |event: &AppEvent| matches!(event, AppEvent::ProviderChanged { .. });
    events.into_iter().any(followed)
}

/// As [`followed`], in a read since the last look.
fn has_followed(follower: &Follower) -> bool {
    let reads = follower.reads.lock().unwrap();
    followed(reads.iter().flatten().flat_map(|read| &read.report.events))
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

/// The user's account goes on at another Dispatch after the loss of its own. The wallet is read
/// though the one it left is silent, and that read follows the account.
#[tokio::test]
async fn test_feed_account_that_left_its_dispatch_is_read_without_its_answer() {
    let (mut s, follower) = Silent::asked().await;
    s.leave();
    s.pass(LIMIT_MS).await;
    assert_eq!(s.feed_reads(), [READ]);
    assert_eq!(follower.failed(), [false; 0]);
    s.pass(LIMIT_MS).await;
    let events: Vec<_> = follower.events().into_iter().flatten().collect();
    assert!(followed(&events), "{events:?}");
}

/// The client looks for the document itself only in the second read.
#[tokio::test]
async fn test_feed_account_that_left_before_a_wait_ended_is_followed_after_the_usual_pauses() {
    let (mut s, follower) = Silent::during_a_wait().await;
    s.leave();
    let looks = s.looks();
    // The wait, and then the question.
    s.pass(LIMIT_MS).await;
    s.pass(LIMIT_MS).await;
    assert_eq!((s.feed_reads(), s.looks()), (vec![ASK, READ], looks + 1));
    s.pass(LIMIT_MS).await;
    let told = [("OutcomeUnknown", "transport_no_answer".to_owned())];
    assert_eq!(errors(&follower), told);
    s.pass(MIN_PAUSE_MS).await;
    s.pass(LIMIT_MS).await;
    assert_eq!((s.feed_reads(), s.looks()), (vec![ASK, READ], looks + 2));
    s.pass(LIMIT_MS).await;
    let events: Vec<_> = follower.events().into_iter().flatten().collect();
    assert!(followed(&events), "{events:?}");
}

#[tokio::test]
async fn test_feed_account_that_leaves_after_a_look_is_followed_from_the_next_one() {
    let (mut s, follower) = Silent::during_a_wait().await;
    let looks = s.looks();
    s.pass(LIMIT_MS).await;
    s.pass(LIMIT_MS).await;
    assert_eq!((follower.failed(), s.looks()), (vec![true], looks + 1));
    s.leave();
    s.feed_reads();
    // A pause and a question may have been under way.
    let latest_ms = DOC_CACHE_MS + MAX_PAUSE_MS + LIMIT_MS;
    let looked = |s: &mut Silent| {
        let looked = s.looks() > looks + 1;
        assert!(looked || !s.feed_reads().contains(&READ));
        looked
    };
    let passed_ms = s.pass_until(latest_ms, looked).await;
    assert!(passed_ms >= DOC_CACHE_MS, "{passed_ms}");
    // The two reads at once, and the pause and the question between them.
    let latest_ms = MAX_PAUSE_MS + 4 * LIMIT_MS;
    s.pass_until(latest_ms, |_| has_followed(&follower)).await;
}

/// Each read that goes on without the answer can hold the wallet until the time limits of its requests.
#[tokio::test]
async fn test_feed_account_whose_document_the_client_cannot_read_gets_few_reads() {
    let (mut s, follower) = Silent::during_a_wait().await;
    s.leave();
    s.pass(LIMIT_MS).await;
    s.pass(LIMIT_MS).await;
    assert_eq!(s.feed_reads(), [ASK, READ]);
    let homeserver = Arc::clone(s.p.world.payer.homeserver());
    homeserver.set_down(true);
    let looks = s.looks();
    let mut read_at_ms = vec![0];
    for passed_ms in (0..DOC_CACHE_MS).step_by(STEP_MS as usize) {
        if s.feed_reads().contains(&READ) {
            read_at_ms.push(passed_ms);
        }
        s.pass_for_all(STEP_MS).await;
    }
    // The two at once, and the later ones.
    assert_eq!(read_at_ms.len(), 4, "{read_at_ms:?}");
    let later = read_at_ms[1..].windows(2).map(|reads| reads[1] - reads[0]);
    for interval_ms in later {
        let latest_ms = READ_INTERVAL_MS + MAX_PAUSE_MS + LIMIT_MS;
        assert!((READ_INTERVAL_MS..=latest_ms).contains(&interval_ms));
    }
    // That one is the client's.
    assert_eq!(s.looks(), looks + 1);
    assert!(follower.failed().iter().all(|failed| *failed));

    homeserver.set_down(false);
    s.pass_until(FOLLOWED_MS, |_| has_followed(&follower)).await;
}

/// A payment that is tried during the silence has the client look for the document, and for ten minutes
/// no read does then. So the two reads at once are in vain.
#[tokio::test]
async fn test_feed_news_after_a_payment_in_the_silence_are_found_by_a_later_read() {
    for removes in [false, true] {
        let (mut s, follower) = Silent::during_a_wait().await;
        s.pass(LIMIT_MS).await;
        s.pass(LIMIT_MS).await;
        // The first look found no news. The next one isn't due yet.
        assert_eq!(follower.failed(), [true]);
        s.pass_for_all(DOC_CACHE_MS / 2).await;
        let request = s.p.world.request;
        let paying = tokio::spawn(s.p.driver.pay_request(request, PayOptions::default()));
        let looks = s.looks();
        s.p.host.runtime.settled().await;
        assert_eq!(s.looks(), looks + 1, "removes: {removes}");
        let paid = |_: &mut Silent| paying.is_finished();
        let paying_ms = s.pass_until(3 * LIMIT_MS, paid).await;
        let error = paying.await.unwrap().unwrap().outcome.unwrap_err();
        assert_eq!(error.case(), "OutcomeUnknown");

        if removes {
            s.remove();
        } else {
            s.leave();
        }
        s.feed_reads();
        let mut reads = 0;
        let over = |s: &mut Silent| {
            let new = s.feed_reads();
            reads += new.iter().filter(|read| **read == READ).count();
            if removes {
                follower.ended.is_finished()
            } else {
                has_followed(&follower)
            }
        };
        let passed_ms = s.pass_until(FOLLOWED_MS - paying_ms, over).await;
        assert!(reads > 2, "{reads} in {passed_ms} ms, removes: {removes}");
        if removes {
            assert!(follower.end().await.unwrap_err().is_app_removed());
        }
    }
}

#[tokio::test]
async fn test_feed_receive_follows_an_account_that_left_its_dispatch() {
    for leaves_first in [true, false] {
        let s = Silent::new().await;
        // As after a wait of a loop without an answer.
        let own_dispatch = &s.p.driver.shared.own_dispatch;
        own_dispatch.set_unanswered(TransportError::Timeout);
        s.silence(true);
        if !leaves_first {
            s.receive().await.unwrap_err();
        }
        s.leave();
        if !leaves_first {
            let looks = s.looks();
            s.receive().await.unwrap_err();
            assert_eq!(s.looks(), looks);
            s.pass(DOC_CACHE_MS).await;
        }
        s.receive().await.unwrap_err();
        let read = s.receive().await.unwrap();
        assert!(followed(&read.report.events), "{leaves_first}: {read:?}");
    }
}

#[tokio::test]
async fn test_feed_loop_ends_once_the_app_is_removed_during_the_silence() {
    let (mut s, follower) = Silent::during_a_wait().await;
    s.remove();
    for _ in 0..2 {
        s.pass(LIMIT_MS).await;
        s.pass(LIMIT_MS).await;
        assert_eq!(s.feed_reads(), [ASK, READ]);
        s.pass(LIMIT_MS).await;
        let told = [("OutcomeUnknown", "transport_no_answer".to_owned())];
        assert_eq!(errors(&follower), told);
        s.pass(MIN_PAUSE_MS).await;
    }
    s.pass(2 * MIN_PAUSE_MS).await;
    assert!(follower.end().await.unwrap_err().is_app_removed());
}

#[tokio::test]
async fn test_feed_receive_tells_that_the_app_is_removed_during_the_silence() {
    let s = Silent::new().await;
    let own_dispatch = &s.p.driver.shared.own_dispatch;
    own_dispatch.set_unanswered(TransportError::Timeout);
    s.silence(true);
    s.p.world.remove(s.p.app);
    for _ in 0..2 {
        assert!(!s.receive().await.unwrap_err().is_app_removed());
    }
    assert!(s.receive().await.unwrap_err().is_app_removed());
}

/// Neither a newer document of the same generation nor one that doesn't verify says that the account
/// left, and no document says nothing.
#[tokio::test]
async fn test_feed_document_that_names_no_other_dispatch_ends_no_question() {
    for case in ["newer", "another's", "no document", "no file", "down"] {
        let (mut s, follower) = Silent::asked().await;
        let signer = &s.p.world.payer;
        let homeserver = signer.homeserver();
        match case {
            "newer" => drop(signer.sign_next(|_| {}).unwrap()),
            "another's" => {
                let other = s.p.world.payee.sign_next(|doc| doc.generation += 1);
                let other = serde_json::to_vec(other.unwrap().signed()).unwrap();
                homeserver.put(s.p.id, IDENTITY_PATH, other);
            }
            "no document" => homeserver.put(s.p.id, IDENTITY_PATH, b"{".to_vec()),
            "no file" => homeserver.remove(s.p.id, IDENTITY_PATH),
            _ => homeserver.set_down(true),
        }
        let looks = s.looks();
        s.pass(LIMIT_MS).await;
        let told = [("OutcomeUnknown", "transport_no_answer".to_owned())];
        assert_eq!(errors(&follower), told, "{case}");
        assert_eq!(s.looks(), looks + 1, "{case}");
        assert_eq!(s.feed_reads(), [""; 0], "{case}");
        s.pass(2 * MIN_PAUSE_MS).await;
        assert_eq!(s.feed_reads(), [ASK], "{case}");
    }
}

/// The loop and the calls share the ten minutes.
#[tokio::test]
async fn test_feed_silent_dispatch_has_the_homeserver_asked_every_ten_minutes() {
    let (s, follower) = Silent::asked().await;
    let looks = s.looks();
    s.pass(LIMIT_MS).await;
    assert_eq!(s.looks(), looks + 1);
    let read = tokio::spawn(s.p.driver.receive());
    s.pass(LIMIT_MS).await;
    assert!(read.await.unwrap().is_err());
    assert_eq!(s.looks(), looks + 1);
    s.pass(DOC_CACHE_MS).await;
    follower.failed();
    // The pause before the question of the loop may have ended only now.
    s.pass(LIMIT_MS).await;
    s.pass(LIMIT_MS).await;
    assert!(follower.failed().contains(&true));
    assert_eq!(s.looks(), looks + 2);
}

/// Without a failed call before it, the question loads nothing from the store.
#[tokio::test]
async fn test_feed_question_reads_no_events_from_the_store() {
    let mut s = Silent::new().await;
    s.p.driver.receive().await.unwrap();
    let own_dispatch = &s.p.driver.shared.own_dispatch;
    own_dispatch.set_unanswered(TransportError::Timeout);
    s.feed_reads();
    s.silence(true);
    let scans = s.p.world.store.scans();
    let _read = tokio::spawn(s.p.driver.receive());
    s.p.host.runtime.settled().await;
    assert_eq!(s.feed_reads(), [ASK]);
    assert_eq!(s.p.world.store.scans(), scans);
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

/// After the question, a slow Homeserver holds up only the loop or the `receive` that asked.
#[tokio::test]
async fn test_feed_look_at_a_slow_homeserver_holds_no_call_and_ends_at_once() {
    for (follows, closes) in [(true, false), (true, true), (false, true)] {
        let case = format!("follows: {follows}, closes: {closes}");
        let mut s = Silent::new().await;
        let (slow, env) = SlowHomeserver::before(s.p.world.env(), s.p.id);
        s.p.driver.close().await.unwrap();
        s.p.driver = s.p.host.load(env, s.p.app).await;
        let own_dispatch = &s.p.driver.shared.own_dispatch;
        own_dispatch.set_unanswered(TransportError::Timeout);
        s.feed_reads();
        s.silence(true);
        let (stop, ended) = if follows {
            let Follower { stop, ended, .. } = s.p.start();
            (Some(stop), ended)
        } else {
            let read = s.p.driver.receive();
            let ended = async move { read.await.map(|_| FeedEnd::NotTaken) };
            (None, tokio::spawn(ended))
        };
        s.p.host.runtime.settled().await;
        assert_eq!((s.feed_reads(), slow.asked()), (vec![ASK], 0), "{case}");
        s.pass(LIMIT_MS).await;
        assert_eq!((s.under_way(), slow.asked()), (0, 1), "{case}");

        // No time passes for them.
        let calls = async {
            let call = s.p.driver.call(|_| Box::pin(async { Ok(()) }));
            call.await.unwrap();
            s.p.status().await
        };
        let runtime = s.p.host.runtime.clone();
        let mut settled: BoxFuture<'_, ()> = Box::pin(async move { runtime.settled().await });
        let status = before(&mut settled, calls).await;
        assert_eq!(status, Some(RequestStatus::Open), "{case}");
        assert!(!ended.is_finished(), "{case}");

        if closes {
            s.p.driver.close().await.unwrap();
        } else {
            stop.unwrap().send(()).unwrap();
        }
        s.p.host.runtime.settled().await;
        assert!(ended.is_finished(), "{case}");
        match ended.await.unwrap() {
            Err(WalletError::Closed) => assert!(closes, "{case}"),
            end => assert!(!closes && end.unwrap() == FeedEnd::Stopped, "{case}"),
        }
        assert_eq!((s.feed_reads(), slow.asked()), (vec![], 1), "{case}");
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
