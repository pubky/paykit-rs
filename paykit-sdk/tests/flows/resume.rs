//! A resume visits every journal entry (Paykit spec 7.2, 7.3): a payment the method reports
//! made is journaled with its proof, without the Dispatch, whatever another entry's step met,
//! and nothing is journaled under a wallet-wide stop.

use std::sync::Arc;

use paykit_lib::AttemptId;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    PayOptions, PayOutcome, PayeeStatus, Paykit, PaykitConfig, Rail, Refusal, RequestRef,
    Resolution, Stage,
};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::error::TransportError;
use pubky_dispatch_client::store::WriteBatch;
use pubky_dispatch_client::testing::Fault;

use crate::common::{draft, request_from, store, World};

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

/// The attempt's facts as the local store holds them.
async fn facts(wallet: &Paykit, attempt: &AttemptId) -> serde_json::Value {
    let key = format!("jf/{}", attempt.to_text());
    serde_json::from_slice(
        &wallet
            .app()
            .protocol_get("paykit", key.as_bytes())
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap()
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
        restored
            .end_reconcile(pubky_dispatch_client::app::UserConfirmed::new())
            .await
            .unwrap();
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
    assert_eq!(w.rail.all_pay_calls().values().sum::<u64>(), 1);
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
    assert_eq!(w.rail.all_pay_calls().values().sum::<u64>(), 1);
}

#[tokio::test]
async fn test_reconcile_post_backup_failure_without_surviving_history_stays_doubtful() {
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
    w.rail.settle(&attempt_id, false);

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
    let report = restored.reconcile().await.unwrap();
    assert!(report.resolved.is_empty(), "{report:?}");
    assert_eq!(report.doubtful.len(), 1, "{report:?}");
    assert_eq!(report.doubtful[0].attempts, [attempt_id], "{report:?}");
    let claim = restored
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert!(claim.view.attempts.iter().any(|attempt| {
        attempt.attempt_id == attempt_id.to_bytes()
            && attempt.outcome == pubky_dispatch_core::claims::Outcome::Open
    }));
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 1, "{payments:?}");
    assert!(payments[0].restored, "{payments:?}");
    assert_eq!(payments[0].stage, Stage::RailFailed, "{payments:?}");
    assert_eq!(
        facts(&restored, &attempt_id).await["d"]["restored_failed"],
        serde_json::json!(true)
    );
    assert_eq!(w.rail.all_pay_calls().values().sum::<u64>(), 1);
    let failed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(failed.as_slice(), [PayOutcome::Failed { .. }]),
        "{failed:?}"
    );

    restored
        .end_reconcile(pubky_dispatch_client::app::UserConfirmed::new())
        .await
        .unwrap();

    // A second byte-roundtrip keeps the provenance, not just the first restore's payer-pass mark.
    let second = restored.backup().await.unwrap().to_bytes().unwrap();
    let second = paykit_sdk::PaykitBackup::from_bytes(&second).unwrap();
    drop(restored);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &second,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut restored).await;
    let second_report = restored.reconcile().await.unwrap();
    assert_eq!(second_report.doubtful[0].attempts, [attempt_id]);
    assert_eq!(
        facts(&restored, &attempt_id).await["d"]["restored_failed"],
        serde_json::json!(true)
    );
    restored
        .end_reconcile(pubky_dispatch_client::app::UserConfirmed::new())
        .await
        .unwrap();
    let duplicate = restored
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let Some(Refusal::MayBePaid {
        doubt: Some(doubt), ..
    }) = duplicate.refusal()
    else {
        panic!("{duplicate:?}");
    };
    assert_eq!(doubt.restored, vec![attempt_id], "{doubt:?}");
    assert_eq!(stage(&restored, &attempt_id).await, Stage::RailFailed);
    let held = restored
        .pay_request_automatically(&request, PayOptions::default())
        .await
        .outcome;
    assert!(held.is_err(), "{held:?}");
    assert_eq!(w.rail.all_pay_calls().values().sum::<u64>(), 1);

    // Reconcile learns the late payment directly, without a payment call teaching it first.
    w.rail.complete_after_failure(&attempt_id);
    let late = restored.reconcile().await.unwrap();
    assert!(
        matches!(
            late.resolved.as_slice(),
            [PayOutcome::Paid { attempt_id: id, proof_msg_id: Some(_), .. }] if *id == attempt_id
        ),
        "{late:?}"
    );
    assert!(late.doubtful.is_empty(), "{late:?}");
    assert_eq!(
        facts(&restored, &attempt_id).await["d"]["restored_failed"],
        serde_json::Value::Null
    );
    let paid = restored
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(paid.refusal(), Some(&Refusal::AlreadyPaid), "{paid:?}");
    assert_eq!(w.rail.all_pay_calls().values().sum::<u64>(), 1);
}

#[tokio::test]
async fn test_reconcile_unrebuildable_restored_failure_holds_replacement_until_late_paid() {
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
    // Two eligible endpoints leave the destination, and so the journal entry, unrebuildable.
    let mut two = draft("1", w.clock.now_ms());
    if let paykit_lib::bodies::RequestDestination::Endpoints(endpoints) = &mut two.destination {
        endpoints.insert(
            crate::common::endpoint("btc-bitcoin-p2wpkh"),
            paykit_lib::PaymentEndpointPayload::new("bc1qrequest").unwrap(),
        );
    }
    let request = request_from(&mut shop, w.alice_id(), two).await;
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
    w.rail.settle(&attempt_id, false);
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
    let report = restored.reconcile().await.unwrap();
    assert_eq!(report.doubtful[0].attempts, [attempt_id], "{report:?}");
    assert!(restored.payments().await.unwrap().is_empty());
    assert_eq!(
        facts(&restored, &attempt_id).await["d"]["restored_failed"],
        serde_json::json!(true)
    );
    restored
        .end_reconcile(pubky_dispatch_client::app::UserConfirmed::new())
        .await
        .unwrap();

    // Standalone facts survive another byte-roundtrip. A vanished claim is no resolution and
    // cannot release the conservative global hold.
    let second = restored.backup().await.unwrap().to_bytes().unwrap();
    let second = paykit_sdk::PaykitBackup::from_bytes(&second).unwrap();
    drop(restored);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &second,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut restored).await;
    w.alice.dispatch().fail_next(Fault::Error {
        path: "claims".into(),
        code: pubky_dispatch_core::http::ErrorCode::NotFound,
        current: serde_json::Value::Null,
    });
    restored.reconcile().await.unwrap();
    assert_eq!(
        facts(&restored, &attempt_id).await["d"]["restored_failed"],
        serde_json::json!(true)
    );
    restored
        .end_reconcile(pubky_dispatch_client::app::UserConfirmed::new())
        .await
        .unwrap();

    let held = restored
        .pay_request_automatically(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            held.refusal(),
            Some(Refusal::RecoveryNeeded(
                paykit_sdk::RecoveryReason::PayerPassOwed
            ))
        ),
        "{held:?}"
    );
    assert_eq!(w.rail.all_pay_calls().values().sum::<u64>(), 1);

    w.rail.complete_after_failure(&attempt_id);
    restored.reconcile().await.unwrap();
    let paid = restored
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(paid.refusal(), Some(&Refusal::AlreadyPaid), "{paid:?}");
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().values().sum::<u64>(), 1);
}

/// A restored failure awaiting the user's resolution, with either a rebuildable entry or
/// standalone facts when `standalone` is true.
async fn restored_failure_for_resolution(
    standalone: bool,
    deadline: Option<u64>,
) -> (World, Paykit, RequestRef, AttemptId, [u8; 32]) {
    restored_failure_on(standalone, deadline, store()).await
}

async fn restored_failure_on(
    standalone: bool,
    deadline: Option<u64>,
    storage: Arc<dyn pubky_dispatch_client::store::StateStore>,
) -> (World, Paykit, RequestRef, AttemptId, [u8; 32]) {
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
    if let Some(deadline) = deadline {
        draft = draft.with_payment_deadline_ms(deadline);
    }
    if standalone {
        let paykit_lib::bodies::RequestDestination::Endpoints(endpoints) = &mut draft.destination
        else {
            panic!("the draft carries its own endpoints");
        };
        endpoints.insert(
            crate::common::endpoint("btc-bitcoin-p2wpkh"),
            paykit_lib::PaymentEndpointPayload::new("bc1qrequest").unwrap(),
        );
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
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    w.rail.settle(&attempt_id, false);
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut restored).await;
    restored.reconcile().await.unwrap();
    (w, restored, request, attempt_id, obligation)
}

#[tokio::test]
async fn test_reconcile_user_resolutions_clear_restored_failure_provenance() {
    for standalone in [false, true] {
        for resolution in [Resolution::Failed, Resolution::Done, Resolution::Unknown] {
            let (w, mut restored, request, attempt_id, obligation) =
                restored_failure_for_resolution(standalone, None).await;
            assert_eq!(
                facts(&restored, &attempt_id).await["d"]["restored_failed"],
                serde_json::json!(true),
                "standalone={standalone}, {resolution:?}"
            );
            if resolution == Resolution::Unknown {
                let orphan_after_s = restored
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
            }
            restored
                .resolve_attempt(
                    &obligation,
                    attempt_id,
                    resolution,
                    pubky_dispatch_client::app::UserConfirmed::new(),
                )
                .await
                .unwrap();
            assert_eq!(
                facts(&restored, &attempt_id).await["d"]["restored_failed"],
                serde_json::Value::Null,
                "standalone={standalone}, {resolution:?}"
            );
            if !standalone {
                assert_eq!(stage(&restored, &attempt_id).await, Stage::Finished);
            }
            restored
                .end_reconcile(pubky_dispatch_client::app::UserConfirmed::new())
                .await
                .unwrap();
            match resolution {
                Resolution::Failed => {
                    let replacement = restored
                        .pay_request(&request, PayOptions::default())
                        .await
                        .outcome
                        .unwrap();
                    assert!(
                        matches!(replacement, PayOutcome::Paid { attempt_id: id, .. } if id != attempt_id),
                        "standalone={standalone}: {replacement:?}"
                    );
                }
                Resolution::Done => {
                    let paid = restored
                        .pay_request(&request, PayOptions::default())
                        .await
                        .outcome
                        .unwrap_err();
                    assert_eq!(paid.refusal(), Some(&Refusal::AlreadyPaid));
                }
                Resolution::Unknown => {
                    let held = restored
                        .pay_request_automatically(&request, PayOptions::default())
                        .await
                        .outcome;
                    assert!(held.is_err(), "standalone={standalone}: {held:?}");
                }
                _ => unreachable!("the test covers every current resolution"),
            }
        }
    }
}

#[tokio::test]
async fn test_reconcile_refused_user_resolution_keeps_standalone_failure_provenance() {
    let (w, mut restored, _request, attempt_id, obligation) =
        restored_failure_for_resolution(true, None).await;
    w.alice.dispatch().fail_next(Fault::Error {
        path: "/ops".into(),
        code: pubky_dispatch_core::http::ErrorCode::Conflict,
        current: serde_json::Value::Null,
    });
    let refused = restored
        .resolve_attempt(
            &obligation,
            attempt_id,
            Resolution::Done,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await;
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(
        facts(&restored, &attempt_id).await["d"]["restored_failed"],
        serde_json::json!(true)
    );
}

#[tokio::test]
async fn test_reconcile_accepted_standalone_resolution_clears_facts_only_afterward() {
    use pubky_dispatch_client::store::{Fault as StoreFault, FaultStore, StateStore};

    let base = store();
    let (w, restored, _request, attempt_id, obligation) =
        restored_failure_on(true, None, Arc::clone(&base)).await;
    let app_id = restored.app_id();
    drop(restored);
    let faulty = Arc::new(FaultStore::new(base, StoreFault::None));
    let mut restored = Paykit::load(
        w.env(&w.alice, Arc::clone(&faulty) as Arc<dyn StateStore>),
        PaykitConfig::default(),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut restored).await;
    faulty.fail_put_once(format!("p/paykit/jf/{}", attempt_id.to_text()).as_bytes());
    let crashed = restored
        .resolve_attempt(
            &obligation,
            attempt_id,
            Resolution::Done,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await;
    assert!(crashed.is_err(), "{crashed:?}");
    assert_eq!(
        facts(&restored, &attempt_id).await["d"]["restored_failed"],
        serde_json::json!(true)
    );
    let claim = restored
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        claim.view.attempt(&attempt_id.to_bytes()).unwrap().outcome,
        pubky_dispatch_core::claims::Outcome::Done
    );
}

#[tokio::test]
async fn test_reconcile_local_user_failure_finishes_entry_and_clears_facts() {
    let deadline = pubky_dispatch_client::testing::START_MS + crate::common::HOUR_MS;
    let (w, mut restored, _request, attempt_id, obligation) =
        restored_failure_for_resolution(false, Some(deadline)).await;
    // Once the dated claim is gone, the user's failed resolution has no Dispatch operation to
    // write: the finished entry and its cleared facts commit locally together.
    w.clock
        .advance_ms(31 * pubky_dispatch_core::records::DAY_MS);
    restored.app_mut().prune_claim_evidence().await.unwrap();
    restored
        .resolve_attempt(
            &obligation,
            attempt_id,
            Resolution::Failed,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    assert_eq!(stage(&restored, &attempt_id).await, Stage::Finished);
    assert_eq!(
        facts(&restored, &attempt_id).await["d"]["restored_failed"],
        serde_json::Value::Null
    );
}

#[tokio::test]
async fn test_reconcile_restored_failure_without_surviving_history_requires_confirmation() {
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
        panic!("expected an open attempt");
    };
    let backup = wallet.backup().await.unwrap();
    w.rail.settle(&attempt_id, false);
    let failed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            failed.as_slice(),
            [PayOutcome::Failed { attempt_id: id, .. }] if *id == attempt_id
        ),
        "{failed:?}"
    );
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
    let report = restored.reconcile().await.unwrap();
    assert_eq!(report.doubtful.len(), 1, "{report:?}");
    assert_eq!(report.doubtful[0].attempts, [attempt_id], "{report:?}");
    restored
        .end_reconcile(pubky_dispatch_client::app::UserConfirmed::new())
        .await
        .unwrap();

    let automatic = restored
        .pay_request_automatically(&request, PayOptions::default())
        .await
        .outcome;
    assert!(automatic.is_err(), "{automatic:?}");
    assert_eq!(w.rail.all_pay_calls().values().sum::<u64>(), 1);
    let held = restored
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let Some(Refusal::MayBePaid {
        doubt: Some(doubt), ..
    }) = held.refusal()
    else {
        panic!("{held:?}");
    };
    assert_eq!(doubt.restored, vec![attempt_id], "{doubt:?}");
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().values().sum::<u64>(), 1);

    w.rail.complete_after_failure(&attempt_id);
    let paid = restored
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(paid.refusal(), Some(&Refusal::AlreadyPaid), "{paid:?}");
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Paid { attempt_id: id, proof_msg_id: Some(_), .. }] if *id == attempt_id
        ),
        "{outcomes:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().values().sum::<u64>(), 1);
}

#[tokio::test]
async fn test_reconcile_current_device_failure_survives_without_a_restore() {
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(false),
    );
    let store = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&store)).await;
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
    let app_id = wallet.app_id();
    drop(wallet);
    w.rail.settle(&attempt_id, false);

    // A continuity reconcile finds the current device's claim without its local journal.
    let ns = pubky_dispatch_client::store::client_namespace(&app_id);
    let mut batch = WriteBatch::new();
    for prefix in ["p/paykit/j/", "p/paykit/jf/"] {
        batch
            .delete(
                &ns,
                format!("{prefix}{}", attempt_id.to_text()).into_bytes(),
            )
            .unwrap();
    }
    store.commit(batch).unwrap();
    let mut loaded = w
        .load_on_clock(&w.alice, store, app_id, Arc::clone(&w.clock))
        .await;
    crate::common::finish_listing(&mut loaded).await;
    let report = loaded.reconcile().await.unwrap();
    assert!(
        matches!(
            report.resolved.as_slice(),
            [PayOutcome::Failed { attempt_id: id, .. }] if *id == attempt_id
        ),
        "{report:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().values().sum::<u64>(), 1);
}

#[tokio::test]
async fn test_reconcile_unflagged_failed_claim_adds_no_history_lookup() {
    let w = World::new();
    let store = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&store)).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let pending @ PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected an open attempt");
    };
    wallet.acknowledge_payment_outcome(&pending).await.unwrap();
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let app_id = wallet.app_id();
    w.alice
        .dispatch()
        .fail_attempt(obligation, attempt_id.to_bytes(), app_id);
    drop(wallet);

    // With no restored provenance, an already failed claim needs no method answer at all.
    let ns = pubky_dispatch_client::store::client_namespace(&app_id);
    let mut batch = WriteBatch::new();
    for prefix in ["p/paykit/j/", "p/paykit/jf/"] {
        batch
            .delete(
                &ns,
                format!("{prefix}{}", attempt_id.to_text()).into_bytes(),
            )
            .unwrap();
    }
    store.commit(batch).unwrap();
    let mut loaded = w
        .load_on_clock(&w.alice, store, app_id, Arc::clone(&w.clock))
        .await;
    crate::common::finish_listing(&mut loaded).await;
    w.rail.set_lookup_refused(&attempt_id, true);
    let report = loaded.reconcile().await.unwrap();
    assert!(report.resolved.is_empty(), "{report:?}");
    assert!(report.doubtful.is_empty(), "{report:?}");
}

#[tokio::test]
async fn test_resume_restored_failed_attempt_uses_paid_history_that_does_not_survive_restore() {
    let (w, mut restored, request, attempt_id) = restored_attempt_with_history(false, true).await;
    w.rail.settle(&attempt_id, true);

    let error = restored
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(error.refusal(), Some(&Refusal::AlreadyPaid), "{error:?}");
    let payments = restored.payments().await.unwrap();
    assert_eq!(payments.len(), 1, "{payments:?}");
    assert!(payments[0].paid_by_method, "{payments:?}");
    assert!(payments[0].restored, "{payments:?}");
    assert_eq!(payments[0].stage, Stage::RailPaid, "{payments:?}");
    let outcomes = restored.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Paid { attempt_id: id, proof_msg_id: Some(_), .. }] if *id == attempt_id
        ),
        "{outcomes:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().values().sum::<u64>(), 1);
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
    assert_eq!(w.rail.all_pay_calls().values().sum::<u64>(), 1);
}

#[tokio::test]
async fn test_resume_restored_user_failure_allows_replacement_without_pending_history() {
    for forgotten in [false, true] {
        let (w, mut restored, request, attempt_id) =
            restored_attempt_with_history(false, true).await;
        if forgotten {
            w.rail.forget_history(&attempt_id);
        } else {
            w.rail.settle(&attempt_id, false);
        }

        let replacement = restored
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap();
        assert!(
            matches!(replacement, PayOutcome::Paid { attempt_id: id, .. } if id != attempt_id),
            "forgotten={forgotten}: {replacement:?}"
        );
        assert_eq!(w.rail.all_pay_calls().values().sum::<u64>(), 2);
    }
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
async fn test_resume_restored_first_call_refusal_completes_and_allows_replacement() {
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
    w.rail.next(Behaviour::Refuse);
    // Crash with the first-call refusal journaled but its outcome write unanswered.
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
    let attempt_id = wallet.payments().await.unwrap()[0].attempt_id;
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
    assert_eq!(stage(&restored, &attempt_id).await, Stage::RailFailed);
    let report = restored.reconcile().await.unwrap();
    assert!(
        matches!(
            report.resolved.as_slice(),
            [PayOutcome::Failed { attempt_id: id, reason, .. }]
                if *id == attempt_id && reason == "Paykit spec 7.2: no payment started"
        ),
        "{report:?}"
    );
    assert_eq!(stage(&restored, &attempt_id).await, Stage::Finished);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_pay_calls().values().sum::<u64>(), 1);
    assert!(w.rail.all_executions().is_empty());

    // No handoff and no payment-method history leave no duplicate doubt.
    restored
        .end_reconcile(pubky_dispatch_client::app::UserConfirmed::new())
        .await
        .unwrap();
    let replacement = restored
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(
        matches!(replacement, PayOutcome::Paid { attempt_id: id, .. } if id != attempt_id),
        "{replacement:?}"
    );
    assert_eq!(w.rail.all_pay_calls().values().sum::<u64>(), 2);
}

#[tokio::test]
async fn test_resume_restored_method_failure_allows_replacement_without_pending_history() {
    for forgotten in [false, true] {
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
            panic!("expected an open attempt");
        };
        w.rail.settle(&attempt_id, false);
        let failed = wallet.resume_payments().await.unwrap();
        assert!(
            matches!(failed.as_slice(), [PayOutcome::Failed { .. }]),
            "{failed:?}"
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
        crate::common::finish_listing(&mut restored).await;
        restored.reconcile().await.unwrap();
        restored
            .end_reconcile(pubky_dispatch_client::app::UserConfirmed::new())
            .await
            .unwrap();
        if forgotten {
            w.rail.forget_history(&attempt_id);
        }

        let replacement = restored
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap();
        assert!(
            matches!(replacement, PayOutcome::Paid { attempt_id: id, .. } if id != attempt_id),
            "forgotten={forgotten}: {replacement:?}"
        );
        assert_eq!(w.rail.all_pay_calls().values().sum::<u64>(), 2);
    }
}

#[tokio::test]
async fn test_resume_keeps_the_methods_proof_over_a_replayed_resolution() {
    // The user's resolution of the second payment as failed timed out and is kept, and the
    // resume's first flush can't send it either. The method's history then shows both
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
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Paid { attempt_id, .. }] if *attempt_id == first
        ),
        "{outcomes:?}"
    );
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
    // At the next resume the first flush fails too, and the first payment's write sends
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
    // The copy from while it was in flight, written back as a kept batch would.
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
    for _ in 0..4 {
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
            shop.set_list_endpoints(
                [(
                    crate::common::endpoint("btc-lightning-bolt12"),
                    paykit_lib::PaymentEndpointPayload::new("lno1test").unwrap(),
                )]
                .into_iter()
                .collect(),
            )
            .await
            .unwrap();
            shop.publish_list_to(w.alice_id()).await.unwrap();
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
        fn verify<'a>(
            &'a self,
            check: paykit_sdk::rail::ProofCheck,
        ) -> pubky_dispatch_client::transport::BoxFuture<
            'a,
            Result<Option<u64>, paykit_sdk::RailError>,
        > {
            self.inner.verify(check)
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
