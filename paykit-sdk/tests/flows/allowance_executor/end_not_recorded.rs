//! The user's end of an Allowance whose write isn't recorded: its batch gets no answer and is
//! refused or dropped later, or the app stops first. The Allowance stays ended for the app,
//! nothing is paid under it, and the app records the end by itself (Paykit spec 8.3, "Ending").

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use paykit_lib::records::AllowanceRecord;
use paykit_lib::Collection;
use paykit_sdk::{
    AllowanceRole, AllowanceStatus, AppScopes, CommitOutcome, ExecutorDecision, ExecutorPayOptions,
    PayOutcome, Paykit, PaykitBackup, PaykitConfig, PaykitError, Rail, ReceiveSummary, Refusal,
    RequestRef, RequestStatus,
};
use pubky_dispatch_client::app::{
    AppEvent, Delivery, HeldCursor, RecordTarget, ReplyGrantOnRelease, UserConfirmed, WaitingCall,
    WaitingCalls, KEPT_BATCH_ANSWER_MS,
};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::{Fault as StoreFault, FaultStore, StateStore};
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport, TransportError};
use pubky_dispatch_core::http::ErrorCode;

use super::{finish_restored_reconciliation, first_grant_in, pays_under, terms};
use crate::common::{
    draft, finish_listing, held, read_as_far, request_from, store, World, ALICE_ORIGIN,
};

/// Alice's wallet with an Allowance bob's shop accepted, which it executes, her phone, and an
/// open request of bob's the wallet could pay under it.
struct Setup {
    w: World,
    store: Arc<dyn StateStore>,
    wallet: Paykit,
    phone: Paykit,
    shop: Paykit,
    key: [u8; 32],
    request: RequestRef,
}

/// What becomes of a batch that got no answer.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fate {
    /// The phone wrote the Allowance record meanwhile: `409 conflict`.
    Conflict,
    /// The identity's data epoch changed, as when an app is removed: `409 stale_epoch`.
    StaleEpoch,
    /// The identity's storage is full: `429 quota_exceeded`.
    FullLimit,
    /// No answer came for 30 days: the client drops it.
    Dropped,
}

impl Fate {
    const ALL: [Self; 4] = [
        Self::Conflict,
        Self::StaleEpoch,
        Self::FullLimit,
        Self::Dropped,
    ];
}

impl Setup {
    async fn new() -> Self {
        let store = store();
        let granted = Box::pin(first_grant_in(store.clone(), terms())).await;
        let (w, mut wallet, mut shop, key) = granted;
        w.rail.set_history_payer(wallet.identity());
        let scopes = AppScopes::new().allowance_execute().build().unwrap();
        let mut phone = Box::pin(w.join(&w.alice, "phone", scopes)).await;
        let mut asked = draft("1", w.clock.now_ms());
        asked.proposal_expires_at_ms = None;
        let request = Box::pin(request_from(&mut shop, w.alice_id(), asked)).await;
        Box::pin(wallet.receive(None)).await.unwrap();
        Box::pin(phone.receive(None)).await.unwrap();
        Self {
            w,
            store,
            wallet,
            phone,
            shop,
            key,
            request,
        }
    }

    /// The next batch to alice's Dispatch is taken, not applied and never answered.
    fn unanswered(&self) {
        self.w.alice.dispatch().fail_next(Fault::Unanswered {
            path: "/ops".into(),
            after: 0,
        });
    }

    /// The next batch to alice's Dispatch is refused, her storage being full.
    fn refuse_over_a_limit(&self) {
        self.w.alice.dispatch().fail_next(Fault::Error {
            path: "/ops".into(),
            code: ErrorCode::QuotaExceeded,
            current: serde_json::json!({ "limit": "storage" }),
        });
    }

    /// The wallet's user ends the Allowance and the batch gets no answer: the client keeps it.
    async fn ends_unanswered(&mut self) -> String {
        self.unanswered();
        Box::pin(self.wallet.end_allowance(&self.key))
            .await
            .unwrap()
    }

    /// The batch kept of that end, sent again, meets `fate`.
    async fn meets(&mut self, fate: Fate) {
        match fate {
            Fate::Conflict => writes_again(&mut self.phone, &self.key).await,
            Fate::StaleEpoch => {
                self.w.alice.next_doc(|doc| doc.data_epoch += 1).unwrap();
                for app in [&self.wallet, &self.phone] {
                    let cert = app.app().cert().clone();
                    crate::unrequested::store_bundle(&self.w, app.app_id(), &cert);
                }
            }
            Fate::FullLimit => self.refuse_over_a_limit(),
            Fate::Dropped => self.w.clock.advance_ms(KEPT_BATCH_ANSWER_MS),
        }
        Box::pin(self.wallet.flush()).await.unwrap();
    }

    /// The end of the Allowance's record, as `app` holds it: its `msg_id`.
    async fn recorded(&self, app: &Paykit) -> Option<String> {
        let held = record(app, &self.key).await;
        held.end.map(|end| end.message().msg_id.clone())
    }

    /// How many of the user's ends the wallet keeps that no record shows.
    async fn kept(&self) -> usize {
        let kept = self.wallet.app().protocol_scan("paykit", b"ue/").await;
        kept.unwrap().len()
    }

    /// The request isn't paid under the Allowance: it ended.
    async fn pays_nothing(&mut self, case: &str) {
        let paid = Box::pin(self.wallet.pay_under_allowance(&self.request, &self.key)).await;
        let refused = paid.outcome.unwrap_err();
        assert_eq!(
            refused.refusal(),
            Some(&Refusal::AllowanceEnded),
            "{case}: {refused:?}"
        );
        assert!(self.w.rail.all_pay_calls().is_empty(), "{case}");
    }

    /// The host sees the Allowance ended, and the end `not_recorded` or not, in the list too.
    async fn shows(&self, not_recorded: bool, case: &str) {
        let view = self.wallet.allowance(&self.key).await.unwrap();
        assert_eq!(view.status, AllowanceStatus::Ended, "{case}");
        assert!(!view.consented && !view.confirmation_needed, "{case}");
        assert_eq!(view.end_not_recorded, not_recorded, "{case}");
        let listed = self.wallet.allowances().await.unwrap().entries;
        assert!(listed.contains(&view), "{case}: {listed:?}");
        assert_eq!(self.kept().await, usize::from(not_recorded), "{case}");
    }

    /// The wallet's next receive records the end, the shop gets it once, and nothing more goes.
    async fn records_once(&mut self, case: &str) {
        Box::pin(self.wallet.receive(None)).await.unwrap();
        self.shows(false, case).await;
        let end = self.recorded(&self.wallet).await;
        assert!(end.is_some(), "{case}");
        let mut ends = 0;
        for _ in 0..3 {
            Box::pin(self.wallet.receive(None)).await.unwrap();
            Box::pin(self.wallet.flush()).await.unwrap();
            let read = Box::pin(self.shop.receive(None)).await.unwrap();
            ends += count(&read, "paykit.allowance_end");
        }
        assert_eq!(ends, 1, "{case}");
        assert_eq!(self.recorded(&self.wallet).await, end, "{case}");
        let theirs = self.shop.allowances().await.unwrap().entries;
        assert_eq!(theirs[0].status, AllowanceStatus::Ended, "{case}");
        self.pays_nothing(case).await;
    }

    /// The wallet, loaded again from `store`.
    async fn load(&self, store: Arc<dyn StateStore>, app_id: [u8; 16]) -> Paykit {
        let clock = Arc::clone(&self.w.clock);
        let load = self.w.load_on_clock(&self.w.alice, store, app_id, clock);
        Box::pin(load).await
    }

    /// The wallet loaded again, with nothing on its feed that would hold a payment before the
    /// end of the Allowance is looked at.
    async fn reload(mut self) -> Self {
        let app_id = self.wallet.app_id();
        let wallet = self.load(self.store.clone(), app_id).await;
        self.wallet = wallet;
        self.wallet.take_feed_as_read();
        self
    }

    /// The wallet, restored from `backup` over its own store or into a fresh one.
    async fn restore(mut self, in_place: bool, backup: &PaykitBackup) -> Self {
        if !in_place {
            self.store = store();
        }
        self.wallet = Box::pin(Paykit::restore(
            self.w.env(&self.w.alice, self.store.clone()),
            PaykitConfig::default(),
            backup,
            Arc::clone(&self.w.rail) as Arc<dyn Rail>,
            self.w.timer(),
        ))
        .await
        .unwrap();
        self
    }

    /// A payment of the request under the Allowance, left waiting before its handoff.
    async fn stage(&mut self) -> paykit_lib::AttemptId {
        let staged = Box::pin(self.wallet.pay_under_allowance_staged(
            &self.request,
            &self.key,
            |_ctx| async { ExecutorDecision::Allow(ExecutorPayOptions::default()) },
            |_staged| async { CommitOutcome::Pending },
        ))
        .await
        .outcome
        .unwrap();
        assert!(matches!(staged, PayOutcome::Pending { .. }), "{staged:?}");
        staged.attempt_id()
    }
}

/// The record of the Allowance `id` with bob.
fn target(w: &World, id: &paykit_lib::AllowanceId) -> RecordTarget {
    let family = Collection::Allowances;
    RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(family.name(), family.fixed_policy()),
        &paykit_lib::derive::natural_key::allowance(&w.bob_id(), id),
    )
}

/// The Allowance record at `key`, as `app` holds it.
async fn record(app: &Paykit, key: &[u8; 32]) -> AllowanceRecord {
    let held = app.app().shared_record(key).await.unwrap().unwrap();
    AllowanceRecord::read(held.content.value().unwrap(), &app.identity()).unwrap()
}

/// `app` writes the Allowance record at `key` again, its value the same.
async fn writes_again(app: &mut Paykit, key: &[u8; 32]) {
    let held = app.app().shared_record(key).await.unwrap().unwrap();
    let value = held.content.value().unwrap().to_vec();
    let record = AllowanceRecord::read(&value, &app.identity()).unwrap();
    let family = Collection::Allowances;
    let target = RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(family.name(), family.fixed_policy()),
        &paykit_lib::derive::natural_key::allowance(&record.counterparty, &record.allowance_id),
    );
    Box::pin(crate::periods::writes_value(app, &target, &value)).await;
}

/// How many messages of `kind` a receive took.
fn count(read: &ReceiveSummary, kind: &str) -> usize {
    let taken = |event: &&AppEvent| matches!(event, AppEvent::MessageReceived { kind: taken, .. } if taken == kind);
    read.report.events.iter().filter(taken).count()
}

#[tokio::test]
async fn test_allowance_end_whose_batch_is_lost_pays_nothing_and_is_recorded() {
    // Nothing is paid after the batch is gone, before any receive and after a restart, and the
    // next receive records the end with nothing asked of the user.
    for fate in Fate::ALL {
        for reload in [false, true] {
            let case = format!("{fate:?}, reload: {reload}");
            let mut s = Setup::new().await;
            s.ends_unanswered().await;
            s.pays_nothing(&case).await;
            s.meets(fate).await;
            if reload {
                s = s.reload().await;
            }
            s.pays_nothing(&case).await;
            assert_eq!(s.recorded(&s.wallet).await, None, "{case}");
            s.shows(true, &case).await;
            s.records_once(&case).await;
        }
    }
}

#[tokio::test]
async fn test_allowance_end_whose_batch_is_lost_hands_off_no_waiting_payment() {
    // Nor is it while the client still keeps the end's batch, whose answer never came.
    for fate in Fate::ALL.map(Some).into_iter().chain([None]) {
        let case = format!("{fate:?}");
        let mut s = Setup::new().await;
        let attempt = s.stage().await;
        s.ends_unanswered().await;
        if let Some(fate) = fate {
            s.meets(fate).await;
        }
        let funded = Box::pin(s.wallet.fund_staged_attempt(attempt)).await;
        assert!(
            !matches!(funded, Ok(PayOutcome::Paid { .. })),
            "{case}: {funded:?}"
        );
        assert!(s.w.rail.all_pay_calls().is_empty(), "{case}");
        Box::pin(s.wallet.resume_payments()).await.unwrap();
        assert!(s.w.rail.all_pay_calls().is_empty(), "{case}");
        // The resume records the end too.
        s.shows(false, &case).await;
    }
}

#[tokio::test]
async fn test_allowance_end_kept_is_recorded_when_its_batch_goes() {
    // The batch goes again and applies: the end it carries is the one recorded, and calling
    // again meanwhile answers with that end and writes no other.
    let mut s = Setup::new().await;
    let sent = s.ends_unanswered().await;
    s.shows(true, "kept").await;
    let again = Box::pin(s.wallet.end_allowance(&s.key)).await.unwrap();
    assert_eq!(again, sent);
    Box::pin(s.wallet.flush()).await.unwrap();
    assert_eq!(s.recorded(&s.wallet).await, Some(sent));
    s.records_once("applied").await;
}

#[tokio::test]
async fn test_allowance_end_whose_batch_is_lost_can_be_tried_again_by_its_user() {
    for fate in Fate::ALL {
        let case = format!("{fate:?}");
        let mut s = Setup::new().await;
        s.ends_unanswered().await;
        s.meets(fate).await;
        let end = Box::pin(s.wallet.end_allowance(&s.key)).await.unwrap();
        assert_eq!(s.recorded(&s.wallet).await, Some(end), "{case}");
        s.records_once(&case).await;
        let ended = Box::pin(s.wallet.end_allowance(&s.key)).await.unwrap_err();
        assert_eq!(ended.refusal(), Some(&Refusal::AllowanceEnded), "{case}");
    }
}

/// Ends the wait of the call under way at one of its batches: at the refusal of the first, or
/// while the second has no answer. Nothing asked after that is answered.
struct EndsAtABatch {
    inner: Arc<dyn Transport>,
    calls: WaitingCalls,
    second: bool,
    batches: AtomicUsize,
    ended: Mutex<Option<WaitingCall>>,
}

impl Transport for EndsAtABatch {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            if self.ended.lock().unwrap().is_some() {
                return std::future::pending().await;
            }
            if !request.path_and_query.ends_with("/ops") {
                return self.inner.send(request).await;
            }
            let ends = self.batches.fetch_add(1, Ordering::SeqCst) == usize::from(self.second);
            let end = || *self.ended.lock().unwrap() = Some(self.calls.add());
            if ends && self.second {
                end();
                return std::future::pending().await;
            }
            let answer = self.inner.send(request).await;
            if ends {
                end();
            }
            answer
        })
    }

    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }
}

#[tokio::test]
async fn test_allowance_end_met_by_a_conflict_can_still_be_ended_by_the_host() {
    // The phone wrote the record, so the first batch of the end is refused. The end is kept
    // here. The host ends the read for the next try, or that try's own batch.
    for second in [false, true] {
        let case = format!("second: {second}");
        let mut s = Setup::new().await;
        writes_again(&mut s.phone, &s.key).await;
        let dispatch = s.w.alice.dispatch().transport();
        let ends = Arc::new(EndsAtABatch {
            inner: dispatch.clone(),
            calls: WaitingCalls::default(),
            second,
            batches: AtomicUsize::new(0),
            ended: Mutex::default(),
        });
        s.wallet.calls_give_way_to(&ends.calls);
        s.w.router.add(ALICE_ORIGIN, ends.clone());
        let ending = Box::pin(s.wallet.end_allowance(&s.key));
        let told = tokio::time::timeout(std::time::Duration::from_secs(20), ending)
            .await
            .unwrap_or_else(|_| panic!("{case}: it wasn't ended"));
        assert!(ends.ended.lock().unwrap().take().is_some(), "{case}");
        let batches = ends.batches.load(Ordering::SeqCst);
        assert_eq!(batches, 1 + usize::from(second), "{case}");
        match told {
            Ok(_) if second => {}
            Err(PaykitError::Client(error)) if !second => assert_eq!(error.code(), None, "{case}"),
            told => panic!("{case}: {told:?}"),
        }
        s.shows(true, &case).await;
        s.w.router.add(ALICE_ORIGIN, dispatch);
        s.records_once(&case).await;
    }
}

#[tokio::test]
async fn test_allowance_end_refused_for_a_full_limit_pays_nothing_and_is_recorded() {
    // The call says that the end isn't recorded; it holds all the same, and the app records
    // it once there is room.
    for reload in [false, true] {
        let case = format!("reload: {reload}");
        let mut s = Setup::new().await;
        s.refuse_over_a_limit();
        let refused = Box::pin(s.wallet.end_allowance(&s.key)).await.unwrap_err();
        assert_eq!(refused.code(), Some(ErrorCode::QuotaExceeded), "{case}");
        if reload {
            s = s.reload().await;
        }
        s.pays_nothing(&case).await;
        assert_eq!(s.recorded(&s.wallet).await, None, "{case}");
        s.shows(true, &case).await;
        s.records_once(&case).await;
    }
}

#[tokio::test]
async fn test_allowance_end_not_recorded_outlasts_a_restore() {
    // From the backup made meanwhile, in place or fresh, and over the installation's own copy
    // when the backup is older than the end. The batch isn't restored.
    for (in_place, older) in [(false, false), (true, false), (true, true)] {
        let case = format!("in place: {in_place}, older: {older}");
        let mut s = Setup::new().await;
        let before = s.wallet.backup().await.unwrap();
        s.ends_unanswered().await;
        s.meets(Fate::Conflict).await;
        let meanwhile = s.wallet.backup().await.unwrap();
        s = s
            .restore(in_place, if older { &before } else { &meanwhile })
            .await;
        assert_eq!(s.kept().await, 1, "{case}");
        Box::pin(finish_listing(&mut s.wallet)).await;
        Box::pin(finish_restored_reconciliation(&mut s.wallet)).await;
        let view = s.wallet.allowance(&s.key).await.unwrap();
        if view.confirmation_needed {
            let confirmed = UserConfirmed::new();
            Box::pin(s.wallet.confirm_allowance_executor(&view.hold, confirmed))
                .await
                .unwrap();
        }
        s.pays_nothing(&case).await;
        s.records_once(&case).await;
    }
}

#[tokio::test]
async fn test_allowance_end_not_recorded_outlasts_a_clean_restore_over_a_hold() {
    // The installation lost entries of its inbox, so each Allowance waits until its user
    // confirms it again, and the user then ended this one. A backup from before both is
    // restored over it and is clean. The hold comes back, and the user lets the open request go
    // on. Nothing is asked about this Allowance, which pays nothing: its end is kept and
    // recorded (Paykit spec 7.2, 8.3).
    let case = "over a hold";
    let mut s = Setup::new().await;
    let before = s.wallet.backup().await.unwrap();
    Box::pin(super::missed_item(&s.w, &mut s.wallet)).await;
    let view = s.wallet.allowance(&s.key).await.unwrap();
    assert!(view.confirmation_needed, "{view:?}");
    s.ends_unanswered().await;
    s.meets(Fate::Conflict).await;
    let backup = read_as_far(&before, &s.wallet.backup().await.unwrap());
    s = s.restore(true, &backup).await;
    assert_eq!(s.kept().await, 1);
    Box::pin(finish_listing(&mut s.wallet)).await;
    assert_eq!(
        s.wallet.app().restore_held_cursor(),
        Some(HeldCursor::Clean)
    );
    Box::pin(finish_restored_reconciliation(&mut s.wallet)).await;
    let request = s.wallet.request(&s.request).await.unwrap();
    assert_eq!(request.status, RequestStatus::Held);
    let hold = held(&s.wallet, &s.request).await;
    let confirmed = UserConfirmed::new();
    let let_go_on = s
        .wallet
        .confirm_possibly_cancelled(&s.request, &hold, confirmed);
    Box::pin(let_go_on).await.unwrap();
    let view = s.wallet.allowance(&s.key).await.unwrap();
    assert_eq!(view.status, AllowanceStatus::Ended);
    assert!(!view.consented && !view.confirmation_needed, "{view:?}");
    s.pays_nothing(case).await;
    s.records_once(case).await;
}

#[tokio::test]
async fn test_allowance_end_not_recorded_goes_once_another_app_ended_it() {
    // The phone ends the Allowance while the wallet's batch is kept: that end is the one
    // recorded and sent, and the wallet writes none.
    let mut s = Setup::new().await;
    let mine = s.ends_unanswered().await;
    let theirs = Box::pin(s.phone.end_allowance(&s.key)).await.unwrap();
    Box::pin(s.wallet.flush()).await.unwrap();
    s.pays_nothing("refused").await;
    s.records_once("the phone's").await;
    assert_ne!(mine, theirs);
    assert_eq!(s.recorded(&s.wallet).await, Some(theirs));
}

#[tokio::test]
async fn test_allowance_end_not_recorded_tells_the_executor_once() {
    // The user ends the Allowance on the phone, which isn't its executor: once the end is
    // recorded, the wallet, which is, gets one notice.
    let mut s = Setup::new().await;
    s.unanswered();
    Box::pin(s.phone.end_allowance(&s.key)).await.unwrap();
    writes_again(&mut s.wallet, &s.key).await;
    Box::pin(s.phone.flush()).await.unwrap();
    assert_eq!(s.recorded(&s.phone).await, None);
    let view = s.phone.allowance(&s.key).await.unwrap();
    assert!(view.end_not_recorded && view.status == AllowanceStatus::Ended);
    let mut notices = 0;
    for _ in 0..3 {
        Box::pin(s.phone.receive(None)).await.unwrap();
        Box::pin(s.phone.flush()).await.unwrap();
        let read = Box::pin(s.wallet.receive(None)).await.unwrap();
        notices += count(&read, "paykit.executor_notice");
    }
    assert_eq!(notices, 1);
    let view = s.phone.allowance(&s.key).await.unwrap();
    assert!(!view.end_not_recorded && view.status == AllowanceStatus::Ended);
    s.pays_nothing("the wallet").await;
}

#[tokio::test]
async fn test_allowance_end_not_recorded_leaves_a_later_allowance_with_the_same_counterparty() {
    // The user agrees on a new Allowance with bob after ending the first, or before: the late
    // write of the end goes to the first one's record alone.
    for ends_first in [true, false] {
        let case = format!("ends first: {ends_first}");
        let mut s = Setup::new().await;
        let first = record(&s.wallet, &s.key).await.allowance_id;
        if ends_first {
            s.ends_unanswered().await;
            s.meets(Fate::Conflict).await;
            s.shows(true, &case).await;
        }
        let (bob, confirmed) = (s.w.bob_id(), UserConfirmed::new());
        let proposed = s
            .wallet
            .propose_executable_allowance(bob, terms(), confirmed);
        let proposed = Box::pin(proposed).await.unwrap();
        let new = proposed.record;
        assert_ne!(new, s.key);
        if !ends_first {
            s.ends_unanswered().await;
            s.meets(Fate::Conflict).await;
            s.shows(true, &case).await;
        }
        Box::pin(s.shop.receive(None)).await.unwrap();
        let offers = s.shop.allowances().await.unwrap().entries;
        let offer = offers
            .iter()
            .find(|offer| offer.allowance_id == proposed.allowance_id)
            .unwrap();
        Box::pin(s.shop.accept_allowance(&offer.record))
            .await
            .unwrap();
        Box::pin(s.wallet.receive(None)).await.unwrap();
        s.shows(false, &case).await;
        let ended = record(&s.wallet, &s.key).await;
        assert_eq!(ended.allowance_id, first);
        assert_eq!(
            s.wallet.app().record_key(&target(&s.w, &first)).unwrap(),
            s.key
        );
        let end = ended.end.unwrap();
        assert_eq!(end.message().refs[0], ended.proposal.hash());
        let running = record(&s.wallet, &new).await;
        assert_eq!(running.allowance_id, proposed.allowance_id);
        assert!(running.end.is_none() && running.conflicted.is_none());
        Box::pin(s.wallet.resume_allowance_executor(&new))
            .await
            .unwrap();
        for _ in 0..2 {
            Box::pin(s.wallet.receive(None)).await.unwrap();
            Box::pin(s.shop.receive(None)).await.unwrap();
        }
        let view = s.wallet.allowance(&new).await.unwrap();
        assert_eq!(view.status, AllowanceStatus::Accepted);
        assert!(view.consented && !view.end_not_recorded);
        s.pays_nothing("under the first").await;
        let paid = Box::pin(pays_under(&s.w, &mut s.shop, &mut s.wallet, &new, "1")).await;
        assert!(
            matches!(paid.outcome, Ok(PayOutcome::Paid { .. })),
            "{paid:?}"
        );
    }
}

#[tokio::test]
async fn test_allowance_end_cut_off_pays_nothing_and_is_recorded() {
    // The process stops before or after a commit of the call. From the one that keeps the end
    // on, nothing is paid under the Allowance once the wallet runs again, and it records the
    // end at its next receive.
    let mut kept = 0;
    for stop in [
        StoreFault::StopAfter as fn(u64) -> StoreFault,
        StoreFault::StopBefore,
    ] {
        for n in 1.. {
            assert!(n < 64, "the call never finished");
            let mut s = Setup::new().await;
            let app_id = s.wallet.app_id();
            let faulty = Arc::new(FaultStore::new(s.store.clone(), stop(n)));
            let mut stopping = s.load(faulty.clone(), app_id).await;
            let _ = Box::pin(stopping.end_allowance(&s.key)).await;
            drop(stopping);
            if !faulty.stopped() {
                break;
            }
            s = s.reload().await;
            if s.kept().await == 0 {
                continue;
            }
            kept += 1;
            let case = format!("stopped at {n}");
            s.pays_nothing(&case).await;
            s.shows(true, &case).await;
            s.records_once(&case).await;
        }
    }
    assert!(kept > 2, "{kept}");
}

#[tokio::test]
async fn test_allowance_end_kept_holds_an_acceptance_still_queued() {
    for sealed_again in [false, true] {
        Box::pin(end_kept_holds_an_acceptance(sealed_again)).await;
    }
}

/// `sealed_again`: the data epoch moves on as alice accepts, so what applied is her acceptance
/// sealed again. The app takes it as the one it prepared, and still gives no executor grant.
async fn end_kept_holds_an_acceptance(sealed_again: bool) {
    // Bob proposes and alice accepts, but his Dispatch takes nothing. She ends the Allowance,
    // and that batch is refused later: her acceptance, still queued, doesn't go once bob's
    // Dispatch is back, neither while the end is kept nor after it is recorded.
    let w = World::new();
    let pays = AppScopes::new().allowance_execute().build().unwrap();
    let mut wallet = Box::pin(w.join(&w.alice, "wallet", pays)).await;
    let sells = AppScopes::new().allowance().request().build().unwrap();
    let mut shop = Box::pin(w.join(&w.bob, "shop", sells)).await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let proposed = shop.propose_allowance(w.alice_id(), AllowanceRole::Allowee, terms());
    Box::pin(proposed).await.unwrap();
    Box::pin(wallet.receive(None)).await.unwrap();
    let pending = wallet.allowances().await.unwrap().entries[0].record;
    // The call tries the delivery twice.
    for _ in 0..2 {
        w.bob.dispatch().fail_next(Fault::Unreachable {
            path: "/inbox".into(),
            after: 0,
        });
    }
    if sealed_again {
        w.alice.next_doc(|doc| doc.data_epoch += 1).unwrap();
        let cert = wallet.app().cert().clone();
        crate::unrequested::store_bundle(&w, wallet.app_id(), &cert);
    }
    let accepted = wallet.accept_executable_allowance(&pending, UserConfirmed::new());
    let accepted = Box::pin(accepted).await.unwrap();
    let key = wallet.allowances().await.unwrap().entries[0].record;
    // Held, so that the call that ends the Allowance doesn't send it first.
    let held = wallet.app_mut().hold_message("paykit", &accepted).await;
    assert!(held.unwrap(), "the acceptance went");
    w.alice.dispatch().fail_next(Fault::Unanswered {
        path: "/ops".into(),
        after: 0,
    });
    Box::pin(wallet.end_allowance(&key)).await.unwrap();
    assert!(wallet.allowance(&key).await.unwrap().end_not_recorded);
    let released =
        wallet
            .app_mut()
            .release_message("paykit", &accepted, ReplyGrantOnRelease::IfOwed);
    released.await.unwrap();
    let queued = wallet.app().delivery(&accepted).await.unwrap();
    assert!(
        matches!(queued, Some(Delivery::Queued { .. })),
        "{queued:?}"
    );
    w.alice.dispatch().fail_next(Fault::Error {
        path: "/ops".into(),
        code: ErrorCode::Conflict,
        current: serde_json::json!({}),
    });
    Box::pin(wallet.flush()).await.unwrap();
    assert!(wallet.allowance(&key).await.unwrap().end_not_recorded);
    // Neither a resume nor a read gives the Allowance its first grant.
    let _ = Box::pin(wallet.resume_allowance_executor(&key)).await;
    let mut taken = Vec::new();
    for _ in 0..3 {
        let read = Box::pin(shop.receive(None)).await.unwrap();
        taken.push(count(&read, "paykit.allowance_acceptance"));
        Box::pin(wallet.receive(None)).await.unwrap();
        Box::pin(wallet.flush()).await.unwrap();
    }
    assert_eq!(taken, [0; 3]);
    // Recorded, the end withdrew it: nothing of it is left to go.
    let left = wallet.app().delivery(&accepted).await.unwrap();
    assert!(
        matches!(left, None | Some(Delivery::Failed { .. })),
        "{left:?}"
    );
    let view = wallet.allowance(&key).await.unwrap();
    assert_eq!(view.status, AllowanceStatus::Ended);
    assert!(!view.end_not_recorded);
    assert_eq!(view.executor_app_id, None, "sealed again: {sealed_again}");
}
