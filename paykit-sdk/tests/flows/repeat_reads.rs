//! The reads of a repeat of a handoff, and of the handoff that ends a wait: the own
//! `identity.json` first, then each of the payer's records once, judged as at any handoff
//! (Paykit spec 4; 7.2 step 1, "Waiting before the handoff", and "No second execution"; 8.1; 8.3;
//! 14, "Payment checks").

use std::sync::Arc;

use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::AttemptId;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AppScopes, CommitOutcome, ExecutorDecision, ExecutorPayOptions, NotNowReason, PayOptions,
    PayOutcome, Paykit, RailDeclaration, Refusal, RequestRef, Stage,
};
use pubky_dispatch_client::app::{Collection as DispatchCollection, RecordTarget};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_core::records::RemovedApp;

use crate::allowance_executor::{
    assert_pays_under, only_ledger, repeat_without_method_history, settles,
};
use crate::common::{day_window, draft, request_from, ReadHook, World};
use crate::divergent::set_divergent;
use crate::outcome_record::{payer_record, phone_writes, record_value, INVALID};
use crate::period_payments::{january, period_key};
use crate::unjudged::{Pays, Setup};

const MINUTE_MS: u64 = 60_000;
const OTHER_UPLOADER: [u8; 16] = [0x5a; 16];

const EVERY: [Pays; 5] = [
    Pays::RequestUnderAllowance,
    Pays::RequestByHand,
    Pays::PeriodByPolicy,
    Pays::PeriodUnderAllowance,
    Pays::PeriodByHand,
];

/// The wallet's reads of alice's Dispatch in the requests from line `from` on, by what they
/// read.
fn reads(s: &Setup, request: &RequestRef, from: usize) -> Vec<String> {
    let app = s.wallet.app();
    let floor = RecordTarget::new(
        DispatchCollection::new(
            Collection::BlockFloor.name(),
            Collection::BlockFloor.policy(None),
        ),
        &natural_key::block_floor(&s.w.alice_id()),
    );
    let records = [
        ("Allowance", s.allowance),
        ("request", app.record_key(&payer_record(request)).unwrap()),
        ("period", period_key(&s.wallet, request, january())),
        ("floor", app.record_key(&floor).unwrap()),
    ];
    let log = s.w.router.log();
    let to_alice = |line: &&String| line.starts_with("GET") && line.contains("alice-dispatch");
    log[from..]
        .iter()
        .filter(to_alice)
        .map(|line| {
            let named = |key: &[u8; 32]| {
                line.contains(&format!("/records/{}", pubky_dispatch_core::enc::b64(key)))
            };
            if let Some((name, _)) = records.iter().find(|(_, key)| named(key)) {
                (*name).to_owned()
            } else if line.contains("/allow") {
                "deny list".to_owned()
            } else if line.contains("/claims/") {
                "claim".to_owned()
            } else if line.contains("/records/") {
                "ledger".to_owned()
            } else {
                line.clone()
            }
        })
        .collect()
}

fn named(records: &[&str]) -> Vec<String> {
    records.iter().map(|name| (*name).to_owned()).collect()
}

/// `reads` with those after the first sorted: asked at the same time, so in no order of theirs.
fn first_then_any(mut reads: Vec<String>) -> Vec<String> {
    if let [_, together @ ..] = &mut reads[..] {
        together.sort_unstable();
    }
    reads
}

/// A payment of `pays` in flight at the method.
async fn handed_off(pays: Pays) -> (Setup, RequestRef, AttemptId) {
    let mut s = Setup::new().await;
    let (request, _) = pays.request(&mut s).await;
    s.w.rail.next(Behaviour::Hang);
    let first = pays.pay(&mut s, &request).await.unwrap();
    assert!(matches!(first, PayOutcome::Pending { .. }), "{first:?}");
    let attempt = first.attempt_id();
    assert_eq!(s.w.rail.pay_calls(&attempt), 1);
    (s, request, attempt)
}

/// [`handed_off`] to an idempotent method that keeps no history: the next resume repeats it.
async fn in_flight(pays: Pays) -> (Setup, RequestRef, AttemptId) {
    let (s, request, attempt) = handed_off(pays).await;
    s.w.rail.forget_history(&attempt);
    repeat_without_method_history(&s.w);
    (s, request, attempt)
}

/// A payment of `pays` that waits for its funding.
async fn waiting(pays: Pays) -> (Setup, RequestRef, AttemptId) {
    let mut s = Setup::new().await;
    let (request, _) = pays.request(&mut s).await;
    let attempt = stage(&mut s, pays, &request).await;
    (s, request, attempt)
}

async fn stage(s: &mut Setup, pays: Pays, request: &RequestRef) -> AttemptId {
    const WINDOW_S: u64 = 2 * 86_400;
    let options = PayOptions::default().with_orphan_after_s(WINDOW_S);
    let allow = |_ctx| async {
        ExecutorDecision::Allow(ExecutorPayOptions::default().with_orphan_after_s(WINDOW_S))
    };
    let commit = |_staged| async { CommitOutcome::Pending };
    let wallet = &mut s.wallet;
    let staged = match pays {
        Pays::RequestUnderAllowance => {
            Box::pin(wallet.pay_under_allowance_staged(request, &s.allowance, allow, commit)).await
        }
        Pays::PeriodUnderAllowance => {
            let period = january();
            Box::pin(wallet.pay_period_under_allowance_staged(request, &period, allow, commit))
                .await
        }
        Pays::RequestByHand => Box::pin(wallet.pay_request_staged(request, options, commit)).await,
        Pays::PeriodByHand => {
            Box::pin(wallet.pay_period_staged(request, &january(), options, commit)).await
        }
        Pays::PeriodByPolicy => panic!("a policy stages nothing"),
    };
    let staged = staged.outcome.unwrap();
    assert!(matches!(staged, PayOutcome::Pending { .. }), "{staged:?}");
    staged.attempt_id()
}

async fn resumed(s: &mut Setup) -> Vec<PayOutcome> {
    Box::pin(s.wallet.resume_payments()).await.unwrap()
}

async fn funded(s: &mut Setup, attempt: AttemptId) -> paykit_sdk::Result<PayOutcome> {
    Box::pin(s.wallet.fund_staged_attempt(attempt)).await
}

/// The repeat wasn't made and the attempt stays open: "may be paid" where `withheld`, else
/// pending.
async fn assert_not_repeated(s: &mut Setup, attempt: AttemptId, withheld: bool, case: &str) {
    let resumed = resumed(s).await;
    let told = match resumed.as_slice() {
        [PayOutcome::Uncertain { attempt_id, .. }] if withheld => *attempt_id,
        [PayOutcome::Pending { attempt_id, .. }] if !withheld => *attempt_id,
        _ => panic!("{case}: {resumed:?}"),
    };
    assert_eq!(told, attempt, "{case}");
    assert_eq!(s.w.rail.pay_calls(&attempt), 1, "{case}");
    let payment = s.wallet.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, Stage::Paying, "{case}");
}

/// The attempt goes on waiting, nothing handed off.
async fn assert_waiting(s: &Setup, attempt: AttemptId, case: &str) {
    assert_eq!(s.w.rail.pay_calls(&attempt), 0, "{case}");
    let payment = s.wallet.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, Stage::Attempted, "{case}");
    assert!(payment.commit_pending, "{case}");
}

/// Alice's phone, another own app that pays, with bob's request received.
async fn phone_of(w: &World) -> Paykit {
    let scopes = AppScopes::new().pay().manage_contacts().build().unwrap();
    let mut phone = Box::pin(w.join(&w.alice, "phone", scopes)).await;
    Box::pin(phone.receive(None)).await.unwrap();
    phone
}

#[tokio::test]
async fn test_repeat_reads_each_record_once() {
    let (mut seen, mut expected) = (Vec::new(), Vec::new());
    for pays in EVERY {
        let (mut s, request, attempt) = handed_off(pays).await;
        // At a method that isn't idempotent a resume goes as far as the repeat and makes none:
        // what the next one scans more is the repeat's.
        s.w.rail.forget_history(&attempt);
        s.w.rail.set_declaration(RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        ));
        let scans = s.store.journal_scans();
        resumed(&mut s).await;
        assert_eq!(s.w.rail.pay_calls(&attempt), 1, "{pays:?}");
        let own_scans = s.store.journal_scans() - scans;
        repeat_without_method_history(&s.w);
        // The repeat stays on its way, so no write of its outcome follows the call.
        s.w.rail.next(Behaviour::Hang);
        let (from, scans) = (s.w.router.log().len(), s.store.journal_scans());
        resumed(&mut s).await;
        assert_eq!(s.w.rail.pay_calls(&attempt), 2, "{pays:?}");
        let scans = s.store.journal_scans() - scans - own_scans;
        seen.push((pays, scans, first_then_any(reads(&s, &request, from))));
        let records: &[&str] = match pays {
            Pays::RequestUnderAllowance => &["claim", "Allowance", "deny list", "request", "floor"],
            Pays::RequestByHand => &["claim", "deny list", "request", "floor"],
            Pays::PeriodUnderAllowance => &["claim", "Allowance", "deny list", "request", "period"],
            Pays::PeriodByPolicy | Pays::PeriodByHand => {
                &["claim", "deny list", "request", "period"]
            }
        };
        expected.push((pays, 1, first_then_any(named(records))));
    }
    assert_eq!(seen, expected, "{seen:#?}");
}

#[tokio::test]
async fn test_wait_end_reads_each_record_once() {
    // Under an Allowance the ledger's own check then reads the claim and the payer's record
    // of its open entry, this attempt's, as evidence (Paykit spec 8.3).
    let (mut seen, mut expected) = (Vec::new(), Vec::new());
    for pays in EVERY {
        if pays == Pays::PeriodByPolicy {
            continue;
        }
        let (mut s, request, attempt) = waiting(pays).await;
        s.w.rail.next(Behaviour::Hang);
        let (from, scans) = (s.w.router.log().len(), s.store.journal_scans());
        funded(&mut s, attempt).await.unwrap();
        assert_eq!(s.w.rail.pay_calls(&attempt), 1, "{pays:?}");
        let scans = s.store.journal_scans() - scans;
        seen.push((pays, scans, reads(&s, &request, from)));
        let records: &[&str] = match pays {
            Pays::RequestUnderAllowance => &[
                "claim",
                "request",
                "Allowance",
                "ledger",
                "claim",
                "request",
                "deny list",
                "floor",
            ],
            Pays::RequestByHand => &["claim", "request"],
            Pays::PeriodUnderAllowance => &[
                "claim",
                "request",
                "period",
                "Allowance",
                "ledger",
                "claim",
                "period",
                "deny list",
            ],
            Pays::PeriodByPolicy | Pays::PeriodByHand => &["claim", "request", "period"],
        };
        expected.push((pays, 1, named(records)));
    }
    assert_eq!(seen, expected, "{seen:#?}");
}

#[tokio::test]
async fn test_repeat_withheld_by_a_period_record_divergent_at_its_read() {
    // The Dispatch holds the subscription's or January's record divergent, and the repeat's
    // read is the first view that shows it.
    for pays in [
        Pays::PeriodByPolicy,
        Pays::PeriodUnderAllowance,
        Pays::PeriodByHand,
    ] {
        for of_period in [false, true] {
            let case = format!("{pays:?} period {of_period}");
            let (mut s, request, attempt) = in_flight(pays).await;
            let record = if of_period {
                period_key(&s.wallet, &request, january())
            } else {
                let target = payer_record(&request);
                s.wallet.app().record_key(&target).unwrap()
            };
            let dispatch = s.w.alice.dispatch();
            dispatch
                .make_divergent(OTHER_UPLOADER, record, [1; 32])
                .unwrap();
            assert_not_repeated(&mut s, attempt, true, &case).await;
            let shown = s.wallet.divergent_records().await.unwrap();
            let shown = shown.iter().find(|shown| shown.record == record);
            assert!(shown.is_some_and(|shown| shown.paused), "{case}");
        }
    }
}

/// What holds a repeat.
#[derive(Clone, Copy, Debug)]
enum Holds {
    /// Alice's phone records bob's cancellation, which the wallet hasn't received.
    Cancelled,
    /// Her phone blocks him.
    Blocked,
    CancelledAndBlocked,
    /// Her phone leaves a record that doesn't read.
    Unreadable,
    /// Her phone leaves a record with no request.
    NoRequest,
    DenyListUnread,
    RequestUnread,
}

#[tokio::test]
async fn test_repeat_withheld_by_its_record_may_be_paid_and_held_otherwise_is_pending() {
    for (holds, withheld) in [
        (Holds::Cancelled, true),
        (Holds::Blocked, false),
        (Holds::CancelledAndBlocked, true),
        (Holds::Unreadable, true),
        (Holds::NoRequest, true),
        (Holds::DenyListUnread, false),
        (Holds::RequestUnread, false),
    ] {
        let case = format!("{holds:?}");
        let (mut s, request, attempt) = in_flight(Pays::RequestByHand).await;
        let mut phone = phone_of(&s.w).await;
        if matches!(holds, Holds::Cancelled | Holds::CancelledAndBlocked) {
            let sale = s.shop.payee_activity().await.unwrap()[0].record;
            s.cancel(&sale).await;
            Box::pin(phone.receive(None)).await.unwrap();
        }
        if matches!(holds, Holds::Blocked | Holds::CancelledAndBlocked) {
            phone.block(&s.w.bob_id()).await.unwrap();
        }
        match holds {
            Holds::Unreadable => phone_writes(&mut phone, &request, Some(INVALID)).await,
            Holds::NoRequest => {
                let mut value = record_value(&mut phone, &request).await.unwrap();
                value["request"] = serde_json::Value::Null;
                let value = serde_json::to_vec(&value).unwrap();
                phone_writes(&mut phone, &request, Some(&value)).await;
            }
            Holds::DenyListUnread => unavailable(&s.w, "/allow"),
            Holds::RequestUnread => {
                let key = s.wallet.app().record_key(&payer_record(&request)).unwrap();
                let key = pubky_dispatch_core::enc::b64(&key);
                unavailable(&s.w, &format!("/records/{key}"));
            }
            _ => {}
        }
        assert_not_repeated(&mut s, attempt, withheld, &case).await;
    }
}

#[tokio::test]
async fn test_repeat_held_while_a_period_record_cannot_be_read_is_pending() {
    // The read's failure shows nothing of the record, so it doesn't make the attempt "may be
    // paid".
    for pays in [
        Pays::PeriodByPolicy,
        Pays::PeriodUnderAllowance,
        Pays::PeriodByHand,
    ] {
        for of_period in [false, true] {
            let case = format!("{pays:?} period {of_period}");
            let (mut s, request, attempt) = in_flight(pays).await;
            let app = s.wallet.app();
            let key = if of_period {
                period_key(&s.wallet, &request, january())
            } else {
                app.record_key(&payer_record(&request)).unwrap()
            };
            let key = pubky_dispatch_core::enc::b64(&key);
            unavailable(&s.w, &format!("/records/{key}"));
            assert_not_repeated(&mut s, attempt, false, &case).await;
        }
    }
}

/// The next request of alice's apps to a path that holds `path` is answered `unavailable`.
fn unavailable(w: &World, path: &str) {
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: path.into(),
            code: pubky_dispatch_core::http::ErrorCode::Unavailable,
            current: serde_json::Value::Null,
        });
}

/// Alice's phone writes the record of `request` a minute after her signer found it lost, and
/// her signer then publishes its removal, no longer trusted from before that write. The
/// wallet holds the `identity.json` from before.
async fn removed_phone_writes(s: &Setup, phone: &mut Paykit, request: &RequestRef) {
    let lost = s.w.clock.now_ms();
    s.w.clock.advance_ms(MINUTE_MS / 2);
    let value = record_value(phone, request).await.unwrap();
    let value = serde_json::to_vec(&value).unwrap();
    phone_writes(phone, request, Some(&value)).await;
    let app_id = phone.app_id();
    s.w.alice
        .next_doc(|body| {
            body.apps.retain(|listed| listed.app_id != app_id);
            body.removed.push(RemovedApp {
                app_id,
                distrust_from: lost,
            });
            body.data_epoch += 1;
        })
        .unwrap();
}

#[tokio::test]
async fn test_repeat_trusts_no_write_an_own_app_made_once_removed() {
    let (mut s, request, attempt) = in_flight(Pays::RequestByHand).await;
    let mut phone = phone_of(&s.w).await;
    removed_phone_writes(&s, &mut phone, &request).await;
    assert_not_repeated(&mut s, attempt, true, "removed").await;
}

#[tokio::test]
async fn test_wait_end_trusts_no_write_an_own_app_made_once_removed() {
    let mut s = Setup::new().await;
    let (request, _) = Pays::RequestByHand.request(&mut s).await;
    let mut phone = phone_of(&s.w).await;
    let attempt = stage(&mut s, Pays::RequestByHand, &request).await;
    Box::pin(phone.receive(None)).await.unwrap();
    removed_phone_writes(&s, &mut phone, &request).await;
    let held = funded(&mut s, attempt).await.unwrap_err();
    assert!(
        matches!(
            held.refusal(),
            Some(Refusal::NotNow(NotNowReason::ReadAgain(_)))
        ),
        "{held:?}"
    );
    assert_waiting(&s, attempt, "removed").await;
}

#[tokio::test]
async fn test_wait_end_without_the_own_identity_goes_on_waiting() {
    // Alice's Homeserver doesn't answer when the host funds the attempt: nothing says which
    // own apps' writes count, so it goes on waiting, also when her phone has recorded bob's
    // cancellation meanwhile. The next call pays it once, or ends it.
    for cancelled in [false, true] {
        let mut s = Setup::new().await;
        let (request, sale) = Pays::RequestByHand.request(&mut s).await;
        let mut phone = phone_of(&s.w).await;
        let attempt = stage(&mut s, Pays::RequestByHand, &request).await;
        if cancelled {
            s.cancel(&sale).await;
            Box::pin(phone.receive(None)).await.unwrap();
        }
        s.w.clock.advance_ms(2 * MINUTE_MS);
        s.w.homeserver.set_down(true);
        let from = s.w.router.log().len();
        let held = funded(&mut s, attempt).await.unwrap_err();
        assert!(
            matches!(held.refusal(), Some(Refusal::IdentityUnavailable(_))),
            "{held:?}"
        );
        assert_eq!(reads(&s, &request, from), ["claim"]);
        assert_waiting(&s, attempt, "unread").await;

        s.w.homeserver.set_down(false);
        let ended = funded(&mut s, attempt).await;
        if cancelled {
            let ended = ended.unwrap_err();
            assert!(
                matches!(ended.refusal(), Some(Refusal::AttemptFailed(why))
                    if **why == Refusal::Cancelled),
                "{ended:?}"
            );
        } else {
            let paid = ended.unwrap();
            assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
        }
        assert_eq!(s.w.rail.pay_calls(&attempt), u64::from(!cancelled));
    }
}

#[tokio::test]
async fn test_wait_keeps_a_divergence_a_read_clears() {
    // The wallet's view of the request's record is divergent when the host funds the attempt,
    // or when a resume looks at it first, and the read there shows it clear again: the payment
    // is held until the user confirms the record (Paykit spec 6).
    for resumed_first in [false, true] {
        let (mut s, request, attempt) = waiting(Pays::RequestByHand).await;
        let record = s.wallet.app().record_key(&payer_record(&request)).unwrap();
        let store = Arc::clone(&s.store) as Arc<dyn StateStore>;
        set_divergent(&store, &s.wallet, &record, true);
        if resumed_first {
            let resumed = resumed(&mut s).await;
            assert!(
                matches!(resumed.as_slice(), [PayOutcome::Pending { .. }]),
                "{resumed:?}"
            );
        }
        let held = funded(&mut s, attempt).await.unwrap();
        assert!(matches!(held, PayOutcome::Pending { .. }), "{held:?}");
        assert_waiting(&s, attempt, "divergent").await;
        crate::divergent::confirm(&mut s.wallet, &record)
            .await
            .unwrap();
        let paid = funded(&mut s, attempt).await.unwrap();
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
        assert_eq!(s.w.rail.pay_calls(&attempt), 1, "{resumed_first}");
    }
}

/// Run `step` to its end from within a request of another app.
fn now(step: impl std::future::Future<Output = ()> + Send + 'static) {
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().build();
        runtime.unwrap().block_on(step);
    })
    .join()
    .unwrap();
}

#[tokio::test]
async fn test_wait_end_pays_nothing_once_an_earlier_attempt_shows_paid() {
    paykit_sdk::with_early_ledger_compaction(Box::pin(earlier_attempt_paid_between_the_reads()))
        .await;
}

/// The wallet's first attempt of a request failed, and its ledger holds that failure in its
/// totals. A second one waits for its funding. At its handoff the claim's check reads no
/// payment, and right after it alice's phone settles the first attempt on bob's word: the
/// ledger's own read of the claim shows it `done`, so nothing is paid (Paykit spec 7.1, No new
/// attempt once paid).
async fn earlier_attempt_paid_between_the_reads() {
    let mut s = Setup::new().await;
    let (request, _) = Pays::RequestUnderAllowance.request(&mut s).await;
    s.w.rail.next(Behaviour::Fail);
    let failed = Pays::RequestUnderAllowance.pay(&mut s, &request).await;
    let failed = match failed.unwrap() {
        PayOutcome::Failed { attempt_id, .. } => attempt_id,
        outcome => panic!("{outcome:?}"),
    };
    s.w.clock.advance_ms(MINUTE_MS + 1);
    Box::pin(assert_pays_under(
        &s.w,
        &mut s.shop,
        &mut s.wallet,
        &s.allowance,
        "1",
    ))
    .await;
    let (ledger, _) = only_ledger(&s.wallet).await;
    assert_eq!(ledger.failed.len(), 1, "{ledger:?}");
    let obligation = ledger.failed[0].obligation;
    assert_eq!(ledger.failed[0].attempt_id, failed);

    s.w.clock.advance_ms(MINUTE_MS + 1);
    let waiting = stage(&mut s, Pays::RequestUnderAllowance, &request).await;
    let mut phone = phone_of(&s.w).await;
    let hook = Arc::new(ReadHook::new(Arc::clone(&s.w.router)));
    let app_id = s.wallet.app_id();
    drop(s.wallet);
    let store = Arc::clone(&s.store) as Arc<dyn StateStore>;
    let mut env = s.w.env(&s.w.alice, store);
    env.transport = hook.clone();
    s.wallet = Box::pin(Paykit::load(
        env,
        day_window(),
        app_id,
        Arc::clone(&s.w.rail) as Arc<dyn paykit_sdk::Rail>,
        s.w.timer(),
    ))
    .await
    .unwrap();
    // An automatic payment waits for a read of this load (Paykit spec 8.1).
    s.receive().await;
    hook.after_read("/claims/", move || {
        now(async move { settles(&mut phone, obligation, failed).await });
    });
    let refused = funded(&mut s, waiting).await;
    assert!(hook.fired());
    assert_eq!(s.w.rail.pay_calls(&waiting), 0, "{refused:?}");
    let error = refused.unwrap_err();
    assert!(
        matches!(error.refusal(), Some(Refusal::AttemptFailed(why))
            if matches!(why.as_ref(), Refusal::AlreadyPaid)),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_wait_end_acceptance_goes_to_a_payee_blocked_after_the_deny_list_read() {
    // Alice's phone blocks bob right after the wallet read the deny list: too late for this
    // payment, and its acceptance still goes to him (Paykit spec 7.2 step 2, 14).
    let w = World::new();
    let hook = Arc::new(ReadHook::new(Arc::clone(&w.router)));
    let mut wallet = w
        .join_through(
            &w.alice,
            "wallet",
            AppScopes::new().pay().build().unwrap(),
            day_window(),
            crate::common::store(),
            hook.clone(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let mut phone = phone_of(&w).await;
    let options = PayOptions::default().with_orphan_after_s(2 * 86_400);
    let staged = wallet
        .pay_request_staged(&request, options, |_staged| async {
            CommitOutcome::Pending
        })
        .await
        .outcome
        .unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    let bob = w.bob_id();
    hook.after_read("/allow", move || {
        now(async move { phone.block(&bob).await.unwrap() });
    });
    let paid = wallet
        .fund_staged_attempt(staged.attempt_id())
        .await
        .unwrap();
    assert!(hook.fired());
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.pay_calls(&staged.attempt_id()), 1);
    wallet.flush().await.unwrap();
    let value = record_value(&mut wallet, &request).await.unwrap();
    assert!(!value["response"].is_null(), "{value}");
    let summary = shop.receive(None).await.unwrap();
    assert!(
        summary.report.events.iter().any(|event| matches!(
            event,
            pubky_dispatch_client::app::AppEvent::MessageReceived { kind, .. }
                if kind == "paykit.payment_request_acceptance"
        )),
        "{summary:?}"
    );
}
