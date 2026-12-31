use paykit_lib::PaymentEndpointPayload;
use paykit_sdk::{
    AppScopes, PayOptions, PayOutcome, PayeeStatus, PaykitConfig, PaymentMode, Stage,
};
use pubky_dispatch_client::app::{AppConfig, UserConfirmed};
use pubky_dispatch_core::claims::Outcome;

use crate::common::{btc, endpoint, store, FinishRestore, World};

mod recording;

#[tokio::test]
async fn test_offline_public_payment_is_recorded_once_on_reconnect() {
    pay_public(true).await;
}

#[tokio::test]
async fn test_offline_public_same_selection_pays_once_while_connected() {
    pay_public(false).await;
}

#[tokio::test]
async fn test_offline_public_refused_call_is_no_payment_started() {
    // The method refuses an offline payment's call: nothing was submitted. Like a refused
    // online call it is kept as no payment started, never as the method's failure, whose
    // history the recheck would ask about for nothing.
    let world = World::new();
    let mut wallet = world
        .wallet_with("wallet", store(), PaykitConfig::default())
        .await;
    let _shop = shop_with_endpoint(&world).await;
    wallet.receive(None).await.unwrap();
    world.router.remove(world.alice.origin());
    world.rail.next(paykit_sdk::rail::Behaviour::Refuse);
    let outcome = wallet
        .pay_without_request(payment(&world))
        .await
        .outcome
        .unwrap();
    let PayOutcome::Failed {
        attempt_id, reason, ..
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert!(
        reason.starts_with("the payment method refused the call"),
        "{reason}"
    );
    let key = format!("j/{}", attempt_id.to_text());
    let entry: serde_json::Value = serde_json::from_slice(
        &wallet
            .app()
            .protocol_get("paykit", key.as_bytes())
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        entry["d"]["failed_before_call"],
        serde_json::json!(true),
        "{entry}"
    );
    assert_eq!(
        entry["d"]["failed_by_method"],
        serde_json::json!(false),
        "{entry}"
    );
    let facts = format!("jf/{}", attempt_id.to_text());
    assert!(wallet
        .app()
        .protocol_get("paykit", facts.as_bytes())
        .await
        .unwrap()
        .is_none());
    assert!(world.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_offline_public_payment_rechecks_the_selected_transfer_before_handoff() {
    let world = World::new();
    let mut wallet = world
        .wallet_with("wallet", store(), PaykitConfig::default())
        .await;
    let _shop = shop_with_endpoint(&world).await;
    wallet.receive(None).await.unwrap();
    world.router.remove(world.alice.origin());
    // Planned at the amount paid, the method would transfer another just before handoff.
    world
        .rail
        .next_transfer_amounts(vec![Some(btc("0.001")), Some(btc("0.002"))]);

    let error = wallet
        .pay_without_request(payment(&world))
        .await
        .outcome
        .unwrap_err();
    let Some(paykit_sdk::Refusal::Transfer { quote, .. }) = error.refusal() else {
        panic!("{error:?}");
    };
    assert_eq!(quote.transfer.amount, Some(btc("0.002")));
    assert!(world.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_offline_public_recorded_payment_keeps_the_settled_mark_with_its_done() {
    // A payment made offline is recorded on reconnect and its `done` written: the
    // obligation's SETTLED mark is committed with that `done`, before any read of the feed
    // (Paykit spec 7.2, Kept proofs; 8.4).
    let world = World::new();
    let mut wallet = world.wallet("wallet").await;
    let _shop = shop_with_endpoint(&world).await;
    wallet.receive(None).await.unwrap();
    world.router.remove(world.alice.origin());
    let outcome = wallet
        .pay_without_request(payment(&world))
        .await
        .outcome
        .unwrap();
    assert!(
        matches!(outcome, PayOutcome::PaidOutcomeUnwritten { .. }),
        "{outcome:?}"
    );
    world.clock.advance_ms(30 * 60_000);
    world
        .router
        .add_dispatch(world.alice.origin(), world.alice.dispatch());
    wallet.resume_payments().await.unwrap();
    wallet.resume_payments().await.unwrap();
    let entry = wallet.payments().await.unwrap().remove(0);
    assert_eq!(entry.stage, Stage::Finished);
    let mark = format!("so/{}", pubky_dispatch_core::enc::b64(&entry.obligation));
    assert!(wallet
        .app()
        .protocol_get("paykit", mark.as_bytes())
        .await
        .unwrap()
        .is_some());
}

pub(crate) async fn shop_with_endpoint(world: &World) -> paykit_sdk::Paykit {
    let mut shop = world
        .join_with(
            &world.bob,
            "shop",
            AppScopes::new().request().build().unwrap(),
            PaykitConfig::default().with_app(AppConfig {
                publishes_record: true,
                ..AppConfig::default()
            }),
            store(),
        )
        .await;
    let chosen = endpoint("btc-lightning-bolt12");
    shop.set_public_endpoint(
        chosen.clone(),
        PaymentEndpointPayload::new("lno1tips").unwrap(),
    )
    .await
    .unwrap();
    shop.app_mut().invite(&world.alice_id()).await.unwrap();
    shop
}

pub(crate) fn payment(world: &World) -> paykit_sdk::UnrequestedPayment {
    paykit_sdk::UnrequestedPayment::new(world.bob_id(), btc("0.001")).with_options(
        PayOptions::default()
            .with_endpoint(endpoint("btc-lightning-bolt12"))
            .with_mode(PaymentMode::Public(UserConfirmed::new())),
    )
}

async fn pay_public(disconnect: bool) {
    let world = World::new();
    let mut wallet = world.wallet("wallet").await;
    let chosen = endpoint("btc-lightning-bolt12");
    let mut shop = shop_with_endpoint(&world).await;
    let offer =
        pubky_dispatch_core::records::AppRecord::verify(shop.app().record(), &world.bob_id())
            .unwrap();
    assert_eq!(offer.expires_at(), None);
    wallet.receive(None).await.unwrap();
    if disconnect {
        world.router.remove(world.alice.origin());
    }
    let outcome = wallet
        .pay_without_request(payment(&world))
        .await
        .outcome
        .unwrap();
    let attempt_id = match (disconnect, outcome) {
        (true, PayOutcome::PaidOutcomeUnwritten { attempt_id, .. })
        | (false, PayOutcome::Paid { attempt_id, .. }) => attempt_id,
        (_, other) => panic!("{other:?}"),
    };
    assert_eq!(world.rail.executions(&attempt_id), 1);
    let entries = wallet.payments().await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].endpoint_id, chosen);
    assert_eq!(entries[0].attempt_id, attempt_id);
    assert_eq!(world.rail.paid_amount(&attempt_id), Some(btc("0.001")));
    if disconnect {
        assert_eq!(entries[0].stage, Stage::RailPaid);
        shop.receive(None).await.unwrap();
        assert!(shop.payee_activity().await.unwrap().is_empty());
        world.clock.advance_ms(30 * 60_000);
        world
            .router
            .add_dispatch(world.alice.origin(), world.alice.dispatch());
    }
    wallet.resume_payments().await.unwrap();
    wallet.resume_payments().await.unwrap();
    let claim = wallet
        .app_mut()
        .read_claim(&entries[0].obligation)
        .await
        .unwrap()
        .unwrap()
        .view;
    assert_eq!(claim.attempts.len(), 1);
    assert_eq!(
        claim.attempt(&attempt_id.to_bytes()).unwrap().outcome,
        Outcome::Done
    );
    let recorded = wallet.payments().await.unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].attempt_id, attempt_id);
    assert_eq!(recorded[0].stage, Stage::Finished);
    assert_eq!(world.rail.executions(&attempt_id), 1);
    assert_eq!(world.rail.pay_calls(&attempt_id), 1);
    shop.receive(None).await.unwrap();
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1);
    assert_eq!(sales[0].status, PayeeStatus::ProofReceived);
}

#[tokio::test]
async fn test_offline_public_confirmed_transfer_is_the_amount_recorded_and_proven() {
    // Bob's public endpoint fixes 0.002 btc where alice enters 0.001, and she confirms it:
    // the record and the proof state the 0.002 that moved, and bob's method confirms the
    // payment, made while her Dispatch answers or recorded once it does again (Paykit spec
    // 8.4, "Late recording"; wire 4.10, 5.3).
    for disconnect in [false, true] {
        let world = World::new();
        let mut wallet = world.wallet("wallet").await;
        let mut shop = shop_with_endpoint(&world).await;
        let fixed = PaymentEndpointPayload::new("lno1tips?amount=0.002").unwrap();
        shop.set_public_endpoint(endpoint("btc-lightning-bolt12"), fixed)
            .await
            .unwrap();
        wallet.receive(None).await.unwrap();
        if disconnect {
            world.router.remove(world.alice.origin());
        }
        let refused = wallet.pay_without_request(payment(&world)).await.outcome;
        let refused = refused.unwrap_err();
        let Some(paykit_sdk::Refusal::Transfer { quote, .. }) = refused.refusal() else {
            panic!("{refused:?}");
        };
        let mut confirmed = payment(&world);
        confirmed.options = confirmed.options.with_transfer_confirmed((**quote).clone());
        let attempt_id = wallet
            .pay_without_request(confirmed)
            .await
            .outcome
            .unwrap()
            .attempt_id();
        assert_eq!(world.rail.paid_amount(&attempt_id), Some(btc("0.002")));
        if disconnect {
            world
                .router
                .add_dispatch(world.alice.origin(), world.alice.dispatch());
            wallet.resume_payments().await.unwrap();
            wallet.flush().await.unwrap();
        }
        assert_eq!(
            wallet.payments().await.unwrap()[0].stage,
            Stage::Finished,
            "disconnected: {disconnect}"
        );
        shop.receive(None).await.unwrap();
        shop.receive(None).await.unwrap();
        let sale = shop.payee_activity().await.unwrap()[0].clone();
        assert_eq!(sale.amount, Some(btc("0.002")));
        assert!(shop.confirm_payment(&sale.record).await.unwrap().is_some());
    }
}

#[tokio::test]
async fn test_offline_public_paid_journal_after_restore_waits_on_silent_claim() {
    use paykit_sdk::{Paykit, Rail};
    use std::sync::Arc;
    let world = World::new();
    let mut wallet = world.wallet("wallet").await;
    let _shop = shop_with_endpoint(&world).await;
    wallet.receive(None).await.unwrap();
    world.router.remove(world.alice.origin());
    let id = wallet
        .pay_without_request(payment(&world))
        .await
        .outcome
        .unwrap()
        .attempt_id();
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    world
        .router
        .add_dispatch(world.alice.origin(), world.alice.dispatch());
    let mut restored = Paykit::restore(
        world.env(&world.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&world.rail) as Arc<dyn Rail>,
        world.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    restored.reconcile().await.unwrap();
    restored.finish_restore().await.unwrap();
    restored.resume_payments().await.unwrap();
    assert!(restored
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .is_none());
    assert_eq!(restored.payments().await.unwrap()[0].stage, Stage::RailPaid);
    assert_eq!(world.rail.pay_calls(&id), 1);
}

/// A restored offline public payment still open in its backup, with method history available.
async fn restored_open_attempt_with_history(
    history_survives_restore: bool,
) -> (World, paykit_sdk::Paykit, paykit_lib::AttemptId) {
    use paykit_sdk::{Paykit, Rail};
    use std::sync::Arc;

    let world = World::new();
    world.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(history_survives_restore),
    );
    let mut wallet = world.wallet("wallet").await;
    let _shop = shop_with_endpoint(&world).await;
    wallet.receive(None).await.unwrap();
    world.router.remove(world.alice.origin());
    world.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let PayOutcome::Pending { attempt_id: id, .. } = wallet
        .pay_without_request(payment(&world))
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open offline attempt");
    };
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    world
        .router
        .add_dispatch(world.alice.origin(), world.alice.dispatch());

    let mut restored = Paykit::restore(
        world.env(&world.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&world.rail) as Arc<dyn Rail>,
        world.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut restored).await;
    (world, restored, id)
}

#[tokio::test]
async fn test_offline_public_restored_open_attempt_ignores_failed_history_that_does_not_survive_restore(
) {
    let (world, mut restored, id) = restored_open_attempt_with_history(false).await;
    world.rail.settle(&id, false);
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Uncertain { attempt_id, .. }] if *attempt_id == id
        ),
        "{outcomes:?}"
    );
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 1, "{payments:?}");
    assert_eq!(payments[0].attempt_id, id);
    assert_eq!(payments[0].stage, Stage::Paying, "{payments:?}");
    assert!(payments[0].restored, "{payments:?}");
    assert_eq!(world.rail.pay_calls(&id), 1);
    assert_eq!(world.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_offline_public_restored_open_attempt_uses_failed_history_that_survives_restore() {
    let (world, mut restored, id) = restored_open_attempt_with_history(true).await;
    world.rail.settle(&id, false);
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Failed { attempt_id, .. }] if *attempt_id == id
        ),
        "{outcomes:?}"
    );
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 1, "{payments:?}");
    assert_eq!(payments[0].attempt_id, id);
    assert_eq!(payments[0].stage, Stage::Finished, "{payments:?}");
    assert!(payments[0].restored, "{payments:?}");
    assert_eq!(world.rail.pay_calls(&id), 1);
    assert_eq!(world.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_offline_public_restored_open_attempt_ignores_paid_history_that_does_not_survive_restore(
) {
    let (world, mut restored, id) = restored_open_attempt_with_history(false).await;
    world.rail.settle(&id, true);
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Uncertain { attempt_id, .. }] if *attempt_id == id
        ),
        "{outcomes:?}"
    );
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 1, "{payments:?}");
    assert!(!payments[0].paid_by_method, "{payments:?}");
    assert!(payments[0].restored, "{payments:?}");
    assert_eq!(payments[0].stage, Stage::Paying, "{payments:?}");
    assert_eq!(world.rail.pay_calls(&id), 1);
    assert_eq!(world.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_offline_public_restored_open_attempt_uses_pending_history_that_does_not_survive_restore(
) {
    let (world, mut restored, id) = restored_open_attempt_with_history(false).await;
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Pending { attempt_id, .. }] if *attempt_id == id
        ),
        "{outcomes:?}"
    );
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 1, "{payments:?}");
    assert!(!payments[0].paid_by_method, "{payments:?}");
    assert!(payments[0].restored, "{payments:?}");
    assert_eq!(payments[0].stage, Stage::Paying, "{payments:?}");
    assert_eq!(world.rail.pay_calls(&id), 1);
    assert_eq!(world.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_offline_public_late_success_records_original_attempt() {
    use paykit_sdk::rail::Behaviour;
    let world = World::new();
    let mut wallet = world.wallet("wallet").await;
    let _shop = shop_with_endpoint(&world).await;
    wallet.receive(None).await.unwrap();
    world.router.remove(world.alice.origin());
    world.rail.next(Behaviour::Fail);
    let outcome = wallet
        .pay_without_request(payment(&world))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Failed { .. }));
    let id = outcome.attempt_id();
    world
        .router
        .add_dispatch(world.alice.origin(), world.alice.dispatch());
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    // The claim the payment would have written through the dispatch: its attempt ID blinded
    // with the payer's naming key (Paykit wire 1.5).
    assert_eq!(
        obligation,
        paykit_lib::derive::payment_obligation(wallet.app().naming_key(), &id)
    );
    assert!(wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .is_none());
    world.rail.complete_after_failure(&id);
    wallet.resume_payments().await.unwrap();
    wallet.resume_payments().await.unwrap();
    let claim = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view;
    assert_eq!(claim.attempts.len(), 1);
    assert_eq!(
        claim.attempt(&id.to_bytes()).unwrap().outcome,
        Outcome::Done
    );
    assert_eq!(world.rail.pay_calls(&id), 1);
}

#[tokio::test]
async fn test_offline_public_existing_claim_keeps_its_original_deadline() {
    use pubky_dispatch_client::app::{ClaimOp, OpBatch};
    let world = World::new();
    let mut wallet = world.wallet("wallet").await;
    let _shop = shop_with_endpoint(&world).await;
    wallet.receive(None).await.unwrap();
    world.router.remove(world.alice.origin());
    let id = wallet
        .pay_without_request(payment(&world))
        .await
        .outcome
        .unwrap()
        .attempt_id();
    let key = wallet.payments().await.unwrap()[0].obligation;
    world
        .router
        .add_dispatch(world.alice.origin(), world.alice.dispatch());
    let op = ClaimOp::attempt(key, 0, id.to_bytes(), 300, None);
    wallet
        .app_mut()
        .submit_batch(OpBatch::new().op(op.kind()))
        .await
        .unwrap();
    wallet.resume_payments().await.unwrap();
    wallet.resume_payments().await.unwrap();
    let claim = wallet
        .app_mut()
        .read_claim(&key)
        .await
        .unwrap()
        .unwrap()
        .view;
    assert_eq!(claim.deadline, None);
    assert_eq!(claim.attempts.len(), 1);
    assert_eq!(
        claim.attempt(&id.to_bytes()).unwrap().outcome,
        Outcome::Done
    );
    assert_eq!(world.rail.pay_calls(&id), 1);
}

/// The recording of an offline payment applies and its answer is lost, so its entry names no
/// deadline yet. The user's `done` marks the obligation settled until the claim's own
/// deadline and the time it is kept after, never until the longer time of a claim with no
/// deadline: the mark never comes down, and a later bound would raise a false rollback alarm
/// once the claim is gone (Paykit spec 7.2, Kept proofs). `restored`: the `done` is of a
/// wallet restored from a backup taken before the method answered, whose entry holds no proof.
async fn users_done_marks_the_claim_settled_by_its_own_deadline(restored: bool) {
    use pubky_dispatch_client::app::UserConfirmed;
    use pubky_dispatch_client::testing::Fault;
    let world = World::new();
    let mut wallet = world.wallet("wallet").await;
    let _shop = shop_with_endpoint(&world).await;
    wallet.receive(None).await.unwrap();
    world.router.remove(world.alice.origin());
    world.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let id = wallet
        .pay_without_request(payment(&world))
        .await
        .outcome
        .unwrap()
        .attempt_id();
    let backup = wallet.backup().await.unwrap();
    let key = wallet.payments().await.unwrap()[0].obligation;
    world.rail.settle(&id, true);
    world
        .router
        .add_dispatch(world.alice.origin(), world.alice.dispatch());
    for _ in 0..2 {
        world.alice.dispatch().fail_next(Fault::LoseAnswer {
            path: "/ops".into(),
        });
    }
    let _ = wallet.resume_payments().await;
    if restored {
        drop(wallet);
        wallet = paykit_sdk::Paykit::restore(
            world.env(&world.alice, store()),
            PaykitConfig::default(),
            &backup,
            std::sync::Arc::clone(&world.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
            world.timer(),
        )
        .await
        .unwrap();
        crate::common::finish_listing(&mut wallet).await;
    }
    let entry = crate::local_state::held_json(&wallet, &crate::local_state::journal(&id)).await;
    assert!(entry["d"]["deadline"].is_null(), "{entry}");
    let stage = wallet.payments().await.unwrap()[0].stage;
    assert_eq!(
        stage,
        if restored {
            Stage::Paying
        } else {
            Stage::RailPaid
        }
    );
    let deadline = crate::paid_after_failure::pinned_deadline(&mut wallet, &key).await;
    wallet
        .resolve_attempt(&key, id, paykit_sdk::Resolution::Done, UserConfirmed::new())
        .await
        .unwrap();
    let mark = format!("so/{}", pubky_dispatch_core::enc::b64(&key));
    assert_eq!(
        crate::local_state::held_json(&wallet, &mark).await["d"]["deletable_from_ms"]["1"],
        serde_json::json!(deadline + pubky_dispatch_core::claims::RECONCILIATION_MS)
    );
}

#[tokio::test]
async fn test_offline_public_users_done_restored_marks_settled_by_the_claims_deadline() {
    users_done_marks_the_claim_settled_by_its_own_deadline(true).await;
}

#[tokio::test]
async fn test_offline_public_users_done_reported_made_marks_settled_by_the_claims_deadline() {
    users_done_marks_the_claim_settled_by_its_own_deadline(false).await;
}

#[tokio::test]
async fn test_offline_public_lost_provider_does_not_release_an_unanswered_recording() {
    use pubky_dispatch_client::app::ClaimAttempt;
    use pubky_dispatch_client::testing::Fault;
    let world = World::new();
    let mut wallet = world.wallet("wallet").await;
    let _shop = shop_with_endpoint(&world).await;
    wallet.receive(None).await.unwrap();
    world.router.remove(world.alice.origin());
    let id = wallet
        .pay_without_request(payment(&world))
        .await
        .outcome
        .unwrap()
        .attempt_id();
    let key = wallet.payments().await.unwrap()[0].obligation;
    world
        .router
        .add_dispatch(world.alice.origin(), world.alice.dispatch());
    world.alice.dispatch().fail_next(Fault::Unanswered {
        path: "/ops".into(),
        after: 0,
    });
    // A second unanswered send also covers the ordinary outbox pass at the end of resume.
    world.alice.dispatch().fail_next(Fault::Unanswered {
        path: "/ops".into(),
        after: 0,
    });
    wallet.resume_payments().await.unwrap();
    let kept = wallet
        .app()
        .kept_attempt(ClaimAttempt {
            claim_key: key,
            attempt_id: id.to_bytes(),
        })
        .await
        .unwrap();
    assert!(kept.is_some());
    crate::provider_loss::declare_loss(&world);
    crate::provider_loss::follow_loss(&mut wallet).await;
    wallet.resume_payments().await.unwrap();
    assert!(wallet.app_mut().read_claim(&key).await.unwrap().is_none());
    assert_eq!(wallet.payments().await.unwrap()[0].stage, Stage::RailPaid);
    assert_eq!(world.rail.pay_calls(&id), 1);
}

#[tokio::test]
async fn test_offline_public_applied_recording_with_lost_answer_finishes_after_expiry() {
    use pubky_dispatch_client::testing::Fault;
    let world = World::new();
    let mut wallet = world.wallet("wallet").await;
    let _shop = shop_with_endpoint(&world).await;
    wallet.receive(None).await.unwrap();
    world.router.remove(world.alice.origin());
    let id = wallet
        .pay_without_request(payment(&world))
        .await
        .outcome
        .unwrap()
        .attempt_id();
    let key = wallet.payments().await.unwrap()[0].obligation;
    world
        .router
        .add_dispatch(world.alice.origin(), world.alice.dispatch());
    world.alice.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    // The final ordinary flush also misses the answer. The service has already applied
    // the original attempt and payer record in one transaction.
    world.alice.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    wallet.resume_payments().await.unwrap();
    let written = wallet
        .app_mut()
        .read_claim(&key)
        .await
        .unwrap()
        .unwrap()
        .view;
    assert_eq!(
        written.attempt(&id.to_bytes()).unwrap().outcome,
        Outcome::Open
    );
    world.clock.advance_ms(600_001);
    wallet.resume_payments().await.unwrap();
    let view = wallet
        .app_mut()
        .read_claim(&key)
        .await
        .unwrap()
        .unwrap()
        .view;
    assert_eq!(view.attempts.len(), 1);
    assert_eq!(view.deadline, written.deadline);
    assert_eq!(view.attempt(&id.to_bytes()).unwrap().outcome, Outcome::Done);
    assert_eq!(world.rail.pay_calls(&id), 1);
    // Recorded on a claim that showed the attempt open: nothing is named paid.
    let record = format!("ps/{}", pubky_dispatch_core::enc::b64(&key));
    assert!(!crate::paid_after_failure::holds(&wallet, &record).await);
}

#[tokio::test]
async fn test_offline_public_payment_after_backup_survives_in_place_restore_and_records_on_claim() {
    offline_payment_survives_an_in_place_restore(false).await;
}

#[tokio::test]
async fn test_offline_public_payment_in_the_backup_keeps_its_uninterrupted_history_in_place() {
    // The backup holds the offline payment too, as awaiting its recording. A backup never
    // proves that no recording batch went after it was taken; the installation's own entry
    // does, as no marker of a recording batch is beside it. Restored in place, the payment
    // keeps that history and records its first attempt on the claim (Paykit spec 8.4,
    // "Without the dispatch").
    offline_payment_survives_an_in_place_restore(true).await;
}

#[tokio::test]
async fn test_offline_public_payment_recorded_since_the_backup_takes_no_uninterrupted_history() {
    in_place_restore_after_a_submitted_recording(true).await;
}

#[tokio::test]
async fn test_offline_public_payment_with_a_recording_marker_takes_no_uninterrupted_history() {
    in_place_restore_after_a_submitted_recording(false).await;
}

#[tokio::test]
async fn test_offline_public_queued_recording_since_settled_by_the_user_restores_in_place() {
    // The backup holds the recording of an offline payment as sent with no answer. Since
    // then it was applied, and the user marked the payment made while no claim showed it, as
    // after a provider loss. Restored in place, the installation's copy stands, so the
    // backup's recording has nothing left to record: its marker goes, and nothing is recorded
    // or paid again (Paykit spec 7.2, 8.4).
    use paykit_sdk::{Paykit, Rail};
    use pubky_dispatch_client::app::LocalWrite;
    use pubky_dispatch_client::testing::Fault;
    use std::sync::Arc;
    let world = World::new();
    let storage = store();
    let mut wallet = world
        .wallet_with("wallet", Arc::clone(&storage), PaykitConfig::default())
        .await;
    let _shop = shop_with_endpoint(&world).await;
    wallet.receive(None).await.unwrap();
    world.router.remove(world.alice.origin());
    let id = wallet
        .pay_without_request(payment(&world))
        .await
        .outcome
        .unwrap()
        .attempt_id();
    world
        .router
        .add_dispatch(world.alice.origin(), world.alice.dispatch());
    for _ in 0..2 {
        world.alice.dispatch().fail_next(Fault::LoseAnswer {
            path: "/ops".into(),
        });
    }
    wallet.resume_payments().await.unwrap();
    let marker = format!("off/{}", id.to_text()).into_bytes();
    let at = format!("j/{}", id.to_text()).into_bytes();
    let held =
        async |app: &Paykit, key: &[u8]| app.app().protocol_get("paykit", key).await.unwrap();
    assert!(held(&wallet, &marker).await.is_some());
    let backup = wallet.backup().await.unwrap();
    wallet.resume_payments().await.unwrap();
    assert!(held(&wallet, &marker).await.is_none());
    let mut entry: serde_json::Value =
        serde_json::from_slice(&held(&wallet, &at).await.unwrap()).unwrap();
    assert_eq!(entry["d"]["offline"], "Applied");
    entry["d"]["restored"] = true.into();
    entry["d"]["user_paid"] = true.into();
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[LocalWrite::Put {
                key: at.clone(),
                value: serde_json::to_vec(&entry).unwrap(),
            }],
        )
        .await
        .unwrap();
    drop(wallet);
    let mut restored = Paykit::restore(
        world.env(&world.alice, storage),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&world.rail) as Arc<dyn Rail>,
        world.timer(),
    )
    .await
    .unwrap();
    assert!(held(&restored, &marker).await.is_none());
    let kept: serde_json::Value =
        serde_json::from_slice(&held(&restored, &at).await.unwrap()).unwrap();
    assert_eq!(kept["d"]["offline"], "Applied");
    assert_eq!(kept["d"]["user_paid"], true);
    restored.receive(None).await.unwrap();
    restored.reconcile().await.unwrap();
    restored.finish_restore().await.unwrap();
    restored.resume_payments().await.unwrap();
    assert_eq!(restored.payments().await.unwrap()[0].stage, Stage::Finished);
    assert_eq!(world.rail.executions(&id), 1);
    assert_eq!(world.rail.pay_calls(&id), 1);
}

/// An offline public payment is in a backup as awaiting its recording; then the
/// installation submits that recording, its answer arriving where `answered` (the
/// installation's entry `Applied`), or never, leaving the installation's recording marker
/// beside its entry. Restored in place, the backup's entry takes no uninterrupted history
/// from the installation, whose copy has a recording submitted, so the restore never records
/// it a second time, and the payment is made once (Paykit spec 8.4, "Without the dispatch").
async fn in_place_restore_after_a_submitted_recording(answered: bool) {
    use paykit_sdk::{Paykit, Rail};
    use std::sync::Arc;
    let world = World::new();
    let storage = store();
    let wallet = world
        .wallet_with("wallet", Arc::clone(&storage), PaykitConfig::default())
        .await;
    let app_id = wallet.app_id();
    drop(wallet);
    let seen = Arc::new(SeenOps {
        inner: Arc::clone(&world.router),
        bodies: std::sync::Mutex::new(Vec::new()),
    });
    let mut wallet = world
        .load_with_transport(
            &world.alice,
            Arc::clone(&storage),
            app_id,
            Arc::clone(&seen) as Arc<dyn pubky_dispatch_client::transport::Transport>,
        )
        .await;
    let _shop = shop_with_endpoint(&world).await;
    wallet.receive(None).await.unwrap();
    world.router.remove(world.alice.origin());
    let id = wallet
        .pay_without_request(payment(&world))
        .await
        .outcome
        .unwrap()
        .attempt_id();
    let backup = wallet.backup().await.unwrap();
    let entry_key = format!("j/{}", id.to_text()).into_bytes();
    let offline = async |app: &Paykit| -> serde_json::Value {
        let held = app
            .app()
            .protocol_get("paykit", &entry_key)
            .await
            .unwrap()
            .unwrap();
        serde_json::from_slice::<serde_json::Value>(&held).unwrap()["d"]["offline"].clone()
    };
    assert_eq!(offline(&wallet).await, "AwaitingRecording");
    world
        .router
        .add_dispatch(world.alice.origin(), world.alice.dispatch());
    if answered {
        wallet.receive(None).await.unwrap();
        wallet.resume_payments().await.unwrap();
        assert_eq!(offline(&wallet).await, "Applied");
    } else {
        // The recording goes, and its answer never comes; nor does the outbox pass's.
        for _ in 0..2 {
            world
                .alice
                .dispatch()
                .fail_next(pubky_dispatch_client::testing::Fault::Unanswered {
                    path: "/ops".into(),
                    after: 0,
                });
        }
        wallet.resume_payments().await.unwrap();
        let marker = format!("off/{}", id.to_text()).into_bytes();
        assert!(wallet
            .app()
            .protocol_get("paykit", &marker)
            .await
            .unwrap()
            .is_some());
        assert_eq!(offline(&wallet).await, "AwaitingRecording");
    }
    assert_eq!(seen.recordings(&id), 1);
    drop(wallet);
    let mut env = world.env(&world.alice, storage);
    env.transport = Arc::clone(&seen) as Arc<dyn pubky_dispatch_client::transport::Transport>;
    let mut restored = Paykit::restore(
        env,
        PaykitConfig::default(),
        &backup,
        Arc::clone(&world.rail) as Arc<dyn Rail>,
        world.timer(),
    )
    .await
    .unwrap();
    assert_eq!(offline(&restored).await, "AwaitingRecording");
    // Nothing records the attempt again: the recording submitted before is the only one.
    restored.receive(None).await.unwrap();
    restored.reconcile().await.unwrap();
    restored.finish_restore().await.unwrap();
    restored.resume_payments().await.unwrap();
    restored.resume_payments().await.unwrap();
    assert_eq!(seen.recordings(&id), 1);
    assert_eq!(world.rail.executions(&id), 1);
    assert_eq!(world.rail.pay_calls(&id), 1);
}

/// An offline public payment made with its proof while the Dispatch is unreachable, then a
/// backup taken before it (or after it, when `backup_after_payment`) restored in place over
/// the same installation store: once the Dispatch is back, the payment is recorded on its
/// claim and its proof reaches the payee, without paying twice (Paykit spec 7.2, 8.4).
async fn offline_payment_survives_an_in_place_restore(backup_after_payment: bool) {
    use paykit_sdk::{Paykit, Rail};
    use std::sync::Arc;
    let world = World::new();
    let storage = store();
    let mut wallet = world
        .wallet_with("wallet", Arc::clone(&storage), PaykitConfig::default())
        .await;
    let mut shop = shop_with_endpoint(&world).await;
    wallet.receive(None).await.unwrap();
    let before = wallet.backup().await.unwrap();

    // Dispatch goes offline; wallet makes an offline public payment and gets its proof.
    world.router.remove(world.alice.origin());
    let id = wallet
        .pay_without_request(payment(&world))
        .await
        .outcome
        .unwrap()
        .attempt_id();
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let backup = if backup_after_payment {
        wallet.backup().await.unwrap()
    } else {
        before
    };
    drop(wallet);

    // Restore the backup in place over the same installation store.
    let mut restored = Paykit::restore(
        world.env(&world.alice, storage),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&world.rail) as Arc<dyn Rail>,
        world.timer(),
    )
    .await
    .unwrap();
    let kept = restored.payments().await.unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].attempt_id, id);
    assert!(kept[0].paid_by_method);
    assert_eq!(kept[0].stage, Stage::RailPaid);

    // Dispatch comes back online: the offline payment is recorded on its claim and its proof
    // reaches the payee without paying twice (Paykit spec 7.2, 8.4).
    world
        .router
        .add_dispatch(world.alice.origin(), world.alice.dispatch());
    restored.receive(None).await.unwrap();
    restored.reconcile().await.unwrap();
    restored.finish_restore().await.unwrap();
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Paid { attempt_id, proof_msg_id: Some(_), .. }] if *attempt_id == id
        ),
        "{outcomes:?}"
    );
    let claim = restored
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view;
    assert_eq!(claim.attempts.len(), 1);
    assert_eq!(
        claim.attempt(&id.to_bytes()).unwrap().outcome,
        Outcome::Done
    );
    assert_eq!(restored.payments().await.unwrap()[0].stage, Stage::Finished);
    assert_eq!(world.rail.executions(&id), 1);
    assert_eq!(world.rail.pay_calls(&id), 1);
    shop.receive(None).await.unwrap();
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1);
    assert_eq!(sales[0].status, PayeeStatus::ProofReceived);
}

/// The bodies of every batch sent to a Dispatch, as they go.
struct SeenOps {
    inner: std::sync::Arc<pubky_dispatch_client::testing::Router>,
    bodies: std::sync::Mutex<Vec<Vec<u8>>>,
}

impl SeenOps {
    /// How many batches carried a claim `attempt` op of `attempt`: a kept batch sent again
    /// counts once.
    fn recordings(&self, attempt: &paykit_lib::AttemptId) -> usize {
        let mut batches = std::collections::BTreeSet::new();
        for body in self.bodies.lock().unwrap().iter() {
            let sent: serde_json::Value = serde_json::from_slice(body).unwrap();
            for op in sent["ops"].as_array().unwrap() {
                let Some(signed) = op["body"].as_str() else {
                    continue;
                };
                let op: serde_json::Value =
                    serde_json::from_slice(&pubky_dispatch_core::enc::unb64(signed).unwrap())
                        .unwrap();
                if op["op"] == "claim"
                    && op["type"] == "attempt"
                    && op["attempt_id"] == attempt.to_text()
                {
                    batches.insert(op["batch"]["id"].as_str().unwrap().to_owned());
                }
            }
        }
        batches.len()
    }
}

impl pubky_dispatch_client::transport::Transport for SeenOps {
    fn sleep(&self, ms: u64) -> pubky_dispatch_client::transport::BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(
        &self,
        request: pubky_dispatch_client::transport::Request,
    ) -> pubky_dispatch_client::transport::BoxFuture<
        '_,
        Result<
            pubky_dispatch_client::transport::Response,
            pubky_dispatch_client::error::TransportError,
        >,
    > {
        if request.method == "POST" && request.path_and_query.ends_with("/ops") {
            self.bodies.lock().unwrap().push(request.body.clone());
        }
        self.inner.send(request)
    }

    fn send_before<'a>(
        &'a self,
        request: pubky_dispatch_client::transport::Request,
        first: &'a pubky_dispatch_client::transport::FirstSend,
    ) -> pubky_dispatch_client::transport::BoxFuture<
        'a,
        Result<
            pubky_dispatch_client::transport::Response,
            pubky_dispatch_client::error::TransportError,
        >,
    > {
        if request.method == "POST" && request.path_and_query.ends_with("/ops") {
            self.bodies.lock().unwrap().push(request.body.clone());
        }
        self.inner.send_before(request, first)
    }
}

#[tokio::test]
async fn test_offline_public_late_recording_on_a_failed_claim_names_its_obligation_paid() {
    // The recording applied but its answer was lost; the claim then shows the attempt
    // `failed` when the late recording reads it. The recording's own commit puts the claim's
    // failure in the facts beside the proof and names the obligation paid, so no stop before
    // the outcome is written leaves the entry saying more than its facts (Paykit spec 7.1,
    // No new attempt once paid).
    use pubky_dispatch_client::app::{ClaimOp, OpBatch};
    use pubky_dispatch_client::testing::Fault;
    use pubky_dispatch_core::enc::b64;
    let world = World::new();
    let storage = std::sync::Arc::new(crate::paid_after_failure::RecordingStore::default());
    let mut wallet = world
        .wallet_on(
            "wallet",
            std::sync::Arc::clone(&storage)
                as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
        )
        .await;
    let _shop = shop_with_endpoint(&world).await;
    wallet.receive(None).await.unwrap();
    world.router.remove(world.alice.origin());
    let id = wallet
        .pay_without_request(payment(&world))
        .await
        .outcome
        .unwrap()
        .attempt_id();
    let key = wallet.payments().await.unwrap()[0].obligation;
    world
        .router
        .add_dispatch(world.alice.origin(), world.alice.dispatch());
    world.alice.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    world.alice.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    wallet.resume_payments().await.unwrap();
    let view = wallet
        .app_mut()
        .read_claim(&key)
        .await
        .unwrap()
        .unwrap()
        .view;
    let op = ClaimOp::failed(key, view.step, id.to_bytes());
    wallet
        .app_mut()
        .submit_batch(OpBatch::new().op(op.kind()))
        .await
        .unwrap();
    let record = format!("ps/{}", b64(&key));
    let facts_key = format!("jf/{}", id.to_text());
    assert!(!crate::paid_after_failure::holds(&wallet, &record).await);
    world.clock.advance_ms(600_001);
    wallet.resume_payments().await.unwrap();
    // The commit that first journals the claim's failure is the one that puts it in the
    // facts, names the obligation and drops the recording marker.
    let (first, deleted) = storage
        .first_writing(&crate::local_state::journal(&id), |entry| {
            entry["d"]["failed_on_claim"] == serde_json::json!(true)
        })
        .expect("a commit journals the claim's failure");
    for key in [
        format!("p/paykit/{facts_key}"),
        format!("p/paykit/{record}"),
    ] {
        assert!(first.contains(&key.into_bytes()), "{first:?}");
    }
    let marker = format!("p/paykit/off/{}", id.to_text()).into_bytes();
    assert!(deleted.contains(&marker), "{deleted:?}");
    assert!(crate::paid_after_failure::holds(&wallet, &record).await);
    let facts: serde_json::Value = serde_json::from_slice(
        &wallet
            .app()
            .protocol_get("paykit", facts_key.as_bytes())
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(facts["d"]["failed_on_claim"], serde_json::json!(true));
    assert!(!facts["d"]["proof"].is_null());
    assert_eq!(world.rail.pay_calls(&id), 1);
}

/// The method's own answer to a restored offline handoff is the `Pending` its `pay` gave,
/// while its history, which survives the restore, shows the payment made since: the resume
/// reads the history and journals the proof (Paykit spec 7.2).
#[tokio::test]
async fn test_offline_public_restored_kept_pending_answer_reads_paid_history() {
    let (world, mut restored, id) = restored_open_attempt_with_history(true).await;
    world
        .rail
        .keep_handoff_answer(&id, paykit_sdk::rail::RailOutcome::Pending);
    world.rail.settle(&id, true);
    restored.resume_payments().await.unwrap();
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 1, "{payments:?}");
    assert!(payments[0].paid_by_method, "{payments:?}");
    assert_eq!(world.rail.pay_calls(&id), 1);
}

/// The method's own answer to a restored offline handoff is `Failed`, while its history, which
/// survives the restore, shows the payment made or still running: the history is read all the
/// same, and the payment is never written failed (Paykit spec 7.1, No new attempt once paid;
/// 7.2).
async fn restored_kept_failed_answer(history_paid: bool) {
    let (world, mut restored, id) = restored_open_attempt_with_history(true).await;
    world
        .rail
        .keep_handoff_answer(&id, paykit_sdk::rail::RailOutcome::Failed);
    if history_paid {
        world.rail.settle(&id, true);
    }
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        !outcomes
            .iter()
            .any(|outcome| matches!(outcome, PayOutcome::Failed { .. })),
        "{outcomes:?}"
    );
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 1, "{payments:?}");
    assert_eq!(payments[0].paid_by_method, history_paid, "{payments:?}");
    assert_eq!(world.rail.pay_calls(&id), 1);
}

#[tokio::test]
async fn test_offline_public_restored_kept_failed_answer_reads_paid_history() {
    restored_kept_failed_answer(true).await;
}

#[tokio::test]
async fn test_offline_public_restored_kept_failed_answer_reads_pending_history() {
    restored_kept_failed_answer(false).await;
}

/// The method's own `Paid` for an offline handoff comes while its history, which still shows
/// the payment failed, is read: the payment is journaled with its proof, never finished failed
/// (Paykit spec 7.1, No new attempt once paid; 7.2).
#[tokio::test]
async fn test_offline_public_paid_answer_during_the_history_read_is_journaled() {
    use futures_util::FutureExt;
    use paykit_sdk::{rail::RailOutcome, Rail};

    let (world, mut restored, id) = restored_open_attempt_with_history(true).await;
    let rail = std::sync::Arc::clone(&world.rail);
    world.rail.during_next_lookup(move || {
        rail.settle(&id, true);
        let paid = rail.payment(id).now_or_never().unwrap();
        rail.keep_handoff_answer(&id, paid.unwrap().unwrap());
        rail.next_lookups_answer(vec![Some(RailOutcome::Failed)]);
    });
    let outcomes = restored.resume_payments().await.unwrap();
    // Its claim says nothing of a restored attempt, so the outcome isn't written there yet.
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::PaidOutcomeUnwritten { attempt_id, .. }] if *attempt_id == id
        ),
        "{outcomes:?}"
    );
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 1, "{payments:?}");
    assert!(payments[0].paid_by_method, "{payments:?}");
    assert_eq!(world.rail.pay_calls(&id), 1);
}

/// The method's late refusal of an offline handoff ends it, with no payment started and no
/// look at its history (Paykit spec 7.2).
#[tokio::test]
async fn test_offline_public_late_refusal_ends_the_handoff() {
    let (world, mut restored, id) = restored_open_attempt_with_history(true).await;
    world.rail.set_lookup_unavailable(&id, true);
    world.rail.keep_handoff_refusal(&id);
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(outcomes.as_slice(), [PayOutcome::Failed { attempt_id, .. }] if *attempt_id == id),
        "{outcomes:?}"
    );
    let payment = restored.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, Stage::Finished, "{payment:?}");
    assert!(payment.never_started, "{payment:?}");
}

/// The method's own `Failed` for a restored offline handoff whose history showed it running,
/// then no longer lists it: the own answer the running payment already stood over is no
/// evidence it wasn't made, nor is the history's silence, so the entry stays open and "may be
/// paid", never finished failed (Paykit spec 7.2).
#[tokio::test]
async fn test_offline_public_kept_failed_answer_after_running_history_passes_stays_open() {
    let (world, mut restored, id) = restored_open_attempt_with_history(true).await;
    world
        .rail
        .keep_handoff_answer(&id, paykit_sdk::rail::RailOutcome::Failed);
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(outcomes.as_slice(), [PayOutcome::Pending { attempt_id, .. }] if *attempt_id == id),
        "{outcomes:?}"
    );
    world.rail.forget_history(&id);
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(outcomes.as_slice(), [PayOutcome::Uncertain { attempt_id, .. }] if *attempt_id == id),
        "{outcomes:?}"
    );
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 1, "{payments:?}");
    assert_eq!(payments[0].stage, Stage::Paying, "{payments:?}");
    assert_eq!(world.rail.pay_calls(&id), 1);
}

/// A restored offline handoff whose history's retention ends while the method looks it up:
/// the empty history is judged when it answers, past the retention, so the entry stays open
/// and "may be paid", never finished failed (Paykit spec 7.2).
#[tokio::test]
async fn test_offline_public_retention_ending_during_the_lookup_stays_open() {
    use std::sync::Arc;
    const RETENTION_MS: u64 = 24 * crate::common::HOUR_MS;
    let (world, mut restored, id) = restored_open_attempt_with_history(true).await;
    world.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_retention_ms(RETENTION_MS)
        .with_history_survives_restore(true),
    );
    world.rail.forget_history(&id);
    // Journaled before now: at now plus the retention, the retention has ended.
    let ended = pubky_dispatch_client::clock::Clock::now_ms(&*world.clock) + RETENTION_MS;
    let clock = Arc::clone(&world.clock);
    world.rail.during_next_lookup(move || clock.set_ms(ended));
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(outcomes.as_slice(), [PayOutcome::Uncertain { attempt_id, .. }] if *attempt_id == id),
        "{outcomes:?}"
    );
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 1, "{payments:?}");
    assert_eq!(payments[0].stage, Stage::Paying, "{payments:?}");
    assert_eq!(world.rail.pay_calls(&id), 1);
}

/// An offline payment whose answer was lost, by a method that keeps no history: uncertain at
/// every resume, connected again or not, with no claim that shows it.
pub(crate) async fn uncertain_with_no_claim() -> (World, paykit_sdk::Paykit, paykit_sdk::PaymentView)
{
    let world = World::new();
    world.rail.set_declaration(paykit_sdk::RailDeclaration::new(
        paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
        paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
    ));
    let mut wallet = world.wallet("wallet").await;
    let _shop = shop_with_endpoint(&world).await;
    wallet.receive(None).await.unwrap();
    world.router.remove(world.alice.origin());
    world.rail.next(paykit_sdk::rail::Behaviour::LoseAnswer);
    let paid = wallet.pay_without_request(payment(&world)).await;
    let id = paid.outcome.unwrap().attempt_id();
    world
        .router
        .add_dispatch(world.alice.origin(), world.alice.dispatch());
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Uncertain { attempt_id, .. }] if *attempt_id == id),
        "{resumed:?}"
    );
    let entry = wallet.payments().await.unwrap().remove(0);
    assert_eq!(entry.stage, Stage::Paying);
    assert!(!entry.restored);
    let claim = wallet.app_mut().read_claim(&entry.obligation).await;
    assert!(claim.unwrap().is_none());
    (world, wallet, entry)
}

/// Nothing but the user can tell how an interrupted offline payment ended once the method
/// can't: their word ends it, and it is never handed to the method again (Paykit spec 7.2,
/// 8.4). It writes no record: the payment is recorded once its proof is there.
#[tokio::test]
async fn test_offline_public_uncertain_payment_ends_by_the_users_word() {
    use paykit_sdk::Resolution;
    for resolution in [Resolution::Failed, Resolution::Done] {
        let (world, mut wallet, entry) = uncertain_with_no_claim().await;
        wallet
            .resolve_attempt(
                &entry.obligation,
                entry.attempt_id,
                resolution,
                UserConfirmed::new(),
            )
            .await
            .unwrap();
        let ended = wallet.payments().await.unwrap().remove(0);
        assert_eq!(ended.stage, Stage::Finished, "{resolution:?}");
        let records = wallet.app().records_of("paykit.payer_activity").await;
        assert!(records.unwrap().is_empty(), "{resolution:?}");
        let resumed = wallet.resume_payments().await.unwrap();
        assert!(resumed.is_empty(), "{resolution:?}: {resumed:?}");
        assert_eq!(world.rail.all_pay_calls().len(), 1, "{resolution:?}");
        assert_eq!(world.rail.pay_calls(&entry.attempt_id), 1, "{resolution:?}");
    }
}

/// The user says an offline payment was made while the method still runs it. Once the method
/// proves it, it is recorded on its claim and the payee is sent its proof, once, as if the user
/// had said nothing (Paykit spec 8.4, "Late recording").
#[tokio::test]
async fn test_offline_public_proof_found_after_the_users_done_is_recorded_and_sent() {
    let world = World::new();
    let mut wallet = world.wallet("wallet").await;
    let mut shop = shop_with_endpoint(&world).await;
    wallet.receive(None).await.unwrap();
    world.router.remove(world.alice.origin());
    world.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let paid = wallet.pay_without_request(payment(&world)).await;
    let id = paid.outcome.unwrap().attempt_id();
    world
        .router
        .add_dispatch(world.alice.origin(), world.alice.dispatch());
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let claim = wallet.app_mut().read_claim(&obligation).await.unwrap();
    assert!(claim.is_none());
    let done = paykit_sdk::Resolution::Done;
    wallet
        .resolve_attempt(&obligation, id, done, UserConfirmed::new())
        .await
        .unwrap();
    assert_eq!(wallet.payments().await.unwrap()[0].stage, Stage::Finished);

    world.rail.settle(&id, true);
    for _ in 0..2 {
        wallet.resume_payments().await.unwrap();
    }
    wallet.flush().await.unwrap();
    let claim = wallet.app_mut().read_claim(&obligation).await.unwrap();
    let claim = claim.unwrap().view;
    assert_eq!(claim.attempts.len(), 1);
    let recorded = claim.attempt(&id.to_bytes()).unwrap();
    assert_eq!(recorded.outcome, Outcome::Done);
    let records = wallet.app().records_of("paykit.payer_activity").await;
    let records = records.unwrap();
    assert_eq!(records.len(), 1);
    let record: serde_json::Value =
        serde_json::from_slice(records[0].content.value().unwrap()).unwrap();
    assert!(record["proof"].is_object(), "{record}");
    shop.receive(None).await.unwrap();
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1);
    let sale = sales[0].record;
    assert!(shop.confirm_payment(&sale).await.unwrap().is_some());
    assert_eq!(world.rail.pay_calls(&id), 1);
}

/// Leaving it `unknown` says nothing the entry doesn't, and there is no claim to write it on:
/// refused, and the payment stays as it was (Paykit spec 7.3).
#[tokio::test]
async fn test_offline_public_uncertain_payment_not_left_unknown_without_a_claim() {
    let (_world, mut wallet, entry) = uncertain_with_no_claim().await;
    let unknown = wallet
        .resolve_attempt(
            &entry.obligation,
            entry.attempt_id,
            paykit_sdk::Resolution::Unknown,
            UserConfirmed::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        unknown.refusal(),
        Some(&paykit_sdk::Refusal::NotFound),
        "{unknown:?}"
    );
    let left = wallet.payments().await.unwrap().remove(0);
    assert_eq!(left.stage, Stage::Paying);
}

/// A store failure during offline pre-handoff local reads leaves the journal entry at
/// `Stage::Recorded`, never `Stage::Paying`, and never starts the payment method (Paykit spec 7.2).
#[tokio::test]
async fn test_offline_public_pre_handoff_read_failure_leaves_entry_at_recorded() {
    use std::sync::Arc;
    let world = World::new();
    let storage = Arc::new(crate::common::FailingRecordReads::default());
    let mut wallet = world
        .wallet_with("wallet", storage.clone(), PaykitConfig::default())
        .await;
    let _shop = shop_with_endpoint(&world).await;
    wallet.receive(None).await.unwrap();
    world.router.remove(world.alice.origin());
    let own_block_key = format!(
        "p/paykit/bk/{}",
        pubky_dispatch_core::enc::b64(&world.bob_id())
    );
    storage.stay_down();
    storage.fail_get_after(own_block_key.as_bytes(), 1);
    let outcome = wallet.pay_without_request(payment(&world)).await.outcome;
    assert!(
        matches!(
            outcome,
            Err(paykit_sdk::PaykitError::Client(
                pubky_dispatch_client::app::AppError::Store(
                    pubky_dispatch_client::error::StoreError::Unavailable
                )
            ))
        ),
        "{outcome:?}"
    );
    assert!(storage.get_failed());
    storage.heal();
    assert!(world.rail.all_executions().is_empty());
    let payments = wallet.payments().await.unwrap();
    assert_eq!(payments.len(), 1, "{payments:?}");
    assert_eq!(payments[0].stage, Stage::Recorded, "{payments:?}");
    wallet.resume_payments().await.unwrap();
    let payments = wallet.payments().await.unwrap();
    assert_eq!(payments.len(), 1, "{payments:?}");
    assert_eq!(payments[0].stage, Stage::Abandoned, "{payments:?}");
    assert!(world.rail.all_executions().is_empty());
}

/// Recording an offline payment behind multiple unsent kept batches sets `kept_to_send` via
/// `note_submitted` so the host knows to flush queued batches with `send_kept`.
#[tokio::test]
async fn test_offline_public_record_behind_kept_batch_sets_kept_to_send() {
    use pubky_dispatch_client::clock::Clock;
    use std::sync::Arc;
    let world = World::new();
    let storage = store();
    let scopes = AppScopes::new().pay().request().build().unwrap();
    let mut wallet = world
        .join_with(
            &world.alice,
            "wallet",
            scopes,
            PaykitConfig::default(),
            Arc::clone(&storage),
        )
        .await;
    let app_id = wallet.app_id();
    let mut shop = shop_with_endpoint(&world).await;
    wallet.receive(None).await.unwrap();

    // Pay offline while Dispatch is unreachable, then queue six kept batches ahead of the
    // offline recording (more than `KEPT_RESENDS_PER_READ` + 1) and reload the wallet so
    // in-memory `kept_to_send` starts false.
    world.router.remove(world.alice.origin());
    let id = wallet
        .pay_without_request(payment(&world))
        .await
        .outcome
        .unwrap()
        .attempt_id();
    for value in ["1", "2", "3", "4", "5", "6"] {
        let draft = crate::common::draft(value, world.clock.now_ms());
        let sent = wallet.send_request(world.bob_id(), draft).await.unwrap();
        assert!(sent.request.is_some());
    }
    drop(wallet);
    let mut wallet = world
        .load_on_clock(&world.alice, storage, app_id, Arc::clone(&world.clock))
        .await;
    assert!(!wallet.kept_to_send());

    // Reconnect Dispatch and resume: submitting the offline recording drains the first kept
    // batch, hits `KeptBatchesAhead` behind the second, and `note_submitted` sets `kept_to_send`.
    world
        .router
        .add_dispatch(world.alice.origin(), world.alice.dispatch());
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [PayOutcome::PaidOutcomeUnwritten { attempt_id, .. }] if *attempt_id == id
        ),
        "{resumed:?}"
    );
    assert!(
        wallet.kept_to_send(),
        "recording an offline attempt behind kept batches must set kept_to_send"
    );

    // Flushing kept batches and resuming completes recording and delivers proof once.
    while wallet.kept_to_send() {
        wallet.send_kept().await.unwrap();
    }
    wallet.send_kept().await.unwrap();
    let finished = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            finished.as_slice(),
            [PayOutcome::Paid { attempt_id, proof_msg_id: Some(_), .. }] if *attempt_id == id
        ),
        "{finished:?}"
    );
    shop.receive(None).await.unwrap();
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1);
    assert_eq!(sales[0].status, PayeeStatus::ProofReceived);
}
