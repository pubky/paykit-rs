//! Billing Periods of a subscription from before a provider loss (Paykit spec 7.3, "Consent
//! to one attempt" and "Going on with a subscription", and 8.2). One that started before the
//! end of the loss's window is paid by hand once its user has seen that it may already be
//! paid, and never automatically. The first period paid that way confirms the subscription,
//! and its later periods are ordinary ones once the idle wallet has looked at the Homeserver
//! whether a stop was moved there before the loss (Paykit spec 6.1, "Automatic payments").

use std::sync::Arc;

use paykit_lib::collections::Collection;
use paykit_lib::history::MOVED_AFTER_MS;
use paykit_lib::periods::{AnchoredRule, PeriodRef, Recurrence, Unit};
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AppScopes, CommitOutcome, PayOptions, PayOutcome, Paykit, PaykitBackup, PaykitConfig,
    PaykitError, Rail, RailDeclaration, Refusal, RequestRef,
};
use pubky_dispatch_client::app::{LocalWrite, UserConfirmed};
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_client::testing::START_MS;
use pubky_dispatch_core::records::DAY_MS;

use super::floor_rewrite::allowance;
use super::{
    declare_loss, declare_second_loss, doubt_of, executions, follow_loss, kept_loss,
    shown_generation,
};
use crate::common::{request_from, store, FinishRestore, World};
use crate::credit_once::selling;
use crate::history::idle;
use crate::not_here::moved_some;
use crate::period_payments::{
    by_policy, by_user, details, february, january, march, monthly, subscribed_to,
};

fn early() -> PayOptions {
    PayOptions::default().with_early_payment_confirmed(UserConfirmed::new())
}

/// The doubt `period` is refused with when the user pays it with `options`.
async fn doubt(
    wallet: &mut Paykit,
    request: &RequestRef,
    period: PeriodRef,
    options: PayOptions,
) -> paykit_sdk::PaymentDoubt {
    doubt_of(&by_user(wallet, request, period, options).await)
}

/// Pay `period` by hand over the doubt it is refused with.
pub(super) async fn pay_over_the_doubt(
    wallet: &mut Paykit,
    request: &RequestRef,
    period: PeriodRef,
    options: PayOptions,
) -> PayOutcome {
    let shown = doubt(wallet, request, period, options.clone()).await;
    assert!(shown.before_loss.is_some(), "{shown:?}");
    by_user(
        wallet,
        request,
        period,
        options.with_may_be_paid_confirmed(shown),
    )
    .await
    .unwrap()
}

/// Move the clock into `period`, past its start.
pub(super) fn into(w: &World, period: PeriodRef) {
    w.clock.set_ms(period.starts_at + 60_000);
}

/// Alice's wallet, which executes Allowances, and bob's shop, each knowing the other.
async fn with_allowances(w: &World) -> (Paykit, Paykit) {
    with_allowances_on(w, store()).await
}

/// [`with_allowances`], alice's wallet on `disk`.
pub(super) async fn with_allowances_on(w: &World, disk: Arc<dyn StateStore>) -> (Paykit, Paykit) {
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            paykit_sdk::AppScopes::new()
                .pay()
                .allowance_execute()
                .build()
                .unwrap(),
            Default::default(),
            disk,
        )
        .await;
    let mut shop = w
        .join(
            &w.bob,
            "shop",
            paykit_sdk::AppScopes::new()
                .allowance()
                .request()
                .build()
                .unwrap(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    (wallet, shop)
}

/// Let the payment method's calls be repeated; it keeps no history.
fn repeatable_calls(w: &World) {
    w.rail.set_declaration(
        RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true),
    );
}

fn refused_with(paid: &paykit_sdk::Result<PayOutcome>) -> Option<&Refusal> {
    paid.as_ref().err().and_then(PaykitError::refusal)
}

#[tokio::test]
async fn test_billing_periods_after_a_loss_resume_never_repeats_a_consented_handoff() {
    // The user's consent covers one attempt: a payment handed off over the doubt whose
    // answer never came is not handed off again by a resume, on a method whose calls may be
    // repeated and that keeps no history.
    let w = World::new();
    repeatable_calls(&w);
    let mut shop = w.shop().await;
    let mut wallet = w
        .wallet_with("wallet", store(), crate::common::day_window())
        .await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut wallet).await;
    let shown = doubt(&mut wallet, &request, january(), PayOptions::default()).await;
    w.rail.next(Behaviour::Hang);
    let pending = by_user(
        &mut wallet,
        &request,
        january(),
        PayOptions::default().with_may_be_paid_confirmed(shown),
    )
    .await
    .unwrap();
    let PayOutcome::Pending { attempt_id, .. } = pending else {
        panic!("not in flight: {pending:?}");
    };
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    w.clock.advance_ms(60_000);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        resumed.iter().any(|outcome| matches!(
            outcome,
            PayOutcome::Pending { attempt_id: id, .. } if *id == attempt_id
        )),
        "{resumed:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_billing_periods_confirmed_after_a_loss_resume_repeats_a_later_one() {
    // An automatic payment of a later period whose answer never came is an ordinary one: a
    // resume repeats it as the same attempt. So it does in March, when the request is old and
    // its record could have been moved: the reads before the handoff change nothing about that.
    for period in [february(), march()] {
        let w = World::new();
        repeatable_calls(&w);
        let mut shop = w.shop().await;
        let mut wallet = w
            .wallet_with("wallet", store(), crate::common::day_window())
            .await;
        let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
        w.clock.advance_ms(60_000);
        declare_loss(&w);
        follow_loss(&mut wallet).await;
        idle(&w, &mut wallet).await;
        let paid =
            pay_over_the_doubt(&mut wallet, &request, january(), PayOptions::default()).await;
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
        into(&w, period);
        wallet.receive(None).await.unwrap();
        w.rail.next(Behaviour::Hang);
        let pending = by_policy(&mut wallet, &request, period).await.unwrap();
        let PayOutcome::Pending { attempt_id, .. } = pending else {
            panic!("not in flight: {pending:?}");
        };
        assert_eq!(w.rail.pay_calls(&attempt_id), 1, "{period:?}");
        w.clock.advance_ms(60_000);
        wallet.resume_payments().await.unwrap();
        assert_eq!(w.rail.pay_calls(&attempt_id), 2, "{period:?}");
    }
}

#[tokio::test]
async fn test_billing_periods_after_a_loss_paid_early_by_another_app_is_not_paid_twice() {
    // The phone pays February early, by hand, at the old service, and the wallet learns
    // nothing of it before the loss: the wallet refuses with the doubt. Once the phone has
    // uploaded its evidence, the same consent answers that the period is paid.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    phone.receive(None).await.unwrap();
    let paid = by_user(&mut phone, &request, february(), early())
        .await
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(executions(&w), 1);
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut wallet).await;
    let shown = doubt(&mut wallet, &request, february(), early()).await;
    assert!(shown.before_loss.is_some(), "{shown:?}");
    assert_eq!(executions(&w), 1);
    // January, paid over its doubt, confirms the subscription. February, shown paid by nothing
    // yet, is ordinary for this wallet from here on.
    let paid = pay_over_the_doubt(&mut wallet, &request, january(), PayOptions::default()).await;
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(executions(&w), 2);
    follow_loss(&mut phone).await;
    let again = by_user(
        &mut wallet,
        &request,
        february(),
        early().with_may_be_paid_confirmed(shown),
    )
    .await;
    assert_eq!(refused_with(&again), Some(&Refusal::AlreadyPaid));
    into(&w, february());
    wallet.receive(None).await.unwrap();
    let automatic = by_policy(&mut wallet, &request, february()).await;
    assert_eq!(refused_with(&automatic), Some(&Refusal::AlreadyPaid));
    assert_eq!(executions(&w), 2);
}

#[tokio::test]
async fn test_billing_periods_newer_loss_ends_a_consent() {
    // A consent names the loss it was shown under. After a newer one it pays nothing: not a
    // payment made with it then, nor one that was waiting before its handoff. Neither does the
    // confirmation of the subscription that the waiting one was.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut wallet).await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    // Still inside the first loss's window, so the subscription is in doubt.
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let january_shown = doubt(&mut wallet, &request, january(), PayOptions::default()).await;
    let february_shown = doubt(&mut wallet, &request, february(), early()).await;
    let waiting = Box::pin(
        wallet.pay_period_staged(
            &request,
            &january(),
            PayOptions::default()
                .with_may_be_paid_confirmed(january_shown)
                .with_orphan_after_s(2 * 86_400),
            |_staged| async { CommitOutcome::Pending },
        ),
    )
    .await
    .outcome
    .unwrap();
    let PayOutcome::Pending { attempt_id, .. } = waiting else {
        panic!("not waiting: {waiting:?}");
    };
    // It confirmed the subscription after the first loss: March is in no doubt.
    let confirmed = by_user(&mut wallet, &request, march(), early())
        .await
        .unwrap();
    assert!(
        matches!(confirmed, PayOutcome::Paid { .. }),
        "{confirmed:?}"
    );
    assert_eq!(executions(&w), 1);
    w.clock.advance_ms(60_000);
    declare_second_loss(&w);
    follow_loss(&mut wallet).await;
    let funded = Box::pin(wallet.fund_staged_attempt(attempt_id)).await;
    assert!(!matches!(funded, Ok(PayOutcome::Paid { .. })), "{funded:?}");
    let refused = by_user(
        &mut wallet,
        &request,
        february(),
        early().with_may_be_paid_confirmed(february_shown.clone()),
    )
    .await;
    let now = doubt_of(&refused);
    assert!(
        shown_generation(&now) > shown_generation(&february_shown),
        "{now:?}"
    );
    assert_eq!(executions(&w), 1);
    let paid = by_user(
        &mut wallet,
        &request,
        february(),
        early().with_may_be_paid_confirmed(now),
    )
    .await
    .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(executions(&w), 2);
}

#[tokio::test]
async fn test_billing_periods_started_before_a_loss_are_never_paid_automatically() {
    // Neither the app's own policy nor an Allowance made since the loss pays a period that
    // started before it, whatever the user stated. A payment by hand over the doubt that
    // fails leaves the period in doubt, and so does the confirmation of the subscription.
    let w = World::new();
    w.rail.set_history_payer(w.alice_id());
    let (mut wallet, mut shop) = with_allowances(&w).await;
    let (accepted, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let open = request_from(&mut shop, w.alice_id(), monthly()).await;
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut wallet).await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    shop.app_mut()
        .identity_of(&w.alice_id(), true)
        .await
        .unwrap();
    let key = Box::pin(allowance(&mut wallet, &mut shop)).await;
    Box::pin(wallet.accept_subscription_under_allowance(&open, &key))
        .await
        .unwrap();
    for request in [&accepted, &open] {
        let shown = doubt(&mut wallet, request, january(), PayOptions::default()).await;
        wallet
            .confirm_not_paid_before_loss(
                &shown.obligation,
                &shown.before_loss.unwrap(),
                UserConfirmed::new(),
            )
            .await
            .unwrap();
    }
    let by_the_app = by_policy(&mut wallet, &accepted, january()).await;
    assert!(doubt_of(&by_the_app).before_loss.is_some());
    let under = Box::pin(wallet.pay_period_under_allowance(&open, &january()))
        .await
        .outcome;
    assert!(doubt_of(&under).before_loss.is_some());
    assert_eq!(executions(&w), 0);

    let shown = doubt(&mut wallet, &accepted, january(), PayOptions::default()).await;
    w.rail.next(Behaviour::Fail);
    let failed = by_user(
        &mut wallet,
        &accepted,
        january(),
        PayOptions::default().with_may_be_paid_confirmed(shown.clone()),
    )
    .await
    .unwrap();
    assert!(matches!(failed, PayOutcome::Failed { .. }), "{failed:?}");
    let after = doubt(
        &mut wallet,
        &accepted,
        january(),
        PayOptions::default().with_may_be_paid_confirmed(shown.clone()),
    )
    .await;
    assert_eq!(after.before_loss, shown.before_loss);
    let by_the_app = by_policy(&mut wallet, &accepted, january()).await;
    assert!(by_the_app.is_err(), "{by_the_app:?}");
    assert_eq!(executions(&w), 0);
}

#[tokio::test]
async fn test_billing_periods_after_a_loss_go_on_once_one_is_paid_over_the_doubt() {
    // The user pays January, open at the loss, over the doubt: that is the confirmation of the
    // subscription. February, which starts after the loss's window, is then paid by the app's
    // own policy, and March by hand, with nothing to confirm.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    let until = follow_loss(&mut wallet).await;
    idle(&w, &mut wallet).await;
    assert!(until < february().starts_at);
    let paid = pay_over_the_doubt(&mut wallet, &request, january(), PayOptions::default()).await;
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");

    into(&w, february());
    wallet.receive(None).await.unwrap();
    let automatic = by_policy(&mut wallet, &request, february()).await.unwrap();
    assert!(
        matches!(automatic, PayOutcome::Paid { .. }),
        "{automatic:?}"
    );
    assert_eq!(w.rail.pay_calls(&automatic.attempt_id()), 1);
    let again = by_policy(&mut wallet, &request, february()).await;
    assert_eq!(refused_with(&again), Some(&Refusal::AlreadyPaid));

    into(&w, march());
    wallet.receive(None).await.unwrap();
    let by_hand = by_user(&mut wallet, &request, march(), PayOptions::default())
        .await
        .unwrap();
    assert!(matches!(by_hand, PayOutcome::Paid { .. }), "{by_hand:?}");
    assert_eq!(executions(&w), 3);
}

#[tokio::test]
async fn test_billing_periods_after_a_loss_wait_for_a_confirmed_payment_that_was_applied() {
    // Before the confirmation nothing pays February, by policy or by hand. A consented payment
    // whose attempt the service refused confirms nothing.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    w.clock.advance_ms(60_000);
    let next = declare_loss(&w);
    follow_loss(&mut wallet).await;
    into(&w, february());
    wallet.receive(None).await.unwrap();
    let automatic = by_policy(&mut wallet, &request, february()).await;
    assert!(doubt_of(&automatic).before_loss.is_some());

    let shown = doubt(&mut wallet, &request, january(), PayOptions::default()).await;
    next.fail_next(pubky_dispatch_client::testing::Fault::Error {
        path: "/ops".into(),
        code: pubky_dispatch_core::http::ErrorCode::BadRequest,
        current: serde_json::Value::Null,
    });
    let refused = by_user(
        &mut wallet,
        &request,
        january(),
        PayOptions::default().with_may_be_paid_confirmed(shown),
    )
    .await;
    assert!(refused.is_err(), "{refused:?}");
    let automatic = by_policy(&mut wallet, &request, february()).await;
    assert!(doubt_of(&automatic).before_loss.is_some());
    let by_hand = doubt(&mut wallet, &request, february(), PayOptions::default()).await;
    assert!(by_hand.before_loss.is_some());
    assert_eq!(executions(&w), 0);
}

#[tokio::test]
async fn test_billing_periods_after_a_loss_are_confirmed_by_no_statement() {
    // The user states that a Billing Period wasn't paid before the loss, which counts for no
    // period, and least for the later ones: not for one that starts at the Unix epoch either,
    // whose obligation is the one the request would have without a period.
    for from in [0, START_MS] {
        let w = World::new();
        let mut shop = w.shop().await;
        let mut wallet = w.wallet("wallet").await;
        let recurrence =
            Recurrence::new(AnchoredRule::new(from, 1, Unit::Month).unwrap(), from, None).unwrap();
        let first = PeriodRef::from(recurrence.first().unwrap());
        let next = recurrence.lookup(START_MS + 40 * 86_400_000).unwrap();
        let next = PeriodRef::from(next.unwrap());
        let draft = monthly().with_recurrence(recurrence);
        let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, draft).await;
        w.clock.advance_ms(60_000);
        declare_loss(&w);
        assert!(follow_loss(&mut wallet).await < next.starts_at);
        let loss = kept_loss(&wallet).await;
        for period in [first, next] {
            let shown = doubt(&mut wallet, &request, period, early()).await;
            wallet
                .confirm_not_paid_before_loss(&shown.obligation, &loss, UserConfirmed::new())
                .await
                .unwrap();
            assert_eq!(
                doubt(&mut wallet, &request, period, early()).await,
                shown,
                "from {from}"
            );
        }
        into(&w, next);
        wallet.receive(None).await.unwrap();
        let automatic = by_policy(&mut wallet, &request, next).await;
        assert_eq!(doubt_of(&automatic).before_loss, Some(loss), "from {from}");
        assert_eq!(executions(&w), 0, "from {from}");
    }
}

#[tokio::test]
async fn test_billing_periods_confirmed_after_a_loss_keep_the_doubt_of_an_earlier_one() {
    // February, paid early over its doubt, confirms the subscription. January started before
    // the end of the loss's window: it keeps its own doubt, is never paid automatically, and
    // the consent to February's payment doesn't pass it.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut wallet).await;
    let shown = doubt(&mut wallet, &request, february(), early()).await;
    let paid = pay_over_the_doubt(&mut wallet, &request, february(), early()).await;
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    let automatic = by_policy(&mut wallet, &request, january()).await;
    assert!(doubt_of(&automatic).before_loss.is_some());
    let january_shown = doubt(
        &mut wallet,
        &request,
        january(),
        PayOptions::default().with_may_be_paid_confirmed(shown),
    )
    .await;
    assert!(january_shown.before_loss.is_some());
    assert_eq!(executions(&w), 1);
}

#[tokio::test]
async fn test_billing_periods_paid_early_before_a_loss_stay_paid_once_confirmed() {
    // What this wallet's own state shows of an early payment before the loss decides, whatever
    // the user confirmed since: February is paid, and March, whose call never came back, is not
    // handed off again.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w
        .wallet_with("wallet", store(), crate::common::day_window())
        .await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let paid = by_user(&mut wallet, &request, february(), early())
        .await
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    w.rail.next(Behaviour::Hang);
    let pending = by_user(&mut wallet, &request, march(), early())
        .await
        .unwrap();
    let PayOutcome::Pending { attempt_id, .. } = pending else {
        panic!("not in flight: {pending:?}");
    };
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut wallet).await;
    let confirmed =
        pay_over_the_doubt(&mut wallet, &request, january(), PayOptions::default()).await;
    assert!(
        matches!(confirmed, PayOutcome::Paid { .. }),
        "{confirmed:?}"
    );
    let paid = executions(&w);

    into(&w, february());
    wallet.receive(None).await.unwrap();
    let automatic = by_policy(&mut wallet, &request, february()).await;
    assert_eq!(refused_with(&automatic), Some(&Refusal::AlreadyPaid));
    into(&w, march());
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    let automatic = by_policy(&mut wallet, &request, march()).await;
    assert!(automatic.is_err(), "{automatic:?}");
    let by_hand = by_user(&mut wallet, &request, march(), PayOptions::default()).await;
    assert!(by_hand.is_err(), "{by_hand:?}");
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(executions(&w), paid);
}

#[tokio::test]
async fn test_billing_periods_confirmed_after_a_loss_stop_at_the_payees_cancellation() {
    // The payee cancels after the confirmation, or its cancellation from before the loss arrives
    // only then: every period stops, as at any cancellation.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut wallet).await;
    let paid = pay_over_the_doubt(&mut wallet, &request, january(), PayOptions::default()).await;
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    shop.app_mut()
        .identity_of(&w.alice_id(), true)
        .await
        .unwrap();
    shop.receive(None).await.unwrap();
    shop.cancel_sent_request(&sale, None).await.unwrap();
    wallet.receive(None).await.unwrap();
    into(&w, february());
    wallet.receive(None).await.unwrap();
    let automatic = by_policy(&mut wallet, &request, february()).await;
    assert_eq!(refused_with(&automatic), Some(&Refusal::Cancelled));
    let by_hand = by_user(&mut wallet, &request, february(), PayOptions::default()).await;
    assert_eq!(refused_with(&by_hand), Some(&Refusal::Cancelled));
    assert_eq!(executions(&w), 1);
}

#[tokio::test]
async fn test_billing_periods_confirmed_after_a_loss_wait_for_their_allowance() {
    // A subscription accepted under an Allowance before the loss, and confirmed after it by a
    // payment by hand: its next period isn't paid under the Allowance, which the user hasn't
    // confirmed again since the loss, nor by the app's own policy (Paykit spec 8.3, After
    // provider loss). By hand it is paid as any other.
    let w = World::new();
    w.rail.set_history_payer(w.alice_id());
    let (mut wallet, mut shop) = with_allowances(&w).await;
    let key = Box::pin(allowance(&mut wallet, &mut shop)).await;
    let request = request_from(&mut shop, w.alice_id(), monthly()).await;
    wallet.receive(None).await.unwrap();
    Box::pin(wallet.accept_subscription_under_allowance(&request, &key))
        .await
        .unwrap();
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut wallet).await;
    idle(&w, &mut wallet).await;
    let paid = pay_over_the_doubt(&mut wallet, &request, january(), PayOptions::default()).await;
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    into(&w, february());
    wallet.receive(None).await.unwrap();
    let under = Box::pin(wallet.pay_period_under_allowance(&request, &february()))
        .await
        .outcome;
    assert!(
        matches!(
            refused_with(&under),
            Some(Refusal::AllowanceConfirmationNeeded { .. } | Refusal::HeldForUser(_))
        ),
        "{under:?}"
    );
    let by_the_app = by_policy(&mut wallet, &request, february()).await;
    assert_eq!(refused_with(&by_the_app), Some(&Refusal::ManualOnly));
    assert_eq!(executions(&w), 1);
    let by_hand = by_user(&mut wallet, &request, february(), PayOptions::default())
        .await
        .unwrap();
    assert!(matches!(by_hand, PayOutcome::Paid { .. }), "{by_hand:?}");
    assert_eq!(executions(&w), 2);
}

#[tokio::test]
async fn test_billing_periods_after_a_loss_go_by_their_own_date_where_records_were_moved() {
    // The subscription is from before the loss and its request is more than 30 days old, in an
    // account whose finished records were moved. Confirmed after the loss, it is paid
    // automatically for a later period, which isn't old itself (Paykit spec 6.1, "Here
    // counts" and "Not here").
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut wallet).await;
    let paid = pay_over_the_doubt(&mut wallet, &request, january(), PayOptions::default()).await;
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    moved_some(&mut wallet, Collection::PayerHistory).await;
    into(&w, march());
    idle(&w, &mut wallet).await;
    let automatic = by_policy(&mut wallet, &request, march()).await;
    assert!(
        matches!(automatic, Ok(PayOutcome::Paid { .. })),
        "{automatic:?}"
    );
    assert_eq!(executions(&w), 2);
}

#[tokio::test]
async fn test_billing_periods_paid_over_a_loss_and_a_moved_record_confirm_the_subscription() {
    // January is from before the loss, and old: its record may have been moved as well. The user
    // pays it over both doubts. The loss alone puts the subscription in doubt, so that payment
    // confirms it, and March is paid automatically.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut wallet).await;
    moved_some(&mut wallet, Collection::PayerHistory).await;
    // In March, January ended more than 30 days ago. The index isn't at the Homeserver, so
    // nobody can tell what was moved.
    w.clock.set_ms(january().ends_at + MOVED_AFTER_MS);
    idle(&w, &mut wallet).await;
    let shown = doubt(&mut wallet, &request, january(), PayOptions::default()).await;
    assert!(
        shown.before_loss.is_some() && shown.may_be_moved,
        "{shown:?}"
    );
    assert!(!shown.unverified_history, "{shown:?}");
    let automatic = by_policy(&mut wallet, &request, march()).await;
    assert!(doubt_of(&automatic).before_loss.is_some(), "{automatic:?}");
    let over = PayOptions::default().with_may_be_paid_confirmed(shown);
    let paid = by_user(&mut wallet, &request, january(), over).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    let automatic = by_policy(&mut wallet, &request, march()).await;
    assert!(
        matches!(automatic, Ok(PayOutcome::Paid { .. })),
        "{automatic:?}"
    );
    assert_eq!(executions(&w), 2);
}

#[tokio::test]
async fn test_billing_periods_after_a_loss_take_details_of_an_old_one_once_the_folder_was_read() {
    // January ended 30 days ago and its payee's record isn't here. It may have been moved, and
    // the history record that says so be lost with the service, whatever the loss's date, until
    // the shop has found no history file in the folder (Paykit spec 6.1, "Histories").
    let end = january().ends_at;
    for lost_at in [end + 60_000, START_MS + DAY_MS] {
        let w = World::new();
        let mut shop = w.join(&w.alice, "shop", selling()).await;
        let pay = AppScopes::new().pay().build().unwrap();
        let mut wallet = w.join(&w.bob, "wallet", pay).await;
        wallet.app_mut().invite(&w.alice_id()).await.unwrap();
        shop.app_mut().invite(&w.bob_id()).await.unwrap();
        let request = request_from(&mut shop, w.bob_id(), monthly()).await;
        wallet.receive(None).await.unwrap();
        wallet.accept_subscription(&request).await.unwrap();
        shop.receive(None).await.unwrap();
        let sale = shop.payee_activity().await.unwrap()[0].record;
        w.clock.set_ms(lost_at);
        declare_loss(&w);
        follow_loss(&mut shop).await;
        w.clock.set_ms(end + MOVED_AFTER_MS);
        shop.receive(None).await.unwrap();
        let until = end + MOVED_AFTER_MS + DAY_MS;
        let sent = details(january(), "lnbc1january", until);
        let error = shop
            .send_period_details(&sale, sent.clone())
            .await
            .unwrap_err();
        let held = matches!(error.refusal(), Some(Refusal::HeldForUser(_)));
        assert!(held, "{lost_at}: {error:?}");
        idle(&w, &mut shop).await;
        shop.send_period_details(&sale, sent).await.unwrap();
    }
}

/// Record `generation` as the newest provider loss the app knows of.
async fn record_loss(app: &mut Paykit, generation: u64) {
    app.app_mut()
        .protocol_commit(
            "paykit",
            &[LocalWrite::Put {
                key: b"rl".to_vec(),
                value: format!(r#"{{"v":10,"d":{generation}}}"#).into_bytes(),
            }],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn test_billing_periods_paid_over_an_unverified_history_confirm_no_subscription() {
    // A newer loss is recorded than the one whose window the wallet keeps, so its history is
    // unverified and no loss decides the doubt, which names the kept one all the same. The
    // user pays January over it, once. That confirms nothing: February waits for the user
    // then, and still once the kept loss decides.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut wallet).await;
    let loss = kept_loss(&wallet).await;
    record_loss(&mut wallet, loss.generation() + 1).await;
    let shown = doubt(&mut wallet, &request, january(), PayOptions::default()).await;
    assert_eq!(shown.before_loss, Some(loss));
    assert!(shown.unverified_history, "{shown:?}");
    let paid = by_user(
        &mut wallet,
        &request,
        january(),
        PayOptions::default().with_may_be_paid_confirmed(shown),
    )
    .await
    .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");

    into(&w, february());
    wallet.receive(None).await.unwrap();
    let automatic = by_policy(&mut wallet, &request, february()).await;
    assert!(doubt_of(&automatic).unverified_history, "{automatic:?}");
    record_loss(&mut wallet, loss.generation()).await;
    let automatic = by_policy(&mut wallet, &request, february()).await;
    let held = doubt_of(&automatic);
    assert_eq!(held.before_loss, Some(loss));
    assert!(!held.unverified_history, "{held:?}");
    assert_eq!(executions(&w), 1);
}

/// `backup` restored on `storage`, before its first read.
async fn restored_on(w: &World, storage: Arc<dyn StateStore>, backup: &PaykitBackup) -> Paykit {
    Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap()
}

/// How many subscriptions and one-time requests the user answered the loss's doubt of.
async fn answers_kept(app: &Paykit) -> usize {
    let kept = app.app().protocol_scan("paykit", b"pn/").await.unwrap();
    kept.len()
}

/// The user lets `request` go on over the hold a restore put on it, if any.
async fn end_restore_hold(app: &mut Paykit, request: &RequestRef) {
    if let Some(held) = app.request(request).await.unwrap().held {
        app.confirm_possibly_cancelled(request, &held, UserConfirmed::new())
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn test_billing_periods_restore_brings_only_the_confirmation_its_backup_holds() {
    // A backup taken after the loss and before the confirmation brings none, restored on
    // another device or in place over the wallet that has it: February waits for the user
    // again. One taken after the confirmation brings it, and February is paid.
    for (confirmed, in_place) in [(false, false), (false, true), (true, false)] {
        let case = format!("confirmed {confirmed}, in place {in_place}");
        let w = World::new();
        let storage = store();
        let mut shop = w.shop().await;
        let mut wallet = w.wallet_on("wallet", Arc::clone(&storage)).await;
        let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
        w.clock.advance_ms(60_000);
        declare_loss(&w);
        follow_loss(&mut wallet).await;
        let before = wallet.backup().await.unwrap();
        let paid =
            pay_over_the_doubt(&mut wallet, &request, january(), PayOptions::default()).await;
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{case}: {paid:?}");
        assert_eq!(answers_kept(&wallet).await, 1, "{case}");
        let after = wallet.backup().await.unwrap();
        drop(wallet);

        let target = if in_place { storage } else { store() };
        let backup = if confirmed { &after } else { &before };
        let mut app = restored_on(&w, target, backup).await;
        assert_eq!(answers_kept(&app).await, usize::from(confirmed), "{case}");
        app.receive(None).await.unwrap();
        app.reconcile().await.unwrap();
        app.finish_restore().await.unwrap();
        idle(&w, &mut app).await;
        end_restore_hold(&mut app, &request).await;
        into(&w, february());
        app.receive(None).await.unwrap();
        let automatic = by_policy(&mut app, &request, february()).await;
        if confirmed {
            assert!(
                matches!(automatic, Ok(PayOutcome::Paid { .. })),
                "{case}: {automatic:?}"
            );
        } else {
            let held = doubt_of(&automatic);
            assert_eq!(held.before_loss, Some(kept_loss(&app).await), "{case}");
        }
        assert_eq!(executions(&w), 1 + u64::from(confirmed), "{case}");
    }
}

#[tokio::test]
async fn test_billing_periods_restore_brings_no_confirmation_of_an_older_loss() {
    // The backup holds the confirmation after the first loss. Restored in place over the
    // wallet that followed the second one, it brings none; restored on another device, the
    // confirmation goes once the app follows that loss. February waits for the user.
    for in_place in [false, true] {
        let w = World::new();
        let storage = store();
        let mut shop = w.shop().await;
        let mut wallet = w.wallet_on("wallet", Arc::clone(&storage)).await;
        let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
        w.clock.advance_ms(60_000);
        declare_loss(&w);
        follow_loss(&mut wallet).await;
        let paid =
            pay_over_the_doubt(&mut wallet, &request, january(), PayOptions::default()).await;
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
        let backup = wallet.backup().await.unwrap();
        w.clock.advance_ms(60_000);
        declare_second_loss(&w);
        follow_loss(&mut wallet).await;
        let second = kept_loss(&wallet).await;
        drop(wallet);

        let target = if in_place { storage } else { store() };
        let mut app = restored_on(&w, target, &backup).await;
        assert_eq!(
            answers_kept(&app).await,
            usize::from(!in_place),
            "in place {in_place}"
        );
        follow_loss(&mut app).await;
        assert_eq!(answers_kept(&app).await, 0, "in place {in_place}");
        end_restore_hold(&mut app, &request).await;
        into(&w, february());
        app.receive(None).await.unwrap();
        let held = doubt_of(&by_policy(&mut app, &request, february()).await);
        assert_eq!(held.before_loss, Some(second), "in place {in_place}");
        assert_eq!(executions(&w), 1, "in place {in_place}");
    }
}
