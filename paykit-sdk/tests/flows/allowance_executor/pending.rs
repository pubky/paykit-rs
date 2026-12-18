//! An attempt a compaction moved into the ledger's totals as `failed` while the payment
//! method still reports it pending: it stays reserved in the lifetime amount (Paykit wire
//! 5.5, Counting), and no new attempt for its obligation is made automatically while it is
//! pending, whichever of the method's reads shows it pending (Paykit spec 7.1, No automatic
//! payment of doubtful claims; 8.3, Pending holds a failure). Another obligation still pays
//! within the remaining capacity.

use paykit_lib::periods::{AnchoredRule, PeriodRef, Recurrence, Unit};
use paykit_lib::AttemptId;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{PayOutcome, Paykit, Refusal, RequestRef};
use pubky_dispatch_client::clock::Clock;

use super::{assert_pays_under, first_grant, only_ledger};
use crate::common::{draft, request_from, World};

/// Where the pending answer comes from once the earlier attempt is compacted.
#[derive(Clone, Copy, Debug)]
enum PendingShown {
    /// The payer's complete history shows it pending while a lookup of it answers failed.
    History,
    /// The payer's complete history shows it failed while a lookup of it answers pending:
    /// the claim's check reads the lookup.
    LookupOnly,
    /// No complete history: the executor's own lookups answer it pending. While the claim
    /// shows the failure, the claim's check reads it failed first, and only the reservation's
    /// lookup after it reads it pending.
    OwnLookup,
}

/// What is paid under the Allowance.
#[derive(Clone, Copy, Debug)]
enum Paying {
    OneTime,
    Period,
}

/// What pays the obligation again: a one-time request, or the Billing Period.
struct Obligation {
    request: RequestRef,
    period: Option<PeriodRef>,
}

impl Obligation {
    async fn pay(&self, payer: &mut Paykit, key: &[u8; 32]) -> paykit_sdk::PayResult {
        match &self.period {
            None => Box::pin(payer.pay_under_allowance(&self.request, key)).await,
            Some(period) => Box::pin(payer.pay_period_under_allowance(&self.request, period)).await,
        }
    }
}

/// The obligation paid under the Allowance at `key`: a request of `value`, or the first
/// Billing Period of a subscription of `value` accepted under it.
async fn obligation(
    world: &World,
    payer: &mut Paykit,
    shop: &mut Paykit,
    key: &[u8; 32],
    paying: Paying,
    value: &str,
) -> Obligation {
    match paying {
        Paying::OneTime => {
            let request = Box::pin(request_from(
                shop,
                payer.identity(),
                draft(value, world.clock.now_ms()),
            ))
            .await;
            Box::pin(payer.receive(None)).await.unwrap();
            Obligation {
                request,
                period: None,
            }
        }
        Paying::Period => {
            let start = world.clock.now_ms() / 1_000 * 1_000;
            let schedule = Recurrence::new(
                AnchoredRule::new(start, 1, Unit::Hour).unwrap(),
                start,
                None,
            )
            .unwrap();
            let period = PeriodRef::from(schedule.periods(1).unwrap()[0]);
            let request = Box::pin(request_from(
                shop,
                payer.identity(),
                draft(value, start).with_recurrence(schedule),
            ))
            .await;
            Box::pin(payer.receive(None)).await.unwrap();
            Box::pin(payer.accept_subscription_under_allowance(&request, key))
                .await
                .unwrap();
            Box::pin(shop.receive(None)).await.unwrap();
            Obligation {
                request,
                period: Some(period),
            }
        }
    }
}

/// Pay `obligation` once, left failed by the method, then two other requests, so a
/// compaction moves the failure into the ledger's totals. Returns the failed attempt.
async fn compacted_failure(
    world: &World,
    payer: &mut Paykit,
    shop: &mut Paykit,
    key: &[u8; 32],
    obligation: &Obligation,
) -> AttemptId {
    world.rail.next(Behaviour::Hang);
    let attempt = obligation
        .pay(payer, key)
        .await
        .outcome
        .unwrap()
        .attempt_id();
    world.rail.settle(&attempt, false);
    Box::pin(payer.resume_payments()).await.unwrap();
    world.clock.advance_ms(60_001);
    for amount in ["2", "3"] {
        Box::pin(assert_pays_under(world, shop, payer, key, amount)).await;
        world.clock.advance_ms(60_001);
    }
    let (ledger, _) = only_ledger(payer).await;
    assert!(
        ledger.failed.iter().any(|item| item.attempt_id == attempt),
        "{ledger:?}"
    );
    attempt
}

async fn compacted_pending_failure_holds_its_obligation(paying: Paying, shown: PendingShown) {
    paykit_sdk::with_early_ledger_compaction(Box::pin(async {
        let case = format!("{paying:?} {shown:?}");
        let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
        world.rail.set_history_payer(payer.identity());
        let first = Box::pin(obligation(
            &world, &mut payer, &mut shop, &key, paying, "20",
        ))
        .await;
        let attempt = Box::pin(compacted_failure(
            &world, &mut payer, &mut shop, &key, &first,
        ))
        .await;
        match shown {
            PendingShown::History => {
                assert!(world.rail.hold_lookup_outcome(&attempt), "{case}");
                world.rail.report_history_pending(&attempt);
            }
            PendingShown::LookupOnly => world.rail.report_lookup_pending(&attempt),
            PendingShown::OwnLookup => {
                world.rail.set_history_payer(shop.identity());
                world.rail.report_lookup_pending_after(&attempt, 1);
            }
        }
        // Capacity remains for both: 100, of which 5 is paid and 20 reserved.
        let calls = world.rail.all_pay_calls().len();
        let journal = payer.payments().await.unwrap().len();
        let held = first.pay(&mut payer, &key).await.outcome.unwrap_err();
        assert!(
            matches!(held.refusal(), Some(Refusal::MayBePaid { .. })),
            "{case}: {held:?}"
        );
        assert_eq!(world.rail.all_pay_calls().len(), calls, "{case}");
        assert_eq!(payer.payments().await.unwrap().len(), journal, "{case}");
        // An unrelated obligation pays within the remaining capacity.
        let other = Box::pin(obligation(
            &world,
            &mut payer,
            &mut shop,
            &key,
            Paying::OneTime,
            "8",
        ))
        .await;
        let paid = other.pay(&mut payer, &key).await.outcome;
        assert!(
            matches!(paid, Ok(PayOutcome::Paid { .. })),
            "{case}: {paid:?}"
        );
        // The pending 20 stays reserved where the read the reservation counts from shows it
        // pending. A complete history that shows it failed is what the count reads, while
        // the claim's check still holds the obligation on the lookup's pending answer.
        let usage = Box::pin(payer.reconcile_allowance(&key))
            .await
            .unwrap()
            .unwrap();
        let reserved = if matches!(shown, PendingShown::LookupOnly) {
            "13"
        } else {
            "33"
        };
        assert_eq!(usage.lifetime().as_str(), reserved, "{case}");
        // Once every read answers failed, the obligation is paid again, once.
        world.rail.refresh_history_outcome(&attempt);
        world.rail.report_lookup_pending_after(&attempt, usize::MAX);
        assert!(world.rail.hold_lookup_outcome(&attempt), "{case}");
        let calls = world.rail.all_pay_calls().len();
        let paid = first.pay(&mut payer, &key).await.outcome;
        assert!(
            matches!(paid, Ok(PayOutcome::Paid { .. })),
            "{case}: {paid:?}"
        );
        assert!(first.pay(&mut payer, &key).await.outcome.is_err(), "{case}");
        assert_eq!(world.rail.all_pay_calls().len(), calls + 1, "{case}");
    }))
    .await;
}

#[tokio::test]
async fn test_allowance_compacted_pending_failure_holds_its_request() {
    for shown in [
        PendingShown::History,
        PendingShown::LookupOnly,
        PendingShown::OwnLookup,
    ] {
        Box::pin(compacted_pending_failure_holds_its_obligation(
            Paying::OneTime,
            shown,
        ))
        .await;
    }
}

#[tokio::test]
async fn test_allowance_compacted_pending_failure_holds_its_period() {
    for shown in [
        PendingShown::History,
        PendingShown::LookupOnly,
        PendingShown::OwnLookup,
    ] {
        Box::pin(compacted_pending_failure_holds_its_obligation(
            Paying::Period,
            shown,
        ))
        .await;
    }
}

#[tokio::test]
async fn test_allowance_in_flight_payment_pending_on_either_read_is_not_paid_again() {
    // A payment in flight that both the lookup and the payer's complete history show
    // pending. When one read turns failed and the other still shows it pending, the
    // obligation is still not paid again automatically, across resumes; once both answer
    // failed it is paid again, once (Paykit spec 7.1; 8.3, Pending holds a failure).
    for history_stays_pending in [true, false] {
        let case = format!("history stays pending: {history_stays_pending}");
        let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
        world.rail.set_history_payer(payer.identity());
        let first = Box::pin(obligation(
            &world,
            &mut payer,
            &mut shop,
            &key,
            Paying::OneTime,
            "20",
        ))
        .await;
        world.rail.next(Behaviour::Hang);
        let attempt = first
            .pay(&mut payer, &key)
            .await
            .outcome
            .unwrap()
            .attempt_id();
        Box::pin(payer.resume_payments()).await.unwrap();
        let calls = world.rail.all_pay_calls().len();
        assert!(first.pay(&mut payer, &key).await.outcome.is_err(), "{case}");
        if history_stays_pending {
            world.rail.report_history_pending(&attempt);
        } else {
            world.rail.report_lookup_pending(&attempt);
        }
        world.rail.settle(&attempt, false);
        for _ in 0..2 {
            let _ = Box::pin(payer.resume_payments()).await;
            let held = first.pay(&mut payer, &key).await.outcome;
            assert!(held.is_err(), "{case}: {held:?}");
            assert_eq!(world.rail.all_pay_calls().len(), calls, "{case}");
        }
        world.rail.refresh_history_outcome(&attempt);
        assert!(world.rail.hold_lookup_outcome(&attempt), "{case}");
        Box::pin(payer.resume_payments()).await.unwrap();
        let paid = first.pay(&mut payer, &key).await.outcome;
        assert!(
            matches!(paid, Ok(PayOutcome::Paid { .. })),
            "{case}: {paid:?}"
        );
        assert!(first.pay(&mut payer, &key).await.outcome.is_err(), "{case}");
        assert_eq!(world.rail.all_pay_calls().len(), calls + 1, "{case}");
    }
}
