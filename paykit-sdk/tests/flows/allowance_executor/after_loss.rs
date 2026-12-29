//! After a provider loss (Paykit spec 8.3, "After provider loss"): an Allowance this app
//! executes, granted in a generation the loss ended, pays nothing automatically until its
//! user confirms the usage this app's own state shows. That one confirmation writes its grant
//! and its ledger again, together, and automatic payment goes on for requests that come after
//! the loss, within the limits.

use std::sync::Arc;

use paykit_lib::allowances::{EntryOutcome, Ledger};
use paykit_lib::derive::natural_key;
use paykit_lib::periods::{AnchoredRule, PeriodRef, Recurrence, Unit};
use paykit_lib::records::AllowanceRecord;
use paykit_sdk::{
    AllowanceResume, AllowanceResumeOffer, AllowanceStatus, AppScopes, HeldForUserReason,
    PayOptions, PayOutcome, Paykit, PaykitError, Refusal, RequestRef, RequestStatus, ResumeOutcome,
    ResumeUnavailable, WaitingCall, WaitingCalls,
};
use pubky_dispatch_client::app::{AppError, UserConfirmed, PROTOCOL_PREFIX};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::{
    client_namespace, Fault as StoreFault, FaultStore, KeyValue, StateStore, WriteBatch,
};
use pubky_dispatch_client::testing::{Fault, DISPATCH_ORIGIN};
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport, TransportError};
use pubky_dispatch_core::claims::Outcome;
use pubky_dispatch_core::enc::b64;
use pubky_dispatch_core::http::ErrorCode;
use pubky_dispatch_core::ops::{Condition, SignedOp};
use pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
use serde_json::json;

use super::resume::{lifetime, not_offered, offered, open_attempt, paid_and_open, restored_from};
use super::shown::{allowance_target, held_value, ledger_target, writes_under};
use super::{assert_pays_under, first_grant_in, limited_terms, pays_under, terms};
use crate::common::{draft, request_from, store, ReadHook, World, HOUR_MS};
use crate::period_payments::{request_record, write_payer_record, StageStore};

type Service = Arc<pubky_dispatch_client::testing::ScriptedDispatch>;

const NOT_RESUMED: Refusal =
    Refusal::HeldForUser(HeldForUserReason::AllowanceNotResumedAfterRestore);

fn refusal_of<T: std::fmt::Debug>(result: paykit_sdk::Result<T>) -> Refusal {
    result
        .expect_err("refused")
        .refusal()
        .cloned()
        .expect("a refusal")
}

/// The payment was refused for the Allowance's limit.
fn assert_over_the_limit(result: paykit_sdk::PayResult) {
    let refusal = refusal_of(result.outcome);
    assert!(
        matches!(
            refusal,
            Refusal::NotAutomatic(_)
                | Refusal::NotNow(paykit_sdk::NotNowReason::AllowanceLimit { .. })
        ),
        "{refusal:?}"
    );
}

/// An Allowance granted, then a provider loss the payer has followed and reconciled.
async fn granted_then_lost() -> (World, Paykit, Paykit, [u8; 32]) {
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    w.rail.set_history_payer(payer.identity());
    Box::pin(lost(&w, &mut payer, &mut shop)).await;
    (w, payer, shop, key)
}

/// A provider loss that `payer` has followed and reconciled, and the shop has learned of.
async fn lost(w: &World, payer: &mut Paykit, shop: &mut Paykit) -> Service {
    let service = crate::provider_loss::declare_loss(w);
    Box::pin(followed(w, payer, shop)).await;
    service
}

async fn followed(w: &World, payer: &mut Paykit, shop: &mut Paykit) {
    let until = Box::pin(crate::provider_loss::follow_loss(payer)).await;
    payer.app_mut().invite(&shop.identity()).await.unwrap();
    w.clock
        .set_ms(until.max(w.clock.now_ms()) + pubky_dispatch_client::app::DOC_CACHE_MS);
    Box::pin(shop.receive(None)).await.unwrap();
}

/// Move the clock past the loss's window and the floor rewritten to its bound, so a request
/// dated now is one from after the loss (Paykit spec 7.3; Paykit wire 5.6, Rewriting the
/// floor).
pub(super) async fn past_the_loss(w: &World, payer: &Paykit) {
    let bound = crate::provider_loss::kept_loss(payer)
        .await
        .uncertain_until_ms()
        + CLOCK_TOLERANCE_MS;
    w.clock
        .advance_ms((bound + 2 * CLOCK_TOLERANCE_MS).saturating_sub(w.clock.now_ms()));
}

/// The Allowance record at `key` as `payer` holds it.
async fn record(payer: &Paykit, key: &[u8; 32]) -> AllowanceRecord {
    let held = payer.app().shared_record(key).await.unwrap().unwrap();
    AllowanceRecord::read(held.content.value().unwrap(), &payer.identity()).unwrap()
}

/// The generation the user last confirmed the Allowance at `key` in, and its grant count.
pub(super) async fn confirmed(payer: &Paykit, key: &[u8; 32]) -> (u64, usize) {
    let held = record(payer, key).await;
    let generation = held
        .current_grant(&payer.identity())
        .map(|(grant, _)| grant.confirmed_generation)
        .unwrap();
    (generation, held.grants.len())
}

/// The user's confirmation of `offer`.
async fn confirm(
    payer: &mut Paykit,
    offer: &AllowanceResumeOffer,
) -> paykit_sdk::Result<ResumeOutcome> {
    Box::pin(payer.confirm_allowance_resume(offer, UserConfirmed::new())).await
}

/// The one approval after a loss: the figures shown, confirmed.
pub(super) async fn resumed(payer: &mut Paykit, key: &[u8; 32]) -> AllowanceResumeOffer {
    assert!(payer.allowance(key).await.unwrap().resume_needed);
    let offer = Box::pin(offered(payer, key)).await;
    assert_eq!(
        confirm(payer, &offer).await.unwrap(),
        ResumeOutcome::Resumed
    );
    let view = payer.allowance(key).await.unwrap();
    assert!(
        view.consented && !view.confirmation_needed && !view.resume_needed,
        "{view:?}"
    );
    offer
}

/// A request of `amount` from the shop, received.
async fn requested(w: &World, payer: &mut Paykit, shop: &mut Paykit, amount: &str) -> RequestRef {
    let request = Box::pin(request_from(
        shop,
        payer.identity(),
        draft(amount, w.clock.now_ms()),
    ))
    .await;
    Box::pin(payer.receive(None)).await.unwrap();
    request
}

/// An hourly subscription from the shop, received.
pub(super) async fn subscription(
    w: &World,
    shop: &mut Paykit,
    payer: &mut Paykit,
) -> (RequestRef, Recurrence) {
    let start = w.clock.now_ms() / 1_000 * 1_000;
    let schedule = Recurrence::new(
        AnchoredRule::new(start, 1, Unit::Hour).unwrap(),
        start,
        None,
    )
    .unwrap();
    let request = Box::pin(request_from(
        shop,
        payer.identity(),
        draft("1", start).with_recurrence(schedule),
    ))
    .await;
    Box::pin(payer.receive(None)).await.unwrap();
    (request, schedule)
}

/// A `missed` item of the service, taken.
async fn missed(w: &World, service: &Service, payer: &mut Paykit) {
    let now = w.clock.now_ms();
    service.push_missed(1, now - 1_000, now);
    for _ in 0..3 {
        Box::pin(crate::common::finish_listing(payer)).await;
    }
}

#[tokio::test]
async fn test_allowance_after_loss_goes_on_within_its_limits_on_one_approval() {
    // The whole way: used, an attempt open and a request unpaid, the service loses its data.
    // Until the approval nothing is paid automatically and every call names the resume; the
    // figures count what was paid and the open attempt; after the one approval a new request
    // is paid automatically, one over what the earlier spending leaves isn't, and neither the
    // open attempt nor the older request goes out (Paykit spec 7.3, 8.3).
    let limit = limited_terms(Some("15"), json!([]));
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), limit)).await;
    let (open, open_request) = Box::pin(paid_and_open(&w, &mut payer, &mut shop, &key)).await;
    let older = Box::pin(requested(&w, &mut payer, &mut shop, "1")).await;
    let (before, grants) = Box::pin(confirmed(&payer, &key)).await;
    Box::pin(lost(&w, &mut payer, &mut shop)).await;
    assert!(before <= payer.app().own_identity().body().recovery_from.unwrap());
    Box::pin(past_the_loss(&w, &payer)).await;

    let view = payer.allowance(&key).await.unwrap();
    assert!(
        view.resume_needed && !view.confirmation_needed && view.consented,
        "{view:?}"
    );
    assert_eq!(
        refusal_of(Box::pin(payer.resume_allowance_executor(&key)).await),
        NOT_RESUMED
    );
    assert_eq!(
        refusal_of(
            Box::pin(payer.confirm_allowance_executor(&view.hold, UserConfirmed::new())).await
        ),
        NOT_RESUMED
    );
    let newer = Box::pin(requested(&w, &mut payer, &mut shop, "3")).await;
    let refused = Box::pin(payer.pay_under_allowance(&newer, &key)).await;
    assert_eq!(refusal_of(refused.outcome), NOT_RESUMED);
    let (periods, _) = Box::pin(subscription(&w, &mut shop, &mut payer)).await;
    assert_eq!(
        refusal_of(Box::pin(payer.accept_subscription_under_allowance(&periods, &key)).await),
        NOT_RESUMED
    );
    let paid_before = w.rail.all_executions();

    let offer = Box::pin(resumed(&mut payer, &key)).await;
    assert_eq!(offer.usage.lifetime().as_str(), "12");
    assert!(!offer.confirms_allowance);
    let generation = payer.app().own_identity().generation();
    assert_eq!(
        Box::pin(confirmed(&payer, &key)).await,
        (generation, grants + 1)
    );
    assert_eq!(lifetime(&mut payer, &key).await, "12");
    let totals = payer.allowance(&key).await.unwrap().totals.unwrap();
    assert_eq!(
        (totals.paid.value.as_str(), totals.reserved.value.as_str()),
        ("12", "0"),
        "what the view shows of the ledger written again"
    );

    // Over the 3 left, the new request isn't paid; within them it is.
    let over = Box::pin(pays_under(&w, &mut shop, &mut payer, &key, "4")).await;
    assert_over_the_limit(over);
    assert_eq!(w.rail.all_executions(), paid_before);
    let paid = Box::pin(payer.pay_under_allowance(&newer, &key)).await;
    assert!(
        matches!(paid.outcome, Ok(PayOutcome::Paid { .. })),
        "{paid:?}"
    );
    assert_eq!(lifetime(&mut payer, &key).await, "15");

    // The open attempt fails later: it stays spent, and neither it nor the older request goes
    // out on its own.
    let paid_after = w.rail.all_executions();
    w.rail.settle(&open, false);
    Box::pin(payer.resume_payments()).await.unwrap();
    Box::pin(payer.receive(None)).await.unwrap();
    for request in [&open_request, &older] {
        let result = Box::pin(payer.pay_under_allowance(request, &key)).await;
        assert!(result.outcome.is_err(), "{result:?}");
    }
    assert_eq!(w.rail.all_executions(), paid_after);
    assert_eq!(lifetime(&mut payer, &key).await, "15");
    // The user can always end it.
    Box::pin(payer.end_allowance(&key)).await.unwrap();
    assert_eq!(
        payer.allowance(&key).await.unwrap().status,
        AllowanceStatus::Ended
    );
}

#[tokio::test]
async fn test_allowance_after_loss_request_from_before_it_stays_by_hand() {
    // A request received before the loss isn't paid automatically after the approval, though
    // the Allowance has room (Paykit spec 7.3).
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    w.rail.set_history_payer(payer.identity());
    let older = Box::pin(requested(&w, &mut payer, &mut shop, "1")).await;
    Box::pin(lost(&w, &mut payer, &mut shop)).await;
    Box::pin(past_the_loss(&w, &payer)).await;
    Box::pin(resumed(&mut payer, &key)).await;
    let result = Box::pin(payer.pay_under_allowance(&older, &key)).await;
    assert!(
        crate::provider_loss::held_after_loss(&result.outcome),
        "{result:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "1")).await;
}

#[tokio::test]
async fn test_allowance_after_loss_older_subscription_stays_by_hand() {
    // The Allowance is approved and a subscription accepted under it before the loss isn't:
    // its periods aren't paid automatically, while a new request is (Paykit spec 7.3).
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    w.rail.set_history_payer(payer.identity());
    let (request, schedule) = Box::pin(subscription(&w, &mut shop, &mut payer)).await;
    Box::pin(payer.accept_subscription_under_allowance(&request, &key))
        .await
        .unwrap();
    Box::pin(shop.receive(None)).await.unwrap();
    Box::pin(lost(&w, &mut payer, &mut shop)).await;
    Box::pin(past_the_loss(&w, &payer)).await;
    Box::pin(resumed(&mut payer, &key)).await;
    let due: Vec<_> = schedule
        .periods(200)
        .unwrap()
        .into_iter()
        .filter(|period| {
            (w.clock.now_ms().saturating_sub(HOUR_MS)..=w.clock.now_ms())
                .contains(&period.starts_at)
        })
        .collect();
    assert!(!due.is_empty());
    for period in due {
        let result =
            Box::pin(payer.pay_period_under_allowance(&request, &PeriodRef::from(period))).await;
        assert!(
            crate::provider_loss::held_after_loss(&result.outcome),
            "{result:?}"
        );
    }
    assert!(w.rail.all_executions().is_empty());
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "1")).await;
}

#[tokio::test]
async fn test_allowance_after_loss_old_subscription_sent_again_stays_by_hand() {
    // The payer may have rejected or cancelled it on another device, and the record of that have
    // moved before the loss: nothing at the new service says so (Paykit spec 6.1, "Histories").
    // The Allowance is approved again, and pays a new request, but neither accepts the
    // subscription nor pays a period of it.
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    w.rail.set_history_payer(payer.identity());
    let start = w.clock.now_ms() / 1_000 * 1_000;
    let rule = AnchoredRule::new(start, 1, Unit::Hour).unwrap();
    let schedule = Recurrence::new(rule, start, None).unwrap();
    let sent = crate::paid_after_failure::undated().with_recurrence(schedule);
    let (plaintext, request) = crate::not_here::signed(&w, sent);
    w.clock.advance_ms(paykit_lib::history::MOVED_AFTER_MS);
    let service = Box::pin(lost(&w, &mut payer, &mut shop)).await;
    Box::pin(past_the_loss(&w, &payer)).await;
    Box::pin(resumed(&mut payer, &key)).await;
    crate::not_here::comes(&w, &service, &mut payer, &plaintext).await;
    assert!(crate::common::as_listed(&payer, &request).await.manual_only);
    let accepted = Box::pin(payer.accept_subscription_under_allowance(&request, &key)).await;
    assert_eq!(refusal_of(accepted), Refusal::ManualOnly);
    // Nor once its user accepted it, also where its record names the Allowance.
    Box::pin(payer.accept_subscription(&request)).await.unwrap();
    let mut record = request_record(&w, &payer, &request).await;
    assert!(record.manual_only && record.allowance_id.is_none());
    record.allowance_id = Some(payer.allowance(&key).await.unwrap().allowance_id);
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    write_payer_record(&mut payer, &natural, &record).await;
    let now = w.clock.now_ms();
    let periods = schedule.periods(1_000).unwrap().into_iter();
    let mut current = periods.filter(|period| (period.starts_at..period.ends_at).contains(&now));
    let period = PeriodRef::from(current.next().unwrap());
    let paid = Box::pin(payer.pay_period_under_allowance(&request, &period)).await;
    assert_eq!(refusal_of(paid.outcome), Refusal::ManualOnly);
    assert!(w.rail.all_executions().is_empty());
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "1")).await;
}

#[tokio::test]
async fn test_allowance_after_loss_older_subscription_goes_on_once_confirmed() {
    // The user approves the Allowance, and confirms a subscription accepted under it before
    // the loss by paying one of its periods by hand. Its later periods are then paid under the
    // Allowance again, within what the spending before the loss leaves (Paykit spec 7.3, Going
    // on with a subscription; 8.3, After provider loss).
    let limit = limited_terms(Some("7"), json!([]));
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), limit)).await;
    w.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "5")).await;
    let (request, schedule) = Box::pin(subscription(&w, &mut shop, &mut payer)).await;
    Box::pin(payer.accept_subscription_under_allowance(&request, &key))
        .await
        .unwrap();
    Box::pin(shop.receive(None)).await.unwrap();
    Box::pin(lost(&w, &mut payer, &mut shop)).await;
    Box::pin(past_the_loss(&w, &payer)).await;
    let offer = Box::pin(resumed(&mut payer, &key)).await;
    assert_eq!(offer.usage.lifetime().as_str(), "5");

    let now = w.clock.now_ms();
    let periods: Vec<_> = schedule
        .periods(200)
        .unwrap()
        .into_iter()
        .map(PeriodRef::from)
        .skip_while(|period| period.ends_at <= now)
        .take(4)
        .collect();
    let [current, later @ ..] = periods.as_slice() else {
        panic!("no period is current");
    };
    let refused = Box::pin(payer.pay_period(&request, current, PayOptions::default())).await;
    let Refusal::MayBePaid {
        doubt: Some(doubt), ..
    } = refusal_of(refused.outcome)
    else {
        panic!("the period's doubt isn't shown");
    };
    let over = PayOptions::default().with_may_be_paid_confirmed(*doubt);
    let by_hand = Box::pin(payer.pay_period(&request, current, over)).await;
    assert!(
        matches!(by_hand.outcome, Ok(PayOutcome::Paid { .. })),
        "{by_hand:?}"
    );
    assert_eq!(lifetime(&mut payer, &key).await, "5");
    for (period, total) in later.iter().zip(["6", "7", "over"]) {
        w.clock.set_ms(period.starts_at + 60_000);
        Box::pin(payer.receive(None)).await.unwrap();
        let paid = Box::pin(payer.pay_period_under_allowance(&request, period)).await;
        if total == "over" {
            assert_over_the_limit(paid);
            break;
        }
        assert!(
            matches!(paid.outcome, Ok(PayOutcome::Paid { .. })),
            "{paid:?}"
        );
        assert_eq!(lifetime(&mut payer, &key).await, total);
    }
    assert_eq!(lifetime(&mut payer, &key).await, "7");
}

#[tokio::test]
async fn test_allowance_after_loss_counts_a_prepared_write_whose_result_is_unknown() {
    // The reservation of an attempt was sent and its answer lost with the service: the
    // attempt counts, though this app never accepted the ledger that lists it (Paykit spec
    // 8.3, After provider loss, Figures).
    let limit = limited_terms(Some("10"), json!([]));
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), limit)).await;
    w.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "2")).await;
    let request = Box::pin(requested(&w, &mut payer, &mut shop, "5")).await;
    w.alice.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    let result = Box::pin(payer.pay_under_allowance(&request, &key)).await;
    assert!(result.outcome.is_err(), "{result:?}");
    let executions = w.rail.all_executions();
    Box::pin(lost(&w, &mut payer, &mut shop)).await;
    Box::pin(past_the_loss(&w, &payer)).await;
    let offer = Box::pin(resumed(&mut payer, &key)).await;
    assert_eq!(offer.usage.lifetime().as_str(), "7");
    let over = Box::pin(pays_under(&w, &mut shop, &mut payer, &key, "4")).await;
    assert_over_the_limit(over);
    assert_eq!(w.rail.all_executions(), executions);
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "3")).await;
}

#[tokio::test]
async fn test_allowance_after_loss_open_attempt_stays_spent_when_its_claim_fails() {
    // The confirmation writes the attempt open at the loss `done`: spent for good, for this
    // app and for one that has the ledger alone, also once the claim shows it failed. It
    // doesn't make the request read as paid (Paykit spec 8.3, After provider loss; Paykit
    // wire 5.5, After a provider loss).
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    let scopes = AppScopes::new().allowance_execute().build().unwrap();
    let mut phone = Box::pin(w.join(&w.alice, "phone", scopes)).await;
    let (open, request) = Box::pin(paid_and_open(&w, &mut payer, &mut shop, &key)).await;
    let service = Box::pin(lost(&w, &mut payer, &mut shop)).await;
    Box::pin(past_the_loss(&w, &payer)).await;
    Box::pin(resumed(&mut payer, &key)).await;
    let target = ledger_target(&payer, &key).await;
    let written = held_value(&payer, &target).await;
    let ledger = Ledger::from_json(&written).unwrap();
    let entry = ledger.entries.iter().find(|entry| entry.attempt_id == open);
    let entry = entry.unwrap();
    assert_eq!(entry.outcome, Some(EntryOutcome::Done));

    let (claim, attempt) = (entry.obligation, open.to_bytes());
    let _ = service.open_attempt(claim, attempt, payer.app_id());
    service.fail_attempt(claim, attempt, payer.app_id());
    let read = payer.app_mut().read_claim(&claim).await.unwrap().unwrap();
    assert_eq!(
        read.view.attempt(&attempt).unwrap().outcome,
        Outcome::Failed
    );
    w.rail.settle(&open, false);
    Box::pin(payer.resume_payments()).await.unwrap();
    Box::pin(payer.receive(None)).await.unwrap();
    Box::pin(crate::provider_loss::follow_loss(&mut phone)).await;

    assert_eq!(lifetime(&mut payer, &key).await, "12");
    for app in [&payer, &phone] {
        assert_eq!(held_value(app, &target).await, written);
        let totals = app.allowance(&key).await.unwrap().totals.unwrap();
        assert_eq!(
            (totals.paid.value.as_str(), totals.reserved.value.as_str()),
            ("12", "0")
        );
        let status = app.request(&request).await.unwrap().status;
        assert_ne!(status, RequestStatus::Paid);
    }
}

#[tokio::test]
async fn test_allowance_after_loss_confirmation_sent_again_too_late_is_refused() {
    // The confirmation's batch never reached the service, and is sent again after its time,
    // which a period's boundary and the Allowance's expiry cut: it writes nothing. The figures
    // are shown again while the Allowance runs, and confirming those resumes (Paykit spec 8.3,
    // After provider loss).
    use paykit_lib::allowances::TermsTime;
    let hourly = json!([{ "amount_limit": "20", "payment_count_limit": null,
        "period": { "anchor": "2026-01-01T00:00:00.000Z", "every": 1, "kind": "anchored",
            "unit": "hour" } }]);
    let mut limited = limited_terms(None, hourly);
    let hour = pubky_dispatch_client::testing::START_MS / HOUR_MS * HOUR_MS;
    let end = hour + 72 * HOUR_MS + HOUR_MS / 2;
    limited.expires_at = Some(TermsTime::new(end));
    // When the confirmation is given, and how long after it the batch lands.
    let boundary = hour + 72 * HOUR_MS;
    for (given, later, runs) in [
        (boundary + 1, 60_001, true),
        (boundary - 30_000, 30_001, true),
        (end - 30_000, 30_001, false),
    ] {
        let (w, mut payer, mut shop, key) =
            Box::pin(first_grant_in(store(), limited.clone())).await;
        w.rail.set_history_payer(payer.identity());
        Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "7")).await;
        let service = Box::pin(lost(&w, &mut payer, &mut shop)).await;
        let before = Box::pin(confirmed(&payer, &key)).await;
        assert!(w.clock.now_ms() < given);
        w.clock.set_ms(given);
        let offer = Box::pin(offered(&mut payer, &key)).await;
        service.fail_next(Fault::Unanswered {
            path: "/ops".into(),
            after: 0,
        });
        confirm(&mut payer, &offer)
            .await
            .expect_err("the confirmation's batch isn't answered");
        w.clock.advance_ms(later);
        Box::pin(payer.receive(None)).await.unwrap();
        assert_eq!(Box::pin(confirmed(&payer, &key)).await, before);
        if !runs {
            assert_eq!(
                Box::pin(not_offered(&mut payer, &key)).await,
                ResumeUnavailable::Inactive
            );
            continue;
        }
        let again = Box::pin(resumed(&mut payer, &key)).await;
        assert_eq!(again.usage.lifetime().as_str(), "7");
        assert_eq!(Box::pin(confirmed(&payer, &key)).await.1, before.1 + 1);
        assert_eq!(lifetime(&mut payer, &key).await, "7");
    }
}

#[tokio::test]
async fn test_allowance_after_loss_lower_ledger_takes_nothing_away() {
    // The new service holds a ledger that lists less than the one this app accepted last: the
    // figures stay this app's own, and its ledger is written over the lower one (Paykit spec
    // 8.3, After provider loss, Figures).
    let limit = limited_terms(Some("10"), json!([]));
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), limit)).await;
    let scopes = AppScopes::new().allowance_execute().build().unwrap();
    let mut phone = Box::pin(w.join(&w.alice, "phone", scopes)).await;
    w.rail.set_history_payer(payer.identity());
    let allowance = allowance_target(&payer, &key).await;
    let target = ledger_target(&payer, &key).await;
    let lower = held_value(&payer, &target).await;
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "7")).await;
    Box::pin(lost(&w, &mut payer, &mut shop)).await;
    Box::pin(crate::provider_loss::follow_loss(&mut phone)).await;
    Box::pin(writes_under(&mut phone, &allowance, &target, &lower)).await;
    Box::pin(payer.receive(None)).await.unwrap();
    assert_eq!(held_value(&payer, &target).await, lower);
    Box::pin(past_the_loss(&w, &payer)).await;
    let offer = Box::pin(resumed(&mut payer, &key)).await;
    assert_eq!(offer.usage.lifetime().as_str(), "7");
    assert_eq!(lifetime(&mut payer, &key).await, "7");
    let over = Box::pin(pays_under(&w, &mut shop, &mut payer, &key, "4")).await;
    assert_over_the_limit(over);
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "3")).await;
}

#[tokio::test]
async fn test_allowance_after_loss_divergent_ledger_waits_for_its_user() {
    // An upload that conflicts with the ledger may list what the ledger lacks: nothing is
    // offered or written until the user has seen that record (Paykit spec 6, 8.3).
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    let service = Box::pin(lost(&w, &mut payer, &mut shop)).await;
    let before = Box::pin(confirmed(&payer, &key)).await;
    let target = ledger_target(&payer, &key).await;
    let ledger = payer.app().record_key(&target).unwrap();
    service.make_divergent([0x5a; 16], ledger, [1; 32]).unwrap();
    Box::pin(payer.receive(None)).await.unwrap();
    assert!(matches!(
        refusal_of(Box::pin(payer.allowance_resume(&key)).await),
        Refusal::HeldForUser(HeldForUserReason::AllowanceExecutionHeld(_))
    ));
    assert_eq!(Box::pin(confirmed(&payer, &key)).await, before);
    Box::pin(crate::divergent::confirm(&mut payer, &ledger))
        .await
        .unwrap();
    // Confirmed, it goes on over a view still divergent.
    let held = payer.app().shared_record(&ledger).await.unwrap().unwrap();
    assert!(held.divergent);
    Box::pin(resumed(&mut payer, &key)).await;
    Box::pin(past_the_loss(&w, &payer)).await;
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "1")).await;
}

#[tokio::test]
async fn test_allowance_seen_divergent_at_the_handoff_stays_paused_once_its_view_clears() {
    // The read before the handoff shows the Allowance's record divergent, or the app holds its
    // ledger's so once that read is answered. The payment is held, and a newer view doesn't end
    // the pause: its user confirms the record first (Paykit spec 6, Divergent records; 8.3).
    for of_ledger in [false, true] {
        let stages = Arc::new(StageStore::default());
        let disk: Arc<dyn StateStore> = stages.clone();
        let grant = first_grant_in(disk.clone(), terms());
        let (w, payer, mut shop, key) = Box::pin(grant).await;
        let record = if of_ledger {
            let target = ledger_target(&payer, &key).await;
            payer.app().record_key(&target).unwrap()
        } else {
            key
        };
        let app_id = payer.app_id();
        drop(payer);
        let reads = Arc::new(ReadHook::new(Arc::clone(&w.router)));
        let loaded = w.load_with_transport(&w.alice, disk.clone(), app_id, reads.clone());
        let mut payer = Box::pin(loaded).await;
        // Nothing is read between the attempt's batch and the reads before the handoff, the
        // Allowance's first: what is written by then is first seen there.
        let (dispatch, held_on, armed) = (w.alice.dispatch().clone(), disk.clone(), reads.clone());
        let allowance = format!("/records/{}", b64(&key));
        stages.on_stage("attempted", move || {
            if !of_ledger {
                dispatch
                    .make_divergent([0x5a; 16], record, [1; 32])
                    .unwrap();
            }
            armed.after_read(&allowance, move || {
                if of_ledger {
                    crate::divergent::set_divergent_for(&held_on, &app_id, &record, true);
                }
            });
        });
        let held = Box::pin(pays_under(&w, &mut shop, &mut payer, &key, "1")).await;
        assert!(reads.fired(), "ledger {of_ledger}");
        assert!(
            matches!(held.outcome, Ok(PayOutcome::Pending { .. })),
            "ledger {of_ledger}: {held:?}"
        );
        assert!(w.rail.all_pay_calls().is_empty(), "ledger {of_ledger}");
        crate::divergent::set_divergent(&disk, &payer, &record, false);
        assert!(
            crate::divergent::shown_paused(&payer, &record).await,
            "ledger {of_ledger}"
        );
    }
}

#[tokio::test]
async fn test_allowance_after_loss_divergence_first_shown_by_the_plan_stops_the_payment() {
    // An upload conflicts with the ledger, or with the Allowance's record, and leaves its
    // version as it is: the read that plans the payment is the first to show it. No attempt
    // is written, whose reservation would write over the ledger. Another view then shows it no
    // longer divergent, before a receive has taken the client's report of it, and over a
    // restart or not: the next payment pauses the record for the user before it reads anything
    // (Paykit spec 6, Divergent records; 8.3).
    for (of_ledger, restarted) in [(true, true), (true, false), (false, true), (false, false)] {
        let of = format!("ledger {of_ledger}, restarted {restarted}");
        let disk = store();
        let grant = Box::pin(first_grant_in(disk.clone(), terms())).await;
        let (w, mut payer, mut shop, key) = grant;
        let service = Box::pin(lost(&w, &mut payer, &mut shop)).await;
        Box::pin(resumed(&mut payer, &key)).await;
        Box::pin(past_the_loss(&w, &payer)).await;
        Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "1")).await;
        let record = if of_ledger {
            let target = ledger_target(&payer, &key).await;
            payer.app().record_key(&target).unwrap()
        } else {
            key
        };
        let request = Box::pin(requested(&w, &mut payer, &mut shop, "1")).await;
        let calls = w.rail.all_pay_calls().len();
        let attempts = payer.payments().await.unwrap().len();
        service.make_divergent([0x5a; 16], record, [1; 32]).unwrap();
        let paid = Box::pin(payer.pay_under_allowance(&request, &key)).await;
        let refusal = refusal_of(paid.outcome);
        assert!(
            matches!(
                refusal,
                Refusal::HeldForUser(HeldForUserReason::AllowanceExecutionHeld(_))
            ),
            "{of}: {refusal:?}"
        );

        crate::divergent::set_divergent(&disk, &payer, &record, false);
        if restarted {
            let app_id = payer.app_id();
            drop(payer);
            let loaded = w.load_on_clock(&w.alice, disk.clone(), app_id, Arc::clone(&w.clock));
            payer = Box::pin(loaded).await;
            // An automatic payment waits for a read of this load (Paykit spec 8.1).
            Box::pin(payer.receive(None)).await.unwrap();
            crate::divergent::set_divergent(&disk, &payer, &record, false);
        }
        let paid = Box::pin(payer.pay_under_allowance(&request, &key)).await;
        assert_eq!(
            refusal_of(paid.outcome),
            Refusal::HeldForUser(HeldForUserReason::HeldFromAutomatic),
            "{of}"
        );
        assert!(
            crate::divergent::shown_paused(&payer, &record).await,
            "{of}"
        );
        assert_eq!(w.rail.all_pay_calls().len(), calls, "{of}");
        let made = payer.payments().await.unwrap().len();
        assert_eq!(made, attempts, "{of}");
    }
}

/// A payment under an Allowance resumed after a loss, whose ledger is made divergent once the
/// journal is at `stage`; the wallet, the world and the ledger's key.
async fn paid_with_the_ledger_divergent_at(
    stage: &'static str,
) -> (World, Paykit, [u8; 32], paykit_sdk::PayResult) {
    let stages = Arc::new(StageStore::default());
    let disk: Arc<dyn StateStore> = stages.clone();
    let grant = Box::pin(first_grant_in(disk, terms())).await;
    let (w, mut payer, mut shop, key) = grant;
    let service = Box::pin(lost(&w, &mut payer, &mut shop)).await;
    Box::pin(resumed(&mut payer, &key)).await;
    Box::pin(past_the_loss(&w, &payer)).await;
    let target = ledger_target(&payer, &key).await;
    let ledger = payer.app().record_key(&target).unwrap();
    stages.on_stage(stage, move || {
        service.make_divergent([0x5a; 16], ledger, [1; 32]).unwrap();
    });
    let paid = Box::pin(pays_under(&w, &mut shop, &mut payer, &key, "1")).await;
    assert!(stages.fired(), "{stage}");
    (w, payer, ledger, paid)
}

#[tokio::test]
async fn test_allowance_after_loss_reservation_is_read_back_before_paying() {
    // An upload conflicts with the ledger just after the attempt's batch, and leaves its version
    // as it is: the batch's answer doesn't show it. The ledger is read back, so nothing is paid
    // (Paykit spec 6, Divergent records).
    let paid = Box::pin(paid_with_the_ledger_divergent_at("attempted")).await;
    let (w, _payer, _ledger, paid) = paid;
    assert!(
        !matches!(paid.outcome, Ok(PayOutcome::Paid { .. })),
        "{paid:?}"
    );
    assert!(w.rail.all_pay_calls().is_empty());
}

#[tokio::test]
async fn test_allowance_after_loss_outcome_is_written_on_a_ledger_read_again() {
    // An upload conflicts with the ledger while the payment method pays: no condition of the
    // outcome's batch finds it, and the write ends it at the service. So the ledger is read
    // before the outcome, and its user is still told of the conflict (Paykit spec 6, Divergent
    // records).
    let paid = Box::pin(paid_with_the_ledger_divergent_at("rail_paid")).await;
    let (_w, mut payer, ledger, paid) = paid;
    assert!(
        matches!(paid.outcome, Ok(PayOutcome::Paid { .. })),
        "{paid:?}"
    );
    Box::pin(payer.receive(None)).await.unwrap();
    assert!(crate::divergent::shown_paused(&payer, &ledger).await);
}

#[tokio::test]
async fn test_allowance_after_loss_divergent_ledger_waits_once_its_view_clears() {
    Box::pin(ledger_waits_once_its_view_clears(true)).await;
}

#[tokio::test]
async fn test_allowance_after_loss_ledger_seen_divergent_between_receives_waits() {
    Box::pin(ledger_waits_once_its_view_clears(false)).await;
}

/// The ledger is seen divergent, then a newer write of another own app, with more spent,
/// clears the view, each `received` or in a read between two receives. Its user hasn't
/// confirmed the record, so nothing is offered or written, also for figures shown before; once
/// confirmed, the resume is offered with the higher figures (Paykit spec 6; 8.3, After provider
/// loss, Records).
async fn ledger_waits_once_its_view_clears(received: bool) {
    let limit = limited_terms(Some("10"), json!([]));
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), limit)).await;
    let scopes = AppScopes::new().allowance_execute().build().unwrap();
    let mut phone = Box::pin(w.join(&w.alice, "phone", scopes)).await;
    w.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "2")).await;
    let service = Box::pin(lost(&w, &mut payer, &mut shop)).await;
    Box::pin(crate::provider_loss::follow_loss(&mut phone)).await;
    Box::pin(past_the_loss(&w, &payer)).await;
    let early = Box::pin(offered(&mut payer, &key)).await;
    assert_eq!(early.usage.lifetime().as_str(), "2");
    let allowance = allowance_target(&payer, &key).await;
    let target = ledger_target(&payer, &key).await;
    let ledger = payer.app().record_key(&target).unwrap();
    let mut more = Ledger::from_json(&held_value(&payer, &target).await).unwrap();
    more.spent = Some(paykit_lib::Decimal::new("5").unwrap());
    more.count = 1;
    let more = more.to_json().unwrap();
    service.make_divergent([0x5a; 16], ledger, [1; 32]).unwrap();
    for divergent in [true, false] {
        if !divergent {
            Box::pin(phone.receive(None)).await.unwrap();
            Box::pin(writes_under(&mut phone, &allowance, &target, &more)).await;
        }
        if received {
            Box::pin(payer.receive(None)).await.unwrap();
        } else {
            let read = payer.app_mut().read_record_fresh(&target);
            Box::pin(read).await.unwrap();
        }
        let held = payer.app().shared_record(&ledger).await.unwrap().unwrap();
        assert_eq!(held.divergent, divergent);
    }
    let paused = crate::divergent::shown_paused(&payer, &ledger).await;
    assert_eq!(paused, received);

    let before = Box::pin(confirmed(&payer, &key)).await;
    let resume = Box::pin(payer.allowance_resume(&key)).await;
    let confirmation = confirm(&mut payer, &early).await;
    for refusal in [refusal_of(resume), refusal_of(confirmation)] {
        assert!(
            matches!(
                refusal,
                Refusal::HeldForUser(HeldForUserReason::AllowanceExecutionHeld(_))
            ),
            "{refusal:?}"
        );
    }
    assert_eq!(Box::pin(confirmed(&payer, &key)).await, before);
    assert_eq!(held_value(&payer, &target).await, more);
    assert!(crate::divergent::shown_paused(&payer, &ledger).await);

    Box::pin(crate::divergent::confirm(&mut payer, &ledger))
        .await
        .unwrap();
    let offer = Box::pin(resumed(&mut payer, &key)).await;
    assert_eq!(offer.usage.lifetime().as_str(), "7");
    let over = Box::pin(pays_under(&w, &mut shop, &mut payer, &key, "4")).await;
    assert_over_the_limit(over);
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "3")).await;
}

#[tokio::test]
async fn test_allowance_after_loss_missing_ledger_is_never_written_new() {
    // The new service lost the ledger this app brought there: that is a rollback, never read
    // as nothing spent. Nothing is offered or paid, and no ledger is created (Paykit spec 8.3,
    // A grant implies a ledger, After provider loss).
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    let service = Box::pin(lost(&w, &mut payer, &mut shop)).await;
    Box::pin(past_the_loss(&w, &payer)).await;
    let request = Box::pin(requested(&w, &mut payer, &mut shop, "1")).await;
    let before = Box::pin(confirmed(&payer, &key)).await;
    let target = ledger_target(&payer, &key).await;
    let ledger = payer.app().record_key(&target).unwrap();
    service.drop_record(&ledger).unwrap();
    let resume = Box::pin(payer.allowance_resume(&key)).await;
    assert!(
        matches!(resume, Err(PaykitError::Client(AppError::Alarm(_)))),
        "{resume:?}"
    );
    let result = Box::pin(payer.pay_under_allowance(&request, &key)).await;
    assert!(result.outcome.is_err(), "{result:?}");
    assert!(w.rail.all_executions().is_empty());
    assert_eq!(Box::pin(confirmed(&payer, &key)).await, before);
    service
        .drop_record(&ledger)
        .expect_err("no ledger is created");
}

/// An Allowance granted at `payer`, with another app of the identity that executes too.
async fn granted_beside_another_app() -> (World, Paykit, Paykit, Paykit, [u8; 32]) {
    let (w, payer, shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    let scopes = AppScopes::new().allowance_execute().build().unwrap();
    let phone = Box::pin(w.join(&w.alice, "phone", scopes)).await;
    (w, payer, phone, shop, key)
}

/// `app` writes the Allowance record at `key` again, as `app` holds it.
async fn writes_again(app: &mut Paykit, key: &[u8; 32]) {
    let target = allowance_target(app, key).await;
    let value = held_value(app, &target).await;
    Box::pin(crate::periods::writes_value(app, &target, &value)).await;
}

#[tokio::test]
async fn test_allowance_after_loss_uploaded_allowance_never_held_waits() {
    // Another own app brought a version of the Allowance record this app never held to the new
    // service. Nothing proves its version, so nothing is offered or written, and the user can
    // end the Allowance (Paykit spec 8.3, After provider loss, Records).
    let (w, mut payer, mut phone, mut shop, key) = Box::pin(granted_beside_another_app()).await;
    Box::pin(writes_again(&mut phone, &key)).await;
    crate::provider_loss::declare_loss(&w);
    Box::pin(crate::provider_loss::follow_loss(&mut phone)).await;
    Box::pin(followed(&w, &mut payer, &mut shop)).await;
    let held = payer.app().shared_record(&key).await.unwrap().unwrap();
    assert!(!held.authenticated);
    let before = Box::pin(confirmed(&payer, &key)).await;
    assert!(matches!(
        refusal_of(Box::pin(payer.allowance_resume(&key)).await),
        Refusal::HeldForUser(HeldForUserReason::AllowanceExecutionHeld(_))
    ));
    assert_eq!(Box::pin(confirmed(&payer, &key)).await, before);
    Box::pin(payer.end_allowance(&key)).await.unwrap();
    assert_eq!(
        payer.allowance(&key).await.unwrap().status,
        AllowanceStatus::Ended
    );
}

#[tokio::test]
async fn test_allowance_after_loss_uploaded_ledger_never_held_only_adds() {
    // This app's ledger write applied and its answer was lost. Another own app brings that
    // write to the new service, where nothing proves its version to this app: it is taken
    // into the figures all the same (Paykit spec 8.3, After provider loss, Records).
    let (w, mut payer, mut phone, mut shop, key) = Box::pin(granted_beside_another_app()).await;
    w.rail.set_history_payer(payer.identity());
    let request = Box::pin(requested(&w, &mut payer, &mut shop, "5")).await;
    w.alice.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    let result = Box::pin(payer.pay_under_allowance(&request, &key)).await;
    assert!(result.outcome.is_err(), "{result:?}");
    Box::pin(phone.receive(None)).await.unwrap();
    crate::provider_loss::declare_loss(&w);
    Box::pin(crate::provider_loss::follow_loss(&mut phone)).await;
    Box::pin(followed(&w, &mut payer, &mut shop)).await;
    let target = ledger_target(&payer, &key).await;
    let ledger = payer.app().record_key(&target).unwrap();
    let held = payer.app().shared_record(&ledger).await.unwrap().unwrap();
    assert!(!held.authenticated);
    let shown = Ledger::from_json(held.content.value().unwrap()).unwrap();
    assert_eq!(shown.entries.len(), 1);
    let offer = Box::pin(resumed(&mut payer, &key)).await;
    assert_eq!(offer.usage.lifetime().as_str(), "5");
    Box::pin(past_the_loss(&w, &payer)).await;
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "1")).await;
    assert_eq!(lifetime(&mut payer, &key).await, "6");
}

#[tokio::test]
async fn test_allowance_after_loss_ledger_write_names_the_uploaded_allowances_version() {
    // Over an Allowance record a recovery upload brought, the confirmation's ledger write
    // names its version beside the exact write, so another own app finds the executor there
    // and shows the amounts (Paykit wire 5.4, 5.5, Executor batch).
    let (w, mut payer, mut phone, mut shop, key) = Box::pin(granted_beside_another_app()).await;
    Box::pin(lost(&w, &mut payer, &mut shop)).await;
    let allowance = allowance_target(&payer, &key).await;
    let shown = payer.app_mut().read_record_application(&allowance).await;
    let shown = shown.unwrap().unwrap();
    let (version, revision) = (shown.installed_version, shown.application);
    assert_ne!(
        (version.generation, version.version),
        (revision.generation, revision.seq)
    );
    Box::pin(resumed(&mut payer, &key)).await;
    let target = ledger_target(&payer, &key).await;
    let written = payer.app_mut().read_record_application(&target).await;
    let op = SignedOp::peek(&written.unwrap().unwrap().evidence.op).unwrap();
    for named in [
        Condition::RecordVersion { key, version },
        Condition::RecordCurrent {
            key,
            revision,
            deleted: false,
        },
    ] {
        assert!(op.body().conditions.contains(&named), "{named:?}");
    }
    Box::pin(crate::provider_loss::follow_loss(&mut phone)).await;
    assert!(phone.allowance(&key).await.unwrap().totals.is_some());
}

#[tokio::test]
async fn test_allowance_after_loss_lost_answer_writes_one_grant_and_one_ledger() {
    // The confirmation's batch applied and its answer was lost, or was never answered: the
    // same confirmation given again lands what was sent and is taken, with no second grant.
    for fault in [
        Fault::LoseAnswer {
            path: "/ops".into(),
        },
        Fault::Unanswered {
            path: "/ops".into(),
            after: 0,
        },
    ] {
        let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
        w.rail.set_history_payer(payer.identity());
        Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "7")).await;
        let service = Box::pin(lost(&w, &mut payer, &mut shop)).await;
        let (_, grants) = Box::pin(confirmed(&payer, &key)).await;
        let offer = Box::pin(offered(&mut payer, &key)).await;
        service.fail_next(fault);
        confirm(&mut payer, &offer)
            .await
            .expect_err("the confirmation's batch isn't answered");
        assert_eq!(
            confirm(&mut payer, &offer).await.unwrap(),
            ResumeOutcome::Resumed
        );
        assert_eq!(
            Box::pin(confirmed(&payer, &key)).await,
            (payer.app().own_identity().generation(), grants + 1)
        );
        assert_eq!(
            Box::pin(not_offered(&mut payer, &key)).await,
            ResumeUnavailable::NotHeld
        );
        Box::pin(past_the_loss(&w, &payer)).await;
        Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "3")).await;
        assert_eq!(lifetime(&mut payer, &key).await, "10");
    }
}

/// Alice's wallet loaded again from `store`.
async fn load(w: &World, store: Arc<dyn StateStore>, app_id: [u8; 16]) -> Paykit {
    let config = Default::default();
    w.load_with(&w.alice, store, app_id, Arc::clone(&w.clock), config)
        .await
}

/// A copy of what app `app_id` holds in `from`, as a copied disk has it.
fn copy_of(from: &Arc<dyn StateStore>, app_id: [u8; 16]) -> Arc<dyn StateStore> {
    let ns = client_namespace(&app_id);
    let mut batch = WriteBatch::new();
    for (key, value) in from.scan(&ns, b"", None, u32::MAX).unwrap() {
        batch.put(&ns, key, value).unwrap();
    }
    let copy = store();
    copy.commit(batch).unwrap();
    copy
}

/// Paykit's own state under `prefix` that app `app_id` holds in `from`.
fn paykit_state(from: &Arc<dyn StateStore>, app_id: [u8; 16], prefix: &str) -> Vec<KeyValue> {
    let at = [PROTOCOL_PREFIX, b"paykit/", prefix.as_bytes()].concat();
    from.scan(&client_namespace(&app_id), &at, None, u32::MAX)
        .unwrap()
}

/// The confirmation stopped at `fault` of the store, its batch's answer lost when `lose`,
/// then the app loaded again and the user asked again only if a resume is still offered.
/// Whether the fault was reached.
async fn crash_and_confirm(fault: StoreFault, lose: bool) -> bool {
    let base = store();
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(Arc::clone(&base), terms())).await;
    w.rail.set_history_payer(payer.identity());
    Box::pin(paid_and_open(&w, &mut payer, &mut shop, &key)).await;
    let service = Box::pin(lost(&w, &mut payer, &mut shop)).await;
    let (_, grants) = Box::pin(confirmed(&payer, &key)).await;
    let offer = Box::pin(offered(&mut payer, &key)).await;
    let app_id = payer.app_id();
    drop(payer);

    let faulty = Arc::new(FaultStore::new(Arc::clone(&base), fault));
    let mut crashing = load(&w, Arc::clone(&faulty) as Arc<dyn StateStore>, app_id).await;
    if lose {
        service.fail_next(Fault::LoseAnswer {
            path: "/ops".into(),
        });
    }
    let _ = confirm(&mut crashing, &offer).await;
    let hit = faulty.stopped();
    drop(crashing);

    let mut payer = load(&w, Arc::clone(&base), app_id).await;
    // An answer to lose that the crash came before is lost now, of the batch sent for the
    // first time or sent again.
    let again = match confirm(&mut payer, &offer).await {
        Err(error)
            if lose
                && (error.kept_batch().is_some()
                    || matches!(
                        error.refusal(),
                        Some(Refusal::NotNow(
                            paykit_sdk::NotNowReason::EarlierWriteUnresolved(_)
                        ))
                    )) =>
        {
            confirm(&mut payer, &offer).await.unwrap()
        }
        again => again.unwrap(),
    };
    if let ResumeOutcome::Changed(now) = again {
        let AllowanceResume::Offered(offer) = now else {
            panic!("{fault:?}: {now:?}");
        };
        assert_eq!(
            confirm(&mut payer, &offer).await.unwrap(),
            ResumeOutcome::Resumed,
            "{fault:?}"
        );
    }
    assert_eq!(
        Box::pin(confirmed(&payer, &key)).await,
        (payer.app().own_identity().generation(), grants + 1),
        "{fault:?}: one grant written"
    );
    assert_eq!(lifetime(&mut payer, &key).await, "12", "{fault:?}");
    Box::pin(past_the_loss(&w, &payer)).await;
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "3")).await;
    assert_eq!(lifetime(&mut payer, &key).await, "15", "{fault:?}");
    hit
}

#[tokio::test]
async fn test_allowance_after_loss_confirmation_crashes_anywhere_and_writes_one_grant() {
    // Stopped after any write of the store, with the batch's answer lost or not, the
    // confirmation ends in one new grant with its one ledger, the figures unchanged.
    for lose in [false, true] {
        let mut writes = 1;
        while Box::pin(crash_and_confirm(StoreFault::StopAfter(writes), lose)).await {
            writes += 1;
        }
        assert!(
            writes > 3,
            "the confirmation writes more than {writes} times"
        );
    }
}

/// A grant stopped at `fault` of the store, the first one or, when `again`, the one a
/// confirmation after a loss writes, and the service lost before the app went on. Whether
/// the fault was reached, and whether the app holds the grant.
async fn crash_and_lose(fault: StoreFault, again: bool) -> (bool, bool) {
    let base = store();
    let (w, mut payer, mut shop, key) = if again {
        Box::pin(first_grant_in(Arc::clone(&base), terms())).await
    } else {
        Box::pin(super::accepted_not_granted(Arc::clone(&base))).await
    };
    w.rail.set_history_payer(payer.identity());
    let mut shown = None;
    if again {
        Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "7")).await;
        Box::pin(lost(&w, &mut payer, &mut shop)).await;
        shown = Some(Box::pin(offered(&mut payer, &key)).await);
    }
    let grants = record(&payer, &key).await.grants.len();
    let app_id = payer.app_id();
    drop(payer);

    let faulty = Arc::new(FaultStore::new(Arc::clone(&base), fault));
    let mut crashing = load(&w, Arc::clone(&faulty) as Arc<dyn StateStore>, app_id).await;
    let _ = match &shown {
        Some(offer) => confirm(&mut crashing, offer).await.map(drop),
        None => Box::pin(crashing.resume_allowance_executor(&key)).await,
    };
    let hit = faulty.stopped();
    drop(crashing);

    let mut payer = load(&w, Arc::clone(&base), app_id).await;
    let applied = record(&payer, &key).await.grants.len() > grants;
    if again {
        crate::provider_loss::declare_second_loss(&w);
    } else {
        crate::provider_loss::declare_loss(&w);
    }
    Box::pin(followed(&w, &mut payer, &mut shop)).await;
    Box::pin(past_the_loss(&w, &payer)).await;
    let needed = payer.allowance(&key).await.unwrap().resume_needed;
    let resume = Box::pin(payer.allowance_resume(&key)).await.unwrap();
    assert_eq!(
        needed,
        matches!(resume, AllowanceResume::Offered(_)),
        "{fault:?}, again {again}: {resume:?}"
    );
    assert_eq!(
        needed,
        again || applied,
        "{fault:?}, again {again}: {resume:?}"
    );
    if needed {
        let offer = Box::pin(resumed(&mut payer, &key)).await;
        let spent = if again { "7" } else { "0" };
        assert_eq!(offer.usage.lifetime().as_str(), spent, "{fault:?}");
        Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "1")).await;
    }
    (hit, applied)
}

#[tokio::test]
async fn test_allowance_after_loss_grant_stopped_anywhere_before_it_goes_on() {
    // The app stopped after any write of the store while it granted the Allowance, and the
    // service was lost before it went on. Where the grant had applied, read back or not, the
    // app's own copy of the write shows it, and the resume is offered and pays; where it
    // hadn't, the view names no resume and none is offered (Paykit spec 8.3, After provider
    // loss).
    for again in [false, true] {
        let (mut writes, mut held) = (1, 0);
        loop {
            let (hit, applied) =
                Box::pin(crash_and_lose(StoreFault::StopAfter(writes), again)).await;
            if !hit {
                break;
            }
            held += usize::from(applied);
            writes += 1;
        }
        assert!(
            held > 0,
            "the grant was read back in the write it applied in"
        );
    }
}

#[tokio::test]
async fn test_allowance_after_loss_second_copy_is_refused() {
    // Two copies of the app's store were shown the figures. The first one's confirmation
    // applies; the second one's is refused, and its state ends there: nothing is paid by it,
    // no resume is offered again, and its calls lead the user to end the Allowance and set up
    // a new one (Paykit spec 8.3, After provider loss).
    let installed = store();
    let (w, mut payer, mut shop, key) =
        Box::pin(first_grant_in(Arc::clone(&installed), terms())).await;
    w.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "7")).await;
    Box::pin(lost(&w, &mut payer, &mut shop)).await;
    Box::pin(past_the_loss(&w, &payer)).await;
    let request = Box::pin(requested(&w, &mut payer, &mut shop, "1")).await;
    let (_, grants) = Box::pin(confirmed(&payer, &key)).await;
    let app_id = payer.app_id();
    drop(payer);
    let copied = copy_of(&installed, app_id);
    let mut first = load(&w, installed, app_id).await;
    let mut second = load(&w, copied, app_id).await;
    // An automatic payment waits for a read of this load (Paykit spec 8.1).
    Box::pin(second.receive(None)).await.unwrap();
    let late = Box::pin(offered(&mut second, &key)).await;
    Box::pin(resumed(&mut first, &key)).await;
    Box::pin(assert_pays_under(&w, &mut shop, &mut first, &key, "2")).await;
    assert_eq!(
        confirm(&mut second, &late).await.unwrap(),
        ResumeOutcome::Changed(AllowanceResume::NotOffered(ResumeUnavailable::ProviderLoss))
    );
    let paid = w.rail.all_executions();
    let result = Box::pin(second.pay_under_allowance(&request, &key)).await;
    assert_eq!(refusal_of(result.outcome), NOT_RESUMED);
    assert_eq!(
        refusal_of(Box::pin(second.resume_allowance_executor(&key)).await),
        NOT_RESUMED
    );
    assert_eq!(w.rail.all_executions(), paid);
    assert_eq!(Box::pin(confirmed(&second, &key)).await.1, grants + 1);
}

#[tokio::test]
async fn test_allowance_after_loss_copy_behind_another_resume_is_not_offered() {
    // One of two copies was resumed after a loss, paid, and is gone. After a second loss
    // another app of the identity brings the record with that grant to the new service, and
    // the other copy, which never saw it, goes on there. The grant isn't the one its figures
    // are of, so it is offered nothing and pays nothing (Paykit spec 8.3, After provider loss).
    let installed = store();
    let (w, mut payer, mut shop, key) =
        Box::pin(first_grant_in(Arc::clone(&installed), terms())).await;
    let scopes = AppScopes::new().allowance_execute().build().unwrap();
    let mut phone = Box::pin(w.join(&w.alice, "phone", scopes)).await;
    w.rail.set_history_payer(payer.identity());
    Box::pin(lost(&w, &mut payer, &mut shop)).await;
    let app_id = payer.app_id();
    drop(payer);
    let copied = copy_of(&installed, app_id);
    let mut first = load(&w, installed, app_id).await;
    let mut second = load(&w, copied, app_id).await;
    assert!(second.allowance(&key).await.unwrap().resume_needed);
    Box::pin(resumed(&mut first, &key)).await;
    let (_, grants) = Box::pin(confirmed(&first, &key)).await;
    Box::pin(crate::provider_loss::follow_loss(&mut phone)).await;
    assert_eq!(Box::pin(confirmed(&phone, &key)).await.1, grants);
    Box::pin(past_the_loss(&w, &first)).await;
    Box::pin(assert_pays_under(&w, &mut shop, &mut first, &key, "2")).await;
    drop(first);
    crate::provider_loss::declare_second_loss(&w);
    Box::pin(crate::provider_loss::follow_loss(&mut phone)).await;
    Box::pin(followed(&w, &mut second, &mut shop)).await;
    Box::pin(past_the_loss(&w, &second)).await;
    // Each brought its own write of the record, so the user confirms the one shown first
    // (Paykit spec 6).
    Box::pin(crate::divergent::confirm(&mut second, &key))
        .await
        .unwrap();

    let view = second.allowance(&key).await.unwrap();
    assert!(!view.resume_needed && !view.confirmation_needed, "{view:?}");
    assert_eq!(Box::pin(confirmed(&second, &key)).await.1, grants);
    assert_eq!(
        Box::pin(not_offered(&mut second, &key)).await,
        ResumeUnavailable::GrantChanged
    );
    let paid = w.rail.all_executions();
    let request = Box::pin(requested(&w, &mut second, &mut shop, "1")).await;
    let result = Box::pin(second.pay_under_allowance(&request, &key)).await;
    assert_eq!(refusal_of(result.outcome), NOT_RESUMED);
    assert_eq!(
        refusal_of(Box::pin(second.resume_allowance_executor(&key)).await),
        NOT_RESUMED
    );
    assert_eq!(w.rail.all_executions(), paid);
}

#[tokio::test]
async fn test_allowance_after_loss_record_written_since_is_not_offered() {
    // Another own app wrote the record again after the loss, the grant in it unchanged. The
    // record is no longer the write this app's grant applied in, so no figures are offered
    // and nothing is written over it (Paykit spec 8.3, After provider loss).
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    let scopes = AppScopes::new().allowance_execute().build().unwrap();
    let mut phone = Box::pin(w.join(&w.alice, "phone", scopes)).await;
    Box::pin(lost(&w, &mut payer, &mut shop)).await;
    Box::pin(crate::provider_loss::follow_loss(&mut phone)).await;
    Box::pin(offered(&mut payer, &key)).await;
    let before = Box::pin(confirmed(&payer, &key)).await;
    Box::pin(writes_again(&mut phone, &key)).await;
    Box::pin(payer.receive(None)).await.unwrap();
    assert_eq!(
        Box::pin(not_offered(&mut payer, &key)).await,
        ResumeUnavailable::GrantChanged
    );
    assert!(!payer.allowance(&key).await.unwrap().resume_needed);
    assert_eq!(Box::pin(confirmed(&payer, &key)).await, before);
}

#[tokio::test]
async fn test_allowance_after_loss_another_own_app_uploads_first() {
    // The other app of the identity brings the records to the new service before the
    // executor follows the loss: they are the executor's own writes, so its resume goes on.
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    let scopes = AppScopes::new().allowance_execute().build().unwrap();
    let mut phone = Box::pin(w.join(&w.alice, "phone", scopes)).await;
    crate::provider_loss::declare_loss(&w);
    Box::pin(crate::provider_loss::follow_loss(&mut phone)).await;
    Box::pin(followed(&w, &mut payer, &mut shop)).await;
    Box::pin(resumed(&mut payer, &key)).await;
    Box::pin(past_the_loss(&w, &payer)).await;
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "1")).await;
}

/// Leave of the last attempt app `app_id` made only its journal entry in `installed`: the
/// executor's state is back at `checkpoint`, and no prepared ledger write is kept.
fn only_journaled(installed: &Arc<dyn StateStore>, app_id: [u8; 16], checkpoint: Vec<KeyValue>) {
    assert_eq!(checkpoint.len(), 1);
    let ns = client_namespace(&app_id);
    let mut batch = WriteBatch::new();
    for prefix in ["lw/", "lb/"] {
        for (at, _) in paykit_state(installed, app_id, prefix) {
            batch.delete(&ns, at).unwrap();
        }
    }
    for (at, value) in checkpoint {
        batch.put(&ns, at, value).unwrap();
    }
    installed.commit(batch).unwrap();
}

#[tokio::test]
async fn test_allowance_after_loss_uploaded_totals_of_other_payments_take_no_attempt_away() {
    // Another own app brings a ledger this app never held, whose totals are of payments this
    // app knows nothing of. An attempt old enough to be compacted, in this app's ledger or in
    // its journal alone, isn't taken to be in those totals: both count (Paykit spec 8.3, After
    // provider loss, Figures: never less).
    for journal_only in [false, true] {
        let limit = limited_terms(Some("12"), json!([]));
        let installed = store();
        let (w, mut payer, mut shop, key) =
            Box::pin(first_grant_in(Arc::clone(&installed), limit)).await;
        let scopes = AppScopes::new().allowance_execute().build().unwrap();
        let mut phone = Box::pin(w.join(&w.alice, "phone", scopes)).await;
        w.rail.set_history_payer(payer.identity());
        let app_id = payer.app_id();
        let allowance = allowance_target(&payer, &key).await;
        let target = ledger_target(&payer, &key).await;
        let mut others = Ledger::from_json(&held_value(&payer, &target).await).unwrap();
        others.spent = Some(paykit_lib::Decimal::new("5").unwrap());
        others.count = 1;
        let checkpoint = paykit_state(&installed, app_id, "lv/");
        Box::pin(open_attempt(&w, &mut payer, &mut shop, &key, "5")).await;
        drop(payer);
        if journal_only {
            only_journaled(&installed, app_id, checkpoint);
        }
        Box::pin(phone.receive(None)).await.unwrap();
        let others = others.to_json().unwrap();
        Box::pin(writes_under(&mut phone, &allowance, &target, &others)).await;
        let mut payer = load(&w, installed, app_id).await;
        crate::provider_loss::declare_loss(&w);
        Box::pin(crate::provider_loss::follow_loss(&mut phone)).await;
        Box::pin(followed(&w, &mut payer, &mut shop)).await;
        Box::pin(past_the_loss(&w, &payer)).await;
        let ledger = payer.app().record_key(&target).unwrap();
        let held = payer.app().shared_record(&ledger).await.unwrap().unwrap();
        assert!(!held.authenticated);
        assert_eq!(held_value(&payer, &target).await, others);
        let offer = Box::pin(resumed(&mut payer, &key)).await;
        assert_eq!(
            offer.usage.lifetime().as_str(),
            "10",
            "in the journal alone: {journal_only}"
        );
        let over = Box::pin(pays_under(&w, &mut shop, &mut payer, &key, "3")).await;
        assert_over_the_limit(over);
        Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "2")).await;
    }
}

/// When another own app wrote the ledger that [`counts_beside_another_apps_ledger`] shows:
/// before the loss, after it, or after it and before a second one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Written {
    Before,
    After,
    BeforeASecond,
}

/// An attempt of 5 left open under a limit of 12, old enough to be compacted, and a ledger
/// another own app `written` later, which lists nothing and holds a total of 5. This app has
/// dated that write, but it isn't the executor's, so its total isn't the attempt: the figures
/// count both, and the attempt stays held (Paykit spec 8.3, After provider loss, Figures;
/// Paykit wire 5.5).
async fn counts_beside_another_apps_ledger(written: Written) {
    let limit = limited_terms(Some("12"), json!([]));
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), limit)).await;
    let scopes = AppScopes::new().allowance_execute().build().unwrap();
    let mut phone = Box::pin(w.join(&w.alice, "phone", scopes)).await;
    w.rail.set_history_payer(payer.identity());
    let allowance = allowance_target(&payer, &key).await;
    let target = ledger_target(&payer, &key).await;
    let mut others = Ledger::from_json(&held_value(&payer, &target).await).unwrap();
    others.spent = Some(paykit_lib::Decimal::new("5").unwrap());
    others.count = 1;
    let others = others.to_json().unwrap();
    let (open, request) = Box::pin(open_attempt(&w, &mut payer, &mut shop, &key, "5")).await;
    if written == Written::Before {
        w.clock.advance_ms(HOUR_MS);
        Box::pin(phone.receive(None)).await.unwrap();
        Box::pin(writes_under(&mut phone, &allowance, &target, &others)).await;
        Box::pin(payer.receive(None)).await.unwrap();
    }
    Box::pin(lost(&w, &mut payer, &mut shop)).await;
    Box::pin(crate::provider_loss::follow_loss(&mut phone)).await;
    if written == Written::BeforeASecond {
        let offer = Box::pin(resumed(&mut payer, &key)).await;
        assert_eq!(offer.usage.lifetime().as_str(), "5");
    }
    Box::pin(past_the_loss(&w, &payer)).await;
    if written != Written::Before {
        Box::pin(phone.receive(None)).await.unwrap();
        Box::pin(writes_under(&mut phone, &allowance, &target, &others)).await;
        Box::pin(payer.receive(None)).await.unwrap();
    }
    if written == Written::BeforeASecond {
        crate::provider_loss::declare_second_loss(&w);
        Box::pin(followed(&w, &mut payer, &mut shop)).await;
        Box::pin(past_the_loss(&w, &payer)).await;
    }
    let ledger = payer.app().record_key(&target).unwrap();
    let held = payer.app().shared_record(&ledger).await.unwrap().unwrap();
    assert!(held.authenticated && !held.doubtful && held.written_at_ms.is_some());
    assert_eq!(held.writer, phone.app_id());
    assert_eq!(held.content.value().unwrap(), others);

    let offer = Box::pin(resumed(&mut payer, &key)).await;
    assert_eq!(offer.usage.lifetime().as_str(), "10");
    let paid = w.rail.all_executions();
    w.rail.settle(&open, false);
    Box::pin(payer.resume_payments()).await.unwrap();
    let again = Box::pin(payer.pay_under_allowance(&request, &key)).await;
    assert!(again.outcome.is_err(), "{again:?}");
    let over = Box::pin(pays_under(&w, &mut shop, &mut payer, &key, "3")).await;
    assert_over_the_limit(over);
    assert_eq!(w.rail.all_executions(), paid);
    assert_eq!(lifetime(&mut payer, &key).await, "10");
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "2")).await;
}

#[tokio::test]
async fn test_allowance_after_loss_another_apps_ledger_from_before_it_only_adds() {
    Box::pin(counts_beside_another_apps_ledger(Written::Before)).await;
}

#[tokio::test]
async fn test_allowance_after_loss_another_apps_ledger_from_after_it_only_adds() {
    Box::pin(counts_beside_another_apps_ledger(Written::After)).await;
}

#[tokio::test]
async fn test_allowance_after_loss_another_apps_ledger_only_adds_after_a_second_loss() {
    Box::pin(counts_beside_another_apps_ledger(Written::BeforeASecond)).await;
}

#[tokio::test]
async fn test_allowance_after_loss_prepared_compaction_counts_nothing_twice() {
    // The ledger write sent before the loss, its answer lost, had compacted an earlier payment
    // into its totals and listed a new attempt. This app wrote it on the ledger it accepted
    // last, which its own upload brings to the new service: the payment counts once (Paykit
    // wire 5.5, After a provider loss).
    let limit = limited_terms(Some("10"), json!([]));
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), limit)).await;
    w.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "2")).await;
    w.clock.advance_ms(HOUR_MS);
    assert_eq!(lifetime(&mut payer, &key).await, "2");
    let request = Box::pin(requested(&w, &mut payer, &mut shop, "5")).await;
    w.alice.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    let result = paykit_sdk::with_early_ledger_compaction(Box::pin(
        payer.pay_under_allowance(&request, &key),
    ))
    .await;
    assert!(result.outcome.is_err(), "{result:?}");
    Box::pin(lost(&w, &mut payer, &mut shop)).await;
    Box::pin(past_the_loss(&w, &payer)).await;
    let offer = Box::pin(resumed(&mut payer, &key)).await;
    assert_eq!(offer.usage.lifetime().as_str(), "7");
    let target = ledger_target(&payer, &key).await;
    let written = Ledger::from_json(&held_value(&payer, &target).await).unwrap();
    assert_eq!((written.count, written.entries.len()), (1, 1));
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "3")).await;
}

#[tokio::test]
async fn test_allowance_after_loss_counts_a_journaled_attempt_no_ledger_lists() {
    // The journal shows an attempt handed to the method that neither the ledger accepted last
    // nor a prepared write nor the new service's ledger lists: it counts spent all the same
    // (Paykit spec 8.3, After provider loss, Figures).
    let limit = limited_terms(Some("10"), json!([]));
    let installed = store();
    let (w, mut payer, mut shop, key) =
        Box::pin(first_grant_in(Arc::clone(&installed), limit)).await;
    let scopes = AppScopes::new().allowance_execute().build().unwrap();
    let mut phone = Box::pin(w.join(&w.alice, "phone", scopes)).await;
    w.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "2")).await;
    let app_id = payer.app_id();
    let allowance = allowance_target(&payer, &key).await;
    let target = ledger_target(&payer, &key).await;
    let without = held_value(&payer, &target).await;
    let checkpoint = paykit_state(&installed, app_id, "lv/");
    Box::pin(open_attempt(&w, &mut payer, &mut shop, &key, "5")).await;
    drop(payer);
    only_journaled(&installed, app_id, checkpoint);
    let mut payer = load(&w, installed, app_id).await;
    Box::pin(lost(&w, &mut payer, &mut shop)).await;
    Box::pin(crate::provider_loss::follow_loss(&mut phone)).await;
    Box::pin(writes_under(&mut phone, &allowance, &target, &without)).await;
    Box::pin(payer.receive(None)).await.unwrap();
    Box::pin(past_the_loss(&w, &payer)).await;
    let offer = Box::pin(resumed(&mut payer, &key)).await;
    assert_eq!(offer.usage.lifetime().as_str(), "7");
    let over = Box::pin(pays_under(&w, &mut shop, &mut payer, &key, "4")).await;
    assert_over_the_limit(over);
}

#[tokio::test]
async fn test_allowance_after_loss_change_after_the_figures_refuses_the_confirmation() {
    // Another own app ends the Allowance after the figures were shown, before the
    // confirmation or during it: the confirmation is refused with what stands now, and no
    // grant is written.
    for during in [false, true] {
        let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
        let mut phone = Box::pin(w.join(
            &w.alice,
            "phone",
            AppScopes::new().allowance().build().unwrap(),
        ))
        .await;
        Box::pin(lost(&w, &mut payer, &mut shop)).await;
        Box::pin(crate::provider_loss::follow_loss(&mut phone)).await;
        let before = Box::pin(confirmed(&payer, &key)).await;
        let offer = Box::pin(offered(&mut payer, &key)).await;
        let outcome = if during {
            let step = Arc::new(std::sync::atomic::AtomicU8::new(0));
            let end = async {
                while step.load(std::sync::atomic::Ordering::SeqCst) != 1 {
                    tokio::task::yield_now().await;
                }
                Box::pin(phone.end_allowance(&key)).await.unwrap();
                step.store(2, std::sync::atomic::Ordering::SeqCst);
            };
            let confirm = paykit_sdk::with_pause_before_last_resume_read(
                Arc::clone(&step),
                confirm(&mut payer, &offer),
            );
            Box::pin(async { tokio::join!(confirm, end).0 }).await
        } else {
            Box::pin(phone.end_allowance(&key)).await.unwrap();
            confirm(&mut payer, &offer).await
        };
        assert_eq!(
            outcome.unwrap(),
            ResumeOutcome::Changed(AllowanceResume::NotOffered(ResumeUnavailable::Inactive)),
            "during the confirmation: {during}"
        );
        assert_eq!(record(&payer, &key).await.grants.len(), before.1);
        assert!(w.rail.all_executions().is_empty());
    }
}

#[tokio::test]
async fn test_allowance_after_loss_not_offered_to_a_copy_not_resumed_before_it() {
    // A copy restored and not resumed before the loss may be older than its last use: no
    // resume is offered, and the grant and a payment name the state that leads the user to
    // end the Allowance and set up a new one (Paykit spec 8.3, After provider loss).
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    w.rail.set_history_payer(shop.identity());
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    let mut restored = Box::pin(restored_from(&w, &backup)).await;
    assert!(restored.allowance(&key).await.unwrap().resume_needed);
    Box::pin(lost(&w, &mut restored, &mut shop)).await;
    Box::pin(past_the_loss(&w, &restored)).await;
    Box::pin(assert_ends_here(
        &w,
        &mut restored,
        &mut shop,
        &key,
        ResumeUnavailable::ProviderLoss,
    ))
    .await;
}

/// No resume is offered, for `why`, and nothing is paid: the view shows no resume, the grant
/// and a payment answer that it can't resume on its own, and the user can end the Allowance.
async fn assert_ends_here(
    w: &World,
    payer: &mut Paykit,
    shop: &mut Paykit,
    key: &[u8; 32],
    why: ResumeUnavailable,
) {
    let paid = w.rail.all_executions();
    let view = payer.allowance(key).await.unwrap();
    assert!(!view.resume_needed && !view.confirmation_needed, "{view:?}");
    assert_eq!(Box::pin(not_offered(payer, key)).await, why);
    assert_eq!(
        refusal_of(Box::pin(payer.resume_allowance_executor(key)).await),
        NOT_RESUMED
    );
    let result = Box::pin(pays_under(w, shop, payer, key, "1")).await;
    assert_eq!(refusal_of(result.outcome), NOT_RESUMED);
    assert_eq!(w.rail.all_executions(), paid);
    Box::pin(payer.end_allowance(key)).await.unwrap();
    assert_eq!(
        payer.allowance(key).await.unwrap().status,
        AllowanceStatus::Ended
    );
    assert_eq!(
        Box::pin(not_offered(payer, key)).await,
        ResumeUnavailable::Inactive
    );
}

#[tokio::test]
async fn test_allowance_after_loss_not_offered_without_lasting_lookups() {
    // Only the method's own lookups answer after the approval: a method that keeps its history
    // for a time gives none, whatever history the wallet supplies.
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    w.rail.set_history_payer(payer.identity());
    super::history_without_answer(&w);
    Box::pin(lost(&w, &mut payer, &mut shop)).await;
    Box::pin(past_the_loss(&w, &payer)).await;
    Box::pin(assert_ends_here(
        &w,
        &mut payer,
        &mut shop,
        &key,
        ResumeUnavailable::NoLastingLookups,
    ))
    .await;
}

#[tokio::test]
async fn test_allowance_after_loss_never_granted_before_it_is_not_automatic() {
    // Accepted before the loss but never granted here: it can't be granted now (Paykit spec
    // 8.3, Acceptance), so it pays nothing automatically, and nothing asks for a confirmation
    // that would have no effect.
    let (w, mut payer, mut shop, key) = Box::pin(super::accepted_not_granted(store())).await;
    Box::pin(lost(&w, &mut payer, &mut shop)).await;
    let view = payer.allowance(&key).await.unwrap();
    assert!(!view.confirmation_needed && !view.resume_needed, "{view:?}");
    let set_up_before = Refusal::NotAutomatic(
        "the Allowance was set up before a provider loss and never granted here, so it can't be granted now: the user can end it and set up a new one".into(),
    );
    assert_eq!(
        refusal_of(Box::pin(payer.resume_allowance_executor(&key)).await),
        set_up_before
    );
    assert_eq!(
        refusal_of(
            Box::pin(payer.confirm_allowance_executor(&view.hold, UserConfirmed::new())).await
        ),
        set_up_before
    );
    assert_eq!(
        Box::pin(not_offered(&mut payer, &key)).await,
        ResumeUnavailable::NoExecutorState
    );
}

#[tokio::test]
async fn test_allowance_after_loss_expiry_crossed_by_the_read_writes_nothing() {
    // The terms expire after the figures were shown: the confirmation's fresh read brings the
    // service time up to date, and it is refused, writing no grant.
    use paykit_lib::allowances::TermsTime;
    let mut expiring = terms();
    let end = pubky_dispatch_client::testing::START_MS + 48 * HOUR_MS;
    expiring.expires_at = Some(TermsTime::new(end));
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), expiring)).await;
    Box::pin(lost(&w, &mut payer, &mut shop)).await;
    let before = Box::pin(confirmed(&payer, &key)).await;
    let offer = Box::pin(offered(&mut payer, &key)).await;
    w.clock.set_ms(end + HOUR_MS);
    assert_eq!(
        confirm(&mut payer, &offer).await.unwrap(),
        ResumeOutcome::Changed(AllowanceResume::NotOffered(ResumeUnavailable::Inactive))
    );
    assert!(!payer.allowance(&key).await.unwrap().resume_needed);
    assert_eq!(Box::pin(confirmed(&payer, &key)).await, before);
}

#[tokio::test]
async fn test_allowance_after_loss_second_loss_goes_the_same_way() {
    // The figures shown after one loss count for nothing after a second one; new ones are
    // shown, and the usage goes on from what the first approval wrote, also after payments
    // under it.
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    w.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "7")).await;
    let (_, grants) = Box::pin(confirmed(&payer, &key)).await;
    Box::pin(lost(&w, &mut payer, &mut shop)).await;
    let first = Box::pin(offered(&mut payer, &key)).await;
    crate::provider_loss::declare_second_loss(&w);
    Box::pin(followed(&w, &mut payer, &mut shop)).await;
    let outcome = confirm(&mut payer, &first).await.unwrap();
    let ResumeOutcome::Changed(AllowanceResume::Offered(second)) = outcome else {
        panic!("the older figures were taken: {outcome:?}");
    };
    assert_eq!(Box::pin(confirmed(&payer, &key)).await.1, grants);
    assert_eq!(
        confirm(&mut payer, &second).await.unwrap(),
        ResumeOutcome::Resumed
    );
    Box::pin(past_the_loss(&w, &payer)).await;
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "2")).await;
    crate::provider_loss::declare_third_loss(&w);
    Box::pin(followed(&w, &mut payer, &mut shop)).await;
    let third = Box::pin(resumed(&mut payer, &key)).await;
    assert_eq!(third.usage.lifetime().as_str(), "9");
    assert_eq!(
        Box::pin(confirmed(&payer, &key)).await,
        (payer.app().own_identity().generation(), grants + 2)
    );
    Box::pin(past_the_loss(&w, &payer)).await;
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "1")).await;
    assert_eq!(lifetime(&mut payer, &key).await, "10");
}

#[tokio::test]
async fn test_allowance_after_loss_ending_after_a_second_loss_works() {
    // After a second loss the new service holds the record's write at a lower version than
    // the app's copy names: ending the Allowance builds on the version the service holds,
    // so the user's way out stays open (Pubky Dispatch wire 6.3, 7.6).
    let (w, mut payer, _shop, key) = Box::pin(granted_then_lost()).await;
    let _service = crate::provider_loss::declare_second_loss(&w);
    Box::pin(crate::provider_loss::follow_loss(&mut payer)).await;
    Box::pin(payer.end_allowance(&key)).await.unwrap();
    assert_eq!(
        payer.allowance(&key).await.unwrap().status,
        AllowanceStatus::Ended
    );
}

#[tokio::test]
async fn test_allowance_after_loss_restored_after_the_approval() {
    // A backup taken after the approval resumes as any restored copy does, whatever history
    // the wallet supplies; one from before it is of a grant the loss ended: none is offered.
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    w.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "7")).await;
    Box::pin(lost(&w, &mut payer, &mut shop)).await;
    let before = Box::pin(payer.backup()).await.unwrap();
    Box::pin(resumed(&mut payer, &key)).await;
    Box::pin(past_the_loss(&w, &payer)).await;
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "2")).await;
    let after = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    let mut restored = Box::pin(restored_from(&w, &after)).await;
    assert!(restored.allowance(&key).await.unwrap().resume_needed);
    let offer = Box::pin(resumed(&mut restored, &key)).await;
    assert_eq!(offer.usage.lifetime().as_str(), "9");
    Box::pin(assert_pays_under(&w, &mut shop, &mut restored, &key, "1")).await;
    assert_eq!(lifetime(&mut restored, &key).await, "10");
    drop(restored);
    let mut older = Box::pin(restored_from(&w, &before)).await;
    assert_eq!(
        Box::pin(not_offered(&mut older, &key)).await,
        ResumeUnavailable::ProviderLoss
    );
    assert!(!older.allowance(&key).await.unwrap().resume_needed);
    let paid = w.rail.all_executions();
    let result = Box::pin(pays_under(&w, &mut shop, &mut older, &key, "1")).await;
    assert!(result.outcome.is_err(), "{result:?}");
    assert_eq!(w.rail.all_executions(), paid);
}

#[tokio::test]
async fn test_allowance_after_loss_restored_without_lasting_lookups_is_not_offered() {
    // Resumed after a loss, then restored from a backup taken since, with a method that keeps
    // its history for a time only: the wallet's complete history isn't used under the
    // Allowance again, so nothing can answer. The view names no resume, none is offered, and
    // the user can end the Allowance (Paykit spec 8.3, After provider loss, Afterwards).
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    w.rail.set_history_payer(payer.identity());
    Box::pin(lost(&w, &mut payer, &mut shop)).await;
    Box::pin(resumed(&mut payer, &key)).await;
    Box::pin(past_the_loss(&w, &payer)).await;
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "2")).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    super::history_without_answer(&w);
    let mut restored = Box::pin(restored_from(&w, &backup)).await;
    assert!(!restored.allowance(&key).await.unwrap().resume_needed);
    assert_eq!(
        Box::pin(not_offered(&mut restored, &key)).await,
        ResumeUnavailable::NoLastingLookups
    );
    assert!(!restored.allowance(&key).await.unwrap().resume_needed);
    Box::pin(restored.end_allowance(&key)).await.unwrap();
    assert_eq!(
        restored.allowance(&key).await.unwrap().status,
        AllowanceStatus::Ended
    );
}

#[tokio::test]
async fn test_allowance_after_loss_restored_in_place_from_before_it_ends_here() {
    // A backup from before the loss is restored in place over the app that was resumed after
    // it: the state it brings is of the grant the loss ended, so nothing is paid and no resume
    // is named or offered. The user ends the Allowance, and a new one pays, on the lookups of a
    // method that gives no complete history.
    let installed = store();
    let (w, mut payer, mut shop, key) =
        Box::pin(first_grant_in(Arc::clone(&installed), terms())).await;
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "7")).await;
    let before = Box::pin(payer.backup()).await.unwrap();
    Box::pin(lost(&w, &mut payer, &mut shop)).await;
    Box::pin(resumed(&mut payer, &key)).await;
    Box::pin(past_the_loss(&w, &payer)).await;
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "2")).await;
    drop(payer);
    let before = crate::common::taken_again(&before);
    let mut older = Box::pin(super::restore_funded_wallet(&w, installed, &before)).await;
    Box::pin(super::finish_restored_reconciliation(&mut older)).await;
    let view = older.allowance(&key).await.unwrap();
    assert!(view.confirmation_needed && !view.resume_needed, "{view:?}");
    assert_eq!(
        Box::pin(not_offered(&mut older, &key)).await,
        ResumeUnavailable::ProviderLoss
    );
    // The confirmation every restore asks for is refused too. The requests from here on are
    // made after the restore, so it holds none of them.
    let confirmed = older.confirm_allowance_executor(&view.hold, UserConfirmed::new());
    assert!(matches!(
        refusal_of(Box::pin(confirmed).await),
        Refusal::HeldForUser(HeldForUserReason::AllowanceExecutionHeld(_))
    ));
    w.clock.advance_ms(HOUR_MS);
    let paid = w.rail.all_executions();
    let result = Box::pin(pays_under(&w, &mut shop, &mut older, &key, "1")).await;
    assert!(matches!(
        refusal_of(result.outcome),
        Refusal::AllowanceConfirmationNeeded { .. }
    ));
    assert_eq!(w.rail.all_executions(), paid);
    Box::pin(older.end_allowance(&key)).await.unwrap();
    let fresh = Box::pin(set_up_again(&mut older, &mut shop, &key)).await;
    Box::pin(assert_pays_under(&w, &mut shop, &mut older, &fresh, "1")).await;
}

#[tokio::test]
async fn test_allowance_after_loss_compacts_its_ledger_later() {
    // The ledger written with the approval goes on as any other: later payments compact it,
    // and the usage stays. The attempt open at the loss is in the totals then, and a second
    // loss counts it once, though the journal still holds it unanswered (Paykit wire 5.5,
    // After a provider loss).
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    w.rail.set_history_payer(payer.identity());
    let (open, _) = Box::pin(paid_and_open(&w, &mut payer, &mut shop, &key)).await;
    Box::pin(lost(&w, &mut payer, &mut shop)).await;
    Box::pin(resumed(&mut payer, &key)).await;
    Box::pin(past_the_loss(&w, &payer)).await;
    paykit_sdk::with_early_ledger_compaction(async {
        for total in ["13", "14", "15"] {
            Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "1")).await;
            assert_eq!(lifetime(&mut payer, &key).await, total);
            w.clock.advance_ms(HOUR_MS);
        }
    })
    .await;
    let target = ledger_target(&payer, &key).await;
    let ledger = Ledger::from_json(&held_value(&payer, &target).await).unwrap();
    assert!(ledger.entries.iter().all(|entry| entry.attempt_id != open));
    crate::provider_loss::declare_second_loss(&w);
    Box::pin(followed(&w, &mut payer, &mut shop)).await;
    let again = Box::pin(resumed(&mut payer, &key)).await;
    assert_eq!(again.usage.lifetime().as_str(), "15");
}

#[tokio::test]
async fn test_allowance_after_loss_no_other_own_app_lifts_the_pause() {
    // Another app of the identity can't confirm for the executor, and a record it writes
    // with the executor's grant claiming the current generation doesn't verify: nothing
    // lifts the executor's pause (Paykit spec 8.3: no other app can end this generation
    // pause).
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    let mut phone = Box::pin(w.join(
        &w.alice,
        "phone",
        AppScopes::new().allowance_execute().build().unwrap(),
    ))
    .await;
    let service = Box::pin(lost(&w, &mut payer, &mut shop)).await;
    Box::pin(crate::provider_loss::follow_loss(&mut phone)).await;
    let hold = phone.allowance(&key).await.unwrap().hold;
    assert_eq!(
        refusal_of(Box::pin(phone.confirm_allowance_executor(&hold, UserConfirmed::new())).await),
        Refusal::Usage("another app executes this Allowance".into())
    );
    assert_eq!(
        Box::pin(not_offered(&mut phone, &key)).await,
        ResumeUnavailable::NoExecutorState
    );
    // A new entry, built on the record as held, naming the executor and claiming the
    // current generation over the executor's own signature of the earlier one.
    let mut forged = Box::pin(record(&phone, &key)).await;
    let generation = phone.app().own_identity().generation();
    let held = phone.app().shared_record(&key).await.unwrap().unwrap();
    let mut entry = forged.grants.last().unwrap().clone();
    entry.built_on = held.version;
    entry.grant.confirmed_generation = generation;
    forged.grant = Some(entry.grant.clone());
    forged.grants.push(entry);
    let view = payer.allowance(&key).await.unwrap();
    let target = crate::allowances::allowances_target(&view.counterparty, &view.allowance_id);
    let write = phone
        .app_mut()
        .record_op(&target, Some(&forged.to_json().unwrap()), vec![])
        .await
        .unwrap();
    phone
        .app_mut()
        .submit_batch(pubky_dispatch_client::app::OpBatch::new().entry(write))
        .await
        .unwrap();
    Box::pin(payer.receive(None)).await.unwrap();
    let (request, _) = Box::pin(subscription(&w, &mut shop, &mut payer)).await;
    // The forged entry doesn't verify, so the record names no executor this app can stand
    // on: it isn't taken up here, asks no confirmation, and pays nothing, as without a loss.
    assert_eq!(
        refusal_of(Box::pin(payer.accept_subscription_under_allowance(&request, &key)).await),
        Refusal::HeldForUser(HeldForUserReason::AllowanceExecutionHeld(
            "this app hasn't taken up the Allowance's execution"
        ))
    );
    assert!(!payer.allowance(&key).await.unwrap().confirmation_needed);
    // A `missed` item after that asks nothing either: no confirmation lifts it.
    Box::pin(missed(&w, &service, &mut payer)).await;
    assert!(!payer.allowance(&key).await.unwrap().confirmation_needed);
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_allowance_after_loss_ending_while_paused_works() {
    let (_w, mut payer, _shop, key) = Box::pin(granted_then_lost()).await;
    let offer = Box::pin(offered(&mut payer, &key)).await;
    Box::pin(payer.end_allowance(&key)).await.unwrap();
    let view = payer.allowance(&key).await.unwrap();
    assert_eq!(view.status, AllowanceStatus::Ended);
    assert!(!view.resume_needed);
    assert_eq!(
        confirm(&mut payer, &offer).await.unwrap(),
        ResumeOutcome::Changed(AllowanceResume::NotOffered(ResumeUnavailable::Inactive))
    );
}

#[tokio::test]
async fn test_allowance_after_loss_a_known_wait_comes_before_the_approval() {
    // A `missed` item's mark not yet applied: the Allowance waits for it, and no resume is
    // offered until it is.
    use pubky_dispatch_client::app::LocalWrite;
    let (_w, mut payer, _shop, key) = Box::pin(granted_then_lost()).await;
    payer
        .app_mut()
        .protocol_commit(
            "paykit",
            &[LocalWrite::Put {
                key: b"mc".to_vec(),
                value: br#"{"v":11,"d":true}"#.to_vec(),
            }],
        )
        .await
        .unwrap();
    let waits = Refusal::NotNow(paykit_sdk::NotNowReason::ReadAgain(
        "a missed item holds every Allowance until the next receive marks it for confirmation",
    ));
    assert_eq!(
        refusal_of(Box::pin(payer.allowance_resume(&key)).await),
        waits
    );
    assert_eq!(
        refusal_of(Box::pin(payer.resume_allowance_executor(&key)).await),
        waits
    );
}

#[tokio::test]
async fn test_allowance_after_loss_divergent_record_waits_first() {
    // A divergent Allowance record waits, with no resume offered, since the approval writes
    // over it; once the user confirms the record, the resume is offered (Paykit spec 6, 8.3).
    // So does one whose view has cleared since with no newer write, as once a conflicting
    // upload is found older (Pubky Dispatch wire 7.4.14).
    for cleared in [false, true] {
        let disk = store();
        let (w, mut payer, mut shop, key) =
            Box::pin(first_grant_in(Arc::clone(&disk), terms())).await;
        Box::pin(lost(&w, &mut payer, &mut shop)).await;
        crate::divergent::set_divergent(&disk, &payer, &key, true);
        if cleared {
            // A load pauses each record it finds divergent.
            let app_id = payer.app_id();
            drop(payer);
            payer = load(&w, Arc::clone(&disk), app_id).await;
            crate::divergent::set_divergent(&disk, &payer, &key, false);
            assert!(crate::divergent::shown_paused(&payer, &key).await);
        }
        let before = Box::pin(confirmed(&payer, &key)).await;
        let waits = Refusal::HeldForUser(HeldForUserReason::AllowanceExecutionHeld("the Allowance record was seen divergent or has messages to write first: the user confirms the record as shown, or the next receive writes the messages"));
        assert_eq!(
            refusal_of(Box::pin(payer.allowance_resume(&key)).await),
            waits,
            "cleared: {cleared}"
        );
        assert_eq!(
            refusal_of(Box::pin(payer.resume_allowance_executor(&key)).await),
            waits
        );
        assert_eq!(Box::pin(confirmed(&payer, &key)).await, before);
        Box::pin(crate::divergent::confirm(&mut payer, &key))
            .await
            .unwrap();
        Box::pin(resumed(&mut payer, &key)).await;
        assert_eq!(Box::pin(confirmed(&payer, &key)).await.1, before.1 + 1);
    }
}

#[tokio::test]
async fn test_allowance_after_loss_one_approval_answers_a_missed_item_too() {
    // A `missed` item marked the Allowance for confirmation before the user saw it: the one
    // approval covers it, and the user isn't asked again for the same hold.
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    w.rail.set_history_payer(payer.identity());
    let service = Box::pin(lost(&w, &mut payer, &mut shop)).await;
    Box::pin(missed(&w, &service, &mut payer)).await;
    let view = payer.allowance(&key).await.unwrap();
    assert!(view.resume_needed && !view.confirmation_needed, "{view:?}");
    let offer = Box::pin(resumed(&mut payer, &key)).await;
    assert!(offer.confirms_allowance);
    Box::pin(past_the_loss(&w, &payer)).await;
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "1")).await;
}

#[tokio::test]
async fn test_allowance_after_loss_landed_under_a_newer_hold_asks_again() {
    // The approval's batch is kept unanswered; a `missed` item sets a newer hold before it
    // lands. The grant landed, the user confirms the Allowance under the newer hold, and it
    // pays.
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    w.rail.set_history_payer(payer.identity());
    let service = Box::pin(lost(&w, &mut payer, &mut shop)).await;
    let offer = Box::pin(offered(&mut payer, &key)).await;
    service.fail_next(Fault::Unanswered {
        path: "/ops".into(),
        after: 0,
    });
    confirm(&mut payer, &offer)
        .await
        .expect_err("the approval's batch is unanswered");
    Box::pin(missed(&w, &service, &mut payer)).await;
    let generation = payer.app().own_identity().generation();
    assert_eq!(Box::pin(confirmed(&payer, &key)).await.0, generation);
    let view = payer.allowance(&key).await.unwrap();
    assert!(view.confirmation_needed && !view.resume_needed, "{view:?}");
    assert_ne!(view.hold, offer.hold);
    Box::pin(payer.confirm_allowance_executor(&view.hold, UserConfirmed::new()))
        .await
        .unwrap();
    Box::pin(past_the_loss(&w, &payer)).await;
    Box::pin(assert_pays_under(&w, &mut shop, &mut payer, &key, "1")).await;
}

/// A new Allowance beside the one at `old`, proposed, accepted and granted.
async fn set_up_again(payer: &mut Paykit, shop: &mut Paykit, old: &[u8; 32]) -> [u8; 32] {
    Box::pin(payer.propose_executable_allowance(shop.identity(), terms(), UserConfirmed::new()))
        .await
        .unwrap();
    Box::pin(shop.receive(None)).await.unwrap();
    let offer = shop
        .allowances()
        .await
        .unwrap()
        .into_iter()
        .find(|offer| offer.status == AllowanceStatus::Proposed)
        .unwrap();
    Box::pin(shop.accept_allowance(&offer.record))
        .await
        .unwrap();
    Box::pin(payer.receive(None)).await.unwrap();
    let fresh = payer
        .allowances()
        .await
        .unwrap()
        .into_iter()
        .find(|view| view.record != *old && view.status == AllowanceStatus::Accepted)
        .unwrap()
        .record;
    Box::pin(payer.resume_allowance_executor(&fresh))
        .await
        .unwrap();
    fresh
}

#[tokio::test]
async fn test_allowance_after_loss_new_allowance_pays_its_periods() {
    // An Allowance proposed and accepted after the loss is no pre-loss one: it asks no
    // confirmation and pays its Billing Periods automatically.
    let (w, mut payer, mut shop, key) = Box::pin(granted_then_lost()).await;
    let fresh = Box::pin(set_up_again(&mut payer, &mut shop, &key)).await;
    let view = payer.allowance(&fresh).await.unwrap();
    assert!(view.consented && !view.confirmation_needed, "{view:?}");
    let (request, schedule) = Box::pin(subscription(&w, &mut shop, &mut payer)).await;
    Box::pin(payer.accept_subscription_under_allowance(&request, &fresh))
        .await
        .unwrap();
    Box::pin(shop.receive(None)).await.unwrap();
    let first = PeriodRef::from(schedule.periods(1).unwrap()[0]);
    let paid = Box::pin(payer.pay_period_under_allowance(&request, &first))
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
}

#[tokio::test]
async fn test_allowance_ordinary_end_reads_nothing_first() {
    // A record never uploaded: ending it builds on the version held, with no read first, so
    // a read the service doesn't answer doesn't stop the user's end.
    let (w, mut payer, _shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    w.alice.dispatch().fail_next(Fault::Unreachable {
        path: "/records/".into(),
        after: 0,
    });
    Box::pin(payer.end_allowance(&key)).await.unwrap();
    assert_eq!(
        payer.allowance(&key).await.unwrap().status,
        AllowanceStatus::Ended
    );
}

/// Ends the wait of the call under way at the answer to a batch.
struct EndsAtTheBatch {
    inner: Arc<dyn Transport>,
    calls: WaitingCalls,
    ended: std::sync::Mutex<Option<WaitingCall>>,
}

impl Transport for EndsAtTheBatch {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            let batch = request.path_and_query.ends_with("/ops");
            let answer = self.inner.send(request).await;
            if batch {
                *self.ended.lock().unwrap() = Some(self.calls.add());
            }
            answer
        })
    }

    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }
}

#[tokio::test]
async fn test_allowance_after_loss_refused_write_tells_what_stands_though_ended() {
    // The record changed before the write arrived, and the host ended the wait for it: the
    // call began to write, so it tells what stands now, not that it was never made.
    let (w, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    let service = Box::pin(lost(&w, &mut payer, &mut shop)).await;
    let before = Box::pin(confirmed(&payer, &key)).await;
    let offer = Box::pin(offered(&mut payer, &key)).await;
    let ends = Arc::new(EndsAtTheBatch {
        inner: service.transport(),
        calls: WaitingCalls::default(),
        ended: std::sync::Mutex::default(),
    });
    payer.calls_give_way_to(&ends.calls);
    w.router.add(DISPATCH_ORIGIN, Arc::clone(&ends) as _);
    service.fail_next(Fault::Error {
        path: "/ops".into(),
        code: ErrorCode::Conflict,
        current: serde_json::Value::Null,
    });
    let told = confirm(&mut payer, &offer).await;
    assert!(ends.ended.lock().unwrap().take().is_some());
    let outcome = told.unwrap();
    assert_eq!(
        outcome,
        ResumeOutcome::Changed(AllowanceResume::Offered(Box::new(offer.clone())))
    );
    assert_eq!(Box::pin(confirmed(&payer, &key)).await, before);
    assert_eq!(
        confirm(&mut payer, &offer).await.unwrap(),
        ResumeOutcome::Resumed
    );
}
