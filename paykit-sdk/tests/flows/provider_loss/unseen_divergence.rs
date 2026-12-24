//! A payment after a provider loss that goes by a record found divergent only by then (Paykit
//! spec 6, Divergent records). An upload can conflict with a record and leave its version as
//! it is, and an attempt that writes over the record ends the divergence at the Dispatch: the
//! wallet reads it before that attempt, so the payment waits for its user as for any
//! divergence seen before.

use std::sync::Arc;

use paykit_lib::periods::PeriodRef;
use paykit_sdk::{PayOptions, PayOutcome, Paykit, RequestRef};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_client::testing::{Fault, ScriptedDispatch};
use pubky_dispatch_core::enc::b64;

use super::billing_periods::{into, pay_over_the_doubt, with_allowances_on};
use super::floor_rewrite::{allowance, past_the_loss};
use super::{declare_loss, follow_loss, request_target};
use crate::common::{draft, request_from, store, World, HOUR_MS};
use crate::divergent::{confirm, refused_records, set_divergent, shown_paused};
use crate::period_payments::{
    by_policy, by_user, details, february, january, monthly, period_key, subscribed_to,
};

/// A wallet that has followed a provider loss, with something of bob's shop to pay.
struct AfterLoss {
    w: World,
    disk: Arc<dyn StateStore>,
    /// The service the wallet's identity moved to.
    service: Arc<ScriptedDispatch>,
    wallet: Paykit,
    request: RequestRef,
    /// An Allowance the request may be paid under.
    allowance: Option<[u8; 32]>,
    /// The Billing Period to pay, or `None` for a one-time request.
    period: Option<PeriodRef>,
}

/// How the wallet pays.
#[derive(Clone, Copy, Debug)]
enum By {
    User,
    /// The app's own policy.
    Policy,
    Allowance,
}

impl AfterLoss {
    /// A one-time request from after the loss.
    async fn one_time() -> Self {
        let w = World::new();
        let disk = store();
        // The payment method's history, which an Allowance reads.
        w.rail.set_history_payer(w.alice_id());
        let (mut wallet, mut shop) = with_allowances_on(&w, Arc::clone(&disk)).await;
        w.clock.advance_ms(60_000);
        let service = declare_loss(&w);
        follow_loss(&mut wallet).await;
        wallet.app_mut().invite(&w.bob_id()).await.unwrap();
        shop.app_mut()
            .identity_of(&w.alice_id(), true)
            .await
            .unwrap();
        let allowance = Box::pin(allowance(&mut wallet, &mut shop)).await;
        past_the_loss(&w, &wallet).await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        Self {
            w,
            disk,
            service,
            wallet,
            request,
            allowance: Some(allowance),
            period: None,
        }
    }

    /// February of a subscription the user confirmed after the loss by paying January, with
    /// details its payee sent, so the wallet holds February's own record.
    async fn period() -> Self {
        let w = World::new();
        let disk = store();
        let mut wallet = w.wallet_on("wallet", Arc::clone(&disk)).await;
        let mut shop = w.shop().await;
        let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
        w.clock.advance_ms(60_000);
        let service = declare_loss(&w);
        follow_loss(&mut wallet).await;
        let paid =
            pay_over_the_doubt(&mut wallet, &request, january(), PayOptions::default()).await;
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
        into(&w, february());
        shop.app_mut()
            .identity_of(&w.alice_id(), true)
            .await
            .unwrap();
        let until = w.clock.now_ms() + 24 * HOUR_MS;
        shop.send_period_details(&sale, details(february(), "lnbc1february", until))
            .await
            .unwrap();
        wallet.receive(None).await.unwrap();
        Self {
            w,
            disk,
            service,
            wallet,
            request,
            allowance: None,
            period: Some(february()),
        }
    }

    async fn of(period: bool) -> Self {
        if period {
            Box::pin(Self::period()).await
        } else {
            Box::pin(Self::one_time()).await
        }
    }

    /// The records the attempt writes over: the request's, and the Billing Period's own.
    fn written_over(&self) -> Vec<[u8; 32]> {
        let app = self.wallet.app();
        let request = app.record_key(&request_target(&self.request)).unwrap();
        let own = self
            .period
            .map(|period| period_key(&self.wallet, &self.request, period));
        std::iter::once(request).chain(own).collect()
    }

    async fn pay(&mut self, by: By) -> paykit_sdk::Result<PayOutcome> {
        let (wallet, request, options) = (&mut self.wallet, &self.request, PayOptions::default());
        let paid = match (self.period, by) {
            (Some(period), By::User) => return by_user(wallet, request, period, options).await,
            (Some(period), By::Policy) => return by_policy(wallet, request, period).await,
            (None, By::User) => Box::pin(wallet.pay_request(request, options)).await,
            (None, By::Policy) => {
                Box::pin(wallet.pay_request_automatically(request, options)).await
            }
            (_, By::Allowance) => {
                let key = self.allowance.expect("an Allowance");
                Box::pin(wallet.pay_under_allowance(request, &key)).await
            }
        };
        paid.outcome
    }

    /// An upload conflicts with `record` at the service, and its version stays as it is.
    fn upload_conflicts(&self, record: [u8; 32]) {
        self.service
            .make_divergent([0x5a; 16], record, [7; 32])
            .unwrap();
    }

    /// The wallet's app starts again, from what it kept.
    async fn started_again(self) -> Self {
        let app_id = self.wallet.app_id();
        drop(self.wallet);
        let disk = Arc::clone(&self.disk);
        let clock = Arc::clone(&self.w.clock);
        let wallet = Box::pin(self.w.load_on_clock(&self.w.alice, disk, app_id, clock)).await;
        Self { wallet, ..self }
    }

    /// The payments made by now, and the attempts the wallet knows of.
    async fn made(&self) -> (usize, usize) {
        let calls = self.w.rail.all_pay_calls().len();
        (calls, self.wallet.payments().await.unwrap().len())
    }
}

/// The payment is refused before its attempt, for each record that attempt would write over,
/// and the record stays paused: also once a newer write has cleared its view before the next
/// receive, and over a restart.
async fn stops_before_the_attempt(period: bool, by: By) {
    let records = AfterLoss::of(period).await.written_over().len();
    for nth in 0..records {
        let mut after = AfterLoss::of(period).await;
        let record = after.written_over()[nth];
        let before = after.made().await;
        after.upload_conflicts(record);
        let refused = after.pay(by).await.expect_err("divergent");
        assert_eq!(
            refused_records(&refused),
            vec![(record, true, true)],
            "record {nth}"
        );
        assert_eq!(after.made().await, before, "record {nth}");

        set_divergent(&after.disk, &after.wallet, &record, false);
        let mut after = after.started_again().await;
        assert!(shown_paused(&after.wallet, &record).await, "record {nth}");
        let refused = after.pay(by).await.expect_err("still paused");
        assert_eq!(
            refused_records(&refused),
            vec![(record, true, false)],
            "record {nth}"
        );
        assert_eq!(after.made().await, before, "record {nth}");
    }
}

/// The user confirms the record found divergent: the payment goes over that divergence, which
/// the read before the attempt shows again, and asks nothing more.
async fn goes_once_confirmed(period: bool) {
    let records = AfterLoss::of(period).await.written_over().len();
    for nth in 0..records {
        let mut after = AfterLoss::of(period).await;
        let record = after.written_over()[nth];
        let (calls, _) = after.made().await;
        after.upload_conflicts(record);
        after.pay(By::User).await.expect_err("divergent");
        confirm(&mut after.wallet, &record).await.unwrap();
        let paid = after.pay(By::User).await;
        assert!(
            matches!(paid, Ok(PayOutcome::Paid { .. })),
            "record {nth}: {paid:?}"
        );
        assert_eq!(after.made().await.0, calls + 1, "record {nth}");
    }
}

/// Each record the attempt writes over is read once before it. A read that fails is the
/// payment's error, with no attempt written, and the next try pays.
async fn reads_before_the_attempt(period: bool, by: By) {
    let records = AfterLoss::of(period).await.written_over().len();
    for nth in 0..records {
        let mut after = AfterLoss::of(period).await;
        let path = format!("/records/{}", b64(&after.written_over()[nth]));
        let before = after.made().await;
        after.service.fail_next(Fault::Unreachable {
            path: path.clone(),
            after: 0,
        });
        let failed = after.pay(by).await;
        assert!(failed.is_err(), "record {nth}: {failed:?}");
        assert_eq!(after.made().await, before, "record {nth}");

        let from = after.w.router.log().len();
        let paid = after.pay(by).await;
        assert!(
            matches!(paid, Ok(PayOutcome::Paid { .. })),
            "record {nth}: {paid:?}"
        );
        let log = after.w.router.log().split_off(from);
        let attempt = log.iter().position(|line| line.contains("/ops")).unwrap();
        let read = |line: &&String| line.starts_with("GET") && line.contains(&path);
        assert_eq!(
            log[..attempt].iter().filter(read).count(),
            1,
            "record {nth}: {log:?}"
        );
    }
}

#[tokio::test]
async fn test_unseen_divergence_stops_a_request_paid_by_hand() {
    Box::pin(stops_before_the_attempt(false, By::User)).await;
}

#[tokio::test]
async fn test_unseen_divergence_stops_a_request_paid_under_an_allowance() {
    Box::pin(stops_before_the_attempt(false, By::Allowance)).await;
}

#[tokio::test]
async fn test_unseen_divergence_stops_a_billing_period_paid_by_hand() {
    Box::pin(stops_before_the_attempt(true, By::User)).await;
}

#[tokio::test]
async fn test_unseen_divergence_stops_a_billing_period_paid_automatically() {
    Box::pin(stops_before_the_attempt(true, By::Policy)).await;
}

#[tokio::test]
async fn test_unseen_divergence_holds_a_request_paid_by_the_apps_policy() {
    // This attempt writes nothing over the request's record, so its divergence is read before
    // the handoff: the payment method isn't called, and the record stays paused.
    let mut after = Box::pin(AfterLoss::one_time()).await;
    let record = after.written_over()[0];
    after.upload_conflicts(record);
    let held = after.pay(By::Policy).await;
    assert!(matches!(held, Ok(PayOutcome::Pending { .. })), "{held:?}");
    set_divergent(&after.disk, &after.wallet, &record, false);
    let mut after = after.started_again().await;
    assert!(shown_paused(&after.wallet, &record).await);
    after.wallet.resume_payments().await.unwrap();
    let refused = after.pay(By::Policy).await.expect_err("still paused");
    assert_eq!(refused_records(&refused), vec![(record, true, false)]);
    assert_eq!(after.made().await.0, 0);
}

#[tokio::test]
async fn test_unseen_divergence_confirmed_lets_a_request_go_by_hand() {
    Box::pin(goes_once_confirmed(false)).await;
}

#[tokio::test]
async fn test_unseen_divergence_confirmed_lets_a_billing_period_go_by_hand() {
    Box::pin(goes_once_confirmed(true)).await;
}

#[tokio::test]
async fn test_unseen_divergence_request_record_read_once_before_the_attempt() {
    for by in [By::User, By::Allowance] {
        Box::pin(reads_before_the_attempt(false, by)).await;
    }
}

#[tokio::test]
async fn test_unseen_divergence_billing_period_records_read_once_before_the_attempt() {
    for by in [By::User, By::Policy] {
        Box::pin(reads_before_the_attempt(true, by)).await;
    }
}
