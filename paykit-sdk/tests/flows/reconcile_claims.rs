//! The claims a reconciliation reads together (Paykit spec 7.3; Dispatch spec 12.4 step 2):
//! what it reports and keeps is what a read of each claim by itself gives, for few requests.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use paykit_lib::{AttemptId, Collection};
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AppScopes, PayOptions, PayOutcome, Paykit, PaykitBackup, PaykitConfig, Rail, RequestDraft,
    RequestRef, RequestStatus,
};
use pubky_dispatch_client::app::{AppConfig, AppError, ClaimOp, ClaimRead};
use pubky_dispatch_client::clock::{Clock, TestClock};
use pubky_dispatch_client::error::TransportError;
use pubky_dispatch_client::store::{client_namespace, KeyValue, StateStore};
use pubky_dispatch_client::testing::{Fault, ScriptedDispatch};
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport};
use pubky_dispatch_core::claims::{Basis, ClaimStatus, Outcome};
use pubky_dispatch_core::enc::b64;
use pubky_dispatch_core::keys::AppKeys;

use crate::common::{draft, request_from, store, with_two_endpoints, FinishRestore, World};
use crate::local_state::{held, held_json, put};
use crate::provider_loss::{declare_loss, follow_loss};
use crate::restore::{put_back, restored};

const HOUR_MS: u64 = 60 * 60 * 1_000;
const DAY_MS: u64 = 24 * HOUR_MS;

/// How another own app leaves its attempt on a claim.
#[derive(Clone, Copy)]
enum Left {
    Open,
    Unknown,
    Failed,
    Done,
}

/// A request that may be paid for 60 days.
fn long_draft(w: &World) -> RequestDraft {
    let now = w.clock.now_ms();
    draft("1", now).with_proposal_expires_at_ms(now + 60 * DAY_MS)
}

/// The claim of the one-time `request`.
fn claim_of(app: &Paykit, request: &RequestRef) -> [u8; 32] {
    paykit_lib::derive::request_obligation_blinded(
        &app.app().blind(&request.payee),
        &app.app().blind(&request.request_hash),
        0,
    )
}

/// Alice's phone, another app that pays, by its keys.
async fn phone(w: &World) -> AppKeys {
    w.join(&w.alice, "phone", AppScopes::new().pay().build().unwrap())
        .await;
    w.alice.identity().app_keys("phone")
}

/// The phone's attempt on `claim`, pinned to `deadline`, left as `left`.
fn leave(w: &World, phone: &AppKeys, claim: [u8; 32], left: Left, deadline: u64) {
    let at = w.alice.dispatch();
    let attempt = [claim[0]; 16];
    let opened = ClaimOp::attempt(claim, 0, attempt, 60, Some(deadline));
    at.app_op(phone, opened.kind()).unwrap();
    let outcome = match left {
        Left::Open => return,
        Left::Unknown => {
            w.clock.advance_ms(61_000);
            ClaimOp::unknown(claim, 1, attempt)
        }
        Left::Failed => ClaimOp::failed(claim, 1, attempt),
        Left::Done => done(claim, 1, attempt),
    };
    at.app_op(phone, outcome.kind()).unwrap();
}

fn done(claim: [u8; 32], step: u64, attempt: [u8; 16]) -> ClaimOp {
    ClaimOp::done(claim, step, attempt, Basis::Owner, None).unwrap()
}

/// What `storage` holds of `app_id`, by key.
fn stored(storage: &Arc<dyn StateStore>, app_id: &[u8; 16]) -> Vec<KeyValue> {
    storage
        .scan(&client_namespace(app_id), b"", None, u32::MAX)
        .unwrap()
}

/// How long the first read of claims takes on [`SlowClaims`].
const FIRST_READ_MS: u64 = 1;

/// The world's router, where the first read of claims, of the list or of one, takes
/// [`FIRST_READ_MS`] on the app's clock.
struct SlowClaims {
    inner: Arc<dyn Transport>,
    clock: Arc<TestClock>,
    read: AtomicBool,
}

impl Transport for SlowClaims {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        if request.path_and_query.contains("/claims") && !self.read.swap(true, Ordering::SeqCst) {
            self.clock.advance_ms(FIRST_READ_MS);
        }
        self.inner.send(request)
    }
}

/// Alice's app `app_id` loaded from `storage`, on [`SlowClaims`] and a clock of its own; with
/// `short`, its time budget ends with the first page of the list of claims.
async fn loaded(w: &World, storage: &Arc<dyn StateStore>, app_id: [u8; 16], short: bool) -> Paykit {
    let clock = w.device_clock(w.clock.now_ms());
    let transport = Arc::new(SlowClaims {
        inner: Arc::clone(&w.router) as Arc<dyn Transport>,
        clock: Arc::clone(&clock),
        read: AtomicBool::new(false),
    });
    let mut env = w.alice.env_with(Arc::clone(storage), transport);
    env.clock = clock as Arc<dyn Clock>;
    let mut config = AppConfig::default();
    if short {
        config.call_budget_ms = FIRST_READ_MS;
    }
    Paykit::load(
        env,
        PaykitConfig::default().with_app(config),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap()
}

/// Has the next page of the list of claims of `at` name another page after its last claim, the
/// last of `claims`.
fn name_another_page(at: &ScriptedDispatch, claims: &[[u8; 32]]) {
    let last = claims.iter().max().unwrap();
    at.fail_next(Fault::Replace {
        path: "/claims".into(),
        member: "next".into(),
        value: serde_json::json!(b64(last)),
    });
}

/// The requests for the list of claims and for single claims in the router's log from `from`
/// on.
fn claim_reads(w: &World, from: usize) -> (usize, usize) {
    let log = w.router.log();
    let reads = |single: bool| {
        log[from..]
            .iter()
            .filter(|line| line.starts_with("GET ") && line.contains("/claims"))
            .filter(|line| line.contains("/claims/") == single)
            .count()
    };
    (reads(false), reads(true))
}

/// How many requests for the claim `claim` by itself the router's log holds from `from` on.
fn single_reads_of(w: &World, from: usize, claim: &[u8; 32]) -> usize {
    let single = format!("/claims/{}", b64(claim));
    let log = w.router.log();
    log[from..].iter().filter(|l| l.contains(&single)).count()
}

/// The wallet pays `request`, its payment left running: an attempt open on the claim.
async fn left_running(w: &World, wallet: &mut Paykit, request: &RequestRef) {
    w.rail.next(Behaviour::Hang);
    let paid = wallet.pay_request(request, PayOptions::default()).await;
    assert!(matches!(paid.outcome.unwrap(), PayOutcome::Pending { .. }));
}

/// The kinds of claim [`every_kind`] leaves, in the order of its requests.
const DELETED: usize = 0;
const NONE: usize = 1;
const OWN_DONE: usize = 2;
const OWN_FAILED: usize = 3;
const OPEN: usize = 4;
const UNKNOWN: usize = 5;
const DONE: usize = 6;
const FAILED: usize = 7;
const OWN_OPEN: usize = 8;

/// A wallet on `storage`, restored from a backup and reconciled once, with a request for
/// every kind of claim.
async fn every_kind(w: &World, storage: &Arc<dyn StateStore>) -> (Paykit, Vec<RequestRef>) {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let phone = phone(w).await;
    // Finished and seen by the wallet, then past its deletion time (Dispatch wire 6.8).
    let mut requests = vec![request_from(&mut shop, w.alice_id(), long_draft(w)).await];
    wallet.receive(None).await.unwrap();
    let claim = claim_of(&wallet, &requests[DELETED]);
    leave(w, &phone, claim, Left::Done, w.clock.now_ms() + HOUR_MS);
    let seen = wallet.app_mut().read_claim(&claim).await.unwrap();
    assert!(seen.unwrap().view.tombstone);
    w.clock.advance_ms(31 * DAY_MS);
    for _ in NONE..OWN_OPEN {
        requests.push(request_from(&mut shop, w.alice_id(), long_draft(w)).await);
    }
    let draft = with_two_endpoints(long_draft(w));
    requests.push(request_from(&mut shop, w.alice_id(), draft).await);
    wallet.receive(None).await.unwrap();
    for (at, behaviour) in [
        (OWN_DONE, Behaviour::Succeed),
        (OWN_FAILED, Behaviour::Fail),
    ] {
        w.rail.next(behaviour);
        let paid = wallet
            .pay_request(&requests[at], PayOptions::default())
            .await;
        paid.outcome.unwrap();
    }
    let deadline = w.clock.now_ms() + 30 * DAY_MS;
    for (at, left) in [
        (OPEN, Left::Open),
        (UNKNOWN, Left::Unknown),
        (DONE, Left::Done),
        (FAILED, Left::Failed),
    ] {
        leave(w, &phone, claim_of(&wallet, &requests[at]), left, deadline);
    }
    // Attempted after the backup, to one of two endpoints, so the restored journal doesn't
    // hold it and no entry can be rebuilt.
    let backup = wallet.backup().await.unwrap();
    left_running(w, &mut wallet, &requests[OWN_OPEN]).await;
    drop(wallet);
    let mut app = Paykit::restore(
        w.env(&w.alice, Arc::clone(storage)),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    app.receive(None).await.unwrap();
    app.reconcile().await.unwrap();
    (app, requests)
}

/// How a reconciliation reads its claims.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Way {
    Singly,
    List,
    /// The call's time budget ends after the first page of the list.
    FirstPage,
}

#[tokio::test]
async fn test_reconcile_claims_from_the_list_judged_as_single_reads() {
    for lost in [false, true] {
        let w = World::new();
        let storage = store();
        let (mut app, requests) = every_kind(&w, &storage).await;
        let mut at = Arc::clone(w.alice.dispatch());
        if lost {
            at = declare_loss(&w);
            follow_loss(&mut app).await;
        }
        let app_id = app.app_id();
        drop(app);

        // Copies of the same state, each reconciling its own way.
        let before = stored(&storage, &app_id);
        let mut runs = Vec::new();
        for way in [Way::Singly, Way::List, Way::FirstPage] {
            let copy = put_back(before.clone(), &app_id);
            let mut app = loaded(&w, &copy, app_id, way == Way::FirstPage).await;
            match way {
                Way::Singly => app.read_claims_singly(),
                Way::FirstPage => {
                    let claims = requests[NONE..].iter().map(|r| claim_of(&app, r));
                    let listed: Vec<_> = claims.filter(|c| at.claim(c).is_some()).collect();
                    name_another_page(&at, &listed);
                }
                Way::List => {}
            }
            let from = w.router.log().len();
            let report = app.reconcile().await.unwrap();
            let reads = claim_reads(&w, from);
            let each: Vec<_> = requests
                .iter()
                .map(|r| single_reads_of(&w, from, &claim_of(&app, r)))
                .collect();
            runs.push((way, report, stored(&copy, &app_id), (reads, each), app));
        }
        let (_, single, by_single, single_reads, _) = runs.remove(0);
        assert_eq!(single_reads.0 .0, 0, "lost: {lost}");
        for (way, report, by_way, reads, _) in &runs {
            assert_eq!(report, &single, "lost: {lost}, {way:?}");
            for (one, other) in by_way.iter().zip(&by_single) {
                let key = String::from_utf8_lossy(&one.0);
                assert_eq!(one, other, "lost: {lost}, {way:?}: {key}");
            }
            assert_eq!(by_way.len(), by_single.len(), "lost: {lost}, {way:?}");
            assert_eq!(reads.0 .0, 1, "lost: {lost}, {way:?}");
        }
        let (_, listed, _, first_page_reads, mut app) = runs.pop().unwrap();

        // Every kind was there.
        let mut views = Vec::new();
        for request in &requests {
            let claim = claim_of(&app, request);
            let read: Option<ClaimRead> = app.app_mut().read_claim(&claim).await.unwrap();
            views.push(read.map(|read| read.view));
        }
        assert_eq!((&views[DELETED], &views[NONE]), (&None, &None));
        // What the first page doesn't show is read at its turn, and what it shows finished
        // isn't read. An unfinished claim it shows is read only where the page can't answer
        // for it, or once the method was asked.
        for (at, view) in views.iter().enumerate() {
            let read = first_page_reads.1[at];
            match view {
                None => assert_eq!(read, 1, "lost: {lost}, {at}"),
                Some(view) if view.tombstone => assert_eq!(read, 0, "lost: {lost}, {at}"),
                Some(_) => assert!(read <= 1, "lost: {lost}, {at}: {read}"),
            }
        }
        let doubtful = |at: usize| {
            let claim = claim_of(&app, &requests[at]);
            listed.doubtful.iter().any(|d| d.obligation == claim)
        };
        assert!(doubtful(OPEN) && doubtful(UNKNOWN) && doubtful(OWN_OPEN));
        if lost {
            assert!(views.iter().flatten().any(|view| view.rebuilt), "{views:?}");
            assert!(doubtful(NONE), "in doubt from before the loss");
        } else {
            let view = |at: usize| views[at].as_ref().unwrap();
            let outcome = |at: usize| view(at).attempts[0].outcome;
            assert!(view(OWN_DONE).tombstone && view(DONE).tombstone);
            assert_eq!(outcome(OWN_FAILED), Outcome::Failed);
            assert_eq!(outcome(FAILED), Outcome::Failed);
            assert_eq!(outcome(OPEN), Outcome::Open);
            assert_eq!(outcome(UNKNOWN), Outcome::Unknown);
            assert_eq!(outcome(OWN_OPEN), Outcome::Open);
            assert!(!doubtful(NONE) && !doubtful(DONE) && !doubtful(DELETED));
        }
    }
}

/// `wallet`'s requests in the order a reconciliation judges them.
async fn in_judging_order(wallet: &Paykit, requests: Vec<RequestRef>) -> Vec<RequestRef> {
    let records = wallet
        .app()
        .records_of(Collection::PayerActivity.name())
        .await
        .unwrap();
    let mut ordered = Vec::new();
    for request in requests {
        let record = wallet.request(&request).await.unwrap().record;
        let at = records.iter().position(|held| held.key == record).unwrap();
        ordered.push((at, request));
    }
    ordered.sort_by_key(|(at, _)| *at);
    ordered.into_iter().map(|(_, request)| request).collect()
}

/// A wallet restored from a backup taken before it attempted the first of `count` requests in
/// the order they are judged, that payment still running, and the requests in that order.
async fn restored_before_an_attempt(w: &World, count: usize) -> (Paykit, Vec<RequestRef>) {
    restored_before_an_attempt_on(w, count, long_draft).await
}

/// [`restored_before_an_attempt`], its requests from `draft`.
async fn restored_before_an_attempt_on(
    w: &World,
    count: usize,
    draft: fn(&World) -> RequestDraft,
) -> (Paykit, Vec<RequestRef>) {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut requests = Vec::new();
    for _ in 0..count {
        requests.push(request_from(&mut shop, w.alice_id(), draft(w)).await);
    }
    wallet.receive(None).await.unwrap();
    let requests = in_judging_order(&wallet, requests).await;
    let backup = wallet.backup().await.unwrap();
    left_running(w, &mut wallet, &requests[0]).await;
    drop(wallet);
    (restored(w, &backup).await, requests)
}

#[tokio::test]
async fn test_reconcile_claims_unfinished_read_again_once_the_method_was_asked() {
    // Another own app settles a claim, and fails another, while the method is asked about an
    // earlier obligation: neither is judged on what the claims showed before.
    let w = World::new();
    let phone = phone(&w).await;
    let (mut app, requests) = restored_before_an_attempt(&w, 3).await;
    let deadline = w.clock.now_ms() + 30 * DAY_MS;
    let claims = [1, 2].map(|at| claim_of(&app, &requests[at]));
    for claim in claims {
        leave(&w, &phone, claim, Left::Open, deadline);
    }
    let at: Arc<ScriptedDispatch> = Arc::clone(w.alice.dispatch());
    w.rail.during_next_lookup(move || {
        let [settled, failed] = claims;
        at.app_op(&phone, done(settled, 1, [settled[0]; 16]).kind())
            .unwrap();
        at.app_op(&phone, ClaimOp::failed(failed, 1, [failed[0]; 16]).kind())
            .unwrap();
    });
    let report = app.reconcile().await.unwrap();
    let doubtful: Vec<_> = report.doubtful.iter().map(|d| d.obligation).collect();
    assert_eq!(doubtful, [claim_of(&app, &requests[0])], "{report:?}");
}

#[tokio::test]
async fn test_reconcile_claims_an_attempt_after_the_backup_is_found_and_not_paid_again() {
    // The attempt is in no journal and no record: only its claim shows it (Dispatch spec 12.4
    // step 2). The method reports it paid; nothing is paid a second time.
    let w = World::new();
    let (mut app, requests) = restored_before_an_attempt(&w, 3).await;
    let attempts = w.rail.all_pay_calls();
    let (attempt, _) = attempts.first_key_value().unwrap();
    w.rail.settle(attempt, true);
    let report = app.reconcile().await.unwrap();
    assert!(
        matches!(report.resolved.as_slice(), [PayOutcome::Paid { attempt_id, .. }] if attempt_id == attempt),
        "{report:?}"
    );
    assert!(report.doubtful.is_empty(), "{report:?}");
    app.finish_restore().await.unwrap();
    let status = app.request(&requests[0]).await.unwrap().status;
    assert_eq!(status, RequestStatus::Paid);
    let again = app.pay_request(&requests[0], PayOptions::default()).await;
    assert!(again.outcome.is_err());
    assert_eq!(w.rail.all_pay_calls(), attempts);
}

#[tokio::test]
async fn test_reconcile_claims_read_again_after_its_outcome_leaves_no_doubt_of_a_loss() {
    // An attempt from before a provider loss, on a claim rebuilt at the new service: the
    // reconciliation that writes it `done` lists the request as in doubt no more, since it
    // reads the claim again after the write (Paykit spec 7.3).
    let w = World::new();
    let (mut app, requests) = restored_before_an_attempt(&w, 1).await;
    app.reconcile().await.unwrap();
    declare_loss(&w);
    follow_loss(&mut app).await;
    let report = app.reconcile().await.unwrap();
    let claim = claim_of(&app, &requests[0]);
    assert!(
        matches!(report.doubtful.as_slice(), [d] if d.obligation == claim && d.before_loss.is_some()),
        "{report:?}"
    );
    let (attempt, _) = w.rail.all_pay_calls().pop_first().unwrap();
    w.rail.settle(&attempt, true);
    let report = app.reconcile().await.unwrap();
    assert!(
        matches!(report.resolved.as_slice(), [PayOutcome::Paid { attempt_id, .. }] if *attempt_id == attempt),
        "{report:?}"
    );
    assert!(report.doubtful.is_empty(), "{report:?}");
}

#[tokio::test]
async fn test_reconcile_claims_a_failed_read_holds_payments_and_the_next_call_succeeds() {
    // The list of claims fails, or the read of a claim it shows with an attempt this app
    // hasn't seen.
    for path in ["/claims", "/claims/"] {
        let w = World::new();
        let phone = phone(&w).await;
        let (mut app, requests) = restored_before_an_attempt(&w, 3).await;
        let deadline = w.clock.now_ms() + 30 * DAY_MS;
        let unseen = claim_of(&app, &requests[1]);
        leave(&w, &phone, unseen, Left::Open, deadline);
        let paid = w.rail.all_pay_calls();
        let fault = Fault::Unreachable {
            path: path.into(),
            after: 0,
        };
        w.alice.dispatch().fail_next(fault);
        let from = w.router.log().len();
        let error = app.reconcile().await.unwrap_err();
        assert!(
            matches!(
                error,
                paykit_sdk::PaykitError::Client(AppError::Transport(_))
            ),
            "{path}: {error:?}"
        );
        assert_eq!(claim_reads(&w, from), (1, usize::from(path == "/claims/")));
        for request in &requests {
            let held = app.pay_request(request, PayOptions::default()).await;
            assert!(held.outcome.unwrap_err().refusal().is_some(), "{path}");
        }
        assert!(app.app().reconcile_mode(), "{path}");
        assert_eq!(w.rail.all_pay_calls(), paid, "{path}");

        let report = app.reconcile().await.unwrap();
        let doubtful: Vec<_> = report.doubtful.iter().map(|d| d.obligation).collect();
        assert_eq!(doubtful, [claim_of(&app, &requests[0]), unseen], "{path}");
        app.finish_restore().await.unwrap();
        assert!(!app.app().reconcile_mode(), "{path}");
    }
}

#[tokio::test]
async fn test_reconcile_claims_requests_dont_grow_with_the_records() {
    // Never paid, and paid: a page of the list holds a thousand claims.
    for paid in [false, true] {
        let mut costs = Vec::new();
        for count in [4, 40] {
            let w = World::new();
            let mut wallet = w.wallet("wallet").await;
            let mut shop = w.shop().await;
            let mut requests = Vec::new();
            for _ in 0..count {
                // The Dispatch takes few messages a minute from one sender (Dispatch wire 9.4).
                w.clock.advance_ms(10_000);
                requests.push(request_from(&mut shop, w.alice_id(), long_draft(&w)).await);
                wallet.receive(None).await.unwrap();
            }
            if paid {
                for request in &requests {
                    let paid = wallet.pay_request(request, PayOptions::default()).await;
                    assert!(matches!(paid.outcome.unwrap(), PayOutcome::Paid { .. }));
                }
            }
            let backup: PaykitBackup = wallet.backup().await.unwrap();
            drop(wallet);
            let mut app = restored(&w, &backup).await;
            let from = w.router.log().len();
            let report = app.reconcile().await.unwrap();
            assert!(report.doubtful.is_empty(), "{report:?}");
            assert_eq!(claim_reads(&w, from), (1, 0), "{count}, paid: {paid}");
            costs.push(w.router.log().len() - from);
            for request in &requests {
                let claim = claim_of(&app, request);
                let read = app.app_mut().read_claim(&claim).await.unwrap();
                let settled = read.map(|read| read.view.status == ClaimStatus::Settled);
                assert_eq!(settled, paid.then_some(true));
            }
        }
        assert_eq!(costs[0], costs[1], "paid: {paid}");
    }
}

#[tokio::test]
async fn test_reconcile_claims_keep_the_mark_of_each_claim_the_list_shows_settled() {
    // Another own app settles a request's claim, and one the wallet has only seen, which no
    // record of its names. The read of the list shows both, and keeps the mark of each, before
    // the feed is read again (Paykit spec 7.2, Kept proofs).
    let w = World::new();
    let phone = phone(&w).await;
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), long_draft(&w)).await;
    wallet.receive(None).await.unwrap();
    wallet.reconcile().await.unwrap();
    let deadline = w.clock.now_ms() + 30 * DAY_MS;
    let claims = [claim_of(&wallet, &request), [0x5a; 32]];
    for claim in claims {
        leave(&w, &phone, claim, Left::Open, deadline);
        wallet.app_mut().read_claim(&claim).await.unwrap().unwrap();
        let settled = done(claim, 1, [claim[0]; 16]);
        w.alice.dispatch().app_op(&phone, settled.kind()).unwrap();
    }
    let from = w.router.log().len();
    wallet.reconcile().await.unwrap();
    assert_eq!(claim_reads(&w, from), (1, 0));
    for claim in claims {
        let mark = held(&wallet, &format!("so/{}", b64(&claim))).await;
        assert!(mark.is_some(), "{claim:?}");
    }
}

/// The doubt `app` keeps of the payment `running` ([`left_running`]), kept of `attempt` on
/// `claim` too, which no payer record names. Returns its key.
async fn doubt_beside(
    app: &mut Paykit,
    running: &AttemptId,
    attempt: &AttemptId,
    claim: &[u8; 32],
) -> String {
    let mut facts = held_json(app, &format!("jf/{}", running.to_text())).await;
    assert!(!facts["d"]["running_seen"].is_null());
    facts["d"]["attempt_id"] = serde_json::json!(attempt.to_text());
    facts["d"]["running_seen"]["obligation"] = serde_json::json!(b64(claim));
    let slot = format!("jf/{}", attempt.to_text());
    put(app, &slot, &facts).await;
    slot
}

#[tokio::test]
async fn test_reconcile_claims_a_doubt_outside_the_records_ends_with_its_claim() {
    // The doubt a running payment left, on a claim no payer record names. It ends once that
    // claim is settled, whose mark is kept: from the list where it shows the claim finished,
    // and from a read of its own where another app settles it while the method is asked.
    for settled_meanwhile in [false, true] {
        let w = World::new();
        let phone = phone(&w).await;
        // No entry can be rebuilt for it, so each reconcile asks the method about it again.
        let draft = |w: &World| with_two_endpoints(long_draft(w));
        let (mut app, _) = restored_before_an_attempt_on(&w, 1, draft).await;
        app.reconcile().await.unwrap();
        let (running, _) = w.rail.all_pay_calls().pop_first().unwrap();
        let (attempt, claim) = (AttemptId::from_bytes([0x5b; 16]), [0x5a; 32]);
        let slot = doubt_beside(&mut app, &running, &attempt, &claim).await;
        let deadline = w.clock.now_ms() + 30 * DAY_MS;
        let opened = ClaimOp::attempt(claim, 0, attempt.to_bytes(), 60, Some(deadline));
        let at: Arc<ScriptedDispatch> = Arc::clone(w.alice.dispatch());
        at.app_op(&phone, opened.kind()).unwrap();
        let settle = move || {
            at.app_op(&phone, done(claim, 1, attempt.to_bytes()).kind())
                .unwrap();
        };
        if settled_meanwhile {
            app.app_mut().read_claim(&claim).await.unwrap();
            w.rail.during_next_lookup(settle);
        } else {
            settle();
            app.app_mut().read_claim(&claim).await.unwrap();
        }
        let from = w.router.log().len();
        app.reconcile().await.unwrap();
        let facts = held(&app, &slot).await;
        let doubted = facts.is_some_and(|facts| {
            let facts: serde_json::Value = serde_json::from_slice(&facts).unwrap();
            !facts["d"]["running_seen"].is_null()
        });
        assert!(!doubted, "settled meanwhile: {settled_meanwhile}");
        let mark = held(&app, &format!("so/{}", b64(&claim))).await;
        assert!(mark.is_some(), "settled meanwhile: {settled_meanwhile}");
        // The list answers for the claim, until the method was asked.
        let reads = single_reads_of(&w, from, &claim);
        assert_eq!(reads, usize::from(settled_meanwhile));
    }
}

#[tokio::test]
async fn test_reconcile_claims_a_doubt_stays_where_the_list_didnt_reach_its_claim() {
    // The time budget ends before the claim of a running payment's doubt is read, on which
    // another app wrote since this one read its feed, so that the list can't answer for it.
    // That says nothing about the claim: it is read by itself, and shows the attempt `unknown`.
    let w = World::new();
    let storage = store();
    let (mut app, requests) = every_kind(&w, &storage).await;
    let claim = [0x5a; 32];
    let open = claim_of(&app, &requests[OWN_OPEN]);
    let read = app.app_mut().read_claim(&open).await.unwrap().unwrap();
    let running = AttemptId::from_bytes(read.view.attempts[0].attempt_id);
    let attempt = [0x5b; 16];
    let slot = doubt_beside(&mut app, &running, &AttemptId::from_bytes(attempt), &claim).await;
    let deadline = w.clock.now_ms() + 30 * DAY_MS;
    let opened = ClaimOp::attempt(claim, 0, attempt, 60, Some(deadline));
    let phone = w.alice.identity().app_keys("phone");
    let at = Arc::clone(w.alice.dispatch());
    at.app_op(&phone, opened.kind()).unwrap();
    app.app_mut().read_claim(&claim).await.unwrap().unwrap();
    w.clock.advance_ms(61_000);
    let mut claims = vec![claim];
    claims.extend(requests[OWN_DONE..].iter().map(|r| claim_of(&app, r)));
    let app_id = app.app_id();
    drop(app);

    let mut app = loaded(&w, &storage, app_id, true).await;
    app.receive(None).await.unwrap();
    at.app_op(&phone, ClaimOp::unknown(claim, 1, attempt).kind())
        .unwrap();
    name_another_page(&at, &claims);
    let from = w.router.log().len();
    app.reconcile().await.unwrap();
    let facts = held_json(&app, &slot).await;
    assert!(!facts["d"]["running_seen"].is_null(), "{facts}");
    let reads = single_reads_of(&w, from, &claim);
    assert_eq!((claim_reads(&w, from).0, reads), (1, 1));
}
