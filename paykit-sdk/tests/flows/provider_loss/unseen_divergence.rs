//! A payment or an acceptance after a provider loss that goes by a record found divergent only
//! by then (Paykit spec 6, Divergent records). An upload can conflict with a record and leave
//! its version as it is, and an attempt or an answer that writes over the record ends the
//! divergence at the Dispatch: the wallet reads it before that write, so the payment or the
//! acceptance waits for its user as for any divergence seen before.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::history::MOVED_AFTER_MS;
use paykit_lib::periods::PeriodRef;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AppScopes, CommitOutcome, PayOptions, PayOutcome, PayeeStatus, Paykit, PaykitError,
    ReceiptDetails, Refusal, RequestRef, UnrequestedPayment,
};
use pubky_dispatch_client::app::{
    AppError, AppEvent, Collection as DispatchCollection, KeptReason, RecordRead, RecordTarget,
    UserConfirmed,
};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::error::{StoreError, TransportError};
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_client::testing::{Fault, Router, ScriptedDispatch};
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport};
use pubky_dispatch_core::enc::b64;

use super::billing_periods::{into, pay_over_the_doubt, with_allowances_on};
use super::floor_rewrite::{accepted_allowance, allowance, past_the_loss};
use super::{declare_loss, follow_loss, request_target, NEXT_SECRET};
use crate::common::{
    btc, draft, request_from, sign_again, store, FailingRecordReads, ReadHook, World, HOUR_MS,
};
use crate::credit_once::{selling, EarlierAnswer};
use crate::divergent::{
    confirm, confirm_refused, refused_records, set_divergent, set_divergent_for, shown_paused,
};
use crate::over_a_delete::{moved_away, moved_away_by};
use crate::period_payments::{
    by_policy, by_user, details, february, january, monthly, natural_target, period_natural,
    requested, subscribed_to,
};
use crate::periods::{period_proof, writes_value};
use crate::single_use_lists::reserved;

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
    fn targets(&self) -> Vec<RecordTarget> {
        let own = self
            .period
            .map(|period| natural_target(&period_natural(&self.request, period)));
        std::iter::once(request_target(&self.request))
            .chain(own)
            .collect()
    }

    fn written_over(&self) -> Vec<[u8; 32]> {
        let app = self.wallet.app();
        let key = |target| app.record_key(target).unwrap();
        self.targets().iter().map(key).collect()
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
        self.another_upload_conflicts(record, 7);
    }

    fn another_upload_conflicts(&self, record: [u8; 32], upload: u8) {
        self.service
            .make_divergent([0x5a; 16], record, [upload; 32])
            .unwrap();
    }

    /// Another read of the wallet's shows the `nth` record, and no receive follows it.
    async fn another_read(&mut self, nth: usize) {
        let target = &self.targets()[nth];
        self.wallet
            .app_mut()
            .read_record_fresh(target)
            .await
            .unwrap();
        let record = self.written_over()[nth];
        let held = self.wallet.app().shared_record(&record).await.unwrap();
        assert!(held.unwrap().divergent);
    }

    /// A newer write of the `nth` record ends its divergence, here and at the service.
    async fn written_again(&mut self, nth: usize) {
        let (target, record) = (&self.targets()[nth], self.written_over()[nth]);
        let held = self.wallet.app().shared_record(&record).await.unwrap();
        let value = held.unwrap().content.value().unwrap().to_vec();
        writes_value(&mut self.wallet, target, &value).await;
        let held = self.wallet.app().shared_record(&record).await.unwrap();
        assert!(!held.unwrap().divergent);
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

    /// The read of this load that an automatic payment waits for (Paykit spec 8.1), after which
    /// the view of `record` shows no divergence.
    async fn read_since_the_load(&mut self, record: &[u8; 32]) {
        Box::pin(self.wallet.receive(None)).await.unwrap();
        set_divergent(&self.disk, &self.wallet, record, false);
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
        if !matches!(by, By::User) {
            after.read_since_the_load(&record).await;
        }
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

/// The user confirms the record found divergent, by the payment's own read or by another one
/// before it: the payment goes over that divergence, which its read shows again, and no
/// receive asks about it again, before the payment or after it.
async fn goes_once_confirmed(period: bool) {
    let records = AfterLoss::of(period).await.written_over().len();
    for (nth, read_before) in (0..records).flat_map(|nth| [(nth, false), (nth, true)]) {
        let of = format!("record {nth}, read before {read_before}");
        let mut after = AfterLoss::of(period).await;
        let record = after.written_over()[nth];
        let (calls, _) = after.made().await;
        after.upload_conflicts(record);
        if read_before {
            after.another_read(nth).await;
        }
        let refused = after.pay(By::User).await.expect_err("divergent");
        assert_eq!(
            refused_records(&refused),
            vec![(record, true, true)],
            "{of}"
        );
        confirm(&mut after.wallet, &record).await.unwrap();
        // With the payment's own read, a receive comes first; with another one, the payment.
        if !read_before {
            after.wallet.receive(None).await.unwrap();
            assert!(!shown_paused(&after.wallet, &record).await, "{of}");
        }
        let paid = after.pay(By::User).await;
        assert!(
            matches!(paid, Ok(PayOutcome::Paid { .. })),
            "{of}: {paid:?}"
        );
        assert_eq!(after.made().await.0, calls + 1, "{of}");
        after.wallet.receive(None).await.unwrap();
        assert!(!shown_paused(&after.wallet, &record).await, "{of}");
    }
}

/// The user confirms one divergence, a later view shows it ended, and another upload then
/// conflicts with the same write: the confirmation was of the first, so the user is asked again.
async fn asks_again_about_a_later_one(period: bool) {
    let mut after = AfterLoss::of(period).await;
    let record = after.written_over()[0];
    let (calls, _) = after.made().await;
    after.upload_conflicts(record);
    after.pay(By::User).await.expect_err("divergent");
    confirm(&mut after.wallet, &record).await.unwrap();
    after.wallet.receive(None).await.unwrap();
    set_divergent(&after.disk, &after.wallet, &record, false);
    after.another_upload_conflicts(record, 8);
    let refused = after.pay(By::User).await.expect_err("a later divergence");
    assert_eq!(refused_records(&refused), vec![(record, true, true)]);
    assert_eq!(after.made().await.0, calls);
    confirm(&mut after.wallet, &record).await.unwrap();
    let paid = after.pay(By::User).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
}

/// Another read shows the record divergent, and a newer write ends that before the next
/// receive: the payment method isn't called, and the record waits for its user.
async fn counts_once_written_again(period: bool, by: By) {
    let records = AfterLoss::of(period).await.written_over().len();
    for nth in 0..records {
        let mut after = AfterLoss::of(period).await;
        let record = after.written_over()[nth];
        let (calls, _) = after.made().await;
        after.upload_conflicts(record);
        after.another_read(nth).await;
        after.written_again(nth).await;
        assert!(!shown_paused(&after.wallet, &record).await, "record {nth}");
        let refused = after.pay(by).await.expect_err("divergent before");
        assert_eq!(
            refused_records(&refused),
            vec![(record, true, false)],
            "record {nth}"
        );
        assert!(shown_paused(&after.wallet, &record).await, "record {nth}");
        assert_eq!(after.made().await.0, calls, "record {nth}");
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
    after.read_since_the_load(&record).await;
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
async fn test_unseen_divergence_confirmed_for_a_request_asks_again_about_a_later_one() {
    Box::pin(asks_again_about_a_later_one(false)).await;
}

#[tokio::test]
async fn test_unseen_divergence_confirmed_for_a_billing_period_asks_again_about_a_later_one() {
    Box::pin(asks_again_about_a_later_one(true)).await;
}

#[tokio::test]
async fn test_unseen_divergence_confirmed_from_the_list_asks_nothing_more() {
    // Another read shows the record divergent, and the host lists it before any payment has
    // paused it: the user confirms it there, and neither a payment nor a receive asks again.
    let mut after = Box::pin(AfterLoss::one_time()).await;
    let record = after.written_over()[0];
    after.upload_conflicts(record);
    after.another_read(0).await;
    confirm(&mut after.wallet, &record).await.unwrap();
    let paid = after.pay(By::User).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    assert_eq!(after.made().await.0, 1);
    after.wallet.receive(None).await.unwrap();
    assert!(!shown_paused(&after.wallet, &record).await);
}

#[tokio::test]
async fn test_unseen_divergence_since_the_record_was_shown_refuses_its_confirmation() {
    // The user is shown a record whose divergence a newer write has ended. Another upload then
    // conflicts with that same write: the user hasn't seen that one, so the confirmation is
    // refused, and one of the record as shown again lets the payment go.
    let mut after = Box::pin(AfterLoss::one_time()).await;
    let record = after.written_over()[0];
    after.upload_conflicts(record);
    after.another_read(0).await;
    after.written_again(0).await;
    let refused = after.pay(By::User).await.expect_err("divergent before");
    let Some(Refusal::Divergent { records }) = refused.refusal() else {
        panic!("{refused:?}")
    };
    let shown = records[0].clone();
    assert!(shown.paused && !shown.divergent, "{shown:?}");
    after.another_upload_conflicts(record, 8);
    after.another_read(0).await;
    let confirmed = after
        .wallet
        .confirm_divergent(&shown, UserConfirmed::new())
        .await;
    assert!(
        matches!(confirmed, Err(PaykitError::Conflict(_))),
        "{confirmed:?}"
    );
    let refused = after.pay(By::User).await.expect_err("not confirmed");
    assert_eq!(refused_records(&refused), vec![(record, true, true)]);
    assert_eq!(after.made().await.0, 0);
    confirm(&mut after.wallet, &record).await.unwrap();
    let paid = after.pay(By::User).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
}

#[tokio::test]
async fn test_unseen_divergence_after_a_confirmed_one_refuses_the_earlier_confirmation() {
    // The user confirms a record shown once its divergence has ended, and its mark goes. Another
    // upload then conflicts with that same write, a read shows it, and it ends with no newer
    // write: the version is the one shown, and the user hasn't seen this divergence.
    let mut after = Box::pin(AfterLoss::one_time()).await;
    let record = after.written_over()[0];
    after.upload_conflicts(record);
    after.another_read(0).await;
    after.written_again(0).await;
    let refused = after.pay(By::User).await.expect_err("divergent before");
    let Some(Refusal::Divergent { records }) = refused.refusal() else {
        panic!("{refused:?}")
    };
    let shown = records[0].clone();
    assert!(shown.paused && !shown.divergent, "{shown:?}");
    let confirmation = UserConfirmed::new();
    let confirmed = after.wallet.confirm_divergent(&shown, confirmation).await;
    confirmed.unwrap();
    after.wallet.receive(None).await.unwrap();
    assert!(after.wallet.divergent_records().await.unwrap().is_empty());

    after.another_upload_conflicts(record, 8);
    after.another_read(0).await;
    set_divergent(&after.disk, &after.wallet, &record, false);
    let held = after.wallet.app().shared_record(&record).await.unwrap();
    assert_eq!(Some(held.unwrap().version), shown.version);
    let confirmation = UserConfirmed::new();
    let confirmed = after.wallet.confirm_divergent(&shown, confirmation).await;
    let error = confirmed.expect_err("a later divergence");
    assert_eq!(error.refusal(), Some(&Refusal::NotFound));
    let refused = after.pay(By::User).await.expect_err("not confirmed");
    assert_eq!(refused_records(&refused), vec![(record, true, false)]);
    assert_eq!(after.made().await.0, 0);
}

#[tokio::test]
async fn test_unseen_divergence_ended_twice_at_the_write_shown_divergent() {
    let mut after = Box::pin(AfterLoss::one_time()).await;
    let record = after.written_over()[0];
    let target = request_target(&after.request);
    let id = after.wallet.app_id();
    drop(after.wallet);
    let reads = Arc::new(DivergenceEnds {
        inner: Arc::clone(&after.w.router),
        ended: AtomicBool::new(false),
    });
    let w = &after.w;
    let loaded = w.load_with_transport(&w.alice, after.disk.clone(), id, reads.clone());
    after.wallet = Box::pin(loaded).await;
    let ended = async |wallet: &mut Paykit| {
        reads.ended.store(true, Ordering::SeqCst);
        let read = wallet.app_mut().read_record_fresh(&target).await.unwrap();
        let RecordRead::Fresh(held) = read else {
            panic!("{read:?}");
        };
        assert!(!held.divergent);
        held.version
    };
    after.upload_conflicts(record);
    after.another_read(0).await;
    let wallet = &mut after.wallet;
    let shown = wallet.divergent_records().await.unwrap().pop().unwrap();
    assert!(shown.divergent && shown.record == record);
    wallet
        .confirm_divergent(&shown, UserConfirmed::new())
        .await
        .unwrap();
    assert_eq!(Some(ended(wallet).await), shown.version);
    wallet.receive(None).await.unwrap();
    let marks = wallet.app().protocol_scan("paykit", b"dv/").await.unwrap();
    assert!(marks.is_empty());

    // The second divergence ends at the same write, before a receive takes its report.
    reads.ended.store(false, Ordering::SeqCst);
    after.another_upload_conflicts(record, 8);
    after.another_read(0).await;
    let wallet = &mut after.wallet;
    assert_eq!(Some(ended(wallet).await), shown.version);
    let waiting = wallet.app_mut().pending_duty_events().await.unwrap();
    assert!(waiting.iter().any(|duty| {
        matches!(&duty.event, AppEvent::RecordDivergent { key, .. } if *key == record)
    }));
    let error = wallet
        .confirm_divergent(&shown, UserConfirmed::new())
        .await
        .unwrap_err();
    assert_eq!(error.refusal(), Some(&Refusal::NotFound));
    let refused = after.pay(By::User).await.expect_err("not confirmed");
    assert_eq!(refused_records(&refused), vec![(record, true, false)]);
    assert!(shown_paused(&after.wallet, &record).await);
    assert_eq!(after.made().await.0, 0);
}

#[tokio::test]
async fn test_unseen_divergence_ended_before_the_payment_stops_a_request() {
    for by in [By::User, By::Policy, By::Allowance] {
        Box::pin(counts_once_written_again(false, by)).await;
    }
}

#[tokio::test]
async fn test_unseen_divergence_ended_before_the_payment_stops_a_billing_period() {
    for by in [By::User, By::Policy] {
        Box::pin(counts_once_written_again(true, by)).await;
    }
}

#[tokio::test]
async fn test_unseen_divergence_shown_while_an_attempt_waits_stops_its_funding() {
    // A resume is the first to show the record divergent, and a newer write ends that before
    // the next receive: the waiting attempt isn't funded until the user has confirmed.
    let mut after = Box::pin(AfterLoss::one_time()).await;
    let record = after.written_over()[0];
    let options = PayOptions::default().with_orphan_after_s(2 * 86_400);
    let staged = after
        .wallet
        .pay_request_staged(&after.request, options, |_| async {
            CommitOutcome::Pending
        });
    let waiting = Box::pin(staged).await.outcome;
    let Ok(PayOutcome::Pending { attempt_id, .. }) = waiting else {
        panic!("not waiting: {waiting:?}");
    };
    after.upload_conflicts(record);
    after.wallet.resume_payments().await.unwrap();
    let held = after.wallet.app().shared_record(&record).await.unwrap();
    assert!(held.unwrap().divergent);
    after.written_again(0).await;
    let funded = after.wallet.fund_staged_attempt(attempt_id).await;
    assert!(
        matches!(funded, Ok(PayOutcome::Pending { .. })),
        "{funded:?}"
    );
    assert!(shown_paused(&after.wallet, &record).await);
    assert_eq!(after.made().await.0, 0);

    confirm(&mut after.wallet, &record).await.unwrap();
    let funded = after.wallet.fund_staged_attempt(attempt_id).await;
    assert!(matches!(funded, Ok(PayOutcome::Paid { .. })), "{funded:?}");
    assert_eq!(after.made().await.0, 1);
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

/// A wallet that has followed a provider loss, beside another own app that has, with a Private
/// Payment List of bob's shop from after the loss, whose one endpoint can be paid once.
struct SingleUse {
    w: World,
    service: Arc<ScriptedDispatch>,
    wallet: Paykit,
    phone: Paykit,
    /// The payer's record of the list, and its key.
    target: RecordTarget,
    record: [u8; 32],
}

async fn pays_from_the_list(w: &World, wallet: &mut Paykit) -> paykit_sdk::Result<PayOutcome> {
    let payment = UnrequestedPayment::new(w.bob_id(), btc("1"));
    Box::pin(wallet.pay_without_request(payment)).await.outcome
}

impl SingleUse {
    async fn after_a_loss() -> Self {
        let w = World::new();
        let transport = w.router.clone();
        Self::through(w, store(), transport).await
    }

    async fn through(w: World, disk: Arc<dyn StateStore>, transport: Arc<dyn Transport>) -> Self {
        let scopes = paykit_sdk::AppScopes::new().pay().build().unwrap();
        let mut wallet = w
            .join_through(
                &w.alice,
                "wallet",
                scopes,
                Default::default(),
                disk,
                transport,
            )
            .await;
        wallet.app_mut().invite(&w.bob_id()).await.unwrap();
        let mut phone = w.wallet("phone").await;
        let mut shop = w.shop().await;
        w.clock.advance_ms(60_000);
        let service = declare_loss(&w);
        for app in [&mut wallet, &mut phone] {
            follow_loss(app).await;
            app.app_mut().invite(&w.bob_id()).await.unwrap();
        }
        past_the_loss(&w, &wallet).await;
        shop.app_mut()
            .identity_of(&w.alice_id(), true)
            .await
            .unwrap();
        shop.app_mut().invite(&w.alice_id()).await.unwrap();
        shop.publish_list_to(w.alice_id(), reserved("lno1once"))
            .await
            .unwrap();
        for app in [&mut wallet, &mut phone] {
            app.receive(None).await.unwrap();
        }
        let lists = Collection::PaymentLists;
        let target = RecordTarget::new(
            DispatchCollection::new(lists.name(), lists.fixed_policy()),
            &natural_key::payment_list(&w.bob_id(), &shop.app_id()),
        );
        let record = wallet.app().record_key(&target).unwrap();
        Self {
            w,
            service,
            wallet,
            phone,
            target,
            record,
        }
    }

    fn upload_conflicts(&self) {
        self.service
            .make_divergent([0x5a; 16], self.record, [7; 32])
            .unwrap();
    }

    /// The payments the method was asked for, and the batches the service was sent.
    fn made(&self) -> (usize, usize) {
        let log = self.w.router.log();
        let batches = log.iter().filter(|line| line.contains("/ops")).count();
        (self.w.rail.all_pay_calls().len(), batches)
    }

    async fn pay(&mut self) -> paykit_sdk::Result<PayOutcome> {
        pays_from_the_list(&self.w, &mut self.wallet).await
    }

    async fn pays_once_confirmed(&mut self) {
        confirm(&mut self.wallet, &self.record).await.unwrap();
        let paid = self.pay().await;
        assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    }
}

#[tokio::test]
async fn test_unseen_divergence_stops_a_payment_that_uses_up_a_list() {
    // The attempt marks the endpoint used, over the list's record, whose upload may hold that
    // it was used or withdrawn before (Paykit spec 8.4).
    let mut list = Box::pin(SingleUse::after_a_loss()).await;
    let record = list.record;
    let before = list.made();
    list.upload_conflicts();
    let refused = list.pay().await.expect_err("divergent");
    assert_eq!(refused_records(&refused), vec![(record, true, true)]);
    assert_eq!(list.made(), before);
    list.pays_once_confirmed().await;
}

#[tokio::test]
async fn test_unseen_divergence_ended_before_the_payment_pauses_its_list() {
    // Another read shows the list's record divergent, and that ends before the next receive:
    // the list is paused as the payment selects it.
    let mut list = Box::pin(SingleUse::after_a_loss()).await;
    let record = list.record;
    let before = list.made();
    list.upload_conflicts();
    let read = list.wallet.app_mut().read_record_fresh(&list.target).await;
    let RecordRead::Fresh(held) = read.unwrap() else {
        panic!("not read")
    };
    assert!(held.divergent);
    let value = held.content.value().unwrap().to_vec();
    writes_value(&mut list.wallet, &list.target, &value).await;
    let before = (before.0, before.1 + 1);
    assert_eq!(list.made(), before, "the newer write alone");
    let refused = list.pay().await.expect_err("divergent before");
    assert_eq!(refused_records(&refused), vec![(record, true, false)]);
    assert_eq!(list.made(), before);
    list.pays_once_confirmed().await;
}

#[tokio::test]
async fn test_unseen_divergence_list_used_by_another_app_is_not_paid_to() {
    // Another own app has used the endpoint since the wallet read the list: the read before the
    // attempt shows it, and no attempt is sent.
    let mut list = Box::pin(SingleUse::after_a_loss()).await;
    let paid = pays_from_the_list(&list.w, &mut list.phone).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    let before = list.made();
    let refused = list.pay().await.expect_err("used up");
    assert!(matches!(refused, PaykitError::Conflict(_)), "{refused:?}");
    assert_eq!(list.made(), before);
}

#[tokio::test]
async fn test_unseen_divergence_overtaken_list_read_waits_for_another_read() {
    let w = World::new();
    let reads = EarlierAnswer::new(&w, NEXT_SECRET);
    let mut list = Box::pin(SingleUse::through(w, store(), reads.clone())).await;
    *reads.path.lock().unwrap() = Some(format!("/records/{}", b64(&list.record)));
    // Keep the answer from before the wallet wrote the same list again (Dispatch spec 10.3).
    crate::periods::rewrites(&mut list.wallet, &list.target).await;
    reads.overtaken.store(true, Ordering::SeqCst);
    let read = list
        .wallet
        .app_mut()
        .read_record_fresh(&list.target)
        .await
        .unwrap();
    assert!(
        matches!(
            read,
            RecordRead::Kept {
                reason: KeptReason::Overtaken { .. },
                ..
            }
        ),
        "{read:?}"
    );
    let before = list.made();
    reads.overtaken.store(true, Ordering::SeqCst);
    let error = list.pay().await.unwrap_err();
    assert!(
        matches!(error.refusal(), Some(Refusal::DispatchUnavailable(_))),
        "{error:?}"
    );
    assert_eq!(list.made(), before);
    assert!(matches!(list.pay().await, Ok(PayOutcome::Paid { .. })));
}

#[tokio::test]
async fn test_unseen_divergence_list_read_store_failure_precedes_the_pause() {
    let w = World::new();
    let reads = Arc::new(ReadHook::new(w.router.clone()));
    let disk = Arc::new(FailingRecordReads::default());
    let store: Arc<dyn StateStore> = disk.clone();
    let mut list = Box::pin(SingleUse::through(w, disk.clone(), reads.clone())).await;
    let record = list.record;
    let id = list.wallet.app_id();
    let path = format!("/records/{}", b64(&record));
    let before = list.made();
    // The view changes after selection. Only a failure of the client itself comes
    // before the pause, even when the Dispatch refuses the read.
    for fail in [true, false] {
        list.service.fail_next(Fault::Error {
            path: path.clone(),
            code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
            current: serde_json::Value::Null,
        });
        let failing = disk.clone();
        let view = store.clone();
        reads.after_read(&path, move || {
            set_divergent_for(&view, &id, &record, true);
            if fail {
                failing.fail_nth(1);
            }
        });
        let error = list.pay().await.unwrap_err();
        assert!(reads.fired());
        if fail {
            assert!(
                matches!(
                    error,
                    PaykitError::Client(AppError::Store(StoreError::Unavailable))
                ),
                "{error:?}"
            );
            set_divergent(&store, &list.wallet, &record, false);
        } else {
            assert_eq!(refused_records(&error), vec![(record, true, true)]);
        }
        assert_eq!(list.made(), before);
    }
}

#[tokio::test]
async fn test_unseen_divergence_list_read_once_before_the_attempt() {
    // A read that fails is the payment's error, with no attempt sent, and the next try pays.
    let mut list = Box::pin(SingleUse::after_a_loss()).await;
    let path = format!("/records/{}", b64(&list.record));
    let before = list.made();
    list.service.fail_next(Fault::Unreachable {
        path: path.clone(),
        after: 0,
    });
    let failed = list.pay().await;
    assert!(failed.is_err(), "{failed:?}");
    assert_eq!(list.made(), before);
    let from = list.w.router.log().len();
    let paid = list.pay().await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    let log = list.w.router.log().split_off(from);
    let attempt = log.iter().position(|line| line.contains("/ops")).unwrap();
    let read = |line: &&String| line.starts_with("GET") && line.contains(&path);
    assert_eq!(log[..attempt].iter().filter(read).count(), 1, "{log:?}");
}

/// The client saw each divergence, then stopped before Paykit took the reports.
async fn duty_scans_at_load(count: usize) -> usize {
    let w = World::new();
    let disk = Arc::new(FailingRecordReads::default());
    let mut wallet = w.wallet_on("wallet", disk.clone()).await;
    let mut shop = w.shop().await;
    let mut targets = Vec::new();
    for _ in 0..count {
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        targets.push(request_target(&request));
    }
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(60_000);
    let service = declare_loss(&w);
    follow_loss(&mut wallet).await;
    let mut records = Vec::new();
    for target in targets {
        let key = wallet.app().record_key(&target).unwrap();
        service.make_divergent([0x5a; 16], key, [7; 32]).unwrap();
        wallet.app_mut().read_record_fresh(&target).await.unwrap();
        assert!(
            wallet
                .app()
                .shared_record(&key)
                .await
                .unwrap()
                .unwrap()
                .divergent
        );
        records.push(key);
    }
    let id = wallet.app_id();
    drop(wallet);
    disk.take_duty_scans();
    let wallet = w
        .load_on_clock(&w.alice, disk.clone(), id, w.clock.clone())
        .await;
    let scans = disk.take_duty_scans();
    // A divergent view alone would show a pause. Each mark must also have taken its report.
    let marks = wallet.app().protocol_scan("paykit", b"dv/").await.unwrap();
    assert_eq!(marks.len(), count);
    for (_, value) in marks {
        let mark: serde_json::Value = serde_json::from_slice(&value).unwrap();
        assert!(mark["d"]["event"].is_string());
    }
    for key in records {
        assert!(shown_paused(&wallet, &key).await);
    }
    scans
}

#[tokio::test]
async fn test_load_lists_duty_events_a_fixed_number_of_times() {
    let scans = duty_scans_at_load(3).await;
    assert!(scans > 0);
    assert_eq!(duty_scans_at_load(6).await, scans);
}

/// A subscription bob's shop asks for after a provider loss, which the wallet has read, with
/// the wallet's record of it.
async fn asked_to_subscribe() -> (Arc<ScriptedDispatch>, Paykit, Paykit, RequestRef, [u8; 32]) {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.clock.advance_ms(60_000);
    let service = declare_loss(&w);
    follow_loss(&mut wallet).await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    shop.app_mut()
        .identity_of(&w.alice_id(), true)
        .await
        .unwrap();
    let request = requested(&w, &mut shop, &mut wallet, monthly()).await;
    let app = wallet.app();
    let record = app.record_key(&request_target(&request)).unwrap();
    (service, wallet, shop, request, record)
}

/// Whether the shop holds the acceptance of the one subscription it asked for.
async fn accepted_at(shop: &mut Paykit) -> bool {
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    sales[0].status == PayeeStatus::Accepted
}

#[tokio::test]
async fn test_unseen_divergence_stops_a_subscription_accepted_by_hand() {
    // The upload may hold that the payee cancelled it, and the acceptance writes over it.
    let (service, mut wallet, mut shop, request, record) = asked_to_subscribe().await;
    service.make_divergent([0x5a; 16], record, [7; 32]).unwrap();
    let refused = wallet.accept_subscription(&request).await.unwrap_err();
    assert_eq!(refused_records(&refused), vec![(record, true, true)]);
    assert!(!accepted_at(&mut shop).await);
    confirm(&mut wallet, &record).await.unwrap();
    wallet.accept_subscription(&request).await.unwrap();
    assert!(accepted_at(&mut shop).await);
}

#[tokio::test]
async fn test_unseen_divergence_failed_subscription_read_precedes_the_pause() {
    let (service, mut wallet, mut shop, request, record) = asked_to_subscribe().await;
    service.make_divergent([0x5a; 16], record, [7; 32]).unwrap();
    let refused = wallet.accept_subscription(&request).await.unwrap_err();
    assert_eq!(refused_records(&refused), vec![(record, true, true)]);
    service.fail_next(Fault::Unreachable {
        path: format!("/records/{}", b64(&record)),
        after: 0,
    });
    let error = wallet.accept_subscription(&request).await.unwrap_err();
    assert!(
        matches!(error.refusal(), Some(Refusal::DispatchUnavailable(_))),
        "{error:?}"
    );
    assert!(!accepted_at(&mut shop).await);
    let refused = wallet.accept_subscription(&request).await.unwrap_err();
    assert_eq!(refused_records(&refused), vec![(record, true, true)]);
}

#[tokio::test]
async fn test_unseen_divergence_subscription_no_app_uploaded_is_accepted_by_hand() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = requested(&w, &mut shop, &mut wallet, monthly()).await;
    let record = wallet.app().record_key(&request_target(&request)).unwrap();
    assert!(w.alice.dispatch().record(&record).is_some());
    w.clock.advance_ms(60_000);
    let service = declare_loss(&w);
    // The only app's evidence upload is refused. Recovery goes on (Dispatch spec 12.6).
    service.fail_next(Fault::Error {
        path: "/recovery/upload".into(),
        code: pubky_dispatch_core::http::ErrorCode::Conflict,
        current: serde_json::json!({}),
    });
    follow_loss(&mut wallet).await;
    assert!(wallet.app().shared_record(&record).await.unwrap().is_some());
    assert!(service.record(&record).is_none());
    wallet.accept_subscription(&request).await.unwrap();
    assert!(service.record(&record).is_some());
    assert!(accepted_at(&mut shop).await);
}

#[tokio::test]
async fn test_unseen_divergence_subscription_read_before_its_acceptance_by_hand() {
    // A read that fails is the call's error, with nothing accepted, and the next call accepts.
    let (service, mut wallet, mut shop, request, record) = asked_to_subscribe().await;
    service.fail_next(Fault::Unreachable {
        path: format!("/records/{}", b64(&record)),
        after: 0,
    });
    let failed = wallet.accept_subscription(&request).await;
    assert!(failed.is_err(), "{failed:?}");
    assert!(!accepted_at(&mut shop).await);
    wallet.accept_subscription(&request).await.unwrap();
    assert!(accepted_at(&mut shop).await);
}

#[tokio::test]
async fn test_unseen_divergence_stops_another_payment_by_hand_before_anything_is_written() {
    // A payment by hand failed, so another attempt writes nothing over the request's record.
    // A divergence another read showed, ended since, still refuses it as it is planned: no
    // batch goes, and nothing of the host's is committed (Paykit spec 6).
    let mut after = Box::pin(AfterLoss::one_time()).await;
    after.w.rail.next(Behaviour::Hang);
    let first = after.pay(By::User).await.unwrap();
    assert!(matches!(first, PayOutcome::Pending { .. }), "{first:?}");
    after.w.rail.settle(&first.attempt_id(), false);
    Box::pin(after.wallet.resume_payments()).await.unwrap();
    let view = after.wallet.request(&after.request).await.unwrap();
    assert!(view.manual_only, "{view:?}");

    let record = after.written_over()[0];
    after.upload_conflicts(record);
    after.another_read(0).await;
    after.written_again(0).await;
    let (made, sent) = (after.made().await, after.w.router.log().len());
    let committed = Arc::new(AtomicBool::new(false));
    let commit = {
        let committed = Arc::clone(&committed);
        move |_staged| async move {
            committed.store(true, Ordering::SeqCst);
            CommitOutcome::Proceed
        }
    };
    let options = PayOptions::default();
    let paid = after
        .wallet
        .pay_request_staged(&after.request, options, commit);
    let refused = Box::pin(paid).await.outcome.expect_err("divergent before");
    assert_eq!(refused_records(&refused), vec![(record, true, false)]);
    assert!(!committed.load(Ordering::SeqCst));
    assert_eq!(after.made().await, made);
    let log = after.w.router.log().split_off(sent);
    assert!(!log.iter().any(|line| line.ends_with("/ops")), "{log:?}");

    confirm(&mut after.wallet, &record).await.unwrap();
    let paid = after.pay(By::User).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
}

#[tokio::test]
async fn test_unseen_divergence_stops_the_users_done() {
    // A Billing Period's `done` also depends on the parent request (Paykit spec 6, 7.2).
    for (period, nth) in [(false, 0), (true, 1), (true, 0)] {
        let mut after = Box::pin(AfterLoss::of(period)).await;
        after.w.rail.next(Behaviour::Hang);
        let pending = after.pay(By::User).await.unwrap();
        let PayOutcome::Pending { attempt_id, .. } = pending else {
            panic!("{pending:?}");
        };
        let obligation = after
            .wallet
            .payments()
            .await
            .unwrap()
            .into_iter()
            .find(|payment| payment.attempt_id == attempt_id)
            .unwrap()
            .obligation;
        let done = async |wallet: &mut Paykit| {
            wallet
                .resolve_attempt(
                    &obligation,
                    attempt_id,
                    paykit_sdk::Resolution::Done,
                    UserConfirmed::new(),
                )
                .await
        };
        let record = after.written_over()[nth];
        after.upload_conflicts(record);
        let from = after.w.router.log().len();
        let refused = done(&mut after.wallet).await.unwrap_err();
        assert_eq!(refused_records(&refused), vec![(record, true, true)]);
        let log = after.w.router.log().split_off(from);
        assert!(!log.iter().any(|line| line.ends_with("/ops")), "{log:?}");
        confirm(&mut after.wallet, &record).await.unwrap();
        done(&mut after.wallet).await.unwrap();
    }
}

/// The user of alice's shop, whose identity has lost a provider, credits a late proof of bob's
/// January by hand. Another own app deleted the record of his subscription, whose copy the shop
/// keeps, and with `period_deleted` that of January; without it January is old, and its record
/// isn't here. The credit writes the request's record back beside the Billing Period's, so an
/// upload that conflicts with it waits for the user first (Paykit spec 6, 6.1).
async fn stops_the_credit_that_writes_a_request_back(period_deleted: bool) {
    let w = World::new();
    let mut shop = w.join(&w.alice, "shop", selling()).await;
    let pays = AppScopes::new().pay().build().unwrap();
    let mut wallet = w.join(&w.bob, "wallet", pays).await;
    wallet.app_mut().invite(&w.alice_id()).await.unwrap();
    shop.app_mut().invite(&w.bob_id()).await.unwrap();
    let request = request_from(&mut shop, w.bob_id(), monthly()).await;
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&request).await.unwrap();
    shop.receive(None).await.unwrap();
    let side = Collection::PayeeActivity;
    if period_deleted {
        let sale = shop.payee_activity().await.unwrap()[0].record;
        let first = details(january(), "lnbc1invoice", january().ends_at);
        shop.send_period_details(&sale, first).await.unwrap();
        let natural = period_natural(&request, january());
        moved_away(&w.alice, &mut shop, side, &natural).await;
    }
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let of_request = moved_away_by("laptop", &w.alice, &mut shop, side, &natural).await;
    let of_request = shop.app().record_key(&of_request).unwrap();
    if !period_deleted {
        w.clock.set_ms(january().ends_at + HOUR_MS);
    }
    let service = declare_loss(&w);
    follow_loss(&mut shop).await;
    if !period_deleted {
        w.clock.set_ms(january().ends_at + MOVED_AFTER_MS);
        shop.receive(None).await.unwrap();
    }
    shop.app_mut().invite(&w.bob_id()).await.unwrap();
    let body = period_proof(&w, shop.app_id(), january()).await;
    let (kind, refs) = ("paykit.payment_proof", vec![request.request_hash]);
    let proof = w.sign_as(&w.bob, "wallet", &w.alice, kind, refs, body);
    let keys = w.bob.identity().app_keys("wallet");
    let cert = w.bob.dispatch().app(&keys.app_id_bytes()).cert.unwrap();
    service
        .send_plaintext(w.bob_id(), &cert, &proof, &[shop.app_id()])
        .unwrap();
    shop.receive(None).await.unwrap();
    let january = shop.payee_activity().await.unwrap()[0].periods[0].record;
    // The proof waits for the user, with the record deleted or not here.
    let held = shop.app().shared_record(&january).await.unwrap();
    assert_eq!(
        held.map(|held| held.deleted),
        period_deleted.then_some(true)
    );

    service
        .make_divergent([0x5a; 16], of_request, [7; 32])
        .unwrap();
    let seen = || ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
    let from = w.router.log().len();
    let refused = shop.confirm_payment_with(&january, seen()).await;
    let refused = refused.expect_err("the request's record is divergent");
    assert_eq!(refused_records(&refused), vec![(of_request, true, true)]);
    let log = w.router.log().split_off(from);
    assert!(!log.iter().any(|line| line.ends_with("/ops")), "{log:?}");

    confirm_refused(&mut shop, &refused).await;
    let receipt = shop.confirm_payment_with(&january, seen()).await.unwrap();
    assert!(receipt.is_some());
    for record in [january, of_request] {
        let held = shop.app().shared_record(&record).await.unwrap().unwrap();
        assert!(!held.deleted && held.content.value().is_some(), "{held:?}");
    }
}

#[tokio::test]
async fn test_unseen_divergence_of_a_deleted_request_stops_the_credit_of_a_deleted_period() {
    stops_the_credit_that_writes_a_request_back(true).await;
}

#[tokio::test]
async fn test_unseen_divergence_of_a_deleted_request_stops_the_credit_of_an_old_period_not_here() {
    stops_the_credit_that_writes_a_request_back(false).await;
}

#[tokio::test]
async fn test_provider_loss_one_time_done_returns_the_record_conflict_without_another_read() {
    use pubky_dispatch_core::http::ErrorCode;

    let mut after = Box::pin(AfterLoss::one_time()).await;
    after.w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = after.pay(By::User).await.unwrap() else {
        panic!("in flight");
    };
    let obligation = after.wallet.payments().await.unwrap()[0].obligation;
    after.service.fail_next(Fault::Error {
        path: "/ops".into(),
        code: ErrorCode::Conflict,
        current: serde_json::Value::Null,
    });
    let from = after.w.router.log().len();
    let error = after
        .wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            paykit_sdk::Resolution::Done,
            UserConfirmed::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Conflict), "{error:?}");
    // The request is read before the write for divergence (Paykit spec 6).
    // Only a Billing Period calls for reading records again after a conflict.
    let log = after.w.router.log().split_off(from);
    let reads = log
        .iter()
        .filter(|line| line.starts_with("GET") && line.contains("/records/"))
        .count();
    assert_eq!(reads, 1, "{log:?}");
}

#[tokio::test]
async fn test_unseen_divergence_holds_the_outcome_of_a_payment_made() {
    // The payment was handed off before the upload. Its outcome writes over the record, so it
    // waits for the user, also when another read showed the divergence and it has ended since.
    let mut after = Box::pin(AfterLoss::one_time()).await;
    after.w.rail.next(Behaviour::Hang);
    let paid = after.pay(By::User).await.unwrap();
    assert!(matches!(paid, PayOutcome::Pending { .. }), "{paid:?}");
    let record = after.written_over()[0];
    after.upload_conflicts(record);
    after.another_read(0).await;
    after.written_again(0).await;
    after.w.rail.settle(&paid.attempt_id(), true);
    let resumed = Box::pin(after.wallet.resume_payments()).await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::RecordDivergent { record: r, .. }] if *r == record),
        "{resumed:?}"
    );
    confirm(&mut after.wallet, &record).await.unwrap();
    let resumed = Box::pin(after.wallet.resume_payments()).await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Paid { .. }]),
        "{resumed:?}"
    );
}

/// A transport over which, once `ended`, the service shows no record divergent, each at the
/// write it was: as once a later proof puts the uploaded writes in order or disqualifies one
/// (Paykit spec 6).
struct DivergenceEnds {
    inner: Arc<Router>,
    ended: AtomicBool,
}

impl Transport for DivergenceEnds {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            let mut response = self.inner.send(request.clone()).await?;
            let divergent = "\"divergent\":true";
            let body = String::from_utf8_lossy(&response.body).into_owned();
            if self.ended.load(Ordering::SeqCst) && body.contains(divergent) {
                let body = body.replace(divergent, "\"divergent\":false");
                response.body = body.into_bytes();
                sign_again(NEXT_SECRET, &request, &mut response);
            }
            Ok(response)
        })
    }
}

#[tokio::test]
async fn test_unseen_divergence_holds_an_allowances_first_grant() {
    // Another read shows the Allowance's record, or its ledger, divergent, and that ends with
    // no newer write before the next receive. The grant writes over the one and goes by the
    // other: it waits for the user (Paykit spec 6, 8.3).
    for of_ledger in [false, true] {
        let w = World::new();
        let disk = store();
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
        let (key, id) = Box::pin(accepted_allowance(&mut wallet, &mut shop)).await;
        let app_id = wallet.app_id();
        drop(wallet);
        let reads = Arc::new(DivergenceEnds {
            inner: Arc::clone(&w.router),
            ended: AtomicBool::new(false),
        });
        let loaded = w.load_with_transport(&w.alice, disk, app_id, reads.clone());
        let mut wallet = Box::pin(loaded).await;

        let collection = if of_ledger {
            Collection::AllowanceLedgers
        } else {
            Collection::Allowances
        };
        let target = RecordTarget::new(
            DispatchCollection::new(collection.name(), collection.fixed_policy()),
            &natural_key::allowance(&w.bob_id(), &id),
        );
        let record = wallet.app().record_key(&target).unwrap();
        assert_eq!(record == key, !of_ledger);
        service.make_divergent([0x5a; 16], record, [7; 32]).unwrap();
        for divergent in [true, false] {
            reads.ended.store(!divergent, Ordering::SeqCst);
            let read = wallet.app_mut().read_record_fresh(&target).await.unwrap();
            assert!(matches!(read, RecordRead::Fresh(held) if held.divergent == divergent));
        }
        let refused = Box::pin(wallet.resume_allowance_executor(&key)).await;
        let error = refused.expect_err("divergent before");
        assert!(
            matches!(error.refusal(), Some(Refusal::HeldForUser(_))),
            "ledger {of_ledger}: {error:?}"
        );
        assert!(shown_paused(&wallet, &record).await, "ledger {of_ledger}");
        assert!(!wallet.allowance(&key).await.unwrap().consented);

        confirm(&mut wallet, &record).await.unwrap();
        Box::pin(wallet.resume_allowance_executor(&key))
            .await
            .unwrap();
        assert!(wallet.allowance(&key).await.unwrap().consented);
    }
}
