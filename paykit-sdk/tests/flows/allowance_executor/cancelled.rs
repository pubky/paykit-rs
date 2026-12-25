//! A subscription paid under an Allowance and cancelled by the payer while one of its Billing
//! Periods is being paid (Paykit spec 8.1, "Messages that cross"; 8.2, "Ending"; 8.3): the
//! executor's reservation stays until the attempt's outcome, and `failed` releases it.

use std::sync::{mpsc, Arc};

use paykit_lib::derive::natural_key;
use paykit_lib::periods::{AnchoredRule, PeriodRef, Recurrence, Unit};
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    CommitOutcome, ExecutorDecision, ExecutorPayOptions, PayOutcome, Paykit, PaykitError, Rail,
    Refusal, RequestRef, RequestStatus, Resolution,
};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::{Fault as StoreFault, FaultStore};
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_core::claims::Outcome;

use super::{first_grant_in, repeat_without_method_history, terms};
use crate::common::{draft, request_from, World};
use crate::period_payments::{request_record, write_payer_record, StageStore};

/// An hourly subscription for 5 btc that alice's wallet accepted under its Allowance.
struct Funded {
    world: World,
    stages: Arc<StageStore>,
    payer: Paykit,
    /// Another own app that holds the subscription.
    phone: Option<Paykit>,
    /// The Allowance's record.
    key: [u8; 32],
    request: RequestRef,
    period: PeriodRef,
}

async fn funded() -> Funded {
    let stages = Arc::new(StageStore::default());
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(stages.clone(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    let start = world.clock.now_ms() / 1_000 * 1_000;
    let schedule = Recurrence::new(
        AnchoredRule::new(start, 1, Unit::Hour).unwrap(),
        start,
        None,
    )
    .unwrap();
    let period = PeriodRef::from(schedule.periods(1).unwrap()[0]);
    let request = Box::pin(request_from(
        &mut shop,
        payer.identity(),
        draft("5", start).with_recurrence(schedule),
    ))
    .await;
    Box::pin(payer.receive(None)).await.unwrap();
    Box::pin(payer.accept_subscription_under_allowance(&request, &key))
        .await
        .unwrap();
    let mut phone = Box::pin(world.wallet("phone")).await;
    Box::pin(phone.receive(None)).await.unwrap();
    Funded {
        world,
        stages,
        payer,
        phone: Some(phone),
        key,
        request,
        period,
    }
}

impl Funded {
    /// The Allowance's reservations, payments made and lifetime use.
    async fn usage(&mut self) -> (u64, u64, String) {
        let usage = Box::pin(self.payer.reconcile_allowance(&self.key))
            .await
            .unwrap()
            .expect("the Allowance's usage is known");
        (
            usage.reserved(),
            usage.spent(),
            usage.lifetime().as_str().to_owned(),
        )
    }

    async fn outcome(&mut self) -> Outcome {
        let obligation = paykit_lib::derive::request_obligation(
            self.payer.app().naming_key(),
            &self.request.payee,
            &self.request.request_hash,
            self.period.start_secs(),
        );
        let read = self.payer.app_mut().read_claim(&obligation).await.unwrap();
        read.unwrap().view.attempts.last().unwrap().outcome
    }

    /// The next batch to alice's Dispatch doesn't reach it.
    fn unreachable(&self) {
        self.world.alice.dispatch().fail_next(Fault::Unreachable {
            path: "/ops".into(),
            after: 0,
        });
    }

    /// The executor's user cancels, and the batch gets no answer; `phone` writes the request
    /// record again, its value the same, so the kept batch is refused once it is sent.
    async fn cancels_with_no_answer(&mut self, phone: &mut Paykit) {
        self.unreachable();
        let kept = Box::pin(self.payer.cancel_request(&self.request, None)).await;
        let kept = kept.unwrap_err();
        assert!(kept.kept_batch().is_some(), "{kept:?}");
        let natural = natural_key::request_record(&self.request.payee, &self.request.request_hash);
        let record = request_record(&self.world, phone, &self.request).await;
        Box::pin(write_payer_record(phone, &natural, &record)).await;
    }

    async fn status(&self) -> RequestStatus {
        self.payer.request(&self.request).await.unwrap().status
    }
}

#[tokio::test]
async fn test_executor_attempt_planned_before_a_cancellation_reserves_nothing() {
    // The phone cancels between the executor's plan and its batch: the attempt and the
    // reservation it carries fail together on the request record's version.
    let mut f = Box::pin(funded()).await;
    let (mut phone, request) = (f.phone.take().unwrap(), f.request);
    let (sent, back) = mpsc::channel();
    f.stages.on_stage("recorded", move || {
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(phone.cancel_request(&request, None))
                .unwrap();
        })
        .join()
        .unwrap();
        sent.send(()).unwrap();
    });
    let error = Box::pin(f.payer.pay_period_under_allowance(&f.request, &f.period))
        .await
        .outcome
        .unwrap_err();
    assert!(matches!(error, PaykitError::Conflict(_)), "{error:?}");
    assert!(back.try_recv().is_ok());
    assert!(f.world.rail.all_pay_calls().is_empty());
    assert_eq!(f.usage().await, (0, 0, "0".to_owned()));
    Box::pin(f.payer.receive(None)).await.unwrap();
    assert_eq!(f.status().await, RequestStatus::Cancelled);
}

#[tokio::test]
async fn test_executor_cancellation_releases_its_own_attempt_before_its_handoff() {
    let mut f = Box::pin(funded()).await;
    let waiting = Box::pin(f.payer.pay_period_under_allowance_staged(
        &f.request,
        &f.period,
        |_ctx| async { ExecutorDecision::Allow(ExecutorPayOptions::default()) },
        |_staged| async { CommitOutcome::Pending },
    ))
    .await
    .outcome
    .unwrap();
    assert!(matches!(waiting, PayOutcome::Pending { .. }), "{waiting:?}");
    assert_eq!(f.usage().await, (1, 0, "5".to_owned()));
    Box::pin(f.payer.cancel_request(&f.request, None))
        .await
        .unwrap();
    assert_eq!(f.outcome().await, Outcome::Failed);
    assert_eq!(f.usage().await, (0, 0, "0".to_owned()));
    assert!(f.world.rail.all_pay_calls().is_empty());
}

#[tokio::test]
async fn test_executor_waiting_period_marked_paid_by_its_user_spends_nothing() {
    // The period's payment waits for its go-ahead: no money moved, so its user can't mark it
    // paid here. The Allowance counts it as reserved, and its `failed` releases it (Paykit spec
    // 7.2 step 1, 8.3).
    let mut f = Box::pin(funded()).await;
    let waiting = Box::pin(f.payer.pay_period_under_allowance_staged(
        &f.request,
        &f.period,
        |_ctx| async { ExecutorDecision::Allow(ExecutorPayOptions::default()) },
        |_staged| async { CommitOutcome::Pending },
    ))
    .await
    .outcome
    .unwrap();
    let attempt = waiting.attempt_id();
    let obligation = f.payer.payments().await.unwrap()[0].obligation;
    let refused = Box::pin(f.payer.resolve_attempt(
        &obligation,
        attempt,
        Resolution::Done,
        UserConfirmed::new(),
    ))
    .await
    .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::Usage(_))),
        "{refused:?}"
    );
    assert_eq!(f.outcome().await, Outcome::Open);
    assert_eq!(f.usage().await, (1, 0, "5".to_owned()));
    Box::pin(f.payer.resolve_attempt(
        &obligation,
        attempt,
        Resolution::Failed,
        UserConfirmed::new(),
    ))
    .await
    .unwrap();
    assert_eq!(f.outcome().await, Outcome::Failed);
    assert_eq!(f.usage().await, (0, 0, "0".to_owned()));
    assert!(f.world.rail.all_pay_calls().is_empty());
}

#[tokio::test]
async fn test_executor_cancellation_keeps_the_reservation_until_the_payments_outcome() {
    // The payment is in flight at the method when the executor's user cancels: it stays
    // reserved, and only its outcome releases or spends it.
    for paid in [false, true] {
        let mut f = Box::pin(funded()).await;
        f.world.rail.next(Behaviour::Hang);
        let attempt = Box::pin(f.payer.pay_period_under_allowance(&f.request, &f.period))
            .await
            .outcome
            .unwrap()
            .attempt_id();
        Box::pin(f.payer.cancel_request(&f.request, None))
            .await
            .unwrap();
        Box::pin(f.payer.resume_payments()).await.unwrap();
        assert_eq!(f.outcome().await, Outcome::Open, "paid {paid}");
        assert_eq!(f.usage().await, (1, 0, "5".to_owned()), "paid {paid}");
        f.world.rail.settle(&attempt, paid);
        Box::pin(f.payer.resume_payments()).await.unwrap();
        let (outcome, usage) = if paid {
            (Outcome::Done, (0, 1, "5".to_owned()))
        } else {
            (Outcome::Failed, (0, 0, "0".to_owned()))
        };
        assert_eq!(f.outcome().await, outcome);
        assert_eq!(f.usage().await, usage);
        assert_eq!(f.status().await, RequestStatus::Cancelled);
        assert_eq!(f.world.rail.pay_calls(&attempt), 1);
    }
}

/// How alice cancels once the executor handed a payment off.
#[derive(Clone, Copy, Debug)]
enum Cancels {
    Executor,
    Phone,
    /// By the executor, in a batch the phone's write refuses, sent only once the resume goes
    /// on.
    Unrecorded,
}

#[tokio::test]
async fn test_executor_cancelled_subscription_isnt_handed_off_again_at_a_resume() {
    // The payment was handed off to a method that takes a repeat, and nothing tells what
    // became of it. The resume repeats it, but never once the payer cancelled, from the
    // executor or the phone or in a batch that isn't recorded yet: the attempt stays open
    // and keeps its reservation.
    for cancels in [
        None,
        Some(Cancels::Executor),
        Some(Cancels::Phone),
        Some(Cancels::Unrecorded),
    ] {
        let mut f = Box::pin(funded()).await;
        let mut phone = f.phone.take().unwrap();
        f.world.rail.next(Behaviour::Hang);
        let attempt = Box::pin(f.payer.pay_period_under_allowance(&f.request, &f.period))
            .await
            .outcome
            .unwrap()
            .attempt_id();
        // The method's history never lists it, so the resume finds no word of it.
        f.world.rail.forget_history(&attempt);
        Box::pin(phone.receive(None)).await.unwrap();
        match cancels {
            None => {}
            Some(Cancels::Executor) => {
                let cancelled = Box::pin(f.payer.cancel_request(&f.request, None)).await;
                cancelled.unwrap();
            }
            Some(Cancels::Phone) => {
                let cancelled = Box::pin(phone.cancel_request(&f.request, None)).await;
                cancelled.unwrap();
            }
            Some(Cancels::Unrecorded) => {
                f.cancels_with_no_answer(&mut phone).await;
                f.unreachable();
            }
        }
        f.world.clock.advance_ms(60_000);
        let declared = f.world.rail.declaration();
        repeat_without_method_history(&f.world);
        Box::pin(f.payer.resume_payments()).await.unwrap();
        let calls = 1 + u64::from(cancels.is_none());
        assert_eq!(f.world.rail.pay_calls(&attempt), calls, "{cancels:?}");
        if cancels.is_none() {
            continue;
        }
        Box::pin(f.payer.resume_payments()).await.unwrap();
        assert_eq!(f.world.rail.pay_calls(&attempt), 1, "{cancels:?}");
        assert_eq!(f.outcome().await, Outcome::Open, "{cancels:?}");
        assert_eq!(f.status().await, RequestStatus::Cancelled);
        f.world.rail.set_declaration(declared);
        f.world.rail.remember_history(&attempt);
        assert_eq!(f.usage().await, (1, 0, "5".to_owned()), "{cancels:?}");
    }
}

#[tokio::test]
async fn test_executor_cancellation_kept_refuses_payments_until_it_applies() {
    // The executor's user cancels, the batch gets no answer, and the phone's write makes it
    // refused later. No payment starts before the next receive, a staged one that waited
    // before its handoff is never made and frees its reservation, and that receive cancels.
    for staged in [false, true] {
        let mut f = Box::pin(funded()).await;
        let mut phone = f.phone.take().unwrap();
        let mut attempt = None;
        if staged {
            let waiting = Box::pin(f.payer.pay_period_under_allowance_staged(
                &f.request,
                &f.period,
                |_ctx| async { ExecutorDecision::Allow(ExecutorPayOptions::default()) },
                |_staged| async { CommitOutcome::Pending },
            ))
            .await
            .outcome
            .unwrap();
            attempt = Some(waiting.attempt_id());
            Box::pin(phone.receive(None)).await.unwrap();
        }
        f.cancels_with_no_answer(&mut phone).await;
        Box::pin(f.payer.flush()).await.unwrap();
        let refused = Box::pin(f.payer.pay_period_under_allowance(&f.request, &f.period))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(refused.refusal(), Some(&Refusal::Cancelled), "{refused:?}");
        if let Some(attempt) = attempt {
            let funded = Box::pin(f.payer.fund_staged_attempt(attempt)).await;
            assert!(!matches!(funded, Ok(PayOutcome::Paid { .. })), "{funded:?}");
            assert_eq!(f.outcome().await, Outcome::Failed);
        }
        assert_eq!(f.usage().await, (0, 0, "0".to_owned()), "staged {staged}");
        Box::pin(f.payer.receive(None)).await.unwrap();
        let record = request_record(&f.world, &f.payer, &f.request).await;
        assert!(record.cancellation.is_some());
        assert_eq!(f.status().await, RequestStatus::Cancelled);
        assert!(f.world.rail.all_pay_calls().is_empty());
    }
}

#[tokio::test]
async fn test_executor_cancellation_cut_off_pays_nothing_and_is_finished() {
    // The executor's process stops before or after a commit of its user's cancellation. From
    // the one that keeps the cancellation on, nothing is paid under the Allowance once the
    // executor runs again, a staged payment that waited is never made, and the next receive
    // cancels.
    let mut kept = 0;
    for stop in [
        StoreFault::StopAfter as fn(u64) -> StoreFault,
        StoreFault::StopBefore,
    ] {
        for n in 1.. {
            assert!(n < 64, "the call never finished");
            let mut f = Box::pin(funded()).await;
            let waiting = Box::pin(f.payer.pay_period_under_allowance_staged(
                &f.request,
                &f.period,
                |_ctx| async { ExecutorDecision::Allow(ExecutorPayOptions::default()) },
                |_staged| async { CommitOutcome::Pending },
            ))
            .await
            .outcome
            .unwrap();
            let app_id = f.payer.app_id();
            drop(f.payer);
            let store = Arc::new(FaultStore::new(f.stages.clone(), stop(n)));
            let (alice, clock) = (&f.world.alice, &f.world.clock);
            let loaded = f
                .world
                .load_on_clock(alice, store.clone(), app_id, clock.clone());
            let mut stopping = Box::pin(loaded).await;
            let _ = Box::pin(stopping.cancel_request(&f.request, None)).await;
            drop(stopping);
            if !store.stopped() {
                break;
            }
            let loaded = f
                .world
                .load_on_clock(alice, f.stages.clone(), app_id, clock.clone());
            f.payer = Box::pin(loaded).await;
            let left = f.payer.app().protocol_scan("paykit", b"uc/").await;
            if left.unwrap().is_empty() {
                continue;
            }
            kept += 1;
            assert_eq!(f.status().await, RequestStatus::Cancelled);
            let refused = Box::pin(f.payer.pay_period_under_allowance(&f.request, &f.period))
                .await
                .outcome
                .unwrap_err();
            assert_eq!(refused.refusal(), Some(&Refusal::Cancelled), "{refused:?}");
            let funded = Box::pin(f.payer.fund_staged_attempt(waiting.attempt_id())).await;
            assert!(!matches!(funded, Ok(PayOutcome::Paid { .. })), "{funded:?}");
            Box::pin(f.payer.receive(None)).await.unwrap();
            Box::pin(f.payer.resume_payments()).await.unwrap();
            let record = request_record(&f.world, &f.payer, &f.request).await;
            assert!(record.cancellation.is_some());
            assert_eq!(f.outcome().await, Outcome::Failed);
            assert_eq!(f.usage().await, (0, 0, "0".to_owned()));
            assert!(f.world.rail.all_pay_calls().is_empty());
        }
    }
    assert!(kept > 2, "{kept}");
}
