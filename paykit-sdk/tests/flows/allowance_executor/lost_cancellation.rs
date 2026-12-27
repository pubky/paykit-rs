//! A cancellation that only another own app's upload held after a provider loss, and that the
//! payer's next write of the record ended (Paykit spec 6, Divergent records; 7.3, After a
//! provider loss; Pubky Dispatch wire 7.4.14). The payee's cancellation, or the user's own,
//! reached one own app before the loss. Another own app went on without it at the new service,
//! where the user pays by hand, and the first app uploads its record only then. Nothing pays
//! or repeats a payment of that request by itself afterwards.

use std::collections::BTreeMap;

use paykit_lib::collections::Collection;
use paykit_lib::periods::PeriodRef;
use paykit_sdk::rail::{Behaviour, FAKE_LONGEST_COMPLETION_MS, FAKE_PAYMENT_TIME_TOLERANCE_MS};
use paykit_sdk::{
    AppScopes, PayOptions, PayOutcome, Paykit, PeriodPrice, RailDeclaration, Refusal, RequestRef,
    RequestStatus,
};
use pubky_dispatch_client::clock::Clock;

use super::after_loss::{past_the_loss, resumed, subscription};
use super::resume::restored_from;
use super::{assert_pays_under, first_grant_as, terms};
use crate::common::{draft, request_from, store, World};
use crate::provider_loss::{
    activity_target, declare_loss, doubt_of, follow_generation, follow_loss,
};

/// Who cancelled the request before the loss.
#[derive(Clone, Copy, Debug, PartialEq)]
enum By {
    Payee,
    User,
}

/// What was cancelled, and what pays it by itself.
#[derive(Clone, Copy, Debug, PartialEq)]
enum What {
    /// A one-time request, by the app's policy or under its Allowance.
    OneTime,
    /// A subscription accepted by hand, by the app's policy.
    ByPolicy,
    /// A subscription accepted under the Allowance, under it.
    UnderAllowance,
}

/// The request that was cancelled: its Billing Periods from the current one on, or none for a
/// one-time request.
#[derive(Clone)]
struct Cancelled {
    what: What,
    request: RequestRef,
    periods: Vec<PeriodRef>,
    allowance: [u8; 32],
    /// The calls of the payment method, the payment by hand the last of them.
    calls: BTreeMap<paykit_lib::AttemptId, u64>,
}

/// Alice's wallet at the new service, whose user has approved its Allowance again, beside her
/// phone, which holds the cancellation the wallet never read and hasn't followed the loss yet.
struct Lost {
    w: World,
    wallet: Paykit,
    phone: Paykit,
    shop: Paykit,
    cancelled: Cancelled,
}

impl Lost {
    async fn of(what: What, by: By) -> Self {
        let scopes = AppScopes::new().pay().allowance_execute().build().unwrap();
        let (w, mut wallet, mut shop, allowance) =
            Box::pin(first_grant_as(store(), terms(), scopes)).await;
        // A handoff may be repeated, and the method tells what became of each.
        w.rail.set_declaration(
            RailDeclaration::new(FAKE_LONGEST_COMPLETION_MS, FAKE_PAYMENT_TIME_TOLERANCE_MS)
                .with_idempotent(true)
                .with_history(true),
        );
        w.rail.set_history_payer(w.alice_id());
        let mut phone = Box::pin(w.wallet("phone")).await;
        let (request, schedule) = if what != What::OneTime {
            let (request, hourly) = Box::pin(subscription(&w, &mut shop, &mut wallet)).await;
            let accepted = match what {
                What::UnderAllowance => {
                    Box::pin(wallet.accept_subscription_under_allowance(&request, &allowance)).await
                }
                _ => Box::pin(wallet.accept_subscription(&request)).await,
            };
            accepted.unwrap();
            (request, Some(hourly))
        } else {
            let one = draft("1", w.clock.now_ms());
            let request = Box::pin(request_from(&mut shop, w.alice_id(), one)).await;
            Box::pin(wallet.receive(None)).await.unwrap();
            (request, None)
        };
        Box::pin(phone.receive(None)).await.unwrap();
        Box::pin(shop.receive(None)).await.unwrap();
        match by {
            By::Payee => {
                let hash = Some(request.request_hash);
                let sent = shop.payee_activity().await.unwrap();
                let entry = sent.iter().find(|entry| entry.request_hash == hash);
                let record = entry.unwrap().record;
                shop.cancel_sent_request(&record, None).await.unwrap();
                Box::pin(phone.receive(None)).await.unwrap();
            }
            By::User => {
                Box::pin(phone.cancel_request(&request, None))
                    .await
                    .unwrap();
            }
        }
        assert_eq!(status(&phone, &request).await, RequestStatus::Cancelled);
        assert_ne!(status(&wallet, &request).await, RequestStatus::Cancelled);
        w.clock.advance_ms(60_000);
        declare_loss(&w);
        Box::pin(follow_loss(&mut wallet)).await;
        Box::pin(past_the_loss(&w, &wallet)).await;
        Box::pin(resumed(&mut wallet, &allowance)).await;
        let now = w.clock.now_ms();
        let periods = schedule.map_or_else(Vec::new, |schedule| {
            let all = schedule.periods(200).unwrap().into_iter();
            all.map(PeriodRef::from)
                .skip_while(|period| period.ends_at <= now)
                .take(3)
                .collect()
        });
        let cancelled = Cancelled {
            what,
            request,
            periods,
            allowance,
            calls: BTreeMap::new(),
        };
        Self {
            w,
            wallet,
            phone,
            shop,
            cancelled,
        }
    }

    /// The user pays the request, or its current Billing Period, by hand over the doubt of the
    /// loss, and the payment method doesn't answer yet.
    async fn hands_off_by_hand(&mut self) -> paykit_lib::AttemptId {
        let refused = self.by_hand(PayOptions::default()).await;
        let over = PayOptions::default().with_may_be_paid_confirmed(doubt_of(&refused));
        self.w.rail.next(Behaviour::Hang);
        let paid = self.by_hand(over).await.unwrap();
        assert!(matches!(paid, PayOutcome::Pending { .. }), "{paid:?}");
        self.cancelled.calls = self.w.rail.all_pay_calls();
        paid.attempt_id()
    }

    async fn by_hand(&mut self, options: PayOptions) -> paykit_sdk::Result<PayOutcome> {
        let (wallet, request) = (&mut self.wallet, &self.cancelled.request);
        let paid = match self.cancelled.periods.first() {
            Some(period) => Box::pin(wallet.pay_period(request, period, options)).await,
            None => Box::pin(wallet.pay_request(request, options)).await,
        };
        paid.outcome
    }

    /// The phone follows the loss. Its record of the request, with the cancellation, conflicts
    /// there with the one the wallet has written since, and only the phone has read so.
    async fn phone_uploads(&mut self) {
        Box::pin(follow_generation(&mut self.phone)).await;
        let request = &self.cancelled.request;
        assert!(shows_divergent(&self.phone, request).await);
        assert!(!shows_divergent(&self.wallet, request).await);
        let shown = status(&self.wallet, request).await;
        assert_ne!(shown, RequestStatus::Cancelled);
    }

    /// The payment by hand ends as the method says, `paid` or failed, and its outcome is
    /// written.
    async fn finishes(&mut self, attempt: &paykit_lib::AttemptId, paid: bool) {
        self.w.rail.settle(attempt, paid);
        let ended = Box::pin(self.wallet.resume_payments()).await.unwrap();
        let as_told = match ended.as_slice() {
            [PayOutcome::Paid { .. }] => paid,
            [PayOutcome::Failed { .. }] => !paid,
            _ => false,
        };
        assert!(as_told, "paid {paid}: {ended:?}");
    }

    /// The device is gone: the wallet restored on another from a backup made now, its Allowance
    /// approved again.
    async fn restored(mut self) -> (World, Paykit, Paykit) {
        let backup = self.wallet.backup().await.unwrap();
        drop(self.wallet);
        let mut app = Box::pin(restored_from(&self.w, &backup)).await;
        Box::pin(resumed(&mut app, &self.cancelled.allowance)).await;
        (self.w, app, self.shop)
    }
}

impl Cancelled {
    /// `app` does all it does by itself, twice: it pays the request, or each Billing Period
    /// begun by now, by its policy and under the Allowance, then receives and resumes its
    /// payments. The payment method isn't called, nor was it since the payment by hand. Why each
    /// payment was refused.
    async fn pays_nothing(&self, w: &World, app: &mut Paykit, of: &str) -> Vec<Refusal> {
        let mut refused = Vec::new();
        for _ in 0..2 {
            refused.extend(self.automatic(w, app, of).await);
            Box::pin(app.receive(None)).await.unwrap();
            Box::pin(app.resume_payments()).await.unwrap();
        }
        assert_eq!(w.rail.all_pay_calls(), self.calls, "{of}");
        refused
    }

    async fn automatic(&self, w: &World, app: &mut Paykit, of: &str) -> Vec<Refusal> {
        let (request, now) = (&self.request, w.clock.now_ms());
        let mut paid = Vec::new();
        if self.what == What::OneTime {
            let options = PayOptions::default();
            paid.push(Box::pin(app.pay_request_automatically(request, options)).await);
            paid.push(Box::pin(app.pay_under_allowance(request, &self.allowance)).await);
        }
        for period in self.periods.iter().filter(|period| period.starts_at <= now) {
            paid.push(match self.what {
                What::UnderAllowance => {
                    Box::pin(app.pay_period_under_allowance(request, period)).await
                }
                _ => {
                    let price = PeriodPrice::RequestedAmount;
                    Box::pin(app.pay_period_automatically(request, period, price)).await
                }
            });
        }
        let refused = |paid: paykit_sdk::PayResult| match &paid.outcome {
            Err(error) if error.refusal().is_some() => error.refusal().cloned().unwrap(),
            other => panic!("{of}: {other:?}"),
        };
        paid.into_iter().map(refused).collect()
    }
}

/// The Allowance of the restored `app` pays a request from after the loss: what refused the
/// cancelled one was that request's own.
async fn pays_a_new_request(w: &World, app: &mut Paykit, shop: &mut Paykit, key: &[u8; 32]) {
    shop.app_mut()
        .identity_of(&w.alice_id(), true)
        .await
        .unwrap();
    Box::pin(assert_pays_under(w, shop, app, key, "1")).await;
}

async fn status(app: &Paykit, request: &RequestRef) -> RequestStatus {
    app.request(request).await.unwrap().status
}

/// The key of the record of `request`, as `app` keys it.
fn key(app: &Paykit, request: &RequestRef) -> [u8; 32] {
    let target = activity_target(request, Collection::PayerActivity);
    app.app().record_key(&target).unwrap()
}

/// Whether the copy `app` holds of the record of `request` says it is divergent.
async fn shows_divergent(app: &Paykit, request: &RequestRef) -> bool {
    let held = app.app().shared_record(&key(app, request)).await.unwrap();
    held.unwrap().divergent
}

/// The Dispatch shows the record of `request` divergent no more, and `app` told its user of no
/// conflict.
async fn ended_unseen(app: &mut Paykit, request: &RequestRef) -> bool {
    let target = activity_target(request, Collection::PayerActivity);
    app.app_mut().read_record_fresh(&target).await.unwrap();
    !shows_divergent(app, request).await && app.divergent_records().await.unwrap().is_empty()
}

/// Every way the request was cancelled, and the payment by hand ended.
const ENDS: [(By, bool); 4] = [
    (By::Payee, true),
    (By::Payee, false),
    (By::User, true),
    (By::User, false),
];

#[tokio::test]
async fn test_lost_cancellation_ended_by_an_outcome_pays_the_request_no_more_by_itself() {
    // The outcome of the payment by hand is written before the wallet has read the conflict,
    // and ends it: nothing tells the wallet of the cancellation. A payment made isn't made
    // again. After a failed one the request may be paid again by hand only, over the doubt of
    // the loss, as every request from before it.
    for (by, paid) in ENDS {
        let of = format!("cancelled by {by:?}, paid {paid}");
        let mut lost = Box::pin(Lost::of(What::OneTime, by)).await;
        let attempt = lost.hands_off_by_hand().await;
        let cancelled = lost.cancelled.clone();
        let request = &cancelled.request;
        lost.phone_uploads().await;
        lost.finishes(&attempt, paid).await;
        assert!(ended_unseen(&mut lost.wallet, request).await, "{of}");
        let as_after = |refused: &Refusal| match refused {
            Refusal::AlreadyPaid => paid,
            Refusal::MayBePaid { doubt, .. } => {
                !paid && doubt.as_ref().is_some_and(|d| d.before_loss.is_some())
            }
            _ => false,
        };
        let shown = if paid {
            RequestStatus::Paid
        } else {
            RequestStatus::MayBePaid
        };

        let refused = Box::pin(cancelled.pays_nothing(&lost.w, &mut lost.wallet, &of)).await;
        assert!(refused.iter().all(as_after), "{of}: {refused:?}");
        assert_eq!(status(&lost.wallet, request).await, shown, "{of}");
        // The phone keeps the cancellation it holds until it reads the payment.
        Box::pin(lost.phone.receive(None)).await.unwrap();
        let on_phone = if paid {
            RequestStatus::Paid
        } else {
            RequestStatus::Cancelled
        };
        assert_eq!(status(&lost.phone, request).await, on_phone, "{of}");

        let (w, mut app, mut shop) = Box::pin(lost.restored()).await;
        let refused = Box::pin(cancelled.pays_nothing(&w, &mut app, &of)).await;
        assert!(refused.iter().all(as_after), "{of}, restored: {refused:?}");
        // The payee's app comes back, and its cancellation again with it.
        pays_a_new_request(&w, &mut app, &mut shop, &cancelled.allowance).await;
        let shown = match (by, paid) {
            (By::Payee, false) => RequestStatus::Cancelled,
            _ => shown,
        };
        assert_eq!(status(&app, request).await, shown, "{of}");
    }
}

#[tokio::test]
async fn test_lost_cancellation_of_a_subscription_pays_no_later_period_by_itself() {
    // The user went on with the subscription by paying its current period by hand. That
    // payment's outcome goes into the period's record, not the request's, so the conflict over
    // the cancellation stays. The next payment the wallet makes by itself reads the request
    // before it writes anything, and waits for the user, as it does once restored.
    for (what, (by, paid)) in [What::ByPolicy, What::UnderAllowance]
        .into_iter()
        .flat_map(|what| ENDS.map(|end| (what, end)))
    {
        let of = format!("{what:?}, cancelled by {by:?}, paid {paid}");
        let mut lost = Box::pin(Lost::of(what, by)).await;
        let attempt = lost.hands_off_by_hand().await;
        let cancelled = lost.cancelled.clone();
        let record = key(&lost.wallet, &cancelled.request);
        assert_eq!(cancelled.periods.len(), 3, "{of}");
        lost.phone_uploads().await;
        lost.finishes(&attempt, paid).await;
        // The period paid by hand isn't paid again, nor by itself after that payment failed.
        // Each later one waits for the user to look at the conflict.
        let as_after = |refused: &[Refusal], periods: usize| {
            let each = refused.iter().enumerate().all(|(nth, why)| match why {
                Refusal::AlreadyPaid => nth % periods == 0 && paid,
                Refusal::ManualOnly => nth % periods == 0 && !paid,
                Refusal::Divergent { records } => {
                    nth % periods != 0 && records.iter().any(|r| r.record == record && r.paused)
                }
                _ => false,
            });
            each && refused.len() == 2 * periods
        };
        for (later, period) in cancelled.periods.iter().enumerate().skip(1) {
            lost.w.clock.set_ms(period.starts_at + 60_000);
            let refused = Box::pin(cancelled.pays_nothing(&lost.w, &mut lost.wallet, &of)).await;
            assert!(as_after(&refused, later + 1), "{of}: {refused:?}");
            // The conflict was still there when the wallet first read the request.
            let live = |why: &Refusal| matches!(why, Refusal::Divergent { records } if records.iter().any(|r| r.record == record && r.divergent));
            assert!(later > 1 || live(&refused[1]), "{of}: {refused:?}");
        }
        let (w, mut app, mut shop) = Box::pin(lost.restored()).await;
        let refused = Box::pin(cancelled.pays_nothing(&w, &mut app, &of)).await;
        assert!(as_after(&refused, 3), "{of}, restored: {refused:?}");
        // The payee's app comes back, and its cancellation again with it.
        pays_a_new_request(&w, &mut app, &mut shop, &cancelled.allowance).await;
        let shown = match by {
            By::Payee => RequestStatus::Cancelled,
            By::User => RequestStatus::Subscribed,
        };
        assert_eq!(status(&app, &cancelled.request).await, shown, "{of}");
    }
}
