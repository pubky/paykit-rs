//! Billing Periods of a subscription from before a provider loss (Paykit spec 7.3, "Consent
//! to one attempt", and 8.2): each is paid by hand once its user has seen that it may
//! already be paid, and nothing pays one automatically.

use paykit_lib::periods::PeriodRef;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    CommitOutcome, PayOptions, PayOutcome, Paykit, PaykitError, RailDeclaration, Refusal,
    RequestRef,
};
use pubky_dispatch_client::app::UserConfirmed;

use super::floor_rewrite::allowance;
use super::{
    declare_loss, declare_second_loss, doubt_of, executions, follow_loss, shown_generation,
};
use crate::common::{request_from, store, World};
use crate::period_payments::{by_policy, by_user, february, january, monthly, subscribed_to};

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

fn refused_with(paid: &paykit_sdk::Result<PayOutcome>) -> Option<&Refusal> {
    paid.as_ref().err().and_then(PaykitError::refusal)
}

#[tokio::test]
async fn test_billing_periods_after_a_loss_resume_never_repeats_a_consented_handoff() {
    // The user's consent covers one attempt: a payment handed off over the doubt whose
    // answer never came is not handed off again by a resume, on a method whose calls may be
    // repeated and that keeps no history.
    let w = World::new();
    w.rail.set_declaration(
        RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true),
    );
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
            PayOutcome::Uncertain { attempt_id: id, .. } if *id == attempt_id
        )),
        "{resumed:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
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
    follow_loss(&mut phone).await;
    let again = by_user(
        &mut wallet,
        &request,
        february(),
        early().with_may_be_paid_confirmed(shown),
    )
    .await;
    assert_eq!(refused_with(&again), Some(&Refusal::AlreadyPaid));
    assert_eq!(executions(&w), 1);
}

#[tokio::test]
async fn test_billing_periods_newer_loss_ends_a_consent() {
    // A consent names the loss it was shown under. After a newer one it pays nothing: not a
    // payment made with it then, nor one that was waiting before its handoff.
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
    assert_eq!(executions(&w), 0);
    let paid = by_user(
        &mut wallet,
        &request,
        february(),
        early().with_may_be_paid_confirmed(now),
    )
    .await
    .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(executions(&w), 1);
}

#[tokio::test]
async fn test_billing_periods_after_a_loss_are_never_paid_automatically() {
    // Neither the app's own policy nor an Allowance made since the loss pays a period of a
    // subscription from before it, whatever the user stated. A payment by hand over the
    // doubt that fails leaves the period in doubt.
    let w = World::new();
    w.rail.set_history_payer(w.alice_id());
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
            store(),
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
