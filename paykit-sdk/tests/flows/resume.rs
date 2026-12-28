//! A resume visits every journal entry (Paykit spec 7.2, 7.3): a payment the method reports
//! made is journaled with its proof, without the Dispatch, whatever another entry's step met,
//! and nothing is journaled under a wallet-wide stop.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::FutureExt;
use paykit_lib::AttemptId;
use paykit_sdk::rail::{Behaviour, RailOutcome};
use paykit_sdk::{
    AppScopes, MessageDelivery, PayOptions, PayOutcome, PayeeStatus, Paykit, PaykitConfig, Rail,
    ReconcileFinish, Refusal, RequestRef, Resolution, Stage,
};
use pubky_dispatch_client::app::HomeserverReader;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::error::TransportError;
use pubky_dispatch_client::testing::{Fault, TestHomeserver};
use pubky_dispatch_client::transport::BoxFuture;

use crate::common::{draft, request_from, store, FinishRestore, World};

/// Two payments left in flight, in the order a resume visits them.
async fn two_in_flight(w: &World, wallet: &mut Paykit) -> [AttemptId; 2] {
    let mut shop = w.shop().await;
    two_in_flight_from(w, wallet, &mut shop).await
}

/// [`two_in_flight`], to requests `shop` sends.
async fn two_in_flight_from(w: &World, wallet: &mut Paykit, shop: &mut Paykit) -> [AttemptId; 2] {
    for amount in ["1", "2"] {
        request_from(shop, w.alice_id(), draft(amount, w.clock.now_ms())).await;
    }
    wallet.receive(None).await.unwrap();
    for request in wallet.requests().await.unwrap() {
        w.rail.next(Behaviour::Hang);
        let paid = wallet
            .pay_request(&request.request, PayOptions::default())
            .await
            .outcome
            .unwrap();
        assert!(matches!(paid, PayOutcome::Pending { .. }), "{paid:?}");
    }
    let order: Vec<AttemptId> = wallet
        .payments()
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.attempt_id)
        .collect();
    [order[0], order[1]]
}

/// The journal stage of `attempt`.
async fn stage(wallet: &Paykit, attempt: &AttemptId) -> Stage {
    wallet
        .payments()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.attempt_id == *attempt)
        .unwrap()
        .stage
}

/// The Dispatch answers nothing for the next `n` requests.
fn dispatch_down(w: &World, n: usize) {
    for _ in 0..n {
        w.alice.dispatch().fail_next(Fault::Unreachable {
            path: String::new(),
            after: 0,
        });
    }
}

#[tokio::test]
async fn test_resume_dispatch_unreachable_still_journals_a_later_settled_payment() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let [first, second] = two_in_flight(&w, &mut wallet).await;
    // The first failed at the method, so its outcome needs the Dispatch; the second paid.
    w.rail.settle(&first, false);
    w.rail.settle(&second, true);
    dispatch_down(&w, 200);
    // The first is left for the next resume; the caller learns the second was paid and its
    // outcome is owed.
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        resumed
            .iter()
            .any(|o| matches!(o, PayOutcome::Pending { attempt_id, .. } if *attempt_id == first)),
        "{resumed:?}"
    );
    assert!(
        resumed.iter().any(|o| matches!(
            o,
            PayOutcome::PaidOutcomeUnwritten { attempt_id, .. } if *attempt_id == second
        )),
        "{resumed:?}"
    );
    assert_eq!(stage(&wallet, &first).await, Stage::RailFailed);
    assert_eq!(stage(&wallet, &second).await, Stage::RailPaid);
    assert_eq!(w.rail.executions(&second), 1);
    assert_eq!(w.rail.executions(&first), 1);
}

#[tokio::test]
async fn test_resume_restored_entry_reads_its_claim_before_its_history() {
    // A restored entry may have been resolved by the user in another app since the backup:
    // its own step reads its claim before the method's history (Paykit spec 7.2), so with the
    // Dispatch down nothing of it is journaled, even with the method showing it paid.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let [first, second] = two_in_flight(&w, &mut wallet).await;
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    w.rail.settle(&second, true);
    dispatch_down(&w, 200);
    assert!(restored.resume_payments().await.is_err());
    assert_eq!(stage(&restored, &first).await, Stage::Paying);
    assert_eq!(stage(&restored, &second).await, Stage::Paying);
    assert_eq!(w.rail.executions(&second), 1);
}

/// A restored request payment with method history available.
async fn restored_attempt_with_history(
    history_survives_restore: bool,
    resolved_failed: bool,
) -> (World, Paykit, RequestRef, AttemptId) {
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(history_survives_restore),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    if resolved_failed {
        let obligation = wallet.payments().await.unwrap()[0].obligation;
        wallet
            .resolve_attempt(
                &obligation,
                attempt_id,
                Resolution::Failed,
                pubky_dispatch_client::app::UserConfirmed::new(),
            )
            .await
            .unwrap();
    }
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut restored).await;
    if resolved_failed {
        restored.reconcile().await.unwrap();
        restored.finish_restore().await.unwrap();
    }
    (w, restored, request, attempt_id)
}

#[tokio::test]
async fn test_resume_restored_open_attempt_ignores_failed_history_that_does_not_survive_restore() {
    let (w, mut restored, _, attempt_id) = restored_attempt_with_history(false, false).await;
    w.rail.settle(&attempt_id, false);

    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Uncertain { attempt_id: id, .. }] if *id == attempt_id
        ),
        "{outcomes:?}"
    );
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 1, "{payments:?}");
    assert_eq!(payments[0].attempt_id, attempt_id);
    assert_eq!(payments[0].stage, Stage::Paying, "{payments:?}");
    assert!(payments[0].restored, "{payments:?}");
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// The method's own answer to the handoff, such as the late answer of its `pay` call a
/// binding keeps, is no history: it finishes a restored attempt even when the method's history
/// doesn't survive a restore (Paykit spec 7.2).
#[tokio::test]
async fn test_resume_restored_open_attempt_takes_the_methods_own_failed_answer() {
    let (w, mut restored, _, attempt_id) = restored_attempt_with_history(false, false).await;
    w.rail.settle(&attempt_id, false);
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Failed);
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Failed { attempt_id: id, .. }] if *id == attempt_id
        ),
        "{outcomes:?}"
    );
    assert_eq!(stage(&restored, &attempt_id).await, Stage::Finished);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_resume_restored_open_attempt_uses_failed_history_that_survives_restore() {
    let (w, mut restored, _, attempt_id) = restored_attempt_with_history(true, false).await;
    w.rail.settle(&attempt_id, false);
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Failed { attempt_id: id, .. }] if *id == attempt_id
        ),
        "{outcomes:?}"
    );
    assert_eq!(stage(&restored, &attempt_id).await, Stage::Finished);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_resume_restored_failed_attempt_ignores_paid_history_that_does_not_survive_restore() {
    let (w, mut restored, request, attempt_id) = restored_attempt_with_history(false, true).await;
    w.rail.settle(&attempt_id, true);

    let error = restored
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let Some(Refusal::MayBePaid {
        doubt: Some(doubt), ..
    }) = error.refusal()
    else {
        panic!("{error:?}");
    };
    assert_eq!(doubt.pending_at_method, vec![attempt_id], "{doubt:?}");
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 1, "{payments:?}");
    assert!(!payments[0].paid_by_method, "{payments:?}");
    assert!(payments[0].restored, "{payments:?}");
    assert_eq!(payments[0].stage, Stage::Finished, "{payments:?}");
    assert!(restored.resume_payments().await.unwrap().is_empty());
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_resume_restored_failed_attempt_uses_pending_history_that_does_not_survive_restore() {
    let (w, mut restored, request, attempt_id) = restored_attempt_with_history(false, true).await;

    let error = restored
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let Some(Refusal::MayBePaid {
        doubt: Some(doubt), ..
    }) = error.refusal()
    else {
        panic!("{error:?}");
    };
    assert_eq!(doubt.pending_at_method, vec![attempt_id], "{doubt:?}");
    assert_eq!(stage(&restored, &attempt_id).await, Stage::Finished);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// A restored open attempt whose payment method reports it paid after a provider loss left
/// the replacement service with no claim for it.
async fn restored_handoff_with_paid_history(
    history_survives_restore: bool,
) -> (World, Paykit, paykit_sdk::RequestRef, AttemptId) {
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(history_survives_restore),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut laptop = w.wallet("laptop").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    laptop.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    w.rail.settle(&attempt_id, true);
    w.clock.advance_ms(60_000);
    crate::provider_loss::declare_loss(&w);
    crate::provider_loss::follow_loss(&mut laptop).await;

    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::provider_loss::follow_loss(&mut restored).await;
    restored.receive(None).await.unwrap();
    let obligation = restored.payments().await.unwrap()[0].obligation;
    assert!(
        restored
            .app_mut()
            .read_claim(&obligation)
            .await
            .unwrap()
            .is_none(),
        "the new service holds no claim for it"
    );
    restored.resume_payments().await.unwrap();
    (w, restored, request, attempt_id)
}

#[tokio::test]
async fn test_resume_payable_claim_ignores_paid_history_that_does_not_survive_restore() {
    let (w, mut restored, request, attempt_id) = restored_handoff_with_paid_history(false).await;
    let options = crate::common::over_hold(&restored, &request).await;
    let refused = restored
        .pay_request(&request, options.clone())
        .await
        .outcome;
    let doubt = crate::provider_loss::doubt_of(&refused);
    assert_eq!(doubt.restored, vec![attempt_id], "{refused:?}");
    assert!(doubt.pending_at_method.is_empty(), "{refused:?}");
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments[0].stage, Stage::Paying, "{payments:?}");
    assert!(!payments[0].paid_by_method, "{payments:?}");
    let key = format!("j/{}", attempt_id.to_text());
    let entry: serde_json::Value = serde_json::from_slice(
        &restored
            .app()
            .protocol_get("paykit", key.as_bytes())
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert!(entry["d"]["rail_proof"].is_null(), "{entry}");

    let again = restored.pay_request(&request, options).await.outcome;
    assert_eq!(
        crate::provider_loss::doubt_of(&again).restored,
        vec![attempt_id],
        "{again:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_resume_payable_claim_uses_paid_history_that_survives_restore() {
    let (w, mut restored, request, attempt_id) = restored_handoff_with_paid_history(true).await;
    let options = crate::common::over_hold(&restored, &request).await;
    let refused = restored.pay_request(&request, options).await.outcome;
    assert_eq!(
        refused
            .as_ref()
            .err()
            .and_then(paykit_sdk::PaykitError::refusal),
        Some(&paykit_sdk::Refusal::AlreadyPaid),
        "{refused:?}"
    );
    assert!(restored.payments().await.unwrap()[0].paid_by_method);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// A payment from the backup, still pending at a method whose history does not survive a
/// restore, with both the original and restored installations available.
async fn restored_open_handoff() -> (World, Paykit, Paykit, paykit_sdk::RequestRef, AttemptId) {
    restored_open_handoff_with_backup(true).await
}

async fn restored_open_handoff_with_backup(
    attempt_in_backup: bool,
) -> (World, Paykit, Paykit, paykit_sdk::RequestRef, AttemptId) {
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(false),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let backup_before_attempt = if attempt_in_backup {
        None
    } else {
        Some(wallet.backup().await.unwrap())
    };
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    let backup = match backup_before_attempt {
        Some(backup) => backup,
        None => wallet.backup().await.unwrap(),
    };
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    (w, wallet, restored, request, attempt_id)
}

#[tokio::test]
async fn test_resume_restored_non_surviving_history_ignores_failure_and_preserves_pending_and_errors(
) {
    let (w, _wallet, mut restored, _request, attempt_id) = restored_open_handoff().await;
    w.rail.settle(&attempt_id, false);
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Uncertain { attempt_id: uncertain, .. }] if *uncertain == attempt_id
        ),
        "{outcomes:?}"
    );
    assert_eq!(stage(&restored, &attempt_id).await, Stage::Paying);
    assert!(!restored.payments().await.unwrap()[0].paid_by_method);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);

    let (w, _wallet, mut restored, _request, attempt_id) = restored_open_handoff().await;
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Pending { attempt_id: pending, .. }] if *pending == attempt_id
        ),
        "{outcomes:?}"
    );
    assert_eq!(stage(&restored, &attempt_id).await, Stage::Paying);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);

    let (w, _wallet, mut restored, _request, attempt_id) = restored_open_handoff().await;
    w.rail.set_lookup_unavailable(&attempt_id, true);
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Pending { attempt_id: waiting, .. }
            | PayOutcome::Uncertain { attempt_id: waiting, .. }] if *waiting == attempt_id
        ),
        "{outcomes:?}"
    );
    assert_eq!(stage(&restored, &attempt_id).await, Stage::Paying);
    assert!(!restored.payments().await.unwrap()[0].paid_by_method);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

async fn restored_resolved_handoff(
    resolution: paykit_sdk::Resolution,
    attempt_in_backup: bool,
) -> (World, Paykit, paykit_sdk::RequestRef, AttemptId) {
    let (w, mut wallet, mut restored, request, attempt_id) =
        restored_open_handoff_with_backup(attempt_in_backup).await;
    restored.reconcile().await.unwrap();
    restored.finish_restore().await.unwrap();
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let orphan_after_s = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view
        .attempt(&attempt_id.to_bytes())
        .unwrap()
        .orphan_after;
    w.clock.advance_ms((orphan_after_s + 1) * 1000);
    wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            resolution,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    (w, restored, request, attempt_id)
}

fn confirmed_doubt(error: &paykit_sdk::PaykitError) -> PayOptions {
    let Some(paykit_sdk::Refusal::MayBePaid {
        doubt: Some(doubt), ..
    }) = error.refusal()
    else {
        panic!("{error:?}");
    };
    PayOptions::default().with_may_be_paid_confirmed((**doubt).clone())
}

#[tokio::test]
async fn test_resume_restored_failure_ignores_stale_paid_history_and_replaces() {
    let (w, mut restored, request, attempt_id) =
        restored_resolved_handoff(paykit_sdk::Resolution::Failed, true).await;
    w.rail.settle(&attempt_id, true);
    let refused = restored
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let options = confirmed_doubt(&refused);
    w.rail.next(Behaviour::Succeed);
    let replacement = restored
        .pay_request(&request, options)
        .await
        .outcome
        .unwrap();
    assert!(
        matches!(replacement, PayOutcome::Paid { .. }),
        "{replacement:?}"
    );
    assert_ne!(replacement.attempt_id(), attempt_id);
    assert_eq!(w.rail.executions(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 2);
}

#[tokio::test]
async fn test_resume_restored_unknown_ignores_stale_paid_history_and_keeps_doubt() {
    let (w, mut restored, request, attempt_id) =
        restored_resolved_handoff(paykit_sdk::Resolution::Unknown, true).await;
    w.rail.settle(&attempt_id, true);
    let refused = restored
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let Some(paykit_sdk::Refusal::MayBePaid {
        doubt: Some(doubt), ..
    }) = refused.refusal()
    else {
        panic!("{refused:?}");
    };
    assert_eq!(doubt.unknown, vec![attempt_id], "{doubt:?}");
    assert_eq!(w.rail.all_pay_calls().len(), 1);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_resume_entry_less_restored_failure_keeps_stale_paid_doubt() {
    let (w, mut restored, request, attempt_id) =
        restored_resolved_handoff(paykit_sdk::Resolution::Failed, false).await;
    w.rail.settle(&attempt_id, true);
    let refused = restored
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let Some(paykit_sdk::Refusal::MayBePaid {
        doubt: Some(doubt), ..
    }) = refused.refusal()
    else {
        panic!("{refused:?}");
    };
    assert_eq!(doubt.pending_at_method, vec![attempt_id], "{doubt:?}");
    assert_eq!(w.rail.all_pay_calls().len(), 1);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_resume_entry_less_restored_unknown_keeps_stale_paid_doubt() {
    let (w, mut restored, request, attempt_id) =
        restored_resolved_handoff(paykit_sdk::Resolution::Unknown, false).await;
    w.rail.settle(&attempt_id, true);
    let refused = restored
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let Some(paykit_sdk::Refusal::MayBePaid {
        doubt: Some(doubt), ..
    }) = refused.refusal()
    else {
        panic!("{refused:?}");
    };
    assert_eq!(doubt.unknown, vec![attempt_id], "{doubt:?}");
    assert_eq!(w.rail.all_pay_calls().len(), 1);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

async fn current_failure_uses_paid_history(after_restore: bool) {
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(false),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    if after_restore {
        let backup = wallet.backup().await.unwrap();
        drop(wallet);
        let mut restored = Paykit::restore(
            w.env(&w.alice, store()),
            PaykitConfig::default(),
            &backup,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        )
        .await
        .unwrap();
        restored.receive(None).await.unwrap();
        restored.reconcile().await.unwrap();
        restored.finish_restore().await.unwrap();
        wallet = restored;
    }
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let orphan_after_s = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view
        .attempt(&attempt_id.to_bytes())
        .unwrap()
        .orphan_after;
    w.clock.advance_ms((orphan_after_s + 1) * 1000);
    wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            paykit_sdk::Resolution::Failed,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    w.rail.settle(&attempt_id, true);
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&paykit_sdk::Refusal::AlreadyPaid),
        "{refused:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_resume_current_failure_uses_paid_history_without_restore() {
    current_failure_uses_paid_history(false).await;
}

#[tokio::test]
async fn test_resume_unmarked_current_entry_after_restore_uses_paid_history() {
    current_failure_uses_paid_history(true).await;
}

#[tokio::test]
async fn test_resume_other_app_current_failure_uses_paid_history_after_restore() {
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(false),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut other = w.wallet("other").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    other.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    restored.reconcile().await.unwrap();
    restored.finish_restore().await.unwrap();

    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = other
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    let obligation = other.payments().await.unwrap()[0].obligation;
    let orphan_after_s = other
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view
        .attempt(&attempt_id.to_bytes())
        .unwrap()
        .orphan_after;
    w.clock.advance_ms((orphan_after_s + 1) * 1000);
    other
        .resolve_attempt(
            &obligation,
            attempt_id,
            paykit_sdk::Resolution::Failed,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();

    let refused = restored
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let Some(paykit_sdk::Refusal::MayBePaid {
        doubt: Some(doubt), ..
    }) = refused.refusal()
    else {
        panic!("{refused:?}");
    };
    assert_eq!(doubt.other_app_failed, vec![attempt_id], "{doubt:?}");
    let options = confirmed_doubt(&refused);
    w.rail.settle(&attempt_id, true);
    w.rail.next(Behaviour::Succeed);
    let refused = restored
        .pay_request(&request, options)
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&paykit_sdk::Refusal::AlreadyPaid),
        "{refused:?}"
    );
    assert_eq!(w.rail.executions(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_resume_restored_failure_history_controls_are_unchanged() {
    let (w, mut restored, request, attempt_id) =
        restored_resolved_handoff(paykit_sdk::Resolution::Failed, true).await;
    let refused = restored
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let Some(paykit_sdk::Refusal::MayBePaid {
        doubt: Some(doubt), ..
    }) = refused.refusal()
    else {
        panic!("{refused:?}");
    };
    assert_eq!(doubt.pending_at_method, vec![attempt_id], "{doubt:?}");
    assert_eq!(w.rail.all_pay_calls().len(), 1);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);

    let (w, mut restored, request, attempt_id) =
        restored_resolved_handoff(paykit_sdk::Resolution::Failed, true).await;
    w.rail.settle(&attempt_id, false);
    let refused = restored
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let options = confirmed_doubt(&refused);
    w.rail.next(Behaviour::Succeed);
    let replacement = restored
        .pay_request(&request, options)
        .await
        .outcome
        .unwrap();
    assert!(
        matches!(replacement, PayOutcome::Paid { .. }),
        "{replacement:?}"
    );
    assert_ne!(replacement.attempt_id(), attempt_id);
    assert_eq!(w.rail.all_pay_calls().len(), 2);

    let (w, mut restored, request, attempt_id) =
        restored_resolved_handoff(paykit_sdk::Resolution::Failed, true).await;
    w.rail.set_lookup_unavailable(&attempt_id, true);
    let refused = restored
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused, paykit_sdk::PaykitError::Rail(_)),
        "{refused:?}"
    );
    assert_eq!(w.rail.all_pay_calls().len(), 1);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

async fn restored_attempt_after_backup(
    paid: Option<bool>,
    rebuildable: bool,
) -> (World, Paykit, AttemptId) {
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(false),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut draft = draft("1", w.clock.now_ms());
    if !rebuildable {
        draft = crate::common::with_two_endpoints(draft);
    }
    let request = request_from(&mut shop, w.alice_id(), draft).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    if let Some(paid) = paid {
        w.rail.settle(&attempt_id, paid);
    }
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    (w, restored, attempt_id)
}

async fn assert_entry_less_doubtful(
    w: &World,
    restored: &Paykit,
    report: &paykit_sdk::ReconcileReport,
    attempt_id: AttemptId,
) {
    assert!(report.resolved.is_empty(), "{report:?}");
    assert_eq!(report.doubtful.len(), 1, "{report:?}");
    assert_eq!(report.doubtful[0].attempts, vec![attempt_id]);
    assert!(restored.payments().await.unwrap().is_empty());
    let key = format!("j/{}", attempt_id.to_text());
    assert!(crate::local_state::held(restored, &key).await.is_none());
    // Nothing of the attempt is kept but, where the method showed it running or paid on a
    // record that can't vouch for it, that doubt.
    let facts = format!("jf/{}", attempt_id.to_text());
    if crate::local_state::held(restored, &facts).await.is_some() {
        let held = crate::local_state::held_json(restored, &facts).await;
        let mut members: Vec<&str> = held["d"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(_, value)| !value.is_null() && **value != serde_json::json!(false))
            .map(|(name, _)| name.as_str())
            .collect();
        members.sort_unstable();
        assert_eq!(members, ["attempt_id", "running_seen"], "{held}");
    }
    let named = format!(
        "ps/{}",
        pubky_dispatch_core::enc::b64(&report.doubtful[0].obligation)
    );
    assert!(crate::local_state::held(restored, &named).await.is_none());
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// How often the method's history was asked about `attempt`, each time naming `maker` as the
/// app that made it (Paykit spec 7.2, 7.3).
fn asked_as(w: &World, attempt: &AttemptId, maker: [u8; 16]) -> usize {
    let makers = w.rail.makers_asked(attempt);
    assert!(makers.iter().all(|m| *m == maker), "{makers:?}");
    assert_eq!(
        makers.len(),
        w.rail.lookups_asked(attempt),
        "a lookup named no maker"
    );
    makers.len()
}

async fn reconcile_stale_paid_again(w: &World, restored: &mut Paykit, attempt_id: AttemptId) {
    restored.finish_restore().await.unwrap();
    let report = restored.reconcile().await.unwrap();
    assert_entry_less_doubtful(w, restored, &report, attempt_id).await;
}

#[tokio::test]
async fn test_resume_reconcile_ignores_stale_paid_history_after_backup() {
    let (w, mut restored, attempt_id) = restored_attempt_after_backup(Some(true), true).await;
    let before = asked_as(&w, &attempt_id, restored.app_id());
    let report = restored.reconcile().await.unwrap();
    assert_entry_less_doubtful(&w, &restored, &report, attempt_id).await;
    assert!(crate::local_state::held(&restored, "pp").await.is_none());
    // The attempt is this app's, made after the backup: asked about with this app's ID.
    assert!(asked_as(&w, &attempt_id, restored.app_id()) > before);

    reconcile_stale_paid_again(&w, &mut restored, attempt_id).await;
}

#[tokio::test]
async fn test_resume_reconcile_acknowledged_uncertain_stays_doubtful() {
    let (w, _wallet, mut restored, _request, attempt_id) = restored_open_handoff().await;
    w.rail.settle(&attempt_id, true);
    let first = restored.reconcile().await.unwrap();
    assert!(
        matches!(
            first.resolved.as_slice(),
            [PayOutcome::Uncertain { attempt_id: uncertain, .. }] if *uncertain == attempt_id
        ),
        "{first:?}"
    );
    assert_eq!(first.doubtful.len(), 1, "{first:?}");
    assert_eq!(first.doubtful[0].attempts, vec![attempt_id]);
    restored
        .acknowledge_payment_outcome(&first.resolved[0])
        .await
        .unwrap();

    restored.finish_restore().await.unwrap();
    let second = restored.reconcile().await.unwrap();
    assert!(second.resolved.is_empty(), "{second:?}");
    assert_eq!(second.doubtful.len(), 1, "{second:?}");
    assert_eq!(second.doubtful[0].attempts, vec![attempt_id]);
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 1, "{payments:?}");
    assert_eq!(payments[0].attempt_id, attempt_id);
    assert_eq!(payments[0].stage, Stage::Paying, "{payments:?}");
    assert!(payments[0].restored, "{payments:?}");
    assert!(!payments[0].paid_by_method, "{payments:?}");
    let entry =
        crate::local_state::held_json(&restored, &format!("j/{}", attempt_id.to_text())).await;
    assert!(entry["d"]["rail_proof"].is_null(), "{entry}");
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_resume_reconcile_known_paid_restored_open_entry_is_not_doubtful() {
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(true),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    let unanswered = |batches: usize| {
        for _ in 0..batches {
            w.alice.dispatch().fail_next(Fault::Unanswered {
                path: "/ops".into(),
                after: 0,
            });
        }
    };
    w.rail.settle(&attempt_id, true);
    unanswered(2);
    wallet.resume_payments().await.unwrap();
    assert_eq!(stage(&wallet, &attempt_id).await, Stage::RailPaid);
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(false),
    );
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    unanswered(4);

    let report = restored.reconcile().await.unwrap();
    assert!(
        matches!(
            report.resolved.as_slice(),
            [PayOutcome::PaidOutcomeUnwritten { attempt_id: paid, .. }] if *paid == attempt_id
        ),
        "{report:?}"
    );
    assert!(report.doubtful.is_empty(), "{report:?}");
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 1, "{payments:?}");
    assert_eq!(payments[0].attempt_id, attempt_id);
    assert_eq!(payments[0].stage, Stage::RailPaid, "{payments:?}");
    assert!(payments[0].restored, "{payments:?}");
    assert!(payments[0].paid_by_method, "{payments:?}");
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_resume_reconcile_unresolved_fixed_rate_history_writes_no_entry() {
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(false),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let draft = crate::conversion::priced(
        w.clock.now_ms(),
        &[("btc-lightning-bolt11", "lnbc1invoice")],
        &[("btc", "0.0000123456")],
    );
    let request = request_from(&mut shop, w.alice_id(), draft).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    let shown = crate::conversion::priced_of(
        &wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap_err(),
    );
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default().with_rate_authorized(shown))
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    w.rail.settle(&attempt_id, true);
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();

    let report = restored.reconcile().await.unwrap();
    assert_entry_less_doubtful(&w, &restored, &report, attempt_id).await;
    assert!(crate::local_state::held(&restored, "pp").await.is_none());
}

async fn stale_paid_after_unresolved_history(history: bool) {
    let (w, mut restored, attempt_id) = restored_attempt_after_backup(None, true).await;
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(history)
        .with_history_survives_restore(false),
    );
    let report = restored.reconcile().await.unwrap();
    assert_entry_less_doubtful(&w, &restored, &report, attempt_id).await;
    assert!(crate::local_state::held(&restored, "pp").await.is_none());

    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(false),
    );
    w.rail.settle(&attempt_id, true);
    reconcile_stale_paid_again(&w, &mut restored, attempt_id).await;
}

#[tokio::test]
async fn test_resume_reconcile_pending_then_paid_history_stays_doubtful() {
    stale_paid_after_unresolved_history(true).await;
}

#[tokio::test]
async fn test_resume_reconcile_none_then_paid_history_stays_doubtful() {
    stale_paid_after_unresolved_history(false).await;
}

async fn unrebuildable_unresolved_history_allows_unrelated_payment(history: bool) {
    let (w, mut restored, attempt_id) = restored_attempt_after_backup(None, false).await;
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(history)
        .with_history_survives_restore(false),
    );
    let report = restored.reconcile().await.unwrap();
    assert_entry_less_doubtful(&w, &restored, &report, attempt_id).await;
    assert!(crate::local_state::held(&restored, "pp").await.is_none());
    restored.finish_restore().await.unwrap();

    let mut shop = w
        .join(
            &w.bob,
            "second-shop",
            paykit_sdk::AppScopes::new().request().build().unwrap(),
        )
        .await;
    let request = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    restored.receive(None).await.unwrap();
    w.rail.next(Behaviour::Succeed);
    let paid = restored
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_ne!(paid.attempt_id(), attempt_id);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_resume_reconcile_unrebuildable_pending_allows_unrelated_payment() {
    unrebuildable_unresolved_history_allows_unrelated_payment(true).await;
}

#[tokio::test]
async fn test_resume_reconcile_unrebuildable_none_allows_unrelated_payment() {
    unrebuildable_unresolved_history_allows_unrelated_payment(false).await;
}

/// A payment made after the backup that the method's device-local history reports failed
/// stays doubtful through every reconciliation: the stale answer frees no claim, no
/// replacement is made without the user, and the user's `unknown` survives a later
/// reconciliation (Paykit spec 7.2, 7.3; Dispatch spec 12.4).
#[tokio::test]
async fn test_resume_reconcile_failed_history_after_backup_stays_doubtful() {
    let (w, mut restored, attempt_id) = restored_attempt_after_backup(Some(false), true).await;
    let report = restored.reconcile().await.unwrap();
    assert_entry_less_doubtful(&w, &restored, &report, attempt_id).await;
    let obligation = report.doubtful[0].obligation;
    reconcile_stale_paid_again(&w, &mut restored, attempt_id).await;
    let (outcome, orphan_after_s) = claim_attempt(&mut restored, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Open);

    // The request isn't paid again while the attempt may be paid.
    let request = restored.requests().await.unwrap()[0].request;
    let refused = restored
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(refused.refusal().is_some(), "{refused:?}");
    assert_eq!(w.rail.all_pay_calls().len(), 1);

    // The user resolves the orphaned attempt `unknown`; the stale history doesn't turn it
    // `failed`.
    w.clock.advance_ms((orphan_after_s + 1) * 1000);
    restored
        .resolve_attempt(
            &obligation,
            attempt_id,
            Resolution::Unknown,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    let report = restored.reconcile().await.unwrap();
    assert!(report.resolved.is_empty(), "{report:?}");
    let (outcome, _) = claim_attempt(&mut restored, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Unknown);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// A payment made after a past restore is no restored attempt: its journal entry says so,
/// while the restore hold stays for good. When its user marked it `unknown` and the method's
/// history then reports it failed, the reconcile writes it `failed` (Paykit spec 7.2, 7.3).
#[tokio::test]
async fn test_resume_reconcile_failed_history_after_a_past_restore_resolves_unknown() {
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(false),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut restored).await;
    restored.reconcile().await.unwrap();
    restored.finish_restore().await.unwrap();

    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    restored.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = restored
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    let entry = restored.payments().await.unwrap();
    assert!(!entry[0].restored, "{entry:?}");
    let obligation = entry[0].obligation;
    let (_, orphan_after_s) = claim_attempt(&mut restored, &obligation, attempt_id).await;
    w.clock.advance_ms((orphan_after_s + 1) * 1000);
    restored
        .resolve_attempt(
            &obligation,
            attempt_id,
            Resolution::Unknown,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    w.rail.settle(&attempt_id, false);

    restored.reconcile().await.unwrap();
    let (outcome, _) = claim_attempt(&mut restored, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Failed);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// An open attempt the user marked `unknown`, with the method's own `Failed` kept and a
/// history that shows the payment running: the reconcile leaves it doubtful and keeps that
/// the payment was seen running, though its entry is finished. Once the history no longer
/// lists it, the own `Failed` the running payment stood over writes no `failed` over the
/// `unknown` (Paykit spec 7.2, 7.3).
#[tokio::test]
async fn test_resume_reconcile_running_then_silent_history_keeps_unknown() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let (_, orphan_after_s) = claim_attempt(&mut wallet, &obligation, attempt_id).await;
    w.clock.advance_ms((orphan_after_s + 1) * 1000);
    wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            Resolution::Unknown,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Failed);
    wallet.reconcile().await.unwrap();
    let (outcome, _) = claim_attempt(&mut wallet, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Unknown);
    w.rail.forget_history(&attempt_id);
    wallet.reconcile().await.unwrap();
    let (outcome, _) = claim_attempt(&mut wallet, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Unknown);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// An own open attempt the journal doesn't hold, made after the backup a restore came from,
/// with the method's own `Failed` kept and a history that shows the payment running: the
/// reconcile keeps that it was seen running, with no entry to keep it beside. Once the history
/// no longer lists it, the own `Failed` writes no `failed` on the open claim, which would free
/// it for a second payment (Paykit spec 7.1, 7.2).
#[tokio::test]
async fn test_resume_reconcile_running_then_silent_history_keeps_unjournaled_open() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut restored).await;
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Failed);
    restored.reconcile().await.unwrap();
    let (outcome, _) = claim_attempt(&mut restored, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Open);
    w.rail.forget_history(&attempt_id);
    restored.reconcile().await.unwrap();
    let (outcome, _) = claim_attempt(&mut restored, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Open);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
    // The doubt is kept with no entry, and stays while the claim keeps the attempt open,
    // however old: past `MAX_CLAIM_AGE_MS`, under a renewed certificate, the Dispatch still
    // keeps the claim (Dispatch spec 6.3), and the reconcile writes no `failed` from the
    // method's own `Failed` and the history's silence (Paykit spec 7.2).
    let facts = format!("jf/{}", attempt_id.to_text());
    assert!(crate::local_state::held(&restored, &facts).await.is_some());
    let me = restored.app_id();
    let old = restored.app().cert().clone();
    let renewed = crate::certificate::renew(
        &w,
        me,
        &paykit_sdk::AppScopes::new().pay().build().unwrap(),
        pubky_dispatch_core::claims::MAX_CLAIM_AGE_MS + 1,
    );
    crate::certificate::list(&w, me, &old, &renewed);
    let _ = restored.receive(None).await;
    restored.receive(None).await.unwrap();
    let resumed = restored.resume_payments().await;
    assert!(resumed.is_ok(), "{resumed:?}");
    assert!(crate::local_state::held(&restored, &facts).await.is_some());
    restored.reconcile().await.unwrap();
    let (outcome, _) = claim_attempt(&mut restored, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Open);
    assert!(crate::local_state::held(&restored, &facts).await.is_some());
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// While the handoff's own call still runs, its history isn't asked, and that is no word of
/// the history: the payment is running, nothing is kept beside the attempt and no `failed`
/// is written. Once the call is done, the history is asked (Paykit spec 7.2).
#[tokio::test]
async fn test_resume_handoff_still_running_asks_no_history_and_writes_nothing() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Pending);
    w.rail.set_handoff_running(&attempt_id, true);
    w.rail.set_lookup_unavailable(&attempt_id, true);
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    fn count(rail: Arc<paykit_sdk::rail::FakeRail>, asked: Arc<std::sync::atomic::AtomicUsize>) {
        let again = Arc::clone(&rail);
        rail.during_next_lookup(move || {
            asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            count(again, asked);
        });
    }
    count(Arc::clone(&w.rail), Arc::clone(&asked));
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(outcomes.as_slice(), [PayOutcome::Pending { attempt_id: id, .. }] if *id == attempt_id),
        "{outcomes:?}"
    );
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 0);
    let facts = format!("jf/{}", attempt_id.to_text());
    assert!(crate::local_state::held(&wallet, &facts).await.is_none());
    let (outcome, _) = claim_attempt(&mut wallet, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Open);
    // The call done, the history is asked.
    w.rail.set_handoff_running(&attempt_id, false);
    w.rail.set_lookup_unavailable(&attempt_id, false);
    wallet.resume_payments().await.unwrap();
    assert!(asked.load(std::sync::atomic::Ordering::SeqCst) > 0);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// A doubt kept with no entry, after a restore from a backup that predates the attempt, whose
/// payment the method then shows made: the same reconcile keeps the sighting, rebuilds the
/// entry, learns the proof and settles the claim, and retiring the doubt keeps all of that, so
/// the store reads, backs up and reconciles again (Paykit spec 7.1, 7.2).
#[tokio::test]
async fn test_resume_retired_doubt_keeps_what_its_reconcile_learned() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut restored).await;
    // The history shows the payment running, and the method doesn't vouch for it after a
    // restore: the doubt is kept with no entry. A later version of the method does.
    let vouches = w.rail.declaration();
    w.rail
        .set_declaration(vouches.with_history_survives_restore(false));
    restored.reconcile().await.unwrap();
    assert!(restored.payments().await.unwrap().is_empty());
    w.rail.set_declaration(vouches);
    let facts = format!("jf/{}", attempt_id.to_text());
    let held = crate::local_state::held_json(&restored, &facts).await;
    assert!(held["d"]["running_seen"].is_object(), "{held}");
    // The payment completes: one reconcile learns it and settles the claim.
    w.rail.settle(&attempt_id, true);
    restored.reconcile().await.unwrap();
    let (outcome, _) = claim_attempt(&mut restored, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Done);
    let held = crate::local_state::held_json(&restored, &facts).await;
    assert!(held["d"]["running_seen"].is_null(), "{held}");
    assert!(held["d"]["paid_seen"].is_object(), "{held}");
    assert!(held["d"]["proof"].is_object(), "{held}");
    restored.backup().await.unwrap();
    restored.reconcile().await.unwrap();
    assert!(restored.resume_payments().await.is_ok());
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// The method's own `Pending` beside a lookup of its history that can't answer now, such as
/// one not asked while the handoff's own call runs: the payment is running. Later in the same
/// resume the own answer is gone; the lookup's answer kept for the resume is still no word that
/// the history lists nothing, and no `failed` is written (Paykit spec 7.2).
#[tokio::test]
async fn test_resume_unanswered_lookup_kept_for_the_resume_writes_no_failed() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    w.rail.forget_history(&attempt_id);
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Pending);
    w.rail.set_lookup_unavailable(&attempt_id, true);
    let rail = Arc::clone(&w.rail);
    w.rail
        .during_next_lookup(move || rail.forget_handoff_answer(&attempt_id));
    let outcomes = wallet.resume_payments().await;
    assert!(
        !outcomes
            .iter()
            .flatten()
            .any(|outcome| matches!(outcome, PayOutcome::Failed { .. })),
        "{outcomes:?}"
    );
    let (outcome, _) = claim_attempt(&mut wallet, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Open);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// An attempt that ended its wait before the handoff, written `failed` by the host, was never
/// handed to the method: the next payment of the request asks the method nothing about it, and
/// it is paid once (Paykit spec 7.2, "Waiting before the handoff").
#[tokio::test]
async fn test_resume_attempt_ended_unfunded_is_not_asked_about() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request_staged(&request, PayOptions::default(), |_staged| async {
            paykit_sdk::CommitOutcome::Pending
        })
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected a waiting attempt");
    };
    let failed = wallet
        .fail_staged_attempt(attempt_id, "funding failed".into())
        .await
        .unwrap();
    assert!(
        matches!(failed, PayOutcome::Failed { attempt_id: id, .. } if id == attempt_id),
        "{failed:?}"
    );
    let again = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(again, PayOutcome::Paid { .. }), "{again:?}");
    assert_eq!(w.rail.lookups_asked(&attempt_id), 0);
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
}

/// A request payment whose open attempt the user resolved `resolution`, on a method that
/// keeps a history or not, and the method's `Paid` answer for it, read before the history
/// was set.
async fn resolved_attempt(
    history: bool,
    resolution: Resolution,
) -> (
    World,
    Paykit,
    RequestRef,
    AttemptId,
    paykit_sdk::rail::RailOutcome,
) {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    if resolution == Resolution::Unknown {
        let (_, orphan_after_s) = claim_attempt(&mut wallet, &obligation, attempt_id).await;
        w.clock.advance_ms((orphan_after_s + 1) * 1000);
    }
    wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            resolution,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    w.rail.settle(&attempt_id, true);
    let paid = w.rail.payment(attempt_id).await.unwrap().unwrap();
    assert!(matches!(paid, paykit_sdk::rail::RailOutcome::Paid(_)));
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(history),
    );
    (w, wallet, request, attempt_id, paid)
}

/// The request isn't paid again: the earlier attempt was paid.
async fn assert_not_paid_again(w: &World, wallet: &mut Paykit, request: &RequestRef) {
    let refused = wallet
        .pay_request(request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&paykit_sdk::Refusal::AlreadyPaid),
        "{refused:?}"
    );
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// A payment reported failed may still complete: the method's own `Failed`, kept from the
/// handoff, doesn't hide a history that shows the attempt paid since, before a replacement
/// (Paykit spec 7.1, No new attempt once paid; 7.2).
#[tokio::test]
async fn test_resume_kept_failed_answer_does_not_hide_later_paid_history() {
    let (w, mut wallet, request, attempt_id, _) = resolved_attempt(true, Resolution::Failed).await;
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Failed);
    assert_not_paid_again(&w, &mut wallet, &request).await;
}

/// The reconcile doesn't write `failed` from a kept failure over a history that shows the
/// attempt paid since: an attempt made after the backup, on a method whose history survives
/// a restore (Paykit spec 7.2, 7.3).
#[tokio::test]
async fn test_resume_reconcile_kept_failed_answer_does_not_hide_later_paid_history() {
    let (w, mut restored, attempt_id) = restored_attempt_after_backup(Some(true), true).await;
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(true),
    );
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Failed);
    let report = restored.reconcile().await.unwrap();
    assert!(
        !report
            .resolved
            .iter()
            .any(|outcome| matches!(outcome, PayOutcome::Failed { .. })),
        "{report:?}"
    );
    let obligation = restored.payments().await.unwrap()[0].obligation;
    let (outcome, _) = claim_attempt(&mut restored, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Done);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// The method's own `Failed` doesn't answer whether the attempt completed after it was
/// reported failed: the resume reads the method's history before journaling the failure, its
/// `Paid` finishes the attempt paid, and a replacement is refused (Paykit spec 7.1, No new
/// attempt once paid; 7.2).
#[tokio::test]
async fn test_resume_own_failed_outcome_then_paid_history_refuses_a_replacement() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Failed);
    w.rail.settle(&attempt_id, true);
    let looked_up = w.rail.lookups_asked(&attempt_id);
    // The history says it completed since: the attempt is finished paid, never failed.
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Paid { attempt_id: id, proof_msg_id: Some(_), .. }] if *id == attempt_id
        ),
        "{outcomes:?}"
    );
    assert_eq!(stage(&wallet, &attempt_id).await, Stage::Finished);
    // One ask in the resume: the method's own answer and one history read (the fake counts
    // both), the journal's, which the report then writes.
    assert_eq!(
        w.rail.lookups_asked(&attempt_id) - looked_up,
        2,
        "{looked_up}"
    );
    assert_not_paid_again(&w, &mut wallet, &request).await;
}

/// A payment whose `pay` outlived the wallet's wait, resumed once the method's history shows
/// `listed` for it. With `answers_paid` the method then answers that `pay`, paid, after the
/// resume read the history and the claim, before it writes what it found. Returns what the
/// resume told, the claim's outcome and what the wallet keeps of the attempt.
async fn resumed_while_the_method_answers(
    listed: Option<RailOutcome>,
    answers_paid: bool,
) -> (
    Vec<PayOutcome>,
    pubky_dispatch_core::claims::Outcome,
    serde_json::Value,
) {
    let w = World::new();
    let reads = Arc::new(crate::common::ReadHook::new(Arc::clone(&w.router)));
    let mut wallet = w
        .join_through(
            &w.alice,
            "wallet",
            AppScopes::new().pay().build().unwrap(),
            PaykitConfig::default(),
            store(),
            Arc::clone(&reads) as Arc<dyn pubky_dispatch_client::transport::Transport>,
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let pending = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let attempt = pending.attempt_id();
    let obligation = wallet.payments().await.unwrap()[0].obligation;

    w.rail.next_lookups_answer(vec![listed]);
    let (rail, claim_read) = (Arc::clone(&w.rail), Arc::clone(&reads));
    w.rail.during_next_lookup(move || {
        claim_read.after_read("/claims/", move || {
            if answers_paid {
                rail.settle(&attempt, true);
                let paid = rail.payment(attempt).now_or_never().unwrap();
                rail.keep_handoff_answer(&attempt, paid.unwrap().unwrap());
            }
        });
    });
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(reads.fired(), "the resume read no claim after the history");
    let (outcome, _) = claim_attempt(&mut wallet, &obligation, attempt).await;
    let facts = crate::local_state::held_json(&wallet, &format!("jf/{}", attempt.to_text())).await;
    assert_eq!(stage(&wallet, &attempt).await, Stage::Finished);
    assert_eq!(w.rail.pay_calls(&attempt), 1);
    (outcomes, outcome, facts)
}

/// The method's own `Paid` comes after the resume read a history that lacks the payment, or
/// shows it failed, and before its `failed` is written: the payment is recorded paid, and no
/// `failed` is written (Paykit spec 7.1, No new attempt once paid; 7.2).
#[tokio::test]
async fn test_resume_paid_answer_after_the_history_read_is_written_paid() {
    for listed in [None, Some(RailOutcome::Failed)] {
        let (outcomes, claim, facts) = resumed_while_the_method_answers(listed.clone(), true).await;
        assert_eq!(
            claim,
            pubky_dispatch_core::claims::Outcome::Done,
            "{listed:?}: {outcomes:?}"
        );
        assert!(
            matches!(
                outcomes.as_slice(),
                [PayOutcome::Paid {
                    proof_msg_id: Some(_),
                    ..
                }]
            ),
            "{listed:?}: {outcomes:?}"
        );
        assert!(facts["d"]["proof"].is_object(), "{listed:?}: {facts}");
        assert_ne!(facts["d"]["failed_on_claim"], true, "{listed:?}: {facts}");
    }
}

/// With no answer of the method's own by then, the same payment is written `failed` (Paykit
/// spec 7.2).
#[tokio::test]
async fn test_resume_history_without_the_payment_is_written_failed() {
    for listed in [None, Some(RailOutcome::Failed)] {
        let (outcomes, claim, facts) =
            resumed_while_the_method_answers(listed.clone(), false).await;
        assert_eq!(
            claim,
            pubky_dispatch_core::claims::Outcome::Failed,
            "{listed:?}: {outcomes:?}"
        );
        assert!(
            matches!(outcomes.as_slice(), [PayOutcome::Failed { .. }]),
            "{listed:?}: {outcomes:?}"
        );
        assert!(facts["d"]["proof"].is_null(), "{listed:?}: {facts}");
    }
}

/// The method's own `Paid` answer to the handoff counts before a replacement even when the
/// method keeps no history (Paykit spec 7.1, No new attempt once paid).
#[tokio::test]
async fn test_resume_kept_paid_answer_without_history_refuses_a_replacement_of_failed() {
    let (w, mut wallet, request, attempt_id, paid) =
        resolved_attempt(false, Resolution::Failed).await;
    w.rail.keep_handoff_answer(&attempt_id, paid);
    assert_not_paid_again(&w, &mut wallet, &request).await;
}

#[tokio::test]
async fn test_resume_kept_paid_answer_without_history_refuses_a_replacement_of_unknown() {
    let (w, mut wallet, request, attempt_id, paid) =
        resolved_attempt(false, Resolution::Unknown).await;
    w.rail.keep_handoff_answer(&attempt_id, paid);
    assert_not_paid_again(&w, &mut wallet, &request).await;
}

/// A request payment left open by a hanging method, then resolved `failed` by its user.
async fn failed_by_the_user() -> (World, Paykit, RequestRef, AttemptId) {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            Resolution::Failed,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    (w, wallet, request, attempt_id)
}

/// The method's own `Pending` says the payment still runs: a history that shows nothing, or
/// a failure, doesn't let a replacement go (Paykit spec 7.1, 7.2).
async fn kept_pending_holds_a_replacement(history_failed: bool) {
    let (w, mut wallet, request, attempt_id) = failed_by_the_user().await;
    if history_failed {
        w.rail.settle(&attempt_id, false);
    } else {
        w.rail.forget_history(&attempt_id);
    }
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Pending);
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let Some(Refusal::MayBePaid {
        doubt: Some(doubt), ..
    }) = refused.refusal()
    else {
        panic!("{refused:?}");
    };
    assert_eq!(doubt.pending_at_method, vec![attempt_id], "{doubt:?}");
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_resume_kept_pending_answer_with_no_history_holds_a_replacement() {
    kept_pending_holds_a_replacement(false).await;
}

#[tokio::test]
async fn test_resume_kept_pending_answer_with_failed_history_holds_a_replacement() {
    kept_pending_holds_a_replacement(true).await;
}

/// The method's own `Failed` finishes an own attempt the journal lost, as before: a history
/// that shows nothing, or only a failure it can't vouch for after the restore, doesn't keep it
/// in doubt (Paykit spec 7.2, 7.3).
async fn kept_failed_finishes_an_entry_less_attempt(history_failed: bool) {
    let (w, mut restored, attempt_id) = restored_attempt_after_backup(None, true).await;
    if history_failed {
        w.rail.settle(&attempt_id, false);
    } else {
        w.rail.forget_history(&attempt_id);
    }
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Failed);
    let report = restored.reconcile().await.unwrap();
    assert!(report.doubtful.is_empty(), "{report:?}");
    let obligation = restored.payments().await.unwrap()[0].obligation;
    let (outcome, _) = claim_attempt(&mut restored, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Failed);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_resume_reconcile_kept_failed_answer_with_no_history_finishes_the_attempt() {
    kept_failed_finishes_an_entry_less_attempt(false).await;
}

#[tokio::test]
async fn test_resume_reconcile_kept_failed_answer_with_failed_history_finishes_the_attempt() {
    kept_failed_finishes_an_entry_less_attempt(true).await;
}

/// A request payment left open by a hanging method on a history that survives a restore,
/// backed up, then restored: its claim left `unknown` by the user after the backup when
/// `unknown`, open otherwise. Returns the restored wallet, the obligation and the attempt.
async fn restored_handoff(unknown: bool) -> (World, Paykit, [u8; 32], AttemptId) {
    restored_handoff_with(unknown, true).await
}

/// [`restored_handoff`] under a method whose history survives a restore or not (`survives`).
async fn restored_handoff_with(
    unknown: bool,
    survives: bool,
) -> (World, Paykit, [u8; 32], AttemptId) {
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(survives),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    let backup = wallet.backup().await.unwrap();
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    if unknown {
        let (_, orphan_after_s) = claim_attempt(&mut wallet, &obligation, attempt_id).await;
        w.clock.advance_ms((orphan_after_s + 1) * 1000);
        wallet
            .resolve_attempt(
                &obligation,
                attempt_id,
                Resolution::Unknown,
                pubky_dispatch_client::app::UserConfirmed::new(),
            )
            .await
            .unwrap();
    }
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut restored).await;
    (w, restored, obligation, attempt_id)
}

/// A restored open entry whose claim the user marked `unknown` after the backup: the method's
/// own `Failed` doesn't write over that doubt while the history shows the payment paid or
/// still running (Paykit spec 7.2, 7.3).
async fn restored_unknown_with_kept_failed(history_paid: bool) {
    let (w, mut restored, obligation, attempt_id) = restored_handoff(true).await;
    if history_paid {
        w.rail.settle(&attempt_id, true);
    }
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Failed);
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        !outcomes
            .iter()
            .any(|outcome| matches!(outcome, PayOutcome::Failed { .. })),
        "{outcomes:?}"
    );
    let (outcome, _) = claim_attempt(&mut restored, &obligation, attempt_id).await;
    let expected = if history_paid {
        pubky_dispatch_core::claims::Outcome::Done
    } else {
        pubky_dispatch_core::claims::Outcome::Unknown
    };
    assert_eq!(outcome, expected);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// A restored entry whose claim shows the attempt `unknown`, with the method's own `Failed`
/// and a history silent for now: the failure is journaled, and its write stops before its
/// batch goes. Once the history shows the payment made, the next resume writes no `failed`
/// over the `unknown` from the step it read then: the claim is read again, the history asked,
/// and the payment written made (Paykit spec 7.2, 7.3).
#[tokio::test]
async fn test_resume_journaled_failure_over_unknown_reads_the_claim_again() {
    let (w, mut restored, obligation, attempt_id) = restored_handoff(true).await;
    w.rail.forget_history(&attempt_id);
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Failed);
    // The failure's batch is refused, and not kept: the failure stays journaled, unwritten.
    w.alice.dispatch().fail_next(Fault::Error {
        path: "/ops".into(),
        code: pubky_dispatch_core::http::ErrorCode::BadRequest,
        current: serde_json::Value::Null,
    });
    let _ = restored.resume_payments().await;
    assert_eq!(stage(&restored, &attempt_id).await, Stage::RailFailed);
    let (outcome, _) = claim_attempt(&mut restored, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Unknown);
    // The history speaks again, showing the payment made.
    w.rail.remember_history(&attempt_id);
    w.rail.settle(&attempt_id, true);
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        !outcomes
            .iter()
            .any(|outcome| matches!(outcome, PayOutcome::Failed { .. })),
        "{outcomes:?}"
    );
    let (outcome, _) = claim_attempt(&mut restored, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Done);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// A restored entry whose claim shows the attempt `unknown`, with its failure journaled and
/// its write refused. At the next resume the check before the `failed` asks the method's
/// history, which shows the handoff failed, and the failure is written; the recheck of
/// finished failures in that resume takes that answer and doesn't ask the history again
/// (Paykit spec 7.2, at most once per entry per resume).
#[tokio::test]
async fn test_resume_journaled_failure_over_unknown_asks_the_history_once_per_resume() {
    let (w, mut restored, obligation, attempt_id) = restored_handoff(true).await;
    w.rail.forget_history(&attempt_id);
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Failed);
    w.alice.dispatch().fail_next(Fault::Error {
        path: "/ops".into(),
        code: pubky_dispatch_core::http::ErrorCode::BadRequest,
        current: serde_json::Value::Null,
    });
    let _ = restored.resume_payments().await;
    assert_eq!(stage(&restored, &attempt_id).await, Stage::RailFailed);
    w.rail.remember_history(&attempt_id);
    w.rail.settle(&attempt_id, false);
    // Every lookup of the history, counted apart from the reads of the method's own answer.
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    fn count(rail: Arc<paykit_sdk::rail::FakeRail>, asked: Arc<std::sync::atomic::AtomicUsize>) {
        let again = Arc::clone(&rail);
        rail.during_next_lookup(move || {
            asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            count(again, asked);
        });
    }
    count(Arc::clone(&w.rail), Arc::clone(&asked));
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(outcomes.as_slice(), [PayOutcome::Failed { attempt_id: id, .. }] if *id == attempt_id),
        "{outcomes:?}"
    );
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
    let (outcome, _) = claim_attempt(&mut restored, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Failed);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// A restored entry whose claim shows the attempt `unknown`, its failure journaled from the
/// method's own `Failed` and its write refused. The own answer is then lost, as a restart of
/// the binding that kept it loses it, and the history, which doesn't survive the restore,
/// shows the handoff failed: that device-local record can't vouch for a handoff made after
/// the backup, so no `failed` goes over the `unknown` (Paykit spec 7.2, 7.3; Dispatch spec
/// 12.4).
#[tokio::test]
async fn test_resume_journaled_failure_over_unknown_ignores_a_restored_local_failed_history() {
    let (w, mut restored, obligation, attempt_id) = restored_handoff_with(true, false).await;
    w.rail.forget_history(&attempt_id);
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Failed);
    w.alice.dispatch().fail_next(Fault::Error {
        path: "/ops".into(),
        code: pubky_dispatch_core::http::ErrorCode::BadRequest,
        current: serde_json::Value::Null,
    });
    let _ = restored.resume_payments().await;
    assert_eq!(stage(&restored, &attempt_id).await, Stage::RailFailed);
    w.rail.forget_handoff_answer(&attempt_id);
    w.rail.remember_history(&attempt_id);
    w.rail.settle(&attempt_id, false);
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        !outcomes
            .iter()
            .any(|outcome| matches!(outcome, PayOutcome::Failed { .. })),
        "{outcomes:?}"
    );
    let (outcome, _) = claim_attempt(&mut restored, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Unknown);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// The same restored entry, whose history, which doesn't survive the restore, showed the
/// payment running and then shows the handoff failed: with that doubt kept, only a history
/// that vouches for the handoff ends it, so no `failed` goes over the `unknown` (Paykit spec
/// 7.2, 7.3).
#[tokio::test]
async fn test_resume_running_then_restored_local_failed_history_not_written_over_unknown() {
    let (w, mut restored, obligation, attempt_id) = restored_handoff_with(true, false).await;
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        !outcomes
            .iter()
            .any(|outcome| matches!(outcome, PayOutcome::Failed { .. })),
        "{outcomes:?}"
    );
    w.rail.settle(&attempt_id, false);
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        !outcomes
            .iter()
            .any(|outcome| matches!(outcome, PayOutcome::Failed { .. })),
        "{outcomes:?}"
    );
    let (outcome, _) = claim_attempt(&mut restored, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Unknown);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// A restored entry whose claim shows the attempt open, with the method's own `Failed`: its
/// history, which survives the restore, is read all the same, and a payment it shows made or
/// still running is never written `failed` (Paykit spec 7.1, No new attempt once paid; 7.2).
async fn restored_open_with_kept_failed(history_paid: bool) {
    let (w, mut restored, obligation, attempt_id) = restored_handoff(false).await;
    if history_paid {
        w.rail.settle(&attempt_id, true);
    }
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Failed);
    let outcomes = restored.resume_payments().await.unwrap();
    let (outcome, _) = claim_attempt(&mut restored, &obligation, attempt_id).await;
    if history_paid {
        assert!(
            matches!(outcomes.as_slice(), [PayOutcome::Paid { attempt_id: id, .. }] if *id == attempt_id),
            "{outcomes:?}"
        );
        assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Done);
    } else {
        assert!(
            matches!(outcomes.as_slice(), [PayOutcome::Pending { attempt_id: id, .. }] if *id == attempt_id),
            "{outcomes:?}"
        );
        assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Open);
    }
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_resume_restored_open_with_kept_failed_and_paid_history_is_paid() {
    restored_open_with_kept_failed(true).await;
}

#[tokio::test]
async fn test_resume_restored_open_with_kept_failed_and_pending_history_stays_open() {
    restored_open_with_kept_failed(false).await;
}

/// An entry this installation left `Paying`, with the method's own `Failed` and a history that
/// shows the payment still running: the resume journals nothing, and its own step doesn't
/// write `failed` on the open claim from the own answer either (Paykit spec 7.1, 7.2).
#[tokio::test]
async fn test_resume_own_failed_answer_with_pending_history_stays_open() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Failed);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(outcomes.as_slice(), [PayOutcome::Pending { attempt_id: id, .. }] if *id == attempt_id),
        "{outcomes:?}"
    );
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let (outcome, _) = claim_attempt(&mut wallet, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Open);
    assert_eq!(stage(&wallet, &attempt_id).await, Stage::Paying);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// The same entry, once the history that showed the payment running no longer lists it: the
/// method's own `Failed`, which the running payment already stood over, is no evidence it
/// wasn't made, so nothing is journaled and the open claim isn't written `failed` (Paykit spec
/// 7.2).
#[tokio::test]
async fn test_resume_own_failed_answer_after_running_history_passes_stays_open() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Failed);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(outcomes.as_slice(), [PayOutcome::Pending { attempt_id: id, .. }] if *id == attempt_id),
        "{outcomes:?}"
    );
    w.rail.forget_history(&attempt_id);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(outcomes.as_slice(), [PayOutcome::Uncertain { attempt_id: id, .. }] if *id == attempt_id),
        "{outcomes:?}"
    );
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let (outcome, _) = claim_attempt(&mut wallet, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Open);
    assert_eq!(stage(&wallet, &attempt_id).await, Stage::Paying);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// The method's own answer was `Pending`, its call still running, and is now `Failed`, with a
/// history that doesn't list the handoff: the call's own final answer ends it, so the attempt
/// is written failed; only a history that showed it running would have left a doubt (Paykit
/// spec 7.2).
#[tokio::test]
async fn test_resume_own_pending_then_own_failed_answer_fails_the_attempt() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    w.rail.forget_history(&attempt_id);
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Pending);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(outcomes.as_slice(), [PayOutcome::Pending { attempt_id: id, .. }] if *id == attempt_id),
        "{outcomes:?}"
    );
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Failed);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(outcomes.as_slice(), [PayOutcome::Failed { attempt_id: id, .. }] if *id == attempt_id),
        "{outcomes:?}"
    );
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// What a payment that the method refuses, at once or `late`, leaves in the journal, once the
/// request was paid again.
async fn refused_first_handoff(late: bool) -> serde_json::Value {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let asked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    w.rail.during_next_lookup({
        let asked = Arc::clone(&asked);
        move || asked.store(true, std::sync::atomic::Ordering::SeqCst)
    });
    w.rail.next(if late {
        Behaviour::LoseAnswer
    } else {
        Behaviour::Refuse
    });
    let mut outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let attempt_id = outcome.attempt_id();
    if late {
        assert!(matches!(outcome, PayOutcome::Pending { .. }), "{outcome:?}");
        w.rail.forget_history(&attempt_id);
        w.rail.keep_handoff_refusal(&attempt_id);
        outcome = wallet.resume_payments().await.unwrap().remove(0);
    }
    assert!(matches!(outcome, PayOutcome::Failed { .. }), "{outcome:?}");
    // Nor does a later resume ask the history.
    wallet.resume_payments().await.unwrap();
    assert!(!asked.load(std::sync::atomic::Ordering::SeqCst));

    let view = wallet.payments().await.unwrap().remove(0);
    assert!(view.never_started && !view.paid_by_method, "{view:?}");
    let id = attempt_id.to_text();
    let facts = crate::local_state::held(&wallet, &format!("jf/{id}")).await;
    assert!(facts.is_none());
    let entry = crate::local_state::held_json(&wallet, &format!("j/{id}")).await;
    let again = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(again, PayOutcome::Paid { .. }), "{again:?}");
    let member = |name: &str| (name.to_owned(), entry["d"][name].clone());
    serde_json::Value::Object(
        [
            "stage",
            "failed_before_call",
            "failed_by_method",
            "ask_method",
            "ended_unfunded",
            "never_dispatched",
        ]
        .map(member)
        .into_iter()
        .collect(),
    )
}

/// A refusal of the first handoff says that no payment started, whenever it comes: a late one
/// is journaled as one the call itself answered, the history isn't asked, and the request can
/// be paid again (Paykit spec 7.2).
#[tokio::test]
async fn test_resume_late_refusal_recorded_as_an_immediate_one() {
    let late = refused_first_handoff(true).await;
    assert_eq!(late["failed_before_call"], true, "{late}");
    assert_eq!(late, refused_first_handoff(false).await);
}

/// The history showed the payment running before the method's late refusal: the refusal stands
/// over that no more than the method's `Failed` would, so the attempt stays open, and is paid
/// once the history shows it (Paykit spec 7.1, 7.2).
#[tokio::test]
async fn test_resume_late_refusal_of_a_payment_seen_running_leaves_it_open() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let attempt_id = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
        .attempt_id();
    wallet.resume_payments().await.unwrap();
    w.rail.forget_history(&attempt_id);
    w.rail.keep_handoff_refusal(&attempt_id);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(outcomes.as_slice(), [PayOutcome::Uncertain { attempt_id: id, .. }] if *id == attempt_id),
        "{outcomes:?}"
    );
    assert_eq!(stage(&wallet, &attempt_id).await, Stage::Paying);
    w.rail.remember_history(&attempt_id);
    w.rail.settle(&attempt_id, true);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(outcomes.as_slice(), [PayOutcome::Paid { attempt_id: id, .. }] if *id == attempt_id),
        "{outcomes:?}"
    );
}

/// An idempotent method with a history showed the payment running, then no longer lists it
/// while both its retentions are still open: the payment may have been made, so it is never
/// handed to the method again (Paykit spec 7.2, No second execution).
#[tokio::test]
async fn test_resume_running_then_silent_history_makes_no_repeat() {
    let w = World::new();
    w.rail.set_idempotent(true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(outcomes.as_slice(), [PayOutcome::Pending { attempt_id: id, .. }] if *id == attempt_id),
        "{outcomes:?}"
    );
    w.rail.forget_history(&attempt_id);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(outcomes.as_slice(), [PayOutcome::Uncertain { attempt_id: id, .. }] if *id == attempt_id),
        "{outcomes:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let (outcome, _) = claim_attempt(&mut wallet, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Open);
}

/// How the method comes to say nothing of a handoff it carried out.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Silent {
    /// It keeps no history.
    NoHistory,
    /// Its history's retention is over.
    HistoryOver,
    /// Its history showed the payment running and lists it no more.
    NoLongerListed,
}

/// A payment of a request whose answer was lost, by a method `silent` about it since, which
/// can't be asked to pay again: uncertain at every resume of the wallet that made it. The
/// user then resolves it from another of their wallets, as `resolution` says.
async fn uncertain_and_resolved_from_the_phone(
    silent: Silent,
    resolution: Resolution,
) -> (World, Paykit, RequestRef, AttemptId) {
    let w = World::new();
    let declared = paykit_sdk::RailDeclaration::new(
        paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
        paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
    );
    w.rail.set_declaration(match silent {
        Silent::NoHistory => declared,
        Silent::HistoryOver => declared
            .with_history(true)
            .with_history_retention_ms(crate::common::HOUR_MS),
        Silent::NoLongerListed => declared.with_history(true),
    });
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(match silent {
        Silent::NoLongerListed => Behaviour::Hang,
        _ => Behaviour::LoseAnswer,
    });
    let attempt = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
        .attempt_id();
    if silent == Silent::NoLongerListed {
        let running = wallet.resume_payments().await.unwrap();
        assert!(
            matches!(running.as_slice(), [PayOutcome::Pending { .. }]),
            "{running:?}"
        );
    }
    w.rail.forget_history(&attempt);
    // Past the attempt's orphan window another own app may resolve it (Dispatch wire 6.8).
    w.clock.advance_ms(4_201 * 1_000);
    still_uncertain(&mut wallet, attempt, silent).await;

    let mut phone = w.wallet("phone").await;
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    phone
        .resolve_attempt(
            &obligation,
            attempt,
            resolution,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    (w, wallet, request, attempt)
}

/// A resume of `wallet` leaves `attempt` uncertain and open.
async fn still_uncertain(wallet: &mut Paykit, attempt: AttemptId, silent: Silent) {
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Uncertain { attempt_id, .. }] if *attempt_id == attempt),
        "{silent:?}: {resumed:?}"
    );
    assert_eq!(stage(wallet, &attempt).await, Stage::Paying, "{silent:?}");
}

/// The claim shows the payment made, by the user's word in another wallet, and the method has
/// nothing more to say of it: the wallet that made it ends it by the claim, and pays nothing
/// again (Paykit spec 7.2, 7.3).
#[tokio::test]
async fn test_resume_uncertain_payment_ends_once_settled_from_another_wallet() {
    for silent in [
        Silent::NoHistory,
        Silent::HistoryOver,
        Silent::NoLongerListed,
    ] {
        let (w, mut wallet, request, attempt) =
            uncertain_and_resolved_from_the_phone(silent, Resolution::Done).await;
        wallet.receive(None).await.unwrap();
        let resumed = wallet.resume_payments().await.unwrap();
        assert!(
            matches!(resumed.as_slice(), [PayOutcome::Resolved { attempt_id, .. }] if *attempt_id == attempt),
            "{silent:?}: {resumed:?}"
        );
        assert_eq!(
            stage(&wallet, &attempt).await,
            Stage::Finished,
            "{silent:?}"
        );
        let again = wallet.pay_request(&request, PayOptions::default()).await;
        let again = again.outcome.unwrap_err();
        assert_eq!(again.refusal(), Some(&Refusal::AlreadyPaid), "{again:?}");
        assert_eq!(w.rail.all_pay_calls().len(), 1, "{silent:?}");
        assert_eq!(w.rail.pay_calls(&attempt), 1, "{silent:?}");
    }
}

/// The user leaves it `unknown` from another wallet, which settles nothing: the payment stays
/// uncertain where it was made (Paykit spec 7.3).
#[tokio::test]
async fn test_resume_uncertain_payment_stays_so_while_the_claim_shows_it_unknown() {
    for silent in [Silent::NoHistory, Silent::NoLongerListed] {
        let (w, mut wallet, _request, attempt) =
            uncertain_and_resolved_from_the_phone(silent, Resolution::Unknown).await;
        still_uncertain(&mut wallet, attempt, silent).await;
        assert_eq!(w.rail.pay_calls(&attempt), 1, "{silent:?}");
    }
}

#[tokio::test]
async fn test_resume_restored_unknown_with_kept_failed_and_paid_history_not_written_failed() {
    restored_unknown_with_kept_failed(true).await;
}

#[tokio::test]
async fn test_resume_restored_unknown_with_kept_failed_and_pending_history_not_written_failed() {
    restored_unknown_with_kept_failed(false).await;
}

/// The method's own answer to a restored handoff is the `Pending` its `pay` gave, while its
/// history, which survives the restore, shows the payment made since: the resume reads the
/// history and writes the payment made (Paykit spec 7.2).
#[tokio::test]
async fn test_resume_restored_kept_pending_answer_reads_paid_history() {
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(true),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Pending);
    w.rail.settle(&attempt_id, true);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut restored).await;
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(outcomes.as_slice(), [PayOutcome::Paid { attempt_id: paid, .. }] if *paid == attempt_id),
        "{outcomes:?}"
    );
    let payments = restored.payments().await.unwrap();
    assert!(payments[0].paid_by_method, "{payments:?}");
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// A failure about to go over an `unknown` attempt finds the payment made after all, and that
/// payment's write is refused for now: the payment is reported made with its outcome
/// unwritten, never as the write's error (Paykit spec 7.2).
#[tokio::test]
async fn test_resume_paid_found_over_unknown_with_refused_write_is_unwritten() {
    let (w, mut restored, obligation, attempt_id) = restored_handoff(true).await;
    w.rail.settle(&attempt_id, true);
    // The resume's lookup reads the history at a moment it showed the handoff failed; the
    // check before `failed` over `unknown` reads it paid.
    w.rail
        .next_lookups_answer(vec![Some(paykit_sdk::rail::RailOutcome::Failed)]);
    for _ in 0..2 {
        w.alice.dispatch().fail_next(Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::QuotaExceeded,
            current: serde_json::Value::Null,
        });
    }
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::PaidOutcomeUnwritten { attempt_id: id, .. }] if *id == attempt_id
        ),
        "{outcomes:?}"
    );
    assert_eq!(stage(&restored, &attempt_id).await, Stage::RailPaid);
    let (outcome, _) = claim_attempt(&mut restored, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Unknown);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// A lookup of the method's history that fails is no answer: the method's own `Failed` never
/// stands in for a history that couldn't be read, so a payment the history shows made or
/// running, or that can't be read at all, is never written `failed` (Paykit spec 7.1, No new
/// attempt once paid; 7.2). A lookup that fails is tried again at the next resume, never
/// twice in one (Paykit spec 7.2). `history` is what the history shows, `failing` how many
/// lookups fail first.
async fn own_failed_with_failing_lookups(history: Option<bool>, failing: u64) {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    if let Some(paid) = history {
        w.rail.settle(&attempt_id, paid);
    }
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Failed);
    w.rail.fail_next_lookups(failing);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        !outcomes
            .iter()
            .any(|outcome| matches!(outcome, PayOutcome::Failed { .. })),
        "{outcomes:?}"
    );
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    if failing > 0 {
        let (outcome, _) = claim_attempt(&mut wallet, &obligation, attempt_id).await;
        assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Open);
        let outcomes = wallet.resume_payments().await.unwrap();
        assert!(
            !outcomes
                .iter()
                .any(|outcome| matches!(outcome, PayOutcome::Failed { .. })),
            "{outcomes:?}"
        );
    }
    let (outcome, _) = claim_attempt(&mut wallet, &obligation, attempt_id).await;
    let expected = if history == Some(true) {
        pubky_dispatch_core::claims::Outcome::Done
    } else {
        pubky_dispatch_core::claims::Outcome::Open
    };
    assert_eq!(outcome, expected);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_resume_failed_lookup_then_paid_history_is_paid() {
    own_failed_with_failing_lookups(Some(true), 1).await;
}

#[tokio::test]
async fn test_resume_failed_lookup_then_pending_history_stays_open() {
    own_failed_with_failing_lookups(None, 1).await;
}

#[tokio::test]
async fn test_resume_every_lookup_failing_stays_open() {
    own_failed_with_failing_lookups(None, 2).await;
}

/// The outcome and orphan window, in seconds, of `attempt` on the claim of `obligation`, as
/// `app` reads it.
async fn claim_attempt(
    app: &mut Paykit,
    obligation: &[u8; 32],
    attempt: AttemptId,
) -> (pubky_dispatch_core::claims::Outcome, u64) {
    let claim = app.app_mut().read_claim(obligation).await.unwrap().unwrap();
    let held = claim.view.attempt(&attempt.to_bytes()).unwrap();
    (held.outcome, held.orphan_after)
}

#[tokio::test]
async fn test_resume_reconcile_unrebuildable_failed_history_clears_restore_pass_hold() {
    let (w, mut restored, attempt_id) = restored_attempt_after_backup(Some(false), false).await;
    let report = restored.reconcile().await.unwrap();
    assert_entry_less_doubtful(&w, &restored, &report, attempt_id).await;
    assert!(crate::local_state::held(&restored, "pp").await.is_none());

    w.rail.complete_after_failure(&attempt_id);
    reconcile_stale_paid_again(&w, &mut restored, attempt_id).await;
}

#[tokio::test]
async fn test_resume_offline_restore_ignores_stale_paid_history() {
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(false),
    );
    let mut wallet = w.wallet("wallet").await;
    let _shop = crate::offline_public::shop_with_endpoint(&w).await;
    wallet.receive(None).await.unwrap();
    w.router.remove(w.alice.origin());
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_without_request(crate::offline_public::payment(&w))
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    w.router.add_dispatch(w.alice.origin(), w.alice.dispatch());
    w.rail.settle(&attempt_id, true);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    let before = asked_as(&w, &attempt_id, restored.app_id());
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Uncertain { attempt_id: uncertain, .. }] if *uncertain == attempt_id
        ),
        "{outcomes:?}"
    );
    // The offline attempt is this app's: asked about with this app's ID.
    assert!(asked_as(&w, &attempt_id, restored.app_id()) > before);
    assert_eq!(stage(&restored, &attempt_id).await, Stage::Paying);
    assert!(!restored.payments().await.unwrap()[0].paid_by_method);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_resume_reports_a_refused_outcome_write_as_the_journal_holds_it() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let [first, second] = two_in_flight(&w, &mut wallet).await;
    w.rail.settle(&first, true);
    w.rail.settle(&second, true);
    // The first outcome's write is refused for now; the second's goes.
    w.alice.dispatch().fail_next(Fault::Error {
        path: "/ops".into(),
        code: pubky_dispatch_core::http::ErrorCode::Unavailable,
        current: serde_json::Value::Null,
    });
    let resumed = wallet.resume_payments().await.unwrap();
    // Its outcome's batch is kept, and may still go at the end of the run: the resume
    // reports the payment as the journal holds it then, unwritten or paid.
    let first_outcome = resumed.iter().find(|o| o.attempt_id() == first);
    let first_stage = stage(&wallet, &first).await;
    match first_stage {
        Stage::RailPaid => assert!(
            matches!(first_outcome, Some(PayOutcome::PaidOutcomeUnwritten { .. })),
            "{resumed:?}"
        ),
        Stage::Finished | Stage::AcceptanceOwed => assert!(
            matches!(first_outcome, Some(PayOutcome::Paid { .. })),
            "{resumed:?}"
        ),
        other => panic!("{other:?}: {resumed:?}"),
    }
    let second_stage = stage(&wallet, &second).await;
    assert!(
        matches!(second_stage, Stage::Finished | Stage::AcceptanceOwed),
        "{second_stage:?}"
    );
    assert_eq!(w.rail.executions(&first), 1);
    assert_eq!(w.rail.executions(&second), 1);
}

#[tokio::test]
async fn test_resume_under_an_alarm_journals_nothing() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let [first, second] = two_in_flight(&w, &mut wallet).await;
    wallet
        .app_mut()
        .raise_rollback("paykit", "test rollback")
        .await
        .unwrap();
    assert!(wallet.app().alarm().is_some());
    w.rail.settle(&second, true);
    assert!(wallet.resume_payments().await.is_err());
    assert_eq!(stage(&wallet, &first).await, Stage::Paying);
    assert_eq!(stage(&wallet, &second).await, Stage::Paying);
}

#[tokio::test]
async fn test_resume_by_an_app_that_left_journals_nothing() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let [_, second] = two_in_flight(&w, &mut wallet).await;
    wallet
        .app_mut()
        .leave(pubky_dispatch_client::app::LeaveMode::Immediate(
            pubky_dispatch_client::app::UserConfirmed::new(),
        ))
        .await
        .unwrap();
    w.rail.settle(&second, true);
    let journal = wallet.app().protocol_scan("paykit", b"j/").await.unwrap();
    assert!(wallet.resume_payments().await.is_err());
    assert_eq!(
        wallet.app().protocol_scan("paykit", b"j/").await.unwrap(),
        journal
    );
}

#[tokio::test]
async fn test_resume_on_a_failing_store_journals_nothing() {
    use pubky_dispatch_client::store::{Fault as StoreFault, FaultStore, StateStore};
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let app_id = wallet.app_id();
    let [first, second] = two_in_flight(&w, &mut wallet).await;
    drop(wallet);
    w.rail.settle(&second, true);
    // The store stops at the first commit after the load: the resume's first write.
    let mut stopped = false;
    for at in 1..64 {
        let failing = Arc::new(FaultStore::new(
            Arc::clone(&base),
            StoreFault::StopBefore(at),
        ));
        let Ok(mut wallet) = Paykit::load(
            w.env(&w.alice, Arc::clone(&failing) as Arc<dyn StateStore>),
            PaykitConfig::default(),
            app_id,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        )
        .await
        else {
            continue;
        };
        if failing.stopped() {
            continue;
        }
        assert!(wallet.resume_payments().await.is_err());
        assert!(failing.stopped());
        stopped = true;
        break;
    }
    assert!(stopped);
    let wallet = Paykit::load(
        w.env(&w.alice, Arc::clone(&base)),
        PaykitConfig::default(),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_eq!(stage(&wallet, &first).await, Stage::Paying);
    assert_eq!(stage(&wallet, &second).await, Stage::Paying);
}

/// The world's Dispatch services, where the next operation batch (`/ops`), once armed, fails at the
/// host's transport with the error armed, nothing sent; later ones go through.
struct RefusingOps {
    inner: Arc<pubky_dispatch_client::testing::Router>,
    next: std::sync::Mutex<Option<pubky_dispatch_client::error::TransportError>>,
}

impl pubky_dispatch_client::transport::Transport for RefusingOps {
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
        let refused = (request.method == "POST" && request.path_and_query.ends_with("/ops"))
            .then(|| self.next.lock().unwrap().take())
            .flatten();
        Box::pin(async move {
            match refused {
                Some(error) => Err(error),
                None => self.inner.send(request).await,
            }
        })
    }
}

fn host_transport_errors() -> [TransportError; 4] {
    [
        TransportError::FirstSendUnavailable,
        TransportError::Refused("origin".into()),
        TransportError::TooLarge(1),
        TransportError::InvalidRequest("header".into()),
    ]
}

async fn settled_with_transport_error(
    w: &World,
    paid: [bool; 2],
    error: TransportError,
) -> (Paykit, [AttemptId; 2]) {
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let app_id = wallet.app_id();
    let attempts = two_in_flight(w, &mut wallet).await;
    drop(wallet);
    for (attempt, paid) in attempts.iter().zip(paid) {
        w.rail.settle(attempt, paid);
    }
    let transport = Arc::new(RefusingOps {
        inner: Arc::clone(&w.router),
        next: std::sync::Mutex::new(None),
    });
    let wallet = w
        .load_with_transport(
            &w.alice,
            base,
            app_id,
            Arc::clone(&transport) as Arc<dyn pubky_dispatch_client::transport::Transport>,
        )
        .await;
    *transport.next.lock().unwrap() = Some(error);
    (wallet, attempts)
}

#[tokio::test]
async fn test_resume_returns_a_host_transport_failure_behind_a_kept_outcome_write() {
    // Both payments were made. The first outcome write meets a failure of the host's own
    // transport, and the batch the client kept is refused when it is sent again: the host
    // must act, so the resume returns the failure, after the other payment's outcome is
    // written, rather than report the first pending at every resume.
    for error in host_transport_errors() {
        let w = World::new();
        let (mut wallet, [first, second]) =
            settled_with_transport_error(&w, [true, true], error.clone()).await;
        // The first submit fails at the transport. The Dispatch refuses the same batch on
        // retry, leaving the first outcome unwritten (Paykit spec 7.2 step 3).
        w.alice.dispatch().fail_next(Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::Conflict,
            current: serde_json::Value::Null,
        });
        let resumed = wallet.resume_payments().await;
        let Err(paykit_sdk::PaykitError::Client(failure)) = &resumed else {
            panic!("{error:?}: {resumed:?}");
        };
        assert_eq!(
            failure.unkept(),
            &pubky_dispatch_client::app::AppError::Transport(error.clone()),
            "{resumed:?}"
        );
        // The first payment keeps its proof and its outcome is still to write.
        assert_eq!(stage(&wallet, &first).await, Stage::RailPaid, "{error:?}");
        let second_stage = stage(&wallet, &second).await;
        assert!(
            matches!(second_stage, Stage::Finished | Stage::AcceptanceOwed),
            "{error:?}: {second_stage:?}"
        );
        assert_eq!(w.rail.executions(&first), 1);
        assert_eq!(w.rail.executions(&second), 1);
    }
}

#[tokio::test]
async fn test_resume_returns_paid_outcomes_when_the_kept_batch_applied() {
    // Both payments were made. The first outcome write meets the same failure once: the
    // client keeps the batch and sends it again ahead of the second payment's write, and it
    // applies. By the end of the call both outcomes are written, so the resume reports both
    // paid, with nothing left to return (Paykit spec 7.2 steps 3 and 4).
    for error in host_transport_errors() {
        let w = World::new();
        let (mut wallet, attempts) =
            settled_with_transport_error(&w, [true, true], error.clone()).await;
        let resumed = wallet.resume_payments().await;
        let Ok(outcomes) = &resumed else {
            panic!("{error:?}: {resumed:?}");
        };
        assert_eq!(outcomes.len(), attempts.len());
        for (outcome, attempt) in outcomes.iter().zip(attempts) {
            let PayOutcome::Paid {
                attempt_id,
                proof_msg_id: Some(_),
                ..
            } = outcome
            else {
                panic!("{error:?}: {outcome:?}");
            };
            assert_eq!(*attempt_id, attempt);
            assert_eq!(w.rail.executions(&attempt), 1);
            assert_eq!(stage(&wallet, &attempt).await, Stage::Finished);
        }
    }
}

#[tokio::test]
async fn test_resume_returns_a_failed_outcome_when_its_kept_batch_applied() {
    // The method failed the first payment and made the second. The first's failed outcome
    // meets the transport failure once and its kept batch applies ahead of the second's
    // write: the resume reports the failure written and the payment made, and returns no
    // error for a write that went through (Paykit spec 7.2 steps 3 and 4).
    for error in host_transport_errors() {
        let w = World::new();
        let (mut wallet, [first, second]) =
            settled_with_transport_error(&w, [false, true], error.clone()).await;
        let resumed = wallet.resume_payments().await;
        let Ok(outcomes) = &resumed else {
            panic!("{error:?}: {resumed:?}");
        };
        assert!(
            matches!(
                outcomes.as_slice(),
                [
                    PayOutcome::Failed { attempt_id: failed, .. },
                    PayOutcome::Paid { attempt_id: paid, proof_msg_id: Some(_), .. },
                ] if *failed == first && *paid == second
            ),
            "{error:?}: {outcomes:?}"
        );
        assert_eq!(stage(&wallet, &first).await, Stage::Finished, "{error:?}");
        assert_eq!(stage(&wallet, &second).await, Stage::Finished, "{error:?}");
        assert_eq!(w.rail.executions(&first), 1);
        assert_eq!(w.rail.executions(&second), 1);
    }
}

#[tokio::test]
async fn test_resume_returns_paid_outcomes_when_a_timed_out_write_applied() {
    // A timeout is a wait, so it is no error of the resume; the outcome it left unwritten
    // is still reported as the journal holds it once the kept batch has applied.
    let w = World::new();
    let (mut wallet, attempts) =
        settled_with_transport_error(&w, [true, true], TransportError::Timeout).await;
    let outcomes = wallet.resume_payments().await.unwrap();
    assert_eq!(outcomes.len(), attempts.len());
    for (outcome, attempt) in outcomes.iter().zip(attempts) {
        assert!(
            matches!(
                outcome,
                PayOutcome::Paid { attempt_id, proof_msg_id: Some(_), .. } if *attempt_id == attempt
            ),
            "{outcome:?}"
        );
        assert_eq!(w.rail.executions(&attempt), 1);
        assert_eq!(stage(&wallet, &attempt).await, Stage::Finished);
    }
}

/// Two payments in flight on a wallet whose transport refuses its next `/ops` write with
/// the error put in `next`.
async fn in_flight_behind(w: &World) -> (Paykit, [AttemptId; 2], Arc<RefusingOps>) {
    let mut shop = w.shop().await;
    in_flight_behind_from(w, &mut shop).await
}

/// [`in_flight_behind`], to requests `shop` sends.
async fn in_flight_behind_from(
    w: &World,
    shop: &mut Paykit,
) -> (Paykit, [AttemptId; 2], Arc<RefusingOps>) {
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let app_id = wallet.app_id();
    let attempts = two_in_flight_from(w, &mut wallet, shop).await;
    drop(wallet);
    let transport = Arc::new(RefusingOps {
        inner: Arc::clone(&w.router),
        next: std::sync::Mutex::new(None),
    });
    let wallet = w
        .load_with_transport(
            &w.alice,
            base,
            app_id,
            Arc::clone(&transport) as Arc<dyn pubky_dispatch_client::transport::Transport>,
        )
        .await;
    (wallet, attempts, transport)
}

#[tokio::test]
async fn test_resume_reports_a_payment_found_made_after_its_failure_once() {
    // The method reported the first payment failed, and its failure is written. Its history
    // then shows the payment made after all: the recheck's write times out and goes through
    // on the last flush. The attempt is reported once, as the journal holds it: paid.
    let w = World::new();
    let (mut wallet, [first, second], transport) = in_flight_behind(&w).await;
    w.rail.settle(&first, false);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Failed { attempt_id: failed, .. }, PayOutcome::Pending { attempt_id: open, .. }]
                if *failed == first && *open == second
        ),
        "{outcomes:?}"
    );
    w.rail.complete_after_failure(&first);
    *transport.next.lock().unwrap() = Some(TransportError::Timeout);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Paid { attempt_id: paid, proof_msg_id: Some(_), .. }, PayOutcome::Pending { attempt_id: open, .. }]
                if *paid == first && *open == second
        ),
        "{outcomes:?}"
    );
    assert_eq!(stage(&wallet, &first).await, Stage::Finished);
    assert_eq!(w.rail.pay_calls(&first), 1);
}

/// Two payments in flight, the user's resolution of the second as failed kept after a
/// timeout, and the transport set to time out the next write too.
async fn second_resolved_failed_and_kept(w: &World) -> (Paykit, [AttemptId; 2], Arc<RefusingOps>) {
    second_resolved_and_kept(w, paykit_sdk::Resolution::Failed).await
}

/// [`second_resolved_failed_and_kept`], to requests `shop` sends.
async fn second_resolved_failed_and_kept_from(
    w: &World,
    shop: &mut Paykit,
) -> (Paykit, [AttemptId; 2], Arc<RefusingOps>) {
    second_resolved_and_kept_from(w, shop, paykit_sdk::Resolution::Failed).await
}

/// [`second_resolved_failed_and_kept`], the user resolving it as `resolution`.
async fn second_resolved_and_kept(
    w: &World,
    resolution: paykit_sdk::Resolution,
) -> (Paykit, [AttemptId; 2], Arc<RefusingOps>) {
    let mut shop = w.shop().await;
    second_resolved_and_kept_from(w, &mut shop, resolution).await
}

/// [`second_resolved_and_kept`], to requests `shop` sends.
async fn second_resolved_and_kept_from(
    w: &World,
    shop: &mut Paykit,
    resolution: paykit_sdk::Resolution,
) -> (Paykit, [AttemptId; 2], Arc<RefusingOps>) {
    let (mut wallet, [first, second], transport) = in_flight_behind_from(w, shop).await;
    let obligation = wallet
        .payments()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.attempt_id == second)
        .unwrap()
        .obligation;
    *transport.next.lock().unwrap() = Some(TransportError::Timeout);
    let kept = wallet
        .resolve_attempt(
            &obligation,
            second,
            resolution,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap_err();
    assert!(kept.kept_batch().is_some(), "{kept:?}");
    assert_eq!(stage(&wallet, &second).await, Stage::Paying);
    (wallet, [first, second], transport)
}

#[tokio::test]
async fn test_resume_keeps_the_users_done_applied_over_the_methods_failure() {
    // The user's resolution of the second payment as done timed out and is kept. The
    // method's history shows it failed, which the history pass journals; the first payment's
    // write then sends the kept resolution, which finishes the entry as the user said. The
    // method's failure doesn't undo the user's word: the journal keeps the resolution, and
    // the payment is reported resolved, never failed.
    let w = World::new();
    let (mut wallet, [first, second], transport) =
        second_resolved_and_kept(&w, paykit_sdk::Resolution::Done).await;
    w.rail.settle(&first, true);
    w.rail.settle(&second, false);
    *transport.next.lock().unwrap() = Some(TransportError::Timeout);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [
                PayOutcome::Paid { attempt_id: paid, proof_msg_id: Some(_), .. },
                PayOutcome::Resolved { attempt_id: resolved, .. },
            ] if *paid == first && *resolved == second
        ),
        "{outcomes:?}"
    );
    let journal = wallet.payments().await.unwrap();
    let entry = journal.iter().find(|p| p.attempt_id == second).unwrap();
    assert_eq!(entry.stage, Stage::Finished, "{journal:?}");
    assert!(!entry.paid_by_method, "{journal:?}");
    for outcome in &outcomes {
        wallet.acknowledge_payment_outcome(outcome).await.unwrap();
    }
    // Nothing reopens it.
    assert!(wallet.resume_payments().await.unwrap().is_empty());
    assert_eq!(stage(&wallet, &second).await, Stage::Finished);
    assert_eq!(w.rail.pay_calls(&second), 1);
}

#[tokio::test]
async fn test_resume_reports_a_method_refusal_whose_write_was_lost_as_failed() {
    // The method refused the first call, so nothing was submitted, and the failed outcome's
    // write wasn't answered. The next resume writes it and reports it failed, no payment
    // started, not as resolved without a word; nor does it ask the method's history about
    // it, since nothing was submitted.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Refuse);
    // The attempt's write goes through; the outcome's is never answered.
    w.alice.dispatch().fail_next(Fault::Unanswered {
        path: "/ops".into(),
        after: 1,
    });
    let paid = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome;
    assert!(
        !matches!(paid, Ok(PayOutcome::Failed { .. })),
        "the write went through: {paid:?}"
    );
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Failed { reason, .. }] if reason == "Paykit spec 7.2: no payment started"
        ),
        "{paid:?} then {outcomes:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    for outcome in &outcomes {
        wallet.acknowledge_payment_outcome(outcome).await.unwrap();
    }
    assert!(wallet.resume_payments().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_payment_outcome_reads_one_attempt_also_once_acknowledged() {
    // A host may acknowledge the outcome before the call that paid reads it (Paykit spec 7.2).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let [paid, pending] = two_in_flight(&w, &mut wallet).await;
    w.rail.settle(&paid, true);
    let outcomes = wallet.resume_payments().await.unwrap();
    let recorded = outcomes
        .iter()
        .find(
            |outcome| matches!(outcome, PayOutcome::Paid { attempt_id, .. } if *attempt_id == paid),
        )
        .expect("the payment is reported paid");
    wallet.acknowledge_payment_outcome(recorded).await.unwrap();
    let unread = wallet.payment_outcomes().await.unwrap();
    assert!(!unread.contains(recorded), "{unread:?}");
    assert_eq!(
        wallet.payment_outcome(&paid).await.unwrap().as_ref(),
        Some(recorded)
    );
    // The other one is never read as paid, and an attempt never made has no outcome.
    let other = wallet.payment_outcome(&pending).await.unwrap();
    assert!(!matches!(other, Some(PayOutcome::Paid { .. })), "{other:?}");
    let unknown = AttemptId::from_bytes([9; 16]);
    assert_eq!(wallet.payment_outcome(&unknown).await.unwrap(), None);
}

#[tokio::test]
async fn test_resume_keeps_the_methods_proof_over_a_replayed_resolution() {
    // The user's resolution of the second payment as failed timed out and is kept, and the
    // resume's first try can't send it either. The method's history then shows both
    // payments made, and the next write sends the kept resolution ahead of it, whose journal
    // write replaces the second entry. The proof the method gave outlasts it: the payment
    // is reported paid with its proof queued, never paid without one.
    let w = World::new();
    let (mut wallet, [first, second], transport) = second_resolved_failed_and_kept(&w).await;
    for attempt in [first, second] {
        w.rail.settle(&attempt, true);
    }
    *transport.next.lock().unwrap() = Some(TransportError::Timeout);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert_eq!(outcomes.len(), 2, "{outcomes:?}");
    for (outcome, attempt) in outcomes.iter().zip([first, second]) {
        assert!(
            matches!(
                outcome,
                PayOutcome::Paid { attempt_id, proof_msg_id: Some(_), .. } if *attempt_id == attempt
            ),
            "{outcome:?}"
        );
        assert_eq!(w.rail.executions(&attempt), 1);
        assert_eq!(stage(&wallet, &attempt).await, Stage::Finished);
    }
    let paid = wallet.payments().await.unwrap();
    assert!(paid.iter().all(|p| p.paid_by_method), "{paid:?}");
}

#[tokio::test]
async fn test_resume_delivers_the_proof_kept_over_a_replayed_resolution_to_the_payee() {
    // As above, with the payee reading: the proof the method gave, which the replayed
    // resolution's journal write doesn't take back, reaches the payee for both payments.
    let w = World::new();
    let mut shop = w.shop().await;
    let (mut wallet, [first, second], transport) =
        second_resolved_failed_and_kept_from(&w, &mut shop).await;
    for attempt in [first, second] {
        w.rail.settle(&attempt, true);
    }
    *transport.next.lock().unwrap() = Some(TransportError::Timeout);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        outcomes.iter().all(|outcome| matches!(
            outcome,
            PayOutcome::Paid {
                proof_msg_id: Some(_),
                ..
            }
        )),
        "{outcomes:?}"
    );
    wallet.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    let activity = shop.payee_activity().await.unwrap();
    assert_eq!(activity.len(), 2, "{activity:?}");
    for record in &activity {
        assert!(
            matches!(
                record.status,
                PayeeStatus::ProofReceived | PayeeStatus::Receipted
            ),
            "{activity:?}"
        );
    }
}

#[tokio::test]
async fn test_resume_rechecks_every_failed_payment_past_a_lookup_it_cant_read() {
    // Both payments were reported failed by the method, then made after all. The method's
    // history can't be read for the first now: a wait, so the recheck leaves it and still
    // finds the second made. The next recheck finds the first.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let [first, second] = two_in_flight(&w, &mut wallet).await;
    for attempt in [first, second] {
        w.rail.settle(&attempt, false);
    }
    let outcomes = wallet.resume_payments().await.unwrap();
    assert_eq!(outcomes.len(), 2, "{outcomes:?}");
    assert!(
        outcomes
            .iter()
            .all(|outcome| matches!(outcome, PayOutcome::Failed { .. })),
        "{outcomes:?}"
    );
    for outcome in &outcomes {
        wallet.acknowledge_payment_outcome(outcome).await.unwrap();
    }
    for attempt in [first, second] {
        w.rail.complete_after_failure(&attempt);
    }
    w.rail.set_lookup_unavailable(&first, true);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Paid { attempt_id, .. }] if *attempt_id == second
        ),
        "{outcomes:?}"
    );
    for outcome in &outcomes {
        wallet.acknowledge_payment_outcome(outcome).await.unwrap();
    }
    w.rail.set_lookup_unavailable(&first, false);
    let before = asked_as(&w, &first, wallet.app_id());
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Paid { attempt_id, .. }] if *attempt_id == first
        ),
        "{outcomes:?}"
    );
    // The recheck asks about the failed payment with the ID of the app that made it.
    assert!(asked_as(&w, &first, wallet.app_id()) > before);
    for attempt in [first, second] {
        assert_eq!(w.rail.pay_calls(&attempt), 1);
    }
}

#[tokio::test]
async fn test_resume_keeps_the_methods_failure_over_a_replayed_resolution() {
    // As above, but the method's history shows the second payment failed. The kept
    // resolution's journal write replaces the entry without the method's word; that word
    // goes back, so the failure is reported as the method's and its history is asked again
    // later, where it shows the payment made after all.
    let w = World::new();
    let (mut wallet, [first, second], transport) = second_resolved_failed_and_kept(&w).await;
    w.rail.settle(&first, true);
    w.rail.settle(&second, false);
    *transport.next.lock().unwrap() = Some(TransportError::Timeout);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [
                PayOutcome::Paid { attempt_id: paid, proof_msg_id: Some(_), .. },
                PayOutcome::Failed { attempt_id: failed, reason, .. },
            ] if *paid == first && *failed == second && reason == "the payment method reported a failure"
        ),
        "{outcomes:?}"
    );
    assert_eq!(stage(&wallet, &second).await, Stage::Finished);
    for outcome in &outcomes {
        wallet.acknowledge_payment_outcome(outcome).await.unwrap();
    }
    w.rail.complete_after_failure(&second);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Paid { attempt_id: paid, .. }] if *paid == second
        ),
        "{outcomes:?}"
    );
    assert_eq!(w.rail.pay_calls(&second), 1);
}

#[tokio::test]
async fn test_resume_reports_a_payment_whose_outcome_another_entrys_write_sent() {
    // Both payments are made, and neither outcome write is answered: both batches are kept.
    // At the next resume their first try fails too, and the first payment's write sends
    // both kept batches ahead of it, so the second entry is finished before its own turn.
    // It is still reported, once, as the journal holds it.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let [first, second] = two_in_flight(&w, &mut wallet).await;
    for attempt in [first, second] {
        w.rail.settle(&attempt, true);
    }
    let unanswered = |n: usize| {
        for _ in 0..n {
            w.alice.dispatch().fail_next(Fault::Unanswered {
                path: "/ops".into(),
                after: 0,
            });
        }
    };
    // The first's write, its retry ahead of the second's, and the last flush.
    unanswered(3);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::PaidOutcomeUnwritten { attempt_id: a, .. }, PayOutcome::PaidOutcomeUnwritten { attempt_id: b, .. }]
                if *a == first && *b == second
        ),
        "{outcomes:?}"
    );
    unanswered(1);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [
                PayOutcome::Paid { attempt_id: a, proof_msg_id: Some(_), .. },
                PayOutcome::Paid { attempt_id: b, proof_msg_id: Some(_), .. },
            ] if *a == first && *b == second
        ),
        "{outcomes:?}"
    );
    for attempt in [first, second] {
        assert_eq!(stage(&wallet, &attempt).await, Stage::Finished);
        assert_eq!(w.rail.executions(&attempt), 1);
    }
    for outcome in &outcomes {
        wallet.acknowledge_payment_outcome(outcome).await.unwrap();
    }
    assert!(wallet.resume_payments().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_resume_reports_a_restored_failure_written_after_the_methods_history_expired() {
    // The method reported the payment failed, and that failure couldn't be written before
    // the backup was taken. The wallet restored from it writes the failure once the method
    // no longer keeps its history: the recheck then drops the method's word from the entry
    // in the same call, and the failure just written is still reported.
    const DAY_MS: u64 = 24 * crate::common::HOUR_MS;
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_retention_ms(DAY_MS)
        .with_history_survives_restore(true),
    );
    let mut wallet = w.wallet("wallet").await;
    let [first, second] = two_in_flight(&w, &mut wallet).await;
    w.rail.settle(&first, false);
    // The failure's write and its retry on the last flush.
    for _ in 0..2 {
        w.alice.dispatch().fail_next(Fault::Unanswered {
            path: "/ops".into(),
            after: 0,
        });
    }
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Pending { attempt_id: a, .. }, PayOutcome::Pending { attempt_id: b, .. }]
                if *a == first && *b == second
        ),
        "{outcomes:?}"
    );
    assert_eq!(stage(&wallet, &first).await, Stage::RailFailed);
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    w.clock.advance_ms(DAY_MS + 1);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        outcomes.iter().any(|outcome| matches!(
            outcome,
            PayOutcome::Failed { attempt_id, reason, .. }
                if *attempt_id == first && reason == "the payment method reported a failure"
        )),
        "{outcomes:?}"
    );
    assert_eq!(stage(&restored, &first).await, Stage::Finished);
    // The second, back from the backup at the method's call with no history to tell, is
    // never reported failed: nothing says it wasn't paid.
    assert!(
        !outcomes.iter().any(
            |outcome| matches!(outcome, PayOutcome::Failed { attempt_id, .. } if *attempt_id == second)
        ),
        "{outcomes:?}"
    );
    assert_eq!(w.rail.executions(&first), 1);
    assert_eq!(w.rail.executions(&second), 1);
}

/// How the user's resolution of one of two payments in flight reached the dispatch.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Sent {
    /// Its batch never left: kept, nothing applied.
    Unsent,
    /// Applied at the Dispatch, the answer lost: kept, to be sent again.
    AnswerLost,
    /// Applied and answered: the entry is over before the resume.
    Applied,
}

/// What the method's history shows for a payment when the resume runs.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Shows {
    Paid,
    Failed,
    Pending,
}

/// Two payments in flight, one of them (`target`) resolved by the user as `resolution` with
/// its batch `sent` so, the method showing `shows` for the two, and the Dispatch failing as
/// `timeouts` and `claim_unavailable` say: resumed twice. `resume_payments` checks in test
/// builds that each result agrees with the journal it left, every entry that ended in the
/// call reported exactly once; this adds that no payment is made twice.
async fn resumed_under(
    target: usize,
    resolution: Option<(paykit_sdk::Resolution, Sent)>,
    shows: [Shows; 2],
    timeouts: usize,
    claim_unavailable: bool,
) {
    use pubky_dispatch_client::app::UserConfirmed;
    let case = format!(
        "target {target}, {resolution:?}, {shows:?}, {timeouts} timeouts, claims \
         unavailable {claim_unavailable}"
    );
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let attempts = two_in_flight(&w, &mut wallet).await;
    // The user's `failed`, kept behind a timeout, which no call has reported yet.
    let mut user_failed_kept = false;
    let mut told = Vec::new();
    let ops_time_out = |n: usize| {
        for _ in 0..n {
            w.alice.dispatch().fail_next(Fault::Unanswered {
                path: "/ops".into(),
                after: 0,
            });
        }
    };
    if let Some((resolution, sent)) = resolution {
        let obligation = wallet
            .payments()
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.attempt_id == attempts[target])
            .unwrap()
            .obligation;
        match sent {
            Sent::Unsent => ops_time_out(1),
            Sent::AnswerLost => w.alice.dispatch().fail_next(Fault::LoseAnswer {
                path: "/ops".into(),
            }),
            Sent::Applied => {}
        }
        // Refused, kept or applied: each is a state a resume may meet.
        user_failed_kept =
            matches!(resolution, paykit_sdk::Resolution::Failed) && sent != Sent::Applied;
        let _ = wallet
            .resolve_attempt(
                &obligation,
                attempts[target],
                resolution,
                UserConfirmed::new(),
            )
            .await;
    }
    for (attempt, shows) in attempts.iter().zip(shows) {
        match shows {
            Shows::Paid => w.rail.settle(attempt, true),
            Shows::Failed => w.rail.settle(attempt, false),
            Shows::Pending => {}
        }
    }
    ops_time_out(timeouts);
    if claim_unavailable {
        w.alice.dispatch().fail_next(Fault::Error {
            path: "claims".into(),
            code: pubky_dispatch_core::http::ErrorCode::Unavailable,
            current: serde_json::Value::Null,
        });
    }
    for _ in 0..2 {
        // An error carries no outcome and is no disagreement. A result is checked against
        // the journal inside the call; here, that it names only these two payments.
        if let Ok(outcomes) = wallet.resume_payments().await {
            assert!(
                outcomes
                    .iter()
                    .all(|outcome| attempts.contains(&outcome.attempt_id())),
                "{case}: {outcomes:?}"
            );
            // The host acknowledges what it was told, so each outcome is told once.
            for outcome in &outcomes {
                wallet.acknowledge_payment_outcome(outcome).await.unwrap();
            }
            told.extend(outcomes);
        }
    }
    // No payment is made twice, under its attempt or any other.
    let executions = w.rail.all_executions();
    assert!(
        executions.keys().all(|attempt| attempts.contains(attempt)),
        "{case}: {executions:?}"
    );
    assert!(
        executions.values().all(|n| *n <= 1),
        "{case}: {executions:?}"
    );
    // With the Dispatch answering again, the journal settles: nothing is left told as open
    // that the journal holds as over, which the check inside judges once more.
    let settled = wallet.resume_payments().await;
    assert!(settled.is_ok(), "{case}: {settled:?}");
    told.extend(settled.unwrap_or_default());
    // The user's `failed`, applied by its kept batch, is reported as the user's, at most
    // once, where the method neither paid nor failed it: by the call that ended it, unless
    // that call returned an error.
    if user_failed_kept && shows[target] == Shows::Pending {
        let over: Vec<_> = told
            .iter()
            .filter(|outcome| outcome.attempt_id() == attempts[target])
            .filter(|outcome| {
                matches!(
                    outcome,
                    PayOutcome::Failed { .. }
                        | PayOutcome::Resolved { .. }
                        | PayOutcome::Paid { .. }
                )
            })
            .collect();
        assert!(
            over.len() <= 1
                && over.iter().all(|outcome| matches!(
                    outcome,
                    PayOutcome::Failed { reason, .. } if reason == "the user resolved it as failed"
                )),
            "{case}: {told:?}"
        );
    }
}

/// Every combination for a resolution of the payment at `target`.
async fn every_combination(target: usize) {
    use paykit_sdk::Resolution;
    let mut resolutions = vec![None];
    for resolution in [Resolution::Failed, Resolution::Unknown, Resolution::Done] {
        for sent in [Sent::Unsent, Sent::AnswerLost, Sent::Applied] {
            resolutions.push(Some((resolution, sent)));
        }
    }
    for resolution in resolutions {
        for resolved in [Shows::Paid, Shows::Failed, Shows::Pending] {
            // The other payment either writes, which sends a kept batch ahead of it, or
            // doesn't.
            for other in [Shows::Paid, Shows::Pending] {
                let mut shows = [other; 2];
                shows[target] = resolved;
                for (timeouts, claim_unavailable) in [(0, false), (1, false), (1, true), (2, false)]
                {
                    Box::pin(resumed_under(
                        target,
                        resolution,
                        shows,
                        timeouts,
                        claim_unavailable,
                    ))
                    .await;
                }
            }
        }
    }
}

#[tokio::test]
async fn test_resume_result_agrees_with_the_journal_whatever_happens_to_the_first_payment() {
    every_combination(0).await;
}

#[tokio::test]
async fn test_resume_result_agrees_with_the_journal_whatever_happens_to_the_second_payment() {
    every_combination(1).await;
}

/// Alice's wallet on `storage`, with a request of bob's it paid twice: the first attempt the
/// method reported failed, then a retry left in flight. Returns the wallet, the request, the
/// first attempt and the retry.
async fn failed_then_retried(
    w: &World,
    storage: Arc<dyn pubky_dispatch_client::store::StateStore>,
) -> (Paykit, paykit_sdk::RequestRef, AttemptId, AttemptId) {
    let wallet = w.wallet_on("wallet", storage).await;
    failed_then_retried_by(w, wallet).await
}

/// [`failed_then_retried`], by `wallet`.
async fn failed_then_retried_by(
    w: &World,
    mut wallet: Paykit,
) -> (Paykit, paykit_sdk::RequestRef, AttemptId, AttemptId) {
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Fail);
    let PayOutcome::Failed {
        attempt_id: first, ..
    } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("the method reports the first attempt failed");
    };
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending {
        attempt_id: retry, ..
    } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("the retry is in flight");
    };
    (wallet, request, first, retry)
}

#[tokio::test]
async fn test_resume_restore_admits_a_failed_attempt_found_paid_beside_its_retry() {
    // The backup holds the first attempt failed by the method and its retry in flight. The
    // installation then finds the first made after all. Restored in place, the first stands
    // paid, no second payment in progress, so the restore is admitted; and the retry, which
    // an idempotent method would repeat, is never handed off again: the obligation is paid
    // (Paykit spec 7.2, 8.3).
    let w = World::new();
    let storage = store();
    let (mut wallet, _, first, retry) = failed_then_retried(&w, Arc::clone(&storage)).await;
    let backup = wallet.backup().await.unwrap();
    w.rail.complete_after_failure(&first);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        outcomes
            .iter()
            .any(|o| matches!(o, PayOutcome::Paid { attempt_id, .. } if *attempt_id == first)),
        "{outcomes:?}"
    );
    drop(wallet);
    w.rail.forget_history(&retry);
    w.rail.set_idempotent(true);
    let mut restored = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .expect("a paid attempt beside its retry is no second payment in progress");
    crate::common::finish_listing(&mut restored).await;
    let payments = restored.payments().await.unwrap();
    let paid = payments.iter().find(|p| p.attempt_id == first).unwrap();
    assert!(paid.paid_by_method, "{payments:?}");
    restored.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&retry), 1);
    assert_eq!(w.rail.executions(&first), 1);
}

#[tokio::test]
async fn test_resume_no_payment_of_an_obligation_found_paid_goes_again() {
    // Once an attempt of an obligation holds a proof, no other attempt of that obligation is
    // handed to the method (Paykit spec 7.2, "no second execution"; 8.3). Here the first
    // attempt was reported failed and then found made after all: paying the same request
    // again hands nothing off, and the method executes nothing more for it.
    let w = World::new();
    let (mut wallet, request, first, retry) = failed_then_retried(&w, store()).await;
    w.rail.settle(&retry, false);
    w.rail.complete_after_failure(&first);
    wallet.resume_payments().await.unwrap();
    let again = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome;
    assert_eq!(
        again.as_ref().err().and_then(|e| e.refusal()),
        Some(&paykit_sdk::Refusal::AlreadyPaid),
        "{again:?}"
    );
    // The first and the failed retry executed once each, and nothing else ever.
    let executions = w.rail.all_executions();
    assert!(
        executions
            .iter()
            .all(|(attempt, n)| (*attempt == first || *attempt == retry) && *n == 1),
        "{executions:?}"
    );
}

#[tokio::test]
async fn test_resume_late_success_after_the_users_done_finds_no_failed_claim() {
    // The user's `done`, kept and applied after the method's failure, resolved the claim
    // done. The method's history then shows the payment made: the entry is found paid, but
    // nothing marks its claim failed, so no receipt later tells of a payment after a failure
    // that never was.
    let w = World::new();
    let (mut wallet, [first, second], transport) =
        second_resolved_and_kept(&w, paykit_sdk::Resolution::Done).await;
    w.rail.settle(&first, true);
    w.rail.settle(&second, false);
    *transport.next.lock().unwrap() = Some(TransportError::Timeout);
    wallet.resume_payments().await.unwrap();
    w.rail.complete_after_failure(&second);
    wallet.resume_payments().await.unwrap();
    let key = format!("j/{}", second.to_text());
    let entry: serde_json::Value = serde_json::from_slice(
        &wallet
            .app()
            .protocol_get("paykit", key.as_bytes())
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert!(!entry["d"]["rail_proof"].is_null(), "{entry}");
    assert_eq!(
        entry["d"]["failed_on_claim"],
        serde_json::json!(false),
        "{entry}"
    );
}

#[tokio::test]
async fn test_resume_keeps_the_message_a_proof_was_sent_under() {
    // Once the outcome sends the proof, the record keeps its message: an older copy of the
    // entry, from while the payment was in flight, put back is then read finished, and
    // nothing about the payment is done again.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("the payment is in flight");
    };
    let entry_key = format!("j/{}", attempt_id.to_text());
    let older = wallet
        .app()
        .protocol_get("paykit", entry_key.as_bytes())
        .await
        .unwrap()
        .unwrap();
    w.rail.settle(&attempt_id, true);
    let outcomes = wallet.resume_payments().await.unwrap();
    for outcome in &outcomes {
        wallet.acknowledge_payment_outcome(outcome).await.unwrap();
    }
    let sent = outcomes
        .iter()
        .find_map(|o| match o {
            PayOutcome::Paid {
                attempt_id: paid,
                proof_msg_id: Some(sent),
                ..
            } if *paid == attempt_id => Some(sent.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("paid, its proof sent: {outcomes:?}"));
    for outcome in &outcomes {
        wallet.acknowledge_payment_outcome(outcome).await.unwrap();
    }
    let key = format!("jf/{}", attempt_id.to_text());
    let facts: serde_json::Value = serde_json::from_slice(
        &wallet
            .app()
            .protocol_get("paykit", key.as_bytes())
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        facts["d"]["proof_msg_id"],
        serde_json::json!(sent),
        "{facts}"
    );
    assert_eq!(
        facts["d"]["attempt_id"],
        serde_json::json!(attempt_id.to_text())
    );
    // The copy from while it was in flight, written back with its row as a kept batch would.
    let entry: serde_json::Value = serde_json::from_slice(&older).unwrap();
    let obligation = entry["d"]["obligation"].as_str().unwrap();
    let row_key = format!("jo/{obligation}/{}", attempt_id.to_text());
    let open = crate::local_state::versioned(&wallet, serde_json::json!("open")).await;
    crate::local_state::put(&mut wallet, &row_key, &open).await;
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: entry_key.into_bytes(),
                value: older,
            }],
        )
        .await
        .unwrap();
    let read = wallet.payments().await.unwrap();
    let paid = read.iter().find(|p| p.attempt_id == attempt_id).unwrap();
    assert_eq!(paid.stage, Stage::Finished, "{read:?}");
    assert!(paid.paid_by_method, "{read:?}");
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(outcomes.is_empty(), "{outcomes:?}");
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_resume_never_repeats_a_retry_once_another_attempt_holds_a_proof() {
    // The first attempt was reported failed and its retry handed off. A resume finds the
    // first made after all, while the retry's history still shows it running. Later the
    // method keeps no history of the retry any more, but would still take a repeat under
    // its key: once an attempt of the obligation holds a proof, no other attempt of it is
    // handed to the method again (Paykit spec 7.2, "no second execution"; 8.3).
    const DAY_MS: u64 = 24 * crate::common::HOUR_MS;
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_retention_ms(10 * 60_000)
        .with_idempotent(true)
        .with_idempotency_retention_ms(10 * DAY_MS),
    );
    // A slow method's host keeps attempts open long enough for a repeat to complete.
    let wallet = w
        .wallet_with(
            "wallet",
            store(),
            PaykitConfig::default().with_orphan_after_s(10 * DAY_MS / 1000),
        )
        .await;
    let (mut wallet, _, first, retry) = failed_then_retried_by(&w, wallet).await;
    w.rail.complete_after_failure(&first);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        outcomes
            .iter()
            .any(|o| matches!(o, PayOutcome::Paid { attempt_id, .. } if *attempt_id == first)),
        "{outcomes:?}"
    );
    w.rail.forget_history(&retry);
    w.clock.advance_ms(20 * 60_000);
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&retry), 1);
    assert_eq!(w.rail.executions(&first), 1);
}

#[tokio::test]
async fn test_resume_restore_admits_a_paid_attempt_owing_its_outcome_beside_its_retry() {
    // The first attempt was reported failed, its retry handed off, then the first found
    // made after all while its outcome's write goes unanswered: the backup holds it paid and
    // owing that write beside the retry. A paid attempt is no second payment in progress, so
    // a restore of that backup is admitted, and the retry is never handed off again
    // (Paykit spec 7.2).
    let w = World::new();
    let (mut wallet, _, first, retry) = failed_then_retried(&w, store()).await;
    w.rail.complete_after_failure(&first);
    for _ in 0..2 {
        w.alice.dispatch().fail_next(Fault::Unanswered {
            path: "/ops".into(),
            after: 0,
        });
    }
    let _ = wallet.resume_payments().await;
    let before = wallet.payments().await.unwrap();
    let paid = before.iter().find(|p| p.attempt_id == first).unwrap();
    assert_eq!(paid.stage, Stage::RailPaid, "{before:?}");
    let open = before.iter().find(|p| p.attempt_id == retry).unwrap();
    assert!(!open.paid_by_method, "{before:?}");
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .expect("a paid attempt owing its outcome is no second payment in progress");
    crate::common::finish_listing(&mut restored).await;
    restored.resume_payments().await.unwrap();
    let after = restored.payments().await.unwrap();
    let paid = after.iter().find(|p| p.attempt_id == first).unwrap();
    assert!(paid.paid_by_method, "{after:?}");
    assert_eq!(w.rail.pay_calls(&retry), 1);
    assert_eq!(w.rail.executions(&first), 1);
}

/// The declaration of a method that keeps ten minutes of history and takes a repeat under
/// an attempt's key for ten days, and alice's wallet on `storage` keeping its attempts open
/// that long: a retry whose history is gone is one the method would execute again.
async fn slow_repeating_wallet(
    w: &World,
    storage: Arc<dyn pubky_dispatch_client::store::StateStore>,
) -> Paykit {
    const DAY_MS: u64 = 24 * crate::common::HOUR_MS;
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_retention_ms(10 * 60_000)
        .with_history_survives_restore(true)
        .with_idempotent(true)
        .with_idempotency_retention_ms(10 * DAY_MS),
    );
    w.wallet_with(
        "wallet",
        storage,
        PaykitConfig::default().with_orphan_after_s(10 * DAY_MS / 1000),
    )
    .await
}

/// How many times a resume hands the retry to the method, once its history is gone, where
/// the first attempt, failed, is known paid only by a sighting from the method's history that
/// names its obligation paid (`named`), as an Allowance reservation's inventory read keeps
/// it, or not at all.
async fn retry_calls_beside_a_first_named_paid(named: bool) -> u64 {
    use pubky_dispatch_client::app::LocalWrite;
    use pubky_dispatch_core::enc::b64;
    use serde_json::{json, Value};

    let w = World::new();
    let wallet = slow_repeating_wallet(&w, store()).await;
    let (mut wallet, _, first, retry) = failed_then_retried_by(&w, wallet).await;
    if named {
        let obligation = wallet
            .payments()
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.attempt_id == first)
            .unwrap()
            .obligation;
        let facts_key = format!("jf/{}", first.to_text());
        let held = wallet
            .app()
            .protocol_get("paykit", facts_key.as_bytes())
            .await
            .unwrap()
            .unwrap();
        let mut facts: Value = serde_json::from_slice(&held).unwrap();
        facts["d"]["paid_seen"] = json!({
            "source": {"kind": "paid_history"},
            "obligation": b64(&obligation),
            "first_seen_ms": w.clock.now_ms(),
        });
        let mut record = facts.clone();
        record["d"] = json!({"attempts": [first.to_text()], "deadline": null});
        let put = |key: String, value: &Value| LocalWrite::Put {
            key: key.into_bytes(),
            value: serde_json::to_vec(value).unwrap(),
        };
        wallet
            .app_mut()
            .protocol_commit(
                "paykit",
                &[
                    put(facts_key, &facts),
                    put(format!("ps/{}", b64(&obligation)), &record),
                ],
            )
            .await
            .unwrap();
    }
    w.rail.forget_history(&retry);
    w.clock.advance_ms(20 * 60_000);
    wallet.receive(None).await.unwrap();
    // The resume itself goes on: only the repeated handoff is withheld.
    let resumed = wallet.resume_payments().await;
    assert!(resumed.is_ok(), "{resumed:?}");
    w.rail.pay_calls(&retry)
}

#[tokio::test]
async fn test_resume_never_repeats_a_retry_once_its_obligation_is_named_paid() {
    // The first attempt failed; this installation later found it paid in the method's
    // history, with no proof of its own. The retry, whose history is gone, is never handed
    // to the method again (Paykit spec 7.1, No new attempt once paid; 7.2, "no second
    // execution").
    assert_eq!(
        Box::pin(retry_calls_beside_a_first_named_paid(true)).await,
        1
    );
}

#[tokio::test]
async fn test_resume_repeats_a_retry_beside_a_failure_nothing_shows_paid() {
    // The same retry beside a failure nothing shows paid: the method takes it again.
    assert_eq!(
        Box::pin(retry_calls_beside_a_first_named_paid(false)).await,
        2
    );
}

#[tokio::test]
async fn test_resume_never_repeats_a_retry_beside_a_proof_whose_outcome_is_unwritten() {
    // The first attempt is found made after all, but its outcome's write goes unanswered,
    // again and again: the record does not show the obligation paid, only the first
    // attempt's proof does. The retry, whose history is gone, is still never handed to the
    // method again (Paykit spec 7.2, "no second execution").
    let w = World::new();
    let wallet = slow_repeating_wallet(&w, store()).await;
    let (mut wallet, _, first, retry) = failed_then_retried_by(&w, wallet).await;
    w.rail.complete_after_failure(&first);
    let unanswered = || {
        for _ in 0..4 {
            w.alice.dispatch().fail_next(Fault::Unanswered {
                path: "/ops".into(),
                after: 0,
            });
        }
    };
    unanswered();
    let _ = wallet.resume_payments().await;
    let read = wallet.payments().await.unwrap();
    let paid = read.iter().find(|p| p.attempt_id == first).unwrap();
    assert_eq!(paid.stage, Stage::RailPaid, "{read:?}");
    w.rail.forget_history(&retry);
    w.clock.advance_ms(20 * 60_000);
    unanswered();
    let _ = wallet.resume_payments().await;
    assert_eq!(w.rail.pay_calls(&retry), 1);
    assert_eq!(w.rail.executions(&first), 1);
}

#[tokio::test]
async fn test_resume_never_repeats_a_retry_once_the_record_shows_the_obligation_paid() {
    // The wallet's backup is restored into a second installation, which finds the first
    // attempt made after all and writes its outcome. The first installation, still running,
    // holds no proof of it, and the method keeps no history of either attempt any more: only
    // the record shows the obligation paid, and the retry is never handed to the method
    // again (Paykit spec 7.2, 8.3).
    let w = World::new();
    let wallet = slow_repeating_wallet(&w, store()).await;
    let (mut wallet, _, first, retry) = failed_then_retried_by(&w, wallet).await;
    let backup = wallet.backup().await.unwrap();
    let mut second = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut second).await;
    w.rail.complete_after_failure(&first);
    second.resume_payments().await.unwrap();
    let read = second.payments().await.unwrap();
    let paid = read.iter().find(|p| p.attempt_id == first).unwrap();
    assert_eq!(paid.stage, Stage::Finished, "{read:?}");
    w.rail.forget_history(&first);
    w.rail.forget_history(&retry);
    w.clock.advance_ms(20 * 60_000);
    let _ = wallet.receive(None).await;
    let _ = wallet.resume_payments().await;
    let read = wallet.payments().await.unwrap();
    let first_read = read.iter().find(|p| p.attempt_id == first).unwrap();
    assert!(!first_read.paid_by_method, "{read:?}");
    assert_eq!(w.rail.pay_calls(&retry), 1);
    assert_eq!(w.rail.executions(&first), 1);
}

#[tokio::test]
async fn test_outcome_reported_by_resume_is_not_reported_again_by_reconcile() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let pending = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let attempt = pending.attempt_id();
    wallet.acknowledge_payment_outcome(&pending).await.unwrap();
    assert!(wallet.payment_outcomes().await.unwrap().is_empty());

    // The payment settles and `resume_payments` reports Paid.
    w.rail.settle(&attempt, true);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [PayOutcome::Paid { attempt_id, proof_msg_id: Some(_), .. }] if *attempt_id == attempt
        ),
        "{resumed:?}"
    );
    // Until acknowledged, reconcile still surfaces the unacknowledged outcome.
    let before_ack = wallet.reconcile().await.unwrap();
    assert_eq!(before_ack.resolved, resumed);
    // Once acknowledged, neither reconcile nor resume_payments nor payment_outcomes reports it again.
    wallet
        .acknowledge_payment_outcome(&resumed[0])
        .await
        .unwrap();
    assert!(wallet.payment_outcomes().await.unwrap().is_empty());
    assert!(wallet.resume_payments().await.unwrap().is_empty());
    assert!(wallet.reconcile().await.unwrap().resolved.is_empty());
}

#[tokio::test]
async fn test_outcome_survives_restart_before_host_acknowledges() {
    let w = World::new();
    let local_store = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&local_store)).await;
    let app_id = wallet.app_id();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let attempt = paid.attempt_id();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    // Restart before acknowledging: the outcome must still be available after reload.
    drop(wallet);
    let mut reopened = Paykit::load(
        w.env(&w.alice, Arc::clone(&local_store)),
        PaykitConfig::default(),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let pending = reopened.payment_outcomes().await.unwrap();
    assert_eq!(pending, vec![paid.clone()]);
    assert_eq!(
        reopened.resume_payments().await.unwrap(),
        vec![paid.clone()]
    );
    reopened.acknowledge_payment_outcome(&paid).await.unwrap();
    assert!(reopened.payment_outcomes().await.unwrap().is_empty());
    assert!(reopened.resume_payments().await.unwrap().is_empty());
    assert!(reopened.reconcile().await.unwrap().resolved.is_empty());

    // Restart again after acknowledging: still not reported again.
    drop(reopened);
    let mut again = Paykit::load(
        w.env(&w.alice, local_store),
        PaykitConfig::default(),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert!(again.payment_outcomes().await.unwrap().is_empty());
    assert!(again.resume_payments().await.unwrap().is_empty());
    assert!(again.reconcile().await.unwrap().resolved.is_empty());
    assert_eq!(stage(&again, &attempt).await, Stage::Finished);
}

#[tokio::test]
async fn test_stale_failed_ack_does_not_suppress_later_paid_outcome() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("3", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Fail);
    let failed = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let attempt = failed.attempt_id();
    assert!(matches!(failed, PayOutcome::Failed { .. }), "{failed:?}");
    // The payment completes after failure before the host acknowledges the older Failed outcome.
    w.rail.complete_after_failure(&attempt);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [PayOutcome::Paid { attempt_id, proof_msg_id: Some(_), .. }] if *attempt_id == attempt
        ),
        "{resumed:?}"
    );
    // Acknowledging the stale Failed outcome must not hide the newer Paid outcome.
    wallet.acknowledge_payment_outcome(&failed).await.unwrap();
    assert_eq!(wallet.payment_outcomes().await.unwrap(), resumed);
    // Acknowledging the exact Paid outcome retires it.
    wallet
        .acknowledge_payment_outcome(&resumed[0])
        .await
        .unwrap();
    assert!(wallet.payment_outcomes().await.unwrap().is_empty());
    assert!(wallet.resume_payments().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_resolved_outcome_survives_wallet_wide_stop_on_later_entry_in_resume() {
    // Another own app resolves the first attempt on its claim after its orphan window:
    // a request payment takes `finish_owed_acceptance`; an unrequested payment takes
    // `finish_resolved` directly.
    for unrequested in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut other = w.wallet("other").await;
        let [first, second] = if unrequested {
            let mut shop = w.shop().await;
            shop.publish_list_to(w.alice_id(), crate::publishing::offered("lno1test"))
                .await
                .unwrap();
            wallet.receive(None).await.unwrap();
            for amount in ["0.001", "0.002"] {
                w.rail.next(Behaviour::Hang);
                let paid = wallet
                    .pay_without_request(paykit_sdk::UnrequestedPayment::new(
                        w.bob_id(),
                        crate::common::btc(amount),
                    ))
                    .await
                    .outcome
                    .unwrap();
                assert!(matches!(paid, PayOutcome::Pending { .. }), "{paid:?}");
            }
            let order: Vec<AttemptId> = wallet
                .payments()
                .await
                .unwrap()
                .into_iter()
                .map(|p| p.attempt_id)
                .collect();
            [order[0], order[1]]
        } else {
            two_in_flight(&w, &mut wallet).await
        };
        // Acknowledge both initial Pending outcomes so only a newly recorded Resolved can appear.
        for pending in wallet.payment_outcomes().await.unwrap() {
            wallet.acknowledge_payment_outcome(&pending).await.unwrap();
        }
        assert!(wallet.payment_outcomes().await.unwrap().is_empty());

        let payments = wallet.payments().await.unwrap();
        let first_obligation = payments
            .iter()
            .find(|p| p.attempt_id == first)
            .unwrap()
            .obligation;
        let second_obligation = payments
            .iter()
            .find(|p| p.attempt_id == second)
            .unwrap()
            .obligation;

        // Advance past the attempt's orphan window so another own app may resolve it.
        w.clock.advance_ms(4_300_000);

        // Another own app reads the shared state and resolves the first attempt on its claim.
        other.receive(None).await.unwrap();
        other
            .resolve_attempt(
                &first_obligation,
                first,
                paykit_sdk::Resolution::Done,
                paykit_sdk::UserConfirmed::new(),
            )
            .await
            .unwrap();
        // Sync wallet's shared records so `finish_owed_acceptance` writes on the current version.
        wallet.receive(None).await.unwrap();

        // With no method history, `resolve_handed_off` reads each attempt's claim:
        // `first` sees the resolution and runs `finish_resolved`; `second` hits the stop.
        w.rail.set_declaration(
            paykit_sdk::RailDeclaration::new(60_000, 30_000)
                .with_idempotent(true)
                .with_history(false),
        );
        w.rail.forget_history(&first);
        w.rail.forget_history(&second);

        // The second entry's claim read hits a wallet-wide stop inside the same resume call.
        let second_claim_path = format!(
            "/claims/{}",
            pubky_dispatch_core::enc::b64(&second_obligation)
        );
        w.alice.dispatch().fail_next(Fault::Error {
            path: second_claim_path,
            code: pubky_dispatch_core::http::ErrorCode::CertExpired,
            current: serde_json::Value::Null,
        });

        let err = wallet.resume_payments().await.unwrap_err();
        assert!(
            err.code() == Some(pubky_dispatch_core::http::ErrorCode::CertExpired),
            "unrequested={unrequested}: {err:?}"
        );
        assert_eq!(
            stage(&wallet, &first).await,
            Stage::Finished,
            "unrequested={unrequested}"
        );

        // Even though `resume_payments` stopped early with `Err`, the first entry's `Resolved`
        // outcome was committed atomically with its `Stage::Finished` write (Paykit spec 7.2).
        let expected = PayOutcome::resolved(first);
        let outcomes = wallet.payment_outcomes().await.unwrap();
        assert_eq!(
            outcomes,
            vec![expected.clone()],
            "unrequested={unrequested}: {outcomes:?}"
        );

        // A later resume still surfaces `Resolved` until acknowledged, and never drops it.
        let resumed = wallet.resume_payments().await.unwrap();
        assert!(
            resumed.contains(&expected),
            "unrequested={unrequested}: {resumed:?}"
        );
        wallet.acknowledge_payment_outcome(&expected).await.unwrap();
        assert!(
            !wallet.payment_outcomes().await.unwrap().contains(&expected),
            "unrequested={unrequested}"
        );
    }
}

#[tokio::test]
async fn test_resume_float_proof_round_trip_returns_paid() {
    // A method proof carrying a floating-point number must round-trip bit-identically through
    // JSON (`serde_json/float_roundtrip`) so `learn_paid` -> `learn_sent` never trips a
    // corrupt store error on `AttemptFacts` comparison (Paykit spec 7.2).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let proof = serde_json::json!({ "x": 100.0_f64 * 1.1 })
        .as_object()
        .unwrap()
        .clone();
    w.rail.set_next_proof(proof);
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .expect("float proof must round-trip cleanly without corrupt-store refusal");
    assert!(
        matches!(
            outcome,
            PayOutcome::Paid {
                proof_msg_id: Some(_),
                ..
            }
        ),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn test_resume_float_proof_multi_round_trip_returns_paid() {
    // `f64::from_bits(0x3dfe551483727b62)` drifts by 1 ULP on every decode without
    // `serde_json/float_roundtrip`. Test both direct `Value` construction and JSON-decoded
    // input (as bindings deliver it) (Paykit spec 7.2).
    for proof in [
        serde_json::json!({ "x": f64::from_bits(0x3dfe551483727b62) })
            .as_object()
            .unwrap()
            .clone(),
        serde_json::from_str::<serde_json::Value>(r#"{"x":4.413937023585404e-10}"#)
            .unwrap()
            .as_object()
            .unwrap()
            .clone(),
    ] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        w.rail.set_next_proof(proof);
        let outcome = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .expect("exact float round-trip must return Paid");
        assert!(
            matches!(
                outcome,
                PayOutcome::Paid {
                    proof_msg_id: Some(_),
                    ..
                }
            ),
            "{outcome:?}"
        );
    }
}

/// Build a reachable kept-batch state where attempt A's raw `j/<A>` was replayed back to
/// `Paying` while `jf/<A>` durably holds A's proof, beside an open retry B at `Paying`.
async fn stale_paid_entry_beside_open_retry(
    w: &World,
    storage: Arc<dyn pubky_dispatch_client::store::StateStore>,
) -> (Paykit, AttemptId, AttemptId) {
    let mut wallet = w.wallet_on("wallet", storage).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    // Attempt A starts in flight (`Paying`); capture that raw `j/<A>` copy before it settles.
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending {
        attempt_id: first, ..
    } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected attempt A in flight");
    };
    let first_key = format!("j/{}", first.to_text());
    let stale_paying_a = wallet
        .app()
        .protocol_get("paykit", first_key.as_bytes())
        .await
        .unwrap()
        .unwrap();
    // Attempt A fails by method and finishes; retry B starts in flight (`Paying`).
    w.rail.settle(&first, false);
    let outcomes = wallet.resume_payments().await.unwrap();
    for outcome in &outcomes {
        wallet.acknowledge_payment_outcome(outcome).await.unwrap();
    }
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending {
        attempt_id: retry, ..
    } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected retry B in flight");
    };
    // Attempt A completes paid after failure so `jf/<A>` durably records its proof.
    w.rail.complete_after_failure(&first);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        outcomes
            .iter()
            .any(|o| matches!(o, PayOutcome::Paid { attempt_id, .. } if *attempt_id == first)),
        "{outcomes:?}"
    );
    // Simulate a replayed kept batch overwriting raw `j/<A>` back to its stale `Paying` copy
    // while `jf/<A>` still holds A's proof beside open retry B.
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: first_key.into_bytes(),
                value: stale_paying_a,
            }],
        )
        .await
        .unwrap();
    (wallet, first, retry)
}

#[tokio::test]
async fn test_resume_restore_fresh_admits_stale_paying_entry_with_facts_proof_beside_open_retry() {
    // Backup validation and fresh restore must count in-progress payments AFTER laying `jf/`
    // over `j/`, so a stale raw `Paying` copy of paid attempt A beside open retry B is
    // admitted and retry B is never repeated (Paykit spec 7.2, 8.3).
    let w = World::new();
    let (mut wallet, first, retry) = stale_paid_entry_beside_open_retry(&w, store()).await;
    let backup = wallet
        .backup()
        .await
        .expect("backup must admit stale raw Paying entry once jf/ holds its proof");
    drop(wallet);
    w.rail.forget_history(&retry);
    w.rail.set_idempotent(true);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .expect("fresh restore must admit stale raw Paying entry once jf/ holds its proof");
    crate::common::finish_listing(&mut restored).await;
    let payments = restored.payments().await.unwrap();
    let paid = payments.iter().find(|p| p.attempt_id == first).unwrap();
    assert!(paid.paid_by_method, "{payments:?}");
    restored.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&retry), 1);
    assert_eq!(w.rail.pay_calls(&first), 1);
}

#[tokio::test]
async fn test_resume_restore_in_place_admits_stale_paying_entry_with_facts_proof_beside_open_retry()
{
    // In-place restore must likewise count in-progress payments AFTER laying merged `jf/`
    // facts over `j/` (Paykit spec 7.2, 8.3).
    let w = World::new();
    let storage = store();
    let (mut wallet, first, retry) =
        stale_paid_entry_beside_open_retry(&w, Arc::clone(&storage)).await;
    let backup = wallet
        .backup()
        .await
        .expect("backup must admit stale raw Paying entry once jf/ holds its proof");
    drop(wallet);
    w.rail.forget_history(&retry);
    w.rail.set_idempotent(true);
    let mut restored = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .expect("in-place restore must admit stale raw Paying entry once jf/ holds its proof");
    crate::common::finish_listing(&mut restored).await;
    let payments = restored.payments().await.unwrap();
    let paid = payments.iter().find(|p| p.attempt_id == first).unwrap();
    assert!(paid.paid_by_method, "{payments:?}");
    restored.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&retry), 1);
    assert_eq!(w.rail.pay_calls(&first), 1);
}

#[tokio::test]
async fn test_resume_returns_refused_recheck_lookup_while_asking() {
    // A non-wait lookup failure (`RailError::Refused`) on a failed attempt whose recheck is
    // still asking is returned by `resume_payments` (Paykit spec 7.2).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Fail);
    let PayOutcome::Failed { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected method failure");
    };
    w.rail.set_lookup_refused(&attempt_id, true);
    let err = wallet
        .resume_payments()
        .await
        .expect_err("non-wait lookup refusal must be returned while recheck still asks");
    assert!(
        matches!(
            err,
            paykit_sdk::PaykitError::Rail(paykit_sdk::RailError::Refused(_))
        ),
        "{err:?}"
    );
}

#[tokio::test]
async fn test_resume_stops_returning_refused_recheck_lookup_once_ask_again_clears() {
    // Once the method's history retention passes and `ask_again` clears, `resume_payments`
    // stops asking for that attempt and no longer returns the non-wait lookup refusal
    // (Paykit spec 7.2).
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(60_000, 30_000)
            .with_idempotent(true)
            .with_history(true)
            .with_history_retention_ms(60_000),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Fail);
    let PayOutcome::Failed { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected method failure");
    };
    w.rail.set_lookup_refused(&attempt_id, true);
    // Still within retention: recheck asks and returns the refusal.
    let err = wallet.resume_payments().await.unwrap_err();
    assert!(
        matches!(
            err,
            paykit_sdk::PaykitError::Rail(paykit_sdk::RailError::Refused(_))
        ),
        "{err:?}"
    );
    // Past history retention: `ask_again` clears and the lookup refusal is no longer returned.
    w.clock.advance_ms(120_000);
    wallet
        .resume_payments()
        .await
        .expect("recheck must stop asking and succeed once history retention closes");
}

#[tokio::test]
async fn test_resume_finished_handoff_without_proof_found_paid_reported_once() {
    // A handed-off payment finishes without a method answer when the user resolves it (or a
    // restored entry's claim is already resolved on the Dispatch). The wallet keeps the entry
    // and asks the method's history on resume; once the payment completes, it reports it paid
    // once and delivers its proof to the payee (Paykit spec 7.2).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    // The user resolves the in-flight attempt as failed on the claim without a method answer.
    wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            paykit_sdk::Resolution::Failed,
            paykit_sdk::UserConfirmed::new(),
        )
        .await
        .unwrap();
    assert_eq!(stage(&wallet, &attempt_id).await, Stage::Finished);
    // While still pending at the method, resume asks once, reports nothing, and does not prune
    // the entry even past the claim's reconciliation window.
    assert!(wallet.resume_payments().await.unwrap().is_empty());
    assert_eq!(stage(&wallet, &attempt_id).await, Stage::Finished);

    // The payment settles after all: the next resume reports it paid once and sends the proof.
    w.rail.settle(&attempt_id, true);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Paid { attempt_id: paid, proof_msg_id: Some(_), .. }] if *paid == attempt_id
        ),
        "{outcomes:?}"
    );
    for outcome in &outcomes {
        wallet.acknowledge_payment_outcome(outcome).await.unwrap();
    }
    assert!(wallet.resume_payments().await.unwrap().is_empty());
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1);
    assert_eq!(sales[0].status, paykit_sdk::PayeeStatus::ProofReceived);
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_resume_finished_handoff_keeps_asking_after_method_failed_and_stops_at_history_window()
{
    // Subcase 1: a restored handoff whose claim was already resolved finishes without a method
    // answer, then the method reports it failed; per Paykit spec 7.2 asking continues after a
    // failed answer while the history window is open, so a later completion still sends proof.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let backup = wallet.backup().await.unwrap();
    // After the backup, the owner resolves the attempt as failed on the claim without a proof.
    wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            paykit_sdk::Resolution::Failed,
            paykit_sdk::UserConfirmed::new(),
        )
        .await
        .unwrap();
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut restored).await;
    // Method reports failed: the restored entry finishes via `finish_resolved`, learns the
    // method's failed word, and keeps asking while the history window is open.
    w.rail.settle(&attempt_id, false);
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Resolved { attempt_id: id, .. }] if *id == attempt_id
        ),
        "{outcomes:?}"
    );
    for outcome in &outcomes {
        restored.acknowledge_payment_outcome(outcome).await.unwrap();
    }
    // If the payment completes later inside the history window, the next resume still learns
    // the proof and sends it to the payee (Paykit spec 7.2).
    w.rail.complete_after_failure(&attempt_id);
    let late = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            late.as_slice(),
            [PayOutcome::Paid { attempt_id: id, .. }] if *id == attempt_id
        ),
        "{late:?}"
    );
    for outcome in &late {
        restored.acknowledge_payment_outcome(outcome).await.unwrap();
    }
    assert!(restored.resume_payments().await.unwrap().is_empty());
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1);
    assert_eq!(sales[0].status, paykit_sdk::PayeeStatus::ProofReceived);

    // Subcase 2: a finished handoff whose history initially answers `None` also keeps asking
    // while the history window is open.
    struct HideLookupRail {
        inner: Arc<paykit_sdk::rail::FakeRail>,
        hide: std::sync::atomic::AtomicBool,
    }
    impl Rail for HideLookupRail {
        fn declaration(&self) -> paykit_sdk::RailDeclaration {
            self.inner.declaration()
        }
        fn select_endpoints(
            &self,
            candidates: &[paykit_sdk::PaymentEndpointCandidate],
            amount: Option<&paykit_lib::PaymentAmount>,
        ) -> Result<paykit_sdk::EndpointSelection, paykit_sdk::RailError> {
            self.inner.select_endpoints(candidates, amount)
        }
        fn endpoint_identifiers(&self) -> Vec<paykit_lib::PaymentEndpointIdentifier> {
            self.inner.endpoint_identifiers()
        }
        fn transfer(
            &self,
            endpoint_id: &paykit_lib::PaymentEndpointIdentifier,
            payload: &paykit_lib::PaymentEndpointPayload,
            amount: &paykit_lib::PaymentAmount,
        ) -> paykit_sdk::Transfer {
            self.inner.transfer(endpoint_id, payload, amount)
        }
        fn fraction_digits(
            &self,
            endpoint_id: &paykit_lib::PaymentEndpointIdentifier,
        ) -> Option<u32> {
            self.inner.fraction_digits(endpoint_id)
        }
        fn pay<'a>(
            &'a self,
            payment: paykit_sdk::RailPayment,
        ) -> pubky_dispatch_client::transport::BoxFuture<
            'a,
            Result<paykit_sdk::RailOutcome, paykit_sdk::RailError>,
        > {
            self.inner.pay(payment)
        }
        fn payment<'a>(
            &'a self,
            idempotency_key: paykit_lib::AttemptId,
        ) -> pubky_dispatch_client::transport::BoxFuture<
            'a,
            Result<Option<paykit_sdk::RailOutcome>, paykit_sdk::RailError>,
        > {
            if self.hide.load(std::sync::atomic::Ordering::SeqCst) {
                Box::pin(async { Ok(None) })
            } else {
                self.inner.payment(idempotency_key)
            }
        }
        fn payment_by<'a>(
            &'a self,
            idempotency_key: paykit_lib::AttemptId,
            maker: [u8; 16],
        ) -> pubky_dispatch_client::transport::BoxFuture<
            'a,
            Result<Option<paykit_sdk::RailOutcome>, paykit_sdk::RailError>,
        > {
            if self.hide.load(std::sync::atomic::Ordering::SeqCst) {
                Box::pin(async { Ok(None) })
            } else {
                self.inner.payment_by(idempotency_key, maker)
            }
        }
        fn handoff_answer(
            &self,
            idempotency_key: paykit_lib::AttemptId,
            maker: [u8; 16],
        ) -> Option<Result<paykit_sdk::RailOutcome, paykit_sdk::RailError>> {
            if self.hide.load(std::sync::atomic::Ordering::SeqCst) {
                None
            } else {
                self.inner.handoff_answer(idempotency_key, maker)
            }
        }
        fn handoff_running(&self, idempotency_key: paykit_lib::AttemptId) -> bool {
            self.inner.handoff_running(idempotency_key)
        }
        fn verify<'a>(
            &'a self,
            check: paykit_sdk::rail::ProofCheck,
        ) -> pubky_dispatch_client::transport::BoxFuture<
            'a,
            Result<Option<u64>, paykit_sdk::RailError>,
        > {
            self.inner.verify(check)
        }
        fn states_payer(&self, endpoint_id: &paykit_lib::PaymentEndpointIdentifier) -> bool {
            self.inner.states_payer(endpoint_id)
        }
        fn paid_by(
            &self,
            check: paykit_sdk::rail::ProofCheck,
            sender: [u8; 32],
        ) -> pubky_dispatch_client::transport::BoxFuture<
            '_,
            Result<bool, paykit_sdk::rail::RailError>,
        > {
            self.inner.paid_by(check, sender)
        }
        fn settlement_id(
            &self,
            endpoint_id: &paykit_lib::PaymentEndpointIdentifier,
            proof: &serde_json::Map<String, serde_json::Value>,
        ) -> Option<Vec<u8>> {
            self.inner.settlement_id(endpoint_id, proof)
        }
    }

    let w_none = World::new();
    let mut wallet_n = w_none.wallet("wallet").await;
    let mut shop_n = w_none.shop().await;
    let req_n = request_from(
        &mut shop_n,
        w_none.alice_id(),
        draft("1", w_none.clock.now_ms()),
    )
    .await;
    wallet_n.receive(None).await.unwrap();
    w_none.rail.next(Behaviour::Hang);
    let PayOutcome::Pending {
        attempt_id: attempt_n,
        ..
    } = wallet_n
        .pay_request(&req_n, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    let obl_n = wallet_n.payments().await.unwrap()[0].obligation;
    let backup_n = wallet_n.backup().await.unwrap();
    wallet_n
        .resolve_attempt(
            &obl_n,
            attempt_n,
            paykit_sdk::Resolution::Failed,
            paykit_sdk::UserConfirmed::new(),
        )
        .await
        .unwrap();
    let wrapped = Arc::new(HideLookupRail {
        inner: Arc::clone(&w_none.rail),
        hide: std::sync::atomic::AtomicBool::new(true),
    });
    let mut restored_n = Paykit::restore(
        w_none.env(&w_none.alice, store()),
        PaykitConfig::default(),
        &backup_n,
        Arc::clone(&wrapped) as Arc<dyn Rail>,
        w_none.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut restored_n).await;
    // First resume sees `None` from the method's history; entry finishes resolved and keeps asking.
    let first_n = restored_n.resume_payments().await.unwrap();
    assert!(
        matches!(
            first_n.as_slice(),
            [PayOutcome::Resolved { attempt_id: id, .. }] if *id == attempt_n
        ),
        "{first_n:?}"
    );
    for outcome in &first_n {
        restored_n
            .acknowledge_payment_outcome(outcome)
            .await
            .unwrap();
    }
    // Second resume also gets `None` and must still not stop asking.
    assert!(restored_n.resume_payments().await.unwrap().is_empty());
    // When the payment later appears paid in history inside the window, resume picks it up.
    wrapped
        .hide
        .store(false, std::sync::atomic::Ordering::SeqCst);
    w_none.rail.settle(&attempt_n, true);
    let found = restored_n.resume_payments().await.unwrap();
    assert!(
        matches!(
            found.as_slice(),
            [PayOutcome::Paid { attempt_id: id, .. }] if *id == attempt_n
        ),
        "{found:?}"
    );

    // Subcase 3: history window closes while the payment is still pending -> asking stops.
    let w2 = World::new();
    w2.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_retention_ms(crate::common::HOUR_MS)
        .with_history_survives_restore(true),
    );
    let mut wallet2 = w2.wallet("wallet").await;
    let mut shop2 = w2.shop().await;
    let req2 = request_from(&mut shop2, w2.alice_id(), draft("1", w2.clock.now_ms())).await;
    wallet2.receive(None).await.unwrap();
    w2.rail.next(Behaviour::Hang);
    let PayOutcome::Pending {
        attempt_id: attempt2,
        ..
    } = wallet2
        .pay_request(&req2, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    let obl2 = wallet2.payments().await.unwrap()[0].obligation;
    wallet2
        .resolve_attempt(
            &obl2,
            attempt2,
            paykit_sdk::Resolution::Failed,
            paykit_sdk::UserConfirmed::new(),
        )
        .await
        .unwrap();
    // Advance past the 1-hour history retention before settling paid.
    w2.clock.advance_ms(crate::common::HOUR_MS + 1);
    w2.rail.settle(&attempt2, true);
    assert!(wallet2.resume_payments().await.unwrap().is_empty());
    assert!(!wallet2.payments().await.unwrap()[0].paid_by_method);
}

#[tokio::test]
async fn test_resume_finished_done_handoff_failed_then_paid_does_not_mark_failed_on_claim() {
    // A restored handoff whose claim was resolved `done` elsewhere finishes with
    // `ask_method = true` and `user_resolved = None`. If the method's history answers
    // `Failed` at one resume and `Paid` at a later one inside its retention, the late proof
    // still checks the claim and must not set `failed_on_claim` (Paykit spec 7.2).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let backup = wallet.backup().await.unwrap();
    // Resolve the orphaned attempt as `done` on the claim (so `restored` has no `user_resolved`
    // and finishes through `finish_resolved(Outcome::Done)` with `ask_method = true`).
    w.clock.advance_ms(30 * 60_000);
    wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            paykit_sdk::Resolution::Done,
            paykit_sdk::UserConfirmed::new(),
        )
        .await
        .unwrap();
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut restored).await;
    // Method answers `Failed` first; entry finishes resolved and keeps asking without
    // turning into `failed_by_method`.
    w.rail.settle(&attempt_id, false);
    let first = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            first.as_slice(),
            [PayOutcome::Resolved { attempt_id: id, .. }] if *id == attempt_id
        ),
        "{first:?}"
    );
    for outcome in &first {
        restored.acknowledge_payment_outcome(outcome).await.unwrap();
    }
    // Method later answers `Paid` within history retention: proof is sent, and `failed_on_claim`
    // stays false because the claim shows `done`, not `failed`.
    w.rail.complete_after_failure(&attempt_id);
    let late = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            late.as_slice(),
            [PayOutcome::Paid { attempt_id: id, .. }] if *id == attempt_id
        ),
        "{late:?}"
    );
    let key = format!("j/{}", attempt_id.to_text());
    let entry: serde_json::Value = serde_json::from_slice(
        &restored
            .app()
            .protocol_get("paykit", key.as_bytes())
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert!(!entry["d"]["rail_proof"].is_null(), "{entry}");
    assert_eq!(
        entry["d"]["failed_on_claim"],
        serde_json::json!(false),
        "{entry}"
    );
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1);
    assert_eq!(sales[0].status, paykit_sdk::PayeeStatus::ProofReceived);
}

#[tokio::test]
async fn test_resume_restored_finished_handoff_not_asked_when_history_does_not_survive_restore() {
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(false),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let backup = wallet.backup().await.unwrap();
    wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            paykit_sdk::Resolution::Failed,
            paykit_sdk::UserConfirmed::new(),
        )
        .await
        .unwrap();
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut restored).await;
    w.rail.settle(&attempt_id, true);
    // Method history does not survive restore: restored wallet finishes via `finish_resolved`
    // and never asks the method about the restored entry.
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Resolved { attempt_id: id, .. }] if *id == attempt_id
        ),
        "{outcomes:?}"
    );
    for outcome in &outcomes {
        restored.acknowledge_payment_outcome(outcome).await.unwrap();
    }
    assert!(restored.resume_payments().await.unwrap().is_empty());
    assert!(!restored.payments().await.unwrap()[0].paid_by_method);
}

#[tokio::test]
async fn test_resume_finished_handoff_lookup_that_waits_retried_next_resume() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            paykit_sdk::Resolution::Failed,
            paykit_sdk::UserConfirmed::new(),
        )
        .await
        .unwrap();
    w.rail.settle(&attempt_id, true);
    w.rail.set_lookup_unavailable(&attempt_id, true);
    // A lookup that cannot answer now waits and is retried at the next resume.
    assert!(wallet.resume_payments().await.unwrap().is_empty());
    assert!(!wallet.payments().await.unwrap()[0].paid_by_method);

    w.rail.set_lookup_unavailable(&attempt_id, false);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Paid { attempt_id: paid, proof_msg_id: Some(_), .. }] if *paid == attempt_id
        ),
        "{outcomes:?}"
    );
    for outcome in &outcomes {
        wallet.acknowledge_payment_outcome(outcome).await.unwrap();
    }
    assert!(wallet.resume_payments().await.unwrap().is_empty());
}

/// A restored entry whose claim shows the attempt `unknown`, its failure journaled from the
/// method's own `Failed` and its write refused. The own answer is then lost, and the history's
/// retention ends while the method looks the handoff up: its silence is judged when it
/// answers, past the retention, so no `failed` goes over the `unknown` (Paykit spec 7.2, 7.3).
#[tokio::test]
async fn test_resume_journaled_failure_over_unknown_retention_ending_during_the_lookup() {
    const RETENTION_MS: u64 = 24 * crate::common::HOUR_MS;
    let (w, mut restored, obligation, attempt_id) = restored_handoff_with(true, true).await;
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_retention_ms(RETENTION_MS)
        .with_history_survives_restore(true),
    );
    w.rail.forget_history(&attempt_id);
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Failed);
    w.alice.dispatch().fail_next(Fault::Error {
        path: "/ops".into(),
        code: pubky_dispatch_core::http::ErrorCode::BadRequest,
        current: serde_json::Value::Null,
    });
    let _ = restored.resume_payments().await;
    assert_eq!(stage(&restored, &attempt_id).await, Stage::RailFailed);
    w.rail.forget_handoff_answer(&attempt_id);
    // Journaled before now: at now plus the retention, the retention has ended.
    let ended = w.clock.now_ms() + RETENTION_MS;
    let clock = Arc::clone(&w.clock);
    w.rail.during_next_lookup(move || clock.set_ms(ended));
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        !outcomes
            .iter()
            .any(|outcome| matches!(outcome, PayOutcome::Failed { .. })),
        "{outcomes:?}"
    );
    let (outcome, _) = claim_attempt(&mut restored, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Unknown);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// An open attempt whose method answers its own `Pending` while its history shows the payment
/// running too: the own answer stands on the tie, and the history's own word that the payment
/// is running is kept all the same (Paykit spec 7.2).
async fn own_and_history_pending(w: &World, wallet: &mut Paykit) -> AttemptId {
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Pending);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(outcomes.as_slice(), [PayOutcome::Pending { attempt_id: id, .. }] if *id == attempt_id),
        "{outcomes:?}"
    );
    attempt_id
}

/// The method's own `Pending` beside its history's `Failed`: the own answer stands, and the
/// attempt stays open. A restart then loses the own answer and the history's retention ends
/// with no record left, while the idempotency key is still kept: the history once listed the
/// attempt, so it is resolved from that record and never handed to the method again,
/// idempotent or not (Paykit spec 7.2, No second execution).
#[tokio::test]
async fn test_resume_own_pending_over_history_failed_then_lost_makes_no_repeat() {
    const RETENTION_MS: u64 = 2 * crate::common::HOUR_MS;
    const DAY_MS: u64 = 24 * crate::common::HOUR_MS;
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_retention_ms(RETENTION_MS)
        .with_idempotent(true)
        .with_idempotency_retention_ms(10 * DAY_MS),
    );
    let mut wallet = w
        .wallet_with(
            "wallet",
            store(),
            PaykitConfig::default().with_orphan_after_s(10 * DAY_MS / 1000),
        )
        .await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    w.rail.settle(&attempt_id, false);
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Pending);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(outcomes.as_slice(), [PayOutcome::Pending { attempt_id: id, .. }] if *id == attempt_id),
        "{outcomes:?}"
    );
    w.rail.forget_handoff_answer(&attempt_id);
    w.rail.forget_history(&attempt_id);
    w.clock.advance_ms(RETENTION_MS);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(outcomes.as_slice(), [PayOutcome::Uncertain { attempt_id: id, .. }] if *id == attempt_id),
        "{outcomes:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// The method's own `Pending` and its history's `Pending`, then a restart loses the own
/// answer, and the history's retention ends with no record left while the idempotency key is
/// still kept: the history showed the payment running, so it is never handed to the method
/// again (Paykit spec 7.2, No second execution).
#[tokio::test]
async fn test_resume_own_and_history_pending_then_past_the_history_retention_makes_no_repeat() {
    const RETENTION_MS: u64 = 2 * crate::common::HOUR_MS;
    const DAY_MS: u64 = 24 * crate::common::HOUR_MS;
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_retention_ms(RETENTION_MS)
        .with_idempotent(true)
        .with_idempotency_retention_ms(10 * DAY_MS),
    );
    // The attempt stays open long enough for a repeat to complete: only the kept doubt stops
    // one.
    let mut wallet = w
        .wallet_with(
            "wallet",
            store(),
            PaykitConfig::default().with_orphan_after_s(10 * DAY_MS / 1000),
        )
        .await;
    let attempt_id = own_and_history_pending(&w, &mut wallet).await;
    // The payment completes; the own answer is lost with a restart, and the history's window
    // passes with no record left.
    w.rail.settle(&attempt_id, true);
    w.rail.forget_handoff_answer(&attempt_id);
    w.rail.forget_history(&attempt_id);
    w.clock.advance_ms(RETENTION_MS);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(outcomes.as_slice(), [PayOutcome::Uncertain { attempt_id: id, .. }] if *id == attempt_id),
        "{outcomes:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// The method's own `Pending` and its history's `Pending`, then the method's own `Failed` with
/// a history that no longer lists the handoff: the history showed the payment running, and
/// only a history that vouches and shows it failed ends that, so the attempt stays open
/// (Paykit spec 7.2).
#[tokio::test]
async fn test_resume_own_and_history_pending_then_own_failed_with_silent_history_stays_open() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let attempt_id = own_and_history_pending(&w, &mut wallet).await;
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Failed);
    w.rail.forget_history(&attempt_id);
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(outcomes.as_slice(), [PayOutcome::Uncertain { attempt_id: id, .. }] if *id == attempt_id),
        "{outcomes:?}"
    );
    assert_eq!(stage(&wallet, &attempt_id).await, Stage::Paying);
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let (outcome, _) = claim_attempt(&mut wallet, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Open);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// An attempt made after the backup, restored from it with no journal entry: the reconcile
/// meets the method's own `Failed` and a history that shows the payment running, and keeps
/// that doubt with no entry. Returns the restored wallet, its store, the backup it came
/// from, the obligation, the attempt and the request.
async fn entry_less_doubt(
    w: &World,
) -> (
    Paykit,
    Arc<dyn pubky_dispatch_client::store::StateStore>,
    paykit_sdk::PaykitBackup,
    [u8; 32],
    AttemptId,
    RequestRef,
) {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = {
        let draft = crate::common::with_two_endpoints(draft("1", w.clock.now_ms()));
        request_from(&mut shop, w.alice_id(), draft).await
    };
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    drop(wallet);
    let storage = store();
    let mut restored = Paykit::restore(
        w.env(&w.alice, Arc::clone(&storage)),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut restored).await;
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Failed);
    restored.reconcile().await.unwrap();
    let (outcome, _) = claim_attempt(&mut restored, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Open);
    let facts = format!("jf/{}", attempt_id.to_text());
    assert!(crate::local_state::held(&restored, &facts).await.is_some());
    assert!(restored.payments().await.unwrap().is_empty());
    (restored, storage, backup, obligation, attempt_id, request)
}

/// After a restore that `wallet` came from, the history no longer lists the handoff: the
/// doubt the restore carried keeps the attempt open, never written `failed` from the method's
/// own `Failed` (Paykit spec 7.2).
async fn assert_doubt_carried(
    w: &World,
    wallet: &mut Paykit,
    obligation: &[u8; 32],
    attempt_id: AttemptId,
) {
    crate::common::finish_listing(wallet).await;
    let facts = format!("jf/{}", attempt_id.to_text());
    assert!(crate::local_state::held(wallet, &facts).await.is_some());
    w.rail.forget_history(&attempt_id);
    wallet.reconcile().await.unwrap();
    let (outcome, _) = claim_attempt(wallet, obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Open);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// The entry-less doubt goes into the next backup, and a restore of it into a fresh store
/// carries it (Paykit spec 7.2; Dispatch spec 12.4).
#[tokio::test]
async fn test_resume_entry_less_doubt_carried_by_a_restore_into_a_fresh_store() {
    let w = World::new();
    let (mut restored, _, _, obligation, attempt_id, _) = entry_less_doubt(&w).await;
    let backup = restored.backup().await.unwrap();
    drop(restored);
    let mut again = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_doubt_carried(&w, &mut again, &obligation, attempt_id).await;
}

/// The installation holds the entry-less doubt, and is restored in place from the older
/// backup, taken before the attempt: the doubt the installation holds is carried (Paykit spec
/// 7.2; Dispatch spec 12.4).
#[tokio::test]
async fn test_resume_entry_less_doubt_carried_by_an_in_place_restore() {
    let w = World::new();
    let (restored, storage, backup, obligation, attempt_id, _) = entry_less_doubt(&w).await;
    drop(restored);
    let mut again = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_doubt_carried(&w, &mut again, &obligation, attempt_id).await;
}

/// An attempt made after the backup, restored with no entry while the method's history shows
/// it running, which the user then marks `failed`. The claim, not settled, lists it `failed`,
/// and the check before a new payment judges it with the doubt kept: a reconcile leaves the
/// doubt, and once the history no longer lists the payment, a new payment is still refused,
/// never made a second time without the user. Once the user pays by hand over the doubt shown
/// and the obligation settles, the next reconcile retires the doubt and its facts (Paykit spec
/// 7.1, No new attempt once paid; 7.2).
#[tokio::test]
async fn test_resume_failed_attempt_doubt_kept_until_its_claim_settles() {
    let w = World::new();
    let (mut restored, _, _, obligation, attempt_id, request) = entry_less_doubt(&w).await;
    let (_, orphan_after_s) = claim_attempt(&mut restored, &obligation, attempt_id).await;
    w.clock.advance_ms((orphan_after_s + 1) * 1000);
    restored
        .resolve_attempt(
            &obligation,
            attempt_id,
            Resolution::Failed,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    let (outcome, _) = claim_attempt(&mut restored, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Failed);
    restored.finish_restore().await.unwrap();
    let facts = format!("jf/{}", attempt_id.to_text());
    // The history shows the payment running: a new payment is refused as may be paid.
    let again = restored
        .pay_request(&request, PayOptions::default())
        .await
        .outcome;
    assert!(
        matches!(
            again,
            Err(paykit_sdk::PaykitError::Refused(Refusal::MayBePaid { .. }))
        ),
        "{again:?}"
    );
    restored.reconcile().await.unwrap();
    restored.finish_restore().await.unwrap();
    assert!(
        crate::local_state::held(&restored, &facts).await.is_some(),
        "a reconcile kept the doubt of an attempt on a claim not settled"
    );
    // The history no longer lists the payment: the doubt still refuses a second one.
    w.rail.forget_history(&attempt_id);
    w.rail.forget_handoff_answer(&attempt_id);
    let again = restored
        .pay_request(&request, PayOptions::default())
        .await
        .outcome;
    let Err(paykit_sdk::PaykitError::Refused(Refusal::MayBePaid {
        doubt: Some(doubt), ..
    })) = again
    else {
        panic!("expected the doubt shown: {again:?}");
    };
    assert_eq!(w.rail.all_pay_calls().len(), 1);
    // The user has seen the doubt and pays by hand: the obligation settles, nothing reads the
    // doubt any more, and the reconcile retires it with its facts.
    let paid = restored
        .pay_request(
            &request,
            PayOptions::default().with_may_be_paid_confirmed(*doubt),
        )
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_pay_calls().len(), 2);
    assert!(crate::local_state::held(&restored, &facts).await.is_some());
    restored.reconcile().await.unwrap();
    assert!(crate::local_state::held(&restored, &facts).await.is_none());
}

/// A request without a deadline: the user marks the attempt `failed` a day after it started,
/// and the method's history then shows the payment running, so a new payment is refused. The
/// history no longer lists it, and a second past `MAX_CLAIM_AGE_MS` from the journaling the
/// finished entry is pruned, while the claim, which counts from its own last entry, still lists the
/// attempt `failed` and is not settled (Dispatch spec 6.3): the doubt outlives the entry, and a
/// new payment is still refused, never made a second time (Paykit spec 7.1, 7.2).
#[tokio::test]
async fn test_resume_failed_attempt_doubt_outlives_its_entry_past_the_claim_age() {
    const DAY_MS: u64 = 24 * crate::common::HOUR_MS;
    let w = World::new();
    // The method keeps its history two days.
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_retention_ms(2 * DAY_MS)
        .with_history_survives_restore(true),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut unexpiring = draft("1", w.clock.now_ms());
    unexpiring.proposal_expires_at_ms = None;
    let request = request_from(&mut shop, w.alice_id(), unexpiring).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    w.clock.advance_ms(DAY_MS);
    wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            Resolution::Failed,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    let (outcome, _) = claim_attempt(&mut wallet, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Failed);
    let refused = |outcome: &paykit_sdk::Result<PayOutcome>| {
        matches!(
            outcome,
            Err(paykit_sdk::PaykitError::Refused(Refusal::MayBePaid { .. }))
        )
    };
    // The history shows the payment running: a new payment is refused, and the doubt kept.
    let again = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome;
    assert!(refused(&again), "{again:?}");
    let facts = format!("jf/{}", attempt_id.to_text());
    assert!(crate::local_state::held(&wallet, &facts).await.is_some());
    w.rail.forget_history(&attempt_id);
    w.rail.forget_handoff_answer(&attempt_id);
    // Past the journaling's `MAX_CLAIM_AGE_MS`, under a renewed certificate.
    let me = wallet.app_id();
    let old = wallet.app().cert().clone();
    let renewed = crate::certificate::renew(
        &w,
        me,
        &paykit_sdk::AppScopes::new().pay().build().unwrap(),
        pubky_dispatch_core::claims::MAX_CLAIM_AGE_MS - DAY_MS - 60_000,
    );
    crate::certificate::list(&w, me, &old, &renewed);
    let _ = wallet.receive(None).await;
    wallet.receive(None).await.unwrap();
    // A minute before: the entry is kept, and a new payment refused.
    let resumed = wallet.resume_payments().await;
    assert!(resumed.is_ok(), "{resumed:?}");
    let again = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome;
    assert!(refused(&again), "{again:?}");
    // A second past.
    w.clock.advance_ms(61_000);
    wallet.receive(None).await.unwrap();
    let resumed = wallet.resume_payments().await;
    assert!(resumed.is_ok(), "{resumed:?}");
    let entry = format!("j/{}", attempt_id.to_text());
    assert!(
        crate::local_state::held(&wallet, &entry).await.is_none(),
        "the entry is pruned"
    );
    assert!(crate::local_state::held(&wallet, &facts).await.is_some());
    let (outcome, _) = claim_attempt(&mut wallet, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Failed);
    let again = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome;
    assert!(refused(&again), "{again:?}");
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// The user marks a payment `unknown` after the method's two-day history showed it running,
/// on a request with a one-day deadline. Past the history's window, the deadline and the
/// Dispatch's 30 days, the finished entry is pruned while the claim still holds the attempt
/// `unknown` (Dispatch spec 6.3): the doubt outlives the entry, so the method's own `Failed`
/// and the history's silence write no `failed` over the `unknown` (Paykit spec 7.2, 7.3).
#[tokio::test]
async fn test_resume_unknown_doubt_outlives_its_pruned_entry() {
    const DAY_MS: u64 = 24 * crate::common::HOUR_MS;
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_retention_ms(2 * DAY_MS),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let now = w.clock.now_ms();
    let request = request_from(
        &mut shop,
        w.alice_id(),
        draft("1", now).with_payment_deadline_ms(now + 24 * crate::common::HOUR_MS),
    )
    .await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    // The history shows the payment running: the doubt is kept.
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(outcomes.as_slice(), [PayOutcome::Pending { attempt_id: id, .. }] if *id == attempt_id),
        "{outcomes:?}"
    );
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let (_, orphan_after_s) = claim_attempt(&mut wallet, &obligation, attempt_id).await;
    w.clock.advance_ms((orphan_after_s + 1) * 1000);
    wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            Resolution::Unknown,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Failed);
    w.rail.forget_history(&attempt_id);
    w.clock.advance_ms(32 * 24 * crate::common::HOUR_MS);
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    let entry = format!("j/{}", attempt_id.to_text());
    assert!(
        crate::local_state::held(&wallet, &entry).await.is_none(),
        "the entry is pruned"
    );
    let facts = format!("jf/{}", attempt_id.to_text());
    assert!(crate::local_state::held(&wallet, &facts).await.is_some());
    wallet.reconcile().await.unwrap();
    let (outcome, _) = claim_attempt(&mut wallet, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Unknown);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// The user marks a payment `unknown`; a restore from a backup taken before the attempt loses
/// its entry, and past the history's two-hour window the reconcile finds it failed and
/// rebuilds the entry, whose write is refused. The payment then completes, and the history
/// no longer lists it. The rebuilt entry's handoff time is not known, so the history's
/// silence decides nothing, and no `failed` goes over the `unknown` (Paykit spec 7.2, 7.3).
#[tokio::test]
async fn test_resume_rebuilt_entry_silent_history_not_written_over_unknown() {
    const RETENTION_MS: u64 = 2 * crate::common::HOUR_MS;
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_retention_ms(RETENTION_MS)
        .with_history_survives_restore(true),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let (_, orphan_after_s) = claim_attempt(&mut wallet, &obligation, attempt_id).await;
    w.clock.advance_ms((orphan_after_s + 1) * 1000);
    wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            Resolution::Unknown,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut restored).await;
    w.clock.advance_ms(RETENTION_MS + 1);
    // The history shows the handoff failed: the entry is rebuilt, and its `failed` refused.
    w.rail.settle(&attempt_id, false);
    w.alice.dispatch().fail_next(Fault::Error {
        path: "/ops".into(),
        code: pubky_dispatch_core::http::ErrorCode::BadRequest,
        current: serde_json::Value::Null,
    });
    let _ = restored.reconcile().await;
    assert_eq!(stage(&restored, &attempt_id).await, Stage::RailFailed);
    let (outcome, _) = claim_attempt(&mut restored, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Unknown);
    // The payment completes after all, and the history no longer lists it.
    w.rail.complete_after_failure(&attempt_id);
    w.rail.forget_history(&attempt_id);
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        !outcomes
            .iter()
            .any(|outcome| matches!(outcome, PayOutcome::Failed { .. })),
        "{outcomes:?}"
    );
    let (outcome, _) = claim_attempt(&mut restored, &obligation, attempt_id).await;
    assert_eq!(outcome, pubky_dispatch_core::claims::Outcome::Unknown);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// A payment the user marked failed while its method still had it, the method's history
/// window then past, and, where `late_paid`, the method's own late answer to its call that
/// it was paid, as a binding keeps a late `pay` answer. Returns the attempt and what the
/// resume gives.
/// What the method still has of the call when the window closes: nothing, the call itself
/// running, or its own answer `Pending` with no call running.
#[derive(Clone, Copy, Debug, PartialEq)]
enum StillRunning {
    No,
    Call,
    Answer,
}

async fn failed_by_hand_past_the_history_window(
    late_paid: bool,
    running: StillRunning,
) -> (World, Paykit, AttemptId, Vec<PayOutcome>) {
    const RETENTION_MS: u64 = 2 * crate::common::HOUR_MS;
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_retention_ms(RETENTION_MS),
    );
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let pending = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let attempt = pending.attempt_id();
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    wallet
        .resolve_attempt(
            &obligation,
            attempt,
            Resolution::Failed,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    w.clock.advance_ms(RETENTION_MS + 1);
    if late_paid {
        w.rail.settle(&attempt, true);
        let paid = w.rail.payment(attempt).await.unwrap().unwrap();
        w.rail.keep_handoff_answer(&attempt, paid);
    }
    w.rail
        .set_handoff_running(&attempt, running == StillRunning::Call);
    if running == StillRunning::Answer {
        w.rail
            .keep_handoff_answer(&attempt, paykit_sdk::rail::RailOutcome::Pending);
    }
    let resumed = wallet.resume_payments().await.unwrap();
    if late_paid {
        // The proof is journaled beside the attempt, so nothing that lets the late answer
        // go loses the payment.
        let facts =
            crate::local_state::held_json(&wallet, &format!("jf/{}", attempt.to_text())).await;
        assert!(facts["d"]["proof"].is_object(), "{facts}");
    }
    (w, wallet, attempt, resumed)
}

#[tokio::test]
async fn test_resume_late_paid_past_the_history_window_journals_its_proof() {
    // The method's own late answer says paid after its history window closed: the answer
    // needs no history, so the payment is journaled with its proof and reported paid, the
    // proof sent (Paykit spec 7.2, "An owner that finds a payment it reported failed
    // completed after all sends its proof").
    let (_w, _wallet, attempt, resumed) =
        failed_by_hand_past_the_history_window(true, StillRunning::No).await;
    assert!(
        resumed.iter().any(|o| matches!(
            o,
            PayOutcome::Paid { attempt_id, proof_msg_id: Some(_), .. } if *attempt_id == attempt
        )),
        "{resumed:?}"
    );
}

#[tokio::test]
async fn test_resume_past_the_history_window_with_no_own_answer_stops_asking() {
    // With no answer of its own from the method, the history window closed ends the
    // asking, as before: nothing is looked up again.
    let (w, mut wallet, attempt, resumed) =
        failed_by_hand_past_the_history_window(false, StillRunning::No).await;
    assert!(
        !resumed
            .iter()
            .any(|o| matches!(o, PayOutcome::Paid { attempt_id, .. } if *attempt_id == attempt)),
        "{resumed:?}"
    );
    let asked = w.rail.lookups_asked(&attempt);
    wallet.resume_payments().await.unwrap();
    assert_eq!(w.rail.lookups_asked(&attempt), asked);
}

#[tokio::test]
async fn test_resume_past_the_history_window_takes_a_later_own_answer_once() {
    // The resume stopped asking about a payment marked failed by hand, its history window
    // closed and the method having no answer of its own. The method's own late answer then
    // says paid: it is journaled with its proof and reported paid, once (Paykit spec 7.2,
    // "An owner that finds a payment it reported failed completed after all sends its
    // proof").
    let (w, mut wallet, attempt, _) =
        failed_by_hand_past_the_history_window(false, StillRunning::No).await;
    w.rail.settle(&attempt, true);
    let paid = w.rail.payment(attempt).await.unwrap().unwrap();
    w.rail.keep_handoff_answer(&attempt, paid);
    let reported = |resumed: &[PayOutcome]| {
        resumed
            .iter()
            .filter(|o| {
                matches!(
                    o,
                    PayOutcome::Paid { attempt_id, proof_msg_id: Some(_), .. }
                        if *attempt_id == attempt
                )
            })
            .count()
    };
    let resumed = wallet.resume_payments().await.unwrap();
    assert_eq!(reported(&resumed), 1, "{resumed:?}");
    assert!(wallet.payments().await.unwrap()[0].paid_by_method);
    for outcome in &resumed {
        wallet.acknowledge_payment_outcome(outcome).await.unwrap();
    }
    // The binding may still keep the answer: it is not taken again.
    let resumed = wallet.resume_payments().await.unwrap();
    assert_eq!(reported(&resumed), 0, "{resumed:?}");
}

#[tokio::test]
async fn test_resume_past_the_history_window_keeps_asking_while_the_call_runs() {
    // The history window closed while the method's call for the attempt is still running,
    // or while its own answer is still `Pending`: the asking stays, so the `Paid` the call
    // answers later is journaled with its proof and reported (Paykit spec 7.2, "An owner
    // that finds a payment it reported failed completed after all sends its proof").
    for running in [StillRunning::Call, StillRunning::Answer] {
        let (w, mut wallet, attempt, resumed) =
            failed_by_hand_past_the_history_window(false, running).await;
        assert!(
            !resumed.iter().any(
                |o| matches!(o, PayOutcome::Paid { attempt_id, .. } if *attempt_id == attempt)
            ),
            "{running:?}: {resumed:?}"
        );
        w.rail.set_handoff_running(&attempt, false);
        w.rail.settle(&attempt, true);
        let paid = w.rail.payment(attempt).await.unwrap().unwrap();
        w.rail.keep_handoff_answer(&attempt, paid);
        let resumed = wallet.resume_payments().await.unwrap();
        assert!(
            resumed.iter().any(|o| matches!(
                o,
                PayOutcome::Paid { attempt_id, proof_msg_id: Some(_), .. } if *attempt_id == attempt
            )),
            "{running:?}: {resumed:?}"
        );
    }
}

#[tokio::test]
async fn test_resume_past_the_history_window_takes_the_answer_of_a_call_ending_meanwhile() {
    // The history window closed, and the call still running ends, paid, just as the resume
    // reads what the method has of it: the resume finds the call running or its answer,
    // never neither, so the payment is journaled with its proof and reported (Paykit spec
    // 7.2, "An owner that finds a payment it reported failed completed after all sends its
    // proof").
    let (w, mut wallet, attempt, _) =
        failed_by_hand_past_the_history_window(false, StillRunning::Call).await;
    w.rail.settle(&attempt, true);
    let paid = w.rail.payment(attempt).await.unwrap().unwrap();
    w.rail.end_call_after_next_read(&attempt, paid);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        resumed.iter().any(|o| matches!(
            o,
            PayOutcome::Paid { attempt_id, proof_msg_id: Some(_), .. } if *attempt_id == attempt
        )),
        "{resumed:?}"
    );
}

/// A payment the method reports failed, not written yet, and a rejection for bob in a batch the
/// wallet keeps, its answer lost. Returns the rejection's `msg_id`.
async fn failed_payment_and_a_kept_rejection(w: &World, wallet: &mut Paykit) -> String {
    let mut shop = w.shop().await;
    let paid = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let rejected = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&paid, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    w.alice.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    wallet.reject_request(&rejected, None).await.unwrap_err();
    let mut queued = wallet.app().queued_messages("paykit").await.unwrap();
    let rejection = queued.pop().expect("the rejection is kept");
    assert!(queued.is_empty() && rejection.kept_batch.is_some());
    w.rail.settle(&attempt_id, false);
    rejection.msg_id
}

/// The places in `log` of the requests that contain each of `parts`.
fn requests_with(log: &[String], parts: [&str; 2]) -> Vec<usize> {
    (0..log.len())
        .filter(|at| parts.iter().all(|part| log[*at].contains(part)))
        .collect()
}

/// A resume sends the batch kept from before and finishes its payment, and leaves the message
/// that batch queued to the host's flush, untried.
#[tokio::test]
async fn test_resume_leaves_the_message_of_a_kept_batch_to_a_flush() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let rejection = failed_payment_and_a_kept_rejection(&w, &mut wallet).await;
    let before = w.router.log().len();
    let reads = w.homeserver.identity_reads(&w.bob_id());
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(outcomes.as_slice(), [PayOutcome::Failed { .. }]),
        "{outcomes:?}"
    );
    let log = w.router.log().split_off(before);
    let writes = requests_with(&log, [w.alice.origin(), "/ops"]);
    assert_eq!(writes.len(), 2, "the kept batch and the outcome: {log:?}");
    let to_bob = requests_with(&log, [w.bob.origin(), ""]);
    assert!(to_bob.is_empty(), "{log:?}");
    assert_eq!(w.homeserver.identity_reads(&w.bob_id()), reads);
    let delivery = wallet.message_delivery(&rejection).await.unwrap();
    assert!(
        matches!(delivery, Some(MessageDelivery::Queued { tries: 0, .. })),
        "{delivery:?}"
    );
    wallet.flush().await.unwrap();
    assert_accepted(&wallet, &rejection).await;
}

/// `msg_id` reached its recipient's inbox.
async fn assert_accepted(wallet: &Paykit, msg_id: &str) {
    let delivery = wallet.message_delivery(msg_id).await.unwrap();
    assert!(
        matches!(delivery, Some(MessageDelivery::Accepted { .. })),
        "{delivery:?}"
    );
}

/// A payment's proof goes also when only a kept batch wrote its outcome, so the payment's own
/// step never came to it (Paykit spec 7.2): by itself for a host that sends apart, else with
/// the flush after the resume.
#[tokio::test]
async fn test_resume_proof_of_an_outcome_a_kept_batch_wrote_goes_out() {
    for (later_payment, apart) in [(false, false), (true, false), (false, true), (true, true)] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let attempts = two_in_flight(&w, &mut wallet).await;
        if apart {
            wallet.send_apart(true);
        }
        w.rail.settle(&attempts[0], true);
        w.alice.dispatch().fail_next(Fault::LoseAnswer {
            path: "/ops".into(),
        });
        if later_payment {
            // The later payment's own write sends the batch kept for the first one.
            w.rail.settle(&attempts[1], true);
        }
        wallet.resume_payments().await.unwrap();
        wallet.resume_payments().await.unwrap();
        assert_eq!(stage(&wallet, &attempts[0]).await, Stage::Finished);
        if apart {
            wallet.send_now().await.unwrap();
        } else {
            wallet.flush().await.unwrap();
        }
        let proof = wallet
            .payment_outcomes()
            .await
            .unwrap()
            .into_iter()
            .find_map(|outcome| match outcome {
                PayOutcome::Paid {
                    attempt_id,
                    proof_msg_id,
                    ..
                } if attempt_id == attempts[0] => proof_msg_id,
                _ => None,
            })
            .expect("the first payment has a proof");
        assert_accepted(&wallet, &proof).await;
    }
}

/// The world's Homeserver, which never answers a read of `silent`'s once it is set.
struct SilentHomeserver {
    inner: Arc<TestHomeserver>,
    silent: Mutex<Option<[u8; 32]>>,
    asked: AtomicUsize,
}

impl SilentHomeserver {
    fn new(w: &World) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::clone(&w.homeserver),
            silent: Mutex::new(None),
            asked: AtomicUsize::new(0),
        })
    }

    fn silence(&self, identity: Option<[u8; 32]>) {
        *self.silent.lock().unwrap() = identity;
    }
}

impl HomeserverReader for SilentHomeserver {
    fn get(
        &self,
        identity: [u8; 32],
        path: String,
        limit_ms: Option<u64>,
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        if *self.silent.lock().unwrap() == Some(identity) {
            self.asked.fetch_add(1, Ordering::SeqCst);
            return Box::pin(std::future::pending());
        }
        self.inner.get(identity, path, limit_ms)
    }
}

/// Alice's wallet with a request from bob it can reject and, with `pays`, a payment to carol
/// still open, whose attempt is returned.
async fn wallet_with_a_payment_to_carol(
    w: &World,
    homeserver: &Arc<SilentHomeserver>,
    pays: bool,
) -> (Paykit, RequestRef, Option<AttemptId>) {
    let disk = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&disk)).await;
    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
    let app_id = wallet.app_id();
    drop(wallet);
    let homeserver = Arc::clone(homeserver) as Arc<dyn HomeserverReader>;
    let mut wallet = w
        .load_with_homeserver(&w.alice, disk, app_id, homeserver)
        .await;
    let selling = || paykit_sdk::AppScopes::new().request().build().unwrap();
    let mut bobs = w.join(&w.bob, "shop", selling()).await;
    let from_bob = request_from(&mut bobs, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let mut carols = w.join(&w.carol, "shop", selling()).await;
    let from_carol = request_from(&mut carols, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    if !pays {
        return (wallet, from_bob, None);
    }
    w.rail.next(Behaviour::Hang);
    let paid = wallet
        .pay_request(&from_carol, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let PayOutcome::Pending { attempt_id, .. } = paid else {
        panic!("{paid:?}");
    };
    (wallet, from_bob, Some(attempt_id))
}

/// Queue a rejection of `request` that bob's Dispatch doesn't take, then let his Homeserver
/// answer nothing more, his identity due to be read again (Dispatch spec 4.3). Returns the
/// rejection's `msg_id`.
async fn queue_for_silent_bob(
    w: &World,
    wallet: &mut Paykit,
    homeserver: &SilentHomeserver,
    request: &RequestRef,
) -> String {
    w.bob.dispatch().fail_next(Fault::Unreachable {
        path: String::new(),
        after: 0,
    });
    wallet.reject_request(request, None).await.unwrap();
    let queued = wallet.app().queued_messages("paykit").await.unwrap();
    let rejection = queued
        .iter()
        .find(|message| message.to == w.bob_id())
        .expect("the rejection is queued");
    w.clock
        .advance_ms(pubky_dispatch_client::app::DOC_CACHE_MS + 1);
    homeserver.silence(Some(w.bob_id()));
    rejection.msg_id.clone()
}

/// Nothing was asked of bob since `before`, and once he answers again, a flush sends him the
/// rejection. A payment made to carol is finished, its proof with her.
async fn flush_sends_what_waited(
    w: &World,
    wallet: &mut Paykit,
    homeserver: &SilentHomeserver,
    (before, rejection): (usize, &str),
    paid: Option<AttemptId>,
) {
    let log = w.router.log().split_off(before);
    assert_eq!(homeserver.asked.load(Ordering::SeqCst), 0);
    let asked = requests_with(&log, [w.bob.origin(), ""]);
    assert!(asked.is_empty(), "{log:?}");
    homeserver.silence(None);
    wallet.flush().await.unwrap();
    assert_accepted(wallet, rejection).await;
    if let Some(paid) = paid {
        assert_eq!(stage(wallet, &paid).await, Stage::Finished);
        let outcomes = wallet.payment_outcomes().await.unwrap();
        let proof = outcomes.iter().find_map(|outcome| match outcome {
            PayOutcome::Paid {
                attempt_id,
                proof_msg_id,
                ..
            } if *attempt_id == paid => proof_msg_id.as_deref(),
            _ => None,
        });
        assert_accepted(wallet, proof.expect("a proof")).await;
    }
}

/// A message queued for a contact whose Homeserver never answers holds up no resume, with
/// nothing to finish or with a payment to somebody else.
#[tokio::test]
async fn test_resume_asks_nothing_of_a_contact_that_never_answers() {
    for pays in [false, true] {
        let w = World::new();
        let homeserver = SilentHomeserver::new(&w);
        let (mut wallet, request, paid) =
            wallet_with_a_payment_to_carol(&w, &homeserver, pays).await;
        let rejection = queue_for_silent_bob(&w, &mut wallet, &homeserver, &request).await;
        if let Some(attempt) = &paid {
            w.rail.settle(attempt, true);
        }
        let before = w.router.log().len();
        let outcomes = wallet.resume_payments().await.unwrap();
        assert_eq!(outcomes.len(), usize::from(pays), "{outcomes:?}");
        let waited = (before, rejection.as_str());
        flush_sends_what_waited(&w, &mut wallet, &homeserver, waited, paid).await;
    }
}

/// [`test_resume_asks_nothing_of_a_contact_that_never_answers`], for the end of a restore's
/// reconciliation (Paykit spec 7.3).
#[tokio::test]
async fn test_finish_reconcile_asks_nothing_of_a_contact_that_never_answers() {
    for pays in [false, true] {
        let w = World::new();
        let homeserver = SilentHomeserver::new(&w);
        let (mut wallet, request, paid) =
            wallet_with_a_payment_to_carol(&w, &homeserver, pays).await;
        let backup = wallet.backup().await.unwrap();
        drop(wallet);
        let mut env = w.env(&w.alice, store());
        env.homeserver = Arc::clone(&homeserver) as Arc<dyn HomeserverReader>;
        let mut restored = Paykit::restore(
            env,
            PaykitConfig::default(),
            &backup,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        )
        .await
        .unwrap();
        crate::common::finish_listing(&mut restored).await;
        let rejection = queue_for_silent_bob(&w, &mut restored, &homeserver, &request).await;
        if let Some(attempt) = &paid {
            w.rail.settle(attempt, true);
        }
        let before = w.router.log().len();
        let finish = restored.finish_reconcile().await.unwrap();
        assert!(
            matches!(finish, ReconcileFinish::Done(Some(_))),
            "{finish:?}"
        );
        let waited = (before, rejection.as_str());
        flush_sends_what_waited(&w, &mut restored, &homeserver, waited, paid).await;
    }
}

/// For a host that sends apart, a resume doesn't wait for the payee of a payment it finishes
/// either: the proof goes once she answers, with no flush (Dispatch spec 11).
#[tokio::test]
async fn test_resume_sending_apart_waits_for_no_payee() {
    let w = World::new();
    let homeserver = SilentHomeserver::new(&w);
    let (mut wallet, _, paid) = wallet_with_a_payment_to_carol(&w, &homeserver, true).await;
    let paid = paid.expect("a payment to carol");
    wallet.send_apart(true);
    w.clock
        .advance_ms(pubky_dispatch_client::app::DOC_CACHE_MS + 1);
    homeserver.silence(Some(w.carol_id()));
    w.rail.settle(&paid, true);
    let before = w.router.log().len();
    let outcomes = wallet.resume_payments().await.unwrap();
    let [PayOutcome::Paid {
        proof_msg_id: Some(proof),
        ..
    }] = outcomes.as_slice()
    else {
        panic!("{outcomes:?}");
    };
    assert_eq!(homeserver.asked.load(Ordering::SeqCst), 0);
    let log = w.router.log().split_off(before);
    let asked = requests_with(&log, [w.carol.origin(), ""]);
    assert!(asked.is_empty(), "{log:?}");
    homeserver.silence(None);
    wallet.send_now().await.unwrap();
    assert_accepted(&wallet, proof).await;
}
