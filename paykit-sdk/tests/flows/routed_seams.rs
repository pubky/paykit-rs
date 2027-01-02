//! Additive routed-execution seams (Paykit spec 7.2, 8.2, 8.3; Dispatch spec 10.2):
//!
//! 1. Per-attempt `orphan_after_s` override (`PayOptions::with_orphan_after_s`).
//! 2. Staged commit / funding handoff (`pay_*_staged`, `fund_staged_attempt`,
//!    `fail_staged_attempt`).
//! 3. Executor pre-execution context and authorization hook (`pay_under_allowance_with`,
//!    `pay_period_under_allowance_with`, `pay_under_allowance_staged`).

use std::sync::{Arc, Mutex};

use paykit_lib::allowances::AllowanceTerms;
use paykit_lib::bodies::RequestDestination;
use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::periods::{AnchoredRule, PeriodRef, Recurrence, Unit};
use paykit_lib::{AttemptId, PaymentEndpointPayload};
use paykit_sdk::{
    orphan_floor_s, AppScopes, CommitOutcome, ExecutionMode, ExecutorContext, ExecutorDecision,
    ExecutorPayOptions, PayOptions, PayOutcome, PayeeStatus, PaykitError, Rail, Refusal,
    RequestDraft, RequestStatus, Stage, StagedAttempt, UnrequestedPayment,
};
use pubky_dispatch_client::app::{Collection as DispatchCollection, RecordTarget, UserConfirmed};
use pubky_dispatch_client::clock::Clock;
use serde_json::{json, Map, Value};

use crate::common::{
    btc, draft, endpoint, list_version, received_request, request_from, single_use_payload, World,
    HOUR_MS,
};
use crate::request_destination::list_with;

fn allowance_terms(allowed_endpoints: Option<Vec<&str>>) -> AllowanceTerms {
    let allowed = allowed_endpoints
        .map(|ids| Value::Array(ids.into_iter().map(|s| Value::String(s.into())).collect()))
        .unwrap_or(Value::Null);
    AllowanceTerms::from_json(&json!({
        "asset": "btc",
        "lifetime_amount_limit": "100",
        "period_limits": [],
        "per_payment_amount": null,
        "active_from": null,
        "expires_at": null,
        "allowed_payment_endpoint_identifiers": allowed
    }))
    .unwrap()
}

async fn setup_allowance(
    terms: AllowanceTerms,
) -> (World, paykit_sdk::Paykit, paykit_sdk::Paykit, [u8; 32]) {
    let world = World::new();
    let mut payer = Box::pin(world.join(
        &world.alice,
        "wallet",
        AppScopes::new().allowance_execute().build().unwrap(),
    ))
    .await;
    let mut shop = Box::pin(world.join(
        &world.bob,
        "shop",
        AppScopes::new().allowance().request().build().unwrap(),
    ))
    .await;
    payer.app_mut().invite(&shop.identity()).await.unwrap();
    shop.app_mut().invite(&payer.identity()).await.unwrap();
    let _proposal =
        Box::pin(payer.propose_executable_allowance(shop.identity(), terms, UserConfirmed::new()))
            .await
            .unwrap();
    Box::pin(shop.receive(None)).await.unwrap();
    let offer = shop.allowances().await.unwrap().entries.pop().unwrap();
    Box::pin(shop.accept_allowance(&offer.record))
        .await
        .unwrap();
    Box::pin(payer.receive(None)).await.unwrap();
    let accepted = payer.allowances().await.unwrap().entries.pop().unwrap();
    let key = accepted.record;
    // Grant executor authority so automatic payments can execute.
    Box::pin(payer.resume_allowance_executor(&key))
        .await
        .unwrap();
    world.rail.set_history_payer(payer.identity());
    (world, payer, shop, key)
}

#[tokio::test]
async fn test_orphan_after_override_writes_custom_horizon_on_claim() {
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "0.01").await;

    // Multi-day horizon (7 days, e.g. reverse swap / VHTLC) above the rail's default floor.
    let custom_orphan_s = 7 * 86_400;
    assert!(custom_orphan_s > orphan_floor_s(&w.rail.declaration()));

    let outcome = wallet
        .pay_request(
            &request,
            PayOptions::default().with_orphan_after_s(custom_orphan_s),
        )
        .await
        .outcome
        .unwrap();
    let PayOutcome::Paid { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };
    let payment = wallet
        .payments()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.attempt_id == attempt_id)
        .unwrap();
    let claim = wallet
        .app_mut()
        .read_claim(&payment.obligation)
        .await
        .unwrap()
        .unwrap();
    let attempt = claim.view.attempt(&attempt_id.to_bytes()).unwrap();
    assert_eq!(attempt.orphan_after, custom_orphan_s);
}

#[tokio::test]
async fn test_orphan_after_override_below_rail_floor_is_refused() {
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "0.01").await;

    let floor = orphan_floor_s(&w.rail.declaration());
    let err = wallet
        .pay_request(
            &request,
            PayOptions::default().with_orphan_after_s(floor - 1),
        )
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(err, PaykitError::Lib(paykit_lib::Error::Validation(_))),
        "{err:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    assert!(wallet.payments().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_staged_commit_proceed_verifies_attempt_before_commit_and_funds() {
    let w = World::new();
    let (mut wallet, mut shop, request) = received_request(&w, "0.02").await;

    let custom_orphan_s = 3 * 86_400;
    let seen: Arc<Mutex<Option<StagedAttempt>>> = Arc::new(Mutex::new(None));
    let seen_cb = Arc::clone(&seen);
    let rail = Arc::clone(&w.rail);

    let outcome = wallet
        .pay_request_staged(
            &request,
            PayOptions::default().with_orphan_after_s(custom_orphan_s),
            move |staged| async move {
                // Rail must not have been called yet during commit.
                assert!(rail.all_executions().is_empty());
                assert_eq!(staged.orphan_after_s, custom_orphan_s);
                // Debug must redact sensitive payload and payment_reference.
                let dbg = format!("{staged:?}");
                assert!(!dbg.contains(staged.payload.as_str()), "{dbg}");
                if let Some(ref reference) = staged.payment_reference {
                    assert!(!dbg.contains(reference.as_str()), "{dbg}");
                }
                *seen_cb.lock().unwrap() = Some(staged);
                CommitOutcome::Proceed
            },
        )
        .await
        .outcome
        .unwrap();

    let PayOutcome::Paid { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };
    let staged = seen.lock().unwrap().clone().expect("commit ran");
    assert_eq!(staged.attempt_id, attempt_id);
    assert_eq!(w.rail.executions(&attempt_id), 1);

    // Payee receives acceptance and proof after funding.
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1);
    assert_eq!(sales[0].status, PayeeStatus::ProofReceived);
}

#[tokio::test]
async fn test_staged_commit_refused_fails_attempt_without_releasing_acceptance() {
    let w = World::new();
    let (mut wallet, mut shop, request) = received_request(&w, "0.03").await;

    let outcome = wallet
        .pay_request_staged(&request, PayOptions::default(), |_staged| async {
            CommitOutcome::Refused("liquidity_unavailable".into())
        })
        .await
        .outcome
        .unwrap();

    let PayOutcome::Failed {
        attempt_id, reason, ..
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!(reason, "liquidity_unavailable");
    assert_eq!(w.rail.executions(&attempt_id), 0);

    // Payee must never have received an acceptance for the refused commit.
    wallet.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1);
    assert_eq!(sales[0].status, PayeeStatus::Requested);

    // Request stays open and can be paid cleanly on a subsequent attempt.
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Open
    );
    let second = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(second, PayOutcome::Paid { .. }), "{second:?}");
}

#[tokio::test]
async fn test_staged_failure_without_a_text_is_told_as_it_is_kept() {
    // The host or its provider ends the attempt and gives no text, in the commit stage or later.
    // The outcome returned has the reason of the one kept, so the host can store and acknowledge
    // it.
    for refuses_at_once in [true, false] {
        let w = World::new();
        let (mut wallet, _shop, request) = received_request(&w, "0.03").await;
        let staged = wallet.pay_request_staged(&request, PayOptions::default(), |_| async move {
            if refuses_at_once {
                CommitOutcome::Refused(String::new())
            } else {
                CommitOutcome::Pending
            }
        });
        let mut outcome = staged.await.outcome.unwrap();
        if !refuses_at_once {
            let attempt = outcome.attempt_id();
            let failed = wallet.fail_staged_attempt(attempt, String::new());
            outcome = failed.await.unwrap();
        }
        let PayOutcome::Failed { reason, .. } = &outcome else {
            panic!("{outcome:?}");
        };
        assert!(!reason.is_empty());
        assert_eq!(
            wallet.payment_outcomes().await.unwrap(),
            [outcome.clone()],
            "refused at once: {refuses_at_once}"
        );
        wallet.acknowledge_payment_outcome(&outcome).await.unwrap();
        assert_eq!(wallet.payment_outcomes().await.unwrap(), []);
        assert_eq!(wallet.resume_payments().await.unwrap(), []);
    }
}

#[tokio::test]
async fn test_staged_commit_pending_holds_open_across_resume_then_fails_cleanly() {
    let w = World::new();
    let (mut wallet, mut shop, request) = received_request(&w, "0.04").await;

    let outcome = wallet
        .pay_request_staged(&request, PayOptions::default(), |_staged| async {
            CommitOutcome::Pending
        })
        .await
        .outcome
        .unwrap();
    let PayOutcome::Pending { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(w.rail.executions(&attempt_id), 0);

    // Journal reports Stage::Attempted with commit_pending = true.
    let view = wallet
        .payments()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.attempt_id == attempt_id)
        .unwrap();
    assert_eq!(view.stage, Stage::Attempted);
    assert!(view.commit_pending);

    // Payee must not see acceptance while commit is pending.
    wallet.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        PayeeStatus::Requested
    );

    // resume_payments must leave a commit_pending attempt open (not auto-fail it).
    let resumed = wallet.resume_payments().await.unwrap();
    assert_eq!(resumed.len(), 1);
    assert!(
        matches!(resumed[0], PayOutcome::Pending { attempt_id: id, .. } if id == attempt_id),
        "{resumed:?}"
    );
    assert_eq!(w.rail.executions(&attempt_id), 0);
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        PayeeStatus::Requested
    );

    // Once provider reports not_found, fail_staged_attempt closes it as failed without
    // releasing acceptance.
    let failed = wallet
        .fail_staged_attempt(attempt_id, "swap not_found".into())
        .await
        .unwrap();
    assert!(
        matches!(
            failed,
            PayOutcome::Failed {
                attempt_id: id,
                ref reason,
                ..
            } if id == attempt_id && reason == "swap not_found"
        ),
        "{failed:?}"
    );
    wallet.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        PayeeStatus::Requested
    );

    // Calling fail_staged_attempt again on the attempt that ended unfunded answers that it
    // is resolved.
    let again = wallet
        .fail_staged_attempt(attempt_id, "again".into())
        .await
        .unwrap();
    assert!(
        matches!(again, PayOutcome::Resolved { attempt_id: id, .. } if id == attempt_id),
        "{again:?}"
    );

    // Unknown attempt ID returns NotFound.
    let missing = wallet
        .fund_staged_attempt(AttemptId::from_bytes([99; 16]))
        .await
        .unwrap_err();
    assert_eq!(missing.refusal(), Some(&Refusal::NotFound));
}

#[tokio::test]
async fn test_staged_commit_pending_then_fund_staged_attempt_completes_payment() {
    let w = World::new();
    let (mut wallet, mut shop, request) = received_request(&w, "0.05").await;

    let outcome = wallet
        .pay_request_staged(
            &request,
            PayOptions::default().with_orphan_after_s(2 * 86_400),
            |_staged| async { CommitOutcome::Pending },
        )
        .await
        .outcome
        .unwrap();
    let PayOutcome::Pending { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(w.rail.executions(&attempt_id), 0);

    // Advance 20 minutes (past the normal 10-minute pre-handoff budget, but well within
    // the 2-day custom orphan_after horizon) and fund the confirmed staged swap.
    w.clock.advance_ms(20 * 60_000);
    let funded = wallet.fund_staged_attempt(attempt_id).await.unwrap();
    assert!(
        matches!(funded, PayOutcome::Paid { attempt_id: id, .. } if id == attempt_id),
        "{funded:?}"
    );
    assert_eq!(w.rail.executions(&attempt_id), 1);

    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1);
    assert_eq!(sales[0].status, PayeeStatus::ProofReceived);
}

const LIGHTNING: &str = "btc-lightning-bolt12";
const ONCHAIN: &str = "btc-bitcoin-p2wpkh";

/// A payment of 1 btc without a request to bob's list, to its endpoint `id`.
fn to_list(w: &World, id: &str) -> UnrequestedPayment {
    let options = PayOptions::default()
        .with_endpoint(endpoint(id))
        .with_orphan_after_s(2 * 86_400);
    UnrequestedPayment::new(w.bob_id(), btc("1")).with_options(options)
}

/// The wallet stages a payment to bob's list, to its endpoint `id`. Returns the attempt,
/// which waits.
async fn staged_to_list(w: &World, wallet: &mut paykit_sdk::Paykit, id: &str) -> AttemptId {
    let waiting = wallet
        .pay_without_request_staged(to_list(w, id), |_staged| async { CommitOutcome::Pending })
        .await
        .outcome
        .unwrap();
    assert!(matches!(waiting, PayOutcome::Pending { .. }), "{waiting:?}");
    waiting.attempt_id()
}

#[tokio::test]
async fn test_staged_payment_to_a_list_withdrawn_since_ends_failed() {
    // While a payment to a contact's private list waits for its funding, the contact withdraws
    // the list, and the wallet has received that, also where it could only hold the withdrawal
    // aside. The funding, and a resume, end the payment `failed`: nothing is paid (Paykit spec
    // 7.2 step 1, 8.4).
    for aside in [false, true] {
        for by_resume in [false, true] {
            Box::pin(withdrawn_while_waiting(aside, by_resume)).await;
        }
    }
}

async fn withdrawn_while_waiting(aside: bool, by_resume: bool) {
    let case = format!("held aside {aside}, at a resume {by_resume}");
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let to = [wallet.app_id()];
    w.list_to_alice(&mut shop, &to, list_version(1, 1)).await;
    wallet.receive(None).await.unwrap();
    let attempt = staged_to_list(&w, &mut wallet, LIGHTNING).await;

    if aside {
        // A record that doesn't read takes no newer list.
        let target = RecordTarget::new(
            DispatchCollection::new(
                Collection::PaymentLists.name(),
                Collection::PaymentLists.fixed_policy(),
            ),
            &natural_key::payment_list(&w.bob_id(), &shop.app_id()),
        );
        let written = wallet.app_mut().put_record(&target, b"{}", Vec::new());
        written.await.unwrap();
    }
    list_with(&w, &mut shop, &to, list_version(1, 2), &[]).await;
    wallet.receive(None).await.unwrap();
    let held = wallet.held_lists().await.unwrap();
    assert_eq!(held.len(), usize::from(aside), "{case}");

    if by_resume {
        let ended = wallet.resume_payments().await.unwrap();
        assert!(
            matches!(ended.as_slice(), [PayOutcome::Failed { attempt_id, .. }]
                if *attempt_id == attempt),
            "{case}: {ended:?}"
        );
    } else {
        let refused = wallet.fund_staged_attempt(attempt).await.unwrap_err();
        assert!(
            matches!(refused.refusal(), Some(Refusal::AttemptFailed(why))
                if matches!(**why, Refusal::Destination(_))),
            "{case}: {refused:?}"
        );
    }
    assert_eq!(w.rail.all_pay_calls().len(), 0, "{case}");
    assert_eq!(wallet.payments().await.unwrap()[0].stage, Stage::Finished);
}

/// Bob's identity moves to its next generation, his Dispatch the same.
pub(crate) fn next_generation(w: &World) {
    let old = w.homeserver.identity_doc(&w.bob_id()).unwrap();
    w.bob
        .sign_next(|body| {
            body.service_keys
                .push(pubky_dispatch_core::records::ServiceKeyEntry {
                    generation: old.generation(),
                    key: old.body().inbox.service_key,
                });
            body.generation = old.generation() + 1;
        })
        .unwrap();
}

#[tokio::test]
async fn test_staged_payment_to_a_list_withdrawn_in_a_generation_not_reached_goes_on() {
    // An app signs an empty list of a generation the payee's `identity.json` hasn't reached. A
    // number an app signs is no evidence of the identity's generation: that list plays no part,
    // as in the choice of a list to pay, and the payment that waits goes on (Paykit spec 7.2
    // step 1, 8.4; wire 4.13). Once the identity has reached it, it ends the wait.
    for reached in [false, true] {
        for by_resume in [false, true] {
            Box::pin(withdrawn_in_a_later_generation(reached, by_resume)).await;
        }
    }
}

async fn withdrawn_in_a_later_generation(reached: bool, by_resume: bool) {
    let case = format!("reached {reached}, at a resume {by_resume}");
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let to = [wallet.app_id()];
    w.list_to_alice(&mut shop, &to, list_version(1, 1)).await;
    wallet.receive(None).await.unwrap();
    let attempt = staged_to_list(&w, &mut wallet, LIGHTNING).await;
    list_with(&w, &mut shop, &to, list_version(2, 1), &[]).await;
    wallet.receive(None).await.unwrap();
    if reached {
        next_generation(&w);
        let copy = wallet.app_mut().identity_of(&w.bob_id(), true).await;
        assert_eq!(copy.unwrap().doc.generation(), 2, "{case}");
    }

    if by_resume {
        let resumed = wallet.resume_payments().await.unwrap();
        let ends = matches!(resumed.as_slice(), [PayOutcome::Failed { .. }]);
        let waits = matches!(resumed.as_slice(), [PayOutcome::Pending { .. }]);
        assert!(if reached { ends } else { waits }, "{case}: {resumed:?}");
    }
    if reached && !by_resume {
        let refused = wallet.fund_staged_attempt(attempt).await.unwrap_err();
        assert!(
            matches!(refused.refusal(), Some(Refusal::AttemptFailed(why))
                if matches!(**why, Refusal::Destination(_))),
            "{case}: {refused:?}"
        );
    }
    if reached {
        assert_eq!(wallet.payments().await.unwrap()[0].stage, Stage::Finished);
    } else {
        let funded = wallet.fund_staged_attempt(attempt).await.unwrap();
        assert!(
            matches!(funded, PayOutcome::Paid { .. }),
            "{case}: {funded:?}"
        );
    }
    let calls = u64::from(!reached);
    assert_eq!(w.rail.pay_calls(&attempt), calls, "{case}");
}

#[tokio::test]
async fn test_staged_payment_to_a_list_goes_on_under_a_newer_list() {
    // A newer list that isn't empty ends no wait, whether it offers the endpoint again, with
    // the same payload or another, or leaves it out: the payment goes where its attempt was
    // made to (Paykit spec 8.4).
    let offers = [
        vec![(LIGHTNING, "lno1reusable")],
        vec![(LIGHTNING, "lno1other")],
        vec![(ONCHAIN, "bc1qother")],
    ];
    for id in [LIGHTNING, ONCHAIN] {
        for offered in &offers {
            let w = World::new();
            let mut wallet = w.wallet("wallet").await;
            let mut shop = w.shop().await;
            let to = [wallet.app_id()];
            w.list_to_alice(&mut shop, &to, list_version(1, 1)).await;
            wallet.receive(None).await.unwrap();
            let attempt = staged_to_list(&w, &mut wallet, id).await;
            list_with(&w, &mut shop, &to, list_version(1, 2), offered).await;
            wallet.receive(None).await.unwrap();

            let waits = wallet.resume_payments().await.unwrap();
            assert!(
                matches!(waits.as_slice(), [PayOutcome::Pending { .. }]),
                "{id}, {offered:?}: {waits:?}"
            );
            let funded = wallet.fund_staged_attempt(attempt).await.unwrap();
            assert!(
                matches!(funded, PayOutcome::Paid { .. }),
                "{id}, {offered:?}: {funded:?}"
            );
            let single_use = single_use_payload(list_version(1, 1));
            let first = if id == LIGHTNING {
                "lno1reusable"
            } else {
                &single_use
            };
            assert_eq!(w.rail.paid_payload(&attempt).as_deref(), Some(first));
        }
    }
}

#[tokio::test]
async fn test_repeat_of_a_payment_to_a_list_withdrawn_since_not_made() {
    // The method says nothing of a payment it was handed, and would be asked again under the
    // same attempt. Once the contact withdrew the list it isn't: the first call may have paid,
    // so the attempt stays open, never `failed`. A newer list that isn't empty stops no
    // repeat, nor does an empty one of a generation the contact's identity hasn't reached
    // (Paykit spec 7.2, No second execution; 8.4; wire 4.13).
    let other: &[(&str, &str)] = &[(LIGHTNING, "lno1other")];
    for (version, offered) in [
        (list_version(1, 2), &[][..]),
        (list_version(1, 2), other),
        (list_version(2, 1), &[][..]),
    ] {
        let withdrawn = offered.is_empty() && version == list_version(1, 2);
        let w = World::new();
        w.rail.set_declaration(
            paykit_sdk::RailDeclaration::new(
                paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
                paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
            )
            .with_idempotent(true),
        );
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let to = [wallet.app_id()];
        w.list_to_alice(&mut shop, &to, list_version(1, 1)).await;
        wallet.receive(None).await.unwrap();
        w.rail.next(paykit_sdk::rail::Behaviour::Hang);
        let paid = wallet.pay_without_request(to_list(&w, LIGHTNING)).await;
        let attempt = paid.outcome.unwrap().attempt_id();

        list_with(&w, &mut shop, &to, version, offered).await;
        wallet.receive(None).await.unwrap();
        let resumed = wallet.resume_payments().await.unwrap();
        if withdrawn {
            assert!(
                matches!(resumed.as_slice(), [PayOutcome::Uncertain { attempt_id, .. }]
                    if *attempt_id == attempt),
                "{resumed:?}"
            );
            assert_ne!(wallet.payments().await.unwrap()[0].stage, Stage::Finished);
        }
        let calls = if withdrawn { 1 } else { 2 };
        assert_eq!(w.rail.pay_calls(&attempt), calls, "{resumed:?}");
    }
}

#[tokio::test]
async fn test_fund_staged_attempt_past_orphan_window_fails_without_paying() {
    let w = World::new();
    let (mut wallet, mut shop, request) = received_request(&w, "0.05").await;

    let floor = orphan_floor_s(&w.rail.declaration());
    let outcome = wallet
        .pay_request_staged(
            &request,
            PayOptions::default().with_orphan_after_s(floor),
            |_staged| async { CommitOutcome::Pending },
        )
        .await
        .outcome
        .unwrap();
    let PayOutcome::Pending { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };

    // Advance past orphan_after so funding can no longer complete before orphaning.
    w.clock.advance_ms(floor * 1000 + 60_000);
    let err = wallet.fund_staged_attempt(attempt_id).await.unwrap_err();
    assert!(
        matches!(err.refusal(), Some(Refusal::AttemptFailed(_))),
        "{err:?}"
    );
    assert_eq!(w.rail.executions(&attempt_id), 0);
    wallet.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        PayeeStatus::Requested
    );
}

#[tokio::test]
async fn test_executor_hook_receives_context_and_applies_overrides() {
    let (w, mut payer, mut shop, key) = setup_allowance(allowance_terms(Some(vec![
        "btc-lightning-bolt11",
        "btc-bitcoin-p2wpkh",
    ])))
    .await;

    let mut metadata = Map::new();
    metadata.insert("route_tag".into(), json!("secret-flow-42"));
    let mut endpoints = std::collections::BTreeMap::new();
    endpoints.insert(
        endpoint("btc-lightning-bolt11"),
        PaymentEndpointPayload::new("lnbc1hook").unwrap(),
    );
    endpoints.insert(
        endpoint("btc-bitcoin-p2wpkh"),
        PaymentEndpointPayload::new("bc1qhook").unwrap(),
    );
    let req_draft = RequestDraft::new(
        btc("10"),
        paykit_lib::PaymentReference::new("order-secret-ref").unwrap(),
        RequestDestination::Endpoints(endpoints),
    )
    .with_proposal_expires_at_ms(w.clock.now_ms() + 2 * HOUR_MS)
    .with_metadata(metadata.clone());
    let request = request_from(&mut shop, payer.identity(), req_draft).await;
    payer.receive(None).await.unwrap();

    let custom_orphan_s = 5 * 86_400;
    let seen_ctx: Arc<Mutex<Option<ExecutorContext>>> = Arc::new(Mutex::new(None));
    let seen_cb = Arc::clone(&seen_ctx);
    let expected_key = key;

    let outcome = payer
        .pay_under_allowance_with(&request, &key, move |ctx| async move {
            assert_eq!(ctx.mode, ExecutionMode::OneTimeAllowance);
            assert_eq!(ctx.period, None);
            assert_eq!(ctx.allowance_record_key, expected_key);
            assert_eq!(ctx.amount, btc("10"));
            assert_eq!(ctx.payment_reference, "order-secret-ref");
            assert_eq!(ctx.metadata, Some(metadata));
            // Debug must redact metadata and payment_reference.
            let dbg = format!("{ctx:?}");
            assert!(!dbg.contains("secret-flow-42"), "{dbg}");
            assert!(!dbg.contains("order-secret-ref"), "{dbg}");
            *seen_cb.lock().unwrap() = Some(ctx);
            ExecutorDecision::Allow(
                ExecutorPayOptions::default()
                    .with_endpoint(endpoint("btc-bitcoin-p2wpkh"))
                    .with_orphan_after_s(custom_orphan_s),
            )
        })
        .await
        .outcome
        .unwrap();

    let PayOutcome::Paid { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert!(seen_ctx.lock().unwrap().is_some());
    let payment = payer
        .payments()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.attempt_id == attempt_id)
        .unwrap();
    assert_eq!(payment.endpoint_id, endpoint("btc-bitcoin-p2wpkh"));
    let claim = payer
        .app_mut()
        .read_claim(&payment.obligation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        claim
            .view
            .attempt(&attempt_id.to_bytes())
            .unwrap()
            .orphan_after,
        custom_orphan_s
    );
}

#[tokio::test]
async fn test_executor_hook_refuse_blocks_auto_pay_but_leaves_manual_payment_open() {
    let (w, mut payer, mut shop, key) = setup_allowance(allowance_terms(None)).await;
    let request = request_from(&mut shop, payer.identity(), draft("15", w.clock.now_ms())).await;
    payer.receive(None).await.unwrap();

    let err = payer
        .pay_under_allowance_with(&request, &key, |_ctx| async {
            ExecutorDecision::Refuse("policy rejected route".into())
        })
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        err.refusal(),
        Some(&Refusal::NotAutomatic("policy rejected route".into()))
    );
    assert!(w.rail.all_executions().is_empty());
    assert!(payer.payments().await.unwrap().is_empty());

    // The request remains payable by hand.
    let manual = payer
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(manual, PayOutcome::Paid { .. }), "{manual:?}");
}

#[tokio::test]
async fn test_executor_hook_cannot_select_endpoint_outside_allowance_terms() {
    let (w, mut payer, mut shop, key) =
        setup_allowance(allowance_terms(Some(vec!["btc-lightning-bolt11"]))).await;
    let mut endpoints = std::collections::BTreeMap::new();
    endpoints.insert(
        endpoint("btc-lightning-bolt11"),
        PaymentEndpointPayload::new("lnbc1allowed").unwrap(),
    );
    endpoints.insert(
        endpoint("btc-bitcoin-p2wpkh"),
        PaymentEndpointPayload::new("bc1qdisallowed").unwrap(),
    );
    let req_draft = RequestDraft::new(
        btc("5"),
        paykit_lib::PaymentReference::new("ref-scope").unwrap(),
        RequestDestination::Endpoints(endpoints),
    )
    .with_proposal_expires_at_ms(w.clock.now_ms() + 2 * HOUR_MS);
    let request = request_from(&mut shop, payer.identity(), req_draft).await;
    payer.receive(None).await.unwrap();

    // Hook attempts to override to an endpoint disallowed by the Allowance terms.
    let err = payer
        .pay_under_allowance_with(&request, &key, |_ctx| async {
            ExecutorDecision::Allow(
                ExecutorPayOptions::default().with_endpoint(endpoint("btc-bitcoin-p2wpkh")),
            )
        })
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(err.refusal(), Some(Refusal::NoDestination(_))),
        "{err:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_executor_period_hook_receives_period_context_and_supports_refuse_and_allow() {
    let (w, mut payer, mut shop, key) = setup_allowance(allowance_terms(None)).await;
    let start = w.clock.now_ms() / 1_000 * 1_000;
    let schedule = Recurrence::new(
        AnchoredRule::new(start, 1, Unit::Hour).unwrap(),
        start,
        None,
    )
    .unwrap();
    let period = PeriodRef::from(schedule.periods(1).unwrap()[0]);
    let request = request_from(
        &mut shop,
        payer.identity(),
        draft("20", start).with_recurrence(schedule),
    )
    .await;
    payer.receive(None).await.unwrap();
    payer
        .accept_subscription_under_allowance(&request, &key)
        .await
        .unwrap();
    shop.receive(None).await.unwrap();

    // First, hook refuses the Billing Period.
    let refused = payer
        .pay_period_under_allowance_with(&request, &period, move |ctx| async move {
            assert_eq!(ctx.mode, ExecutionMode::BillingPeriodAllowance);
            assert_eq!(ctx.period, Some(period));
            ExecutorDecision::Refuse("fee cap exceeded".into())
        })
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::NotAutomatic("fee cap exceeded".into()))
    );
    assert!(w.rail.all_executions().is_empty());

    // Next, hook allows with a custom orphan_after_s and staged commit proceeds.
    let custom_orphan_s = 4 * 86_400;
    let paid = payer
        .pay_period_under_allowance_staged(
            &request,
            &period,
            move |ctx| async move {
                assert_eq!(ctx.mode, ExecutionMode::BillingPeriodAllowance);
                assert_eq!(ctx.period, Some(period));
                ExecutorDecision::Allow(
                    ExecutorPayOptions::default().with_orphan_after_s(custom_orphan_s),
                )
            },
            move |staged| async move {
                assert_eq!(staged.orphan_after_s, custom_orphan_s);
                CommitOutcome::Proceed
            },
        )
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
}

#[tokio::test]
async fn test_fund_staged_attempt_preserves_commit_pending_across_hold_and_retries() {
    let w = World::new();
    let mut wallet = w
        .join(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
        )
        .await;
    let mut shop = w.shop().await;
    wallet.app_mut().invite(&shop.identity()).await.unwrap();
    shop.app_mut().invite(&wallet.identity()).await.unwrap();
    let request = request_from(&mut shop, w.alice_id(), draft("0.06", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();

    let outcome = wallet
        .pay_request_staged(
            &request,
            PayOptions::default().with_orphan_after_s(2 * 86_400),
            |_staged| async { CommitOutcome::Pending },
        )
        .await
        .outcome
        .unwrap();
    let PayOutcome::Pending { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };

    // Block the payee after the commit so `final_payment_check` returns `FinalCheck::Hold`.
    wallet.block(&shop.identity()).await.unwrap();
    let held = wallet.fund_staged_attempt(attempt_id).await.unwrap();
    assert!(
        matches!(held, PayOutcome::Pending { attempt_id: id, .. } if id == attempt_id),
        "{held:?}"
    );
    assert_eq!(w.rail.executions(&attempt_id), 0);

    // `commit_pending` must remain set on disk so `resume_payments` does not auto-fail it.
    let view = wallet
        .payments()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.attempt_id == attempt_id)
        .unwrap();
    assert_eq!(view.stage, Stage::Attempted);
    assert!(view.commit_pending);
    let resumed = wallet.resume_payments().await.unwrap();
    assert_eq!(resumed.len(), 1);
    assert!(
        matches!(resumed[0], PayOutcome::Pending { attempt_id: id, .. } if id == attempt_id),
        "{resumed:?}"
    );

    // Once the hold clears, retrying `fund_staged_attempt` funds and finishes the payment.
    wallet.unblock(&shop.identity()).await.unwrap();
    let funded = wallet.fund_staged_attempt(attempt_id).await.unwrap();
    assert!(
        matches!(funded, PayOutcome::Paid { attempt_id: id, .. } if id == attempt_id),
        "{funded:?}"
    );
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_fund_staged_attempt_retains_blocked_payee_confirmation() {
    let w = World::new();
    let mut wallet = w
        .join(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
        )
        .await;
    let mut shop = w.shop().await;
    wallet.app_mut().invite(&shop.identity()).await.unwrap();
    shop.app_mut().invite(&wallet.identity()).await.unwrap();
    let request = request_from(&mut shop, w.alice_id(), draft("0.07", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();

    wallet.block(&shop.identity()).await.unwrap();
    let err = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let Some(Refusal::Blocked { payment: shown }) = err.refusal() else {
        panic!("{err:?}");
    };
    let shown = (**shown).clone();

    // User explicitly confirms paying the blocked payee on the staged call, which returns Pending.
    let outcome = wallet
        .pay_request_staged(
            &request,
            PayOptions::default()
                .with_blocked_confirmed(shown)
                .with_orphan_after_s(2 * 86_400),
            |_staged| async { CommitOutcome::Pending },
        )
        .await
        .outcome
        .unwrap();
    let PayOutcome::Pending { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(w.rail.executions(&attempt_id), 0);

    // Deferred funding carries the attempt-bound confirmation and pays while still blocked.
    let funded = wallet.fund_staged_attempt(attempt_id).await.unwrap();
    assert!(
        matches!(funded, PayOutcome::Paid { attempt_id: id, .. } if id == attempt_id),
        "{funded:?}"
    );
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_executor_hook_not_invoked_when_allowance_limit_or_window_fails() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let (w, mut payer, mut shop, key) = setup_allowance(allowance_terms(None)).await;

    // One-time request exceeding the 100 btc lifetime limit must fail before invoking the hook.
    let over = request_from(&mut shop, payer.identity(), draft("101", w.clock.now_ms())).await;
    payer.receive(None).await.unwrap();
    let called = Arc::new(AtomicBool::new(false));
    let called_cb = Arc::clone(&called);
    let err = payer
        .pay_under_allowance_with(&over, &key, move |_ctx| async move {
            called_cb.store(true, Ordering::SeqCst);
            ExecutorDecision::Allow(ExecutorPayOptions::default())
        })
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(err.refusal(), Some(Refusal::NotAutomatic(_))),
        "{err:?}"
    );
    assert!(
        !called.load(Ordering::SeqCst),
        "hook must not run when Allowance limits refuse"
    );

    // Same for a recurring Billing Period exceeding the lifetime limit.
    let start = w.clock.now_ms() / 1_000 * 1_000;
    let schedule = Recurrence::new(
        AnchoredRule::new(start, 1, Unit::Hour).unwrap(),
        start,
        None,
    )
    .unwrap();
    let period = PeriodRef::from(schedule.periods(1).unwrap()[0]);
    let recurring_over = request_from(
        &mut shop,
        payer.identity(),
        draft("101", start).with_recurrence(schedule),
    )
    .await;
    payer.receive(None).await.unwrap();
    payer
        .accept_subscription_under_allowance(&recurring_over, &key)
        .await
        .unwrap();
    shop.receive(None).await.unwrap();

    let called_period = Arc::new(AtomicBool::new(false));
    let called_period_cb = Arc::clone(&called_period);
    let err = payer
        .pay_period_under_allowance_with(&recurring_over, &period, move |_ctx| async move {
            called_period_cb.store(true, Ordering::SeqCst);
            ExecutorDecision::Allow(ExecutorPayOptions::default())
        })
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(err.refusal(), Some(Refusal::NotAutomatic(_))),
        "{err:?}"
    );
    assert!(
        !called_period.load(Ordering::SeqCst),
        "recurring hook must not run when Allowance limits refuse"
    );
}

#[tokio::test]
async fn test_executor_hook_allows_rounded_transfer_at_allowance_minimum() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let terms = AllowanceTerms::from_json(&json!({
        "asset": "btc",
        "lifetime_amount_limit": "1",
        "period_limits": [],
        "per_payment_amount": {
            "minimum": "0.00000001",
            "maximum": "1"
        },
        "active_from": null,
        "expires_at": null,
        "allowed_payment_endpoint_identifiers": null
    }))
    .unwrap();
    let (w, mut payer, mut shop, key) = setup_allowance(terms).await;

    // Request for 0.000000001 BTC rounds up to 0.00000001 BTC on an 8-digit BTC endpoint,
    // which satisfies the 0.00000001 BTC per-payment minimum (Paykit spec 7.2, 8.3).
    let req = request_from(
        &mut shop,
        payer.identity(),
        draft("0.000000001", w.clock.now_ms()),
    )
    .await;
    payer.receive(None).await.unwrap();

    let called = Arc::new(AtomicBool::new(false));
    let called_cb = Arc::clone(&called);
    let outcome = payer
        .pay_under_allowance_with(&req, &key, move |_ctx| async move {
            called_cb.store(true, Ordering::SeqCst);
            ExecutorDecision::Allow(ExecutorPayOptions::default())
        })
        .await
        .outcome
        .unwrap();
    assert!(
        called.load(Ordering::SeqCst),
        "hook must run when rounded transfer satisfies Allowance minimum"
    );
    let PayOutcome::Paid { attempt_id, .. } = outcome else {
        panic!("expected Paid, got {outcome:?}");
    };
    assert_eq!(
        w.rail.paid_amount(&attempt_id),
        Some(btc("0.00000001")),
        "rounded transfer amount must be paid"
    );
}

#[tokio::test]
async fn test_executor_hook_skips_authorization_when_rounded_transfer_exceeds_allowance() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let terms = AllowanceTerms::from_json(&json!({
        "asset": "btc",
        "lifetime_amount_limit": "0.000000005",
        "period_limits": [],
        "per_payment_amount": null,
        "active_from": null,
        "expires_at": null,
        "allowed_payment_endpoint_identifiers": null
    }))
    .unwrap();
    let (w, mut payer, mut shop, key) = setup_allowance(terms).await;

    // 0.000000001 BTC nominal fits under 0.000000005 BTC, but rounds up to 0.00000001 BTC
    // on an 8-digit BTC endpoint, which exceeds the lifetime cap.
    let one_time = request_from(
        &mut shop,
        payer.identity(),
        draft("0.000000001", w.clock.now_ms()),
    )
    .await;
    payer.receive(None).await.unwrap();

    let called = Arc::new(AtomicBool::new(false));
    let called_cb = Arc::clone(&called);
    let err = payer
        .pay_under_allowance_with(&one_time, &key, move |_ctx| async move {
            called_cb.store(true, Ordering::SeqCst);
            ExecutorDecision::Allow(ExecutorPayOptions::default())
        })
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(err.refusal(), Some(Refusal::NotAutomatic(_))),
        "{err:?}"
    );
    assert!(
        !called.load(Ordering::SeqCst),
        "one-time hook must not run when rounded transfer exceeds lifetime limit"
    );

    // Same for the staged one-time Allowance hook entrypoint.
    let staged_called = Arc::new(AtomicBool::new(false));
    let staged_called_cb = Arc::clone(&staged_called);
    let commit_called = Arc::new(AtomicBool::new(false));
    let commit_called_cb = Arc::clone(&commit_called);
    let err = payer
        .pay_under_allowance_staged(
            &one_time,
            &key,
            move |_ctx| async move {
                staged_called_cb.store(true, Ordering::SeqCst);
                ExecutorDecision::Allow(ExecutorPayOptions::default())
            },
            move |_staged| async move {
                commit_called_cb.store(true, Ordering::SeqCst);
                CommitOutcome::Proceed
            },
        )
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(err.refusal(), Some(Refusal::NotAutomatic(_))),
        "{err:?}"
    );
    assert!(!staged_called.load(Ordering::SeqCst));
    assert!(!commit_called.load(Ordering::SeqCst));

    // Same for a recurring Billing Period hook path.
    let start = w.clock.now_ms() / 1_000 * 1_000;
    let schedule = Recurrence::new(
        AnchoredRule::new(start, 1, Unit::Hour).unwrap(),
        start,
        None,
    )
    .unwrap();
    let period = PeriodRef::from(schedule.periods(1).unwrap()[0]);
    let recurring = request_from(
        &mut shop,
        payer.identity(),
        draft("0.000000001", start).with_recurrence(schedule),
    )
    .await;
    payer.receive(None).await.unwrap();
    payer
        .accept_subscription_under_allowance(&recurring, &key)
        .await
        .unwrap();
    shop.receive(None).await.unwrap();

    let called_period = Arc::new(AtomicBool::new(false));
    let called_period_cb = Arc::clone(&called_period);
    let err = payer
        .pay_period_under_allowance_with(&recurring, &period, move |_ctx| async move {
            called_period_cb.store(true, Ordering::SeqCst);
            ExecutorDecision::Allow(ExecutorPayOptions::default())
        })
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(err.refusal(), Some(Refusal::NotAutomatic(_))),
        "{err:?}"
    );
    assert!(
        !called_period.load(Ordering::SeqCst),
        "recurring hook must not run when rounded transfer exceeds lifetime limit"
    );
}

#[tokio::test]
async fn test_executor_hook_mixed_precision_endpoints_respect_rail_and_rounding() {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, Ordering};

    let terms = AllowanceTerms::from_json(&json!({
        "asset": "btc",
        "lifetime_amount_limit": "0.000000005",
        "period_limits": [],
        "per_payment_amount": null,
        "active_from": null,
        "expires_at": null,
        "allowed_payment_endpoint_identifiers": null
    }))
    .unwrap();
    let (w, mut payer, mut shop, key) = setup_allowance(terms).await;
    let p2tr = endpoint("btc-bitcoin-p2tr");
    let bolt11 = endpoint("btc-lightning-bolt11");
    w.rail.set_fraction_digits(p2tr.clone(), Some(8));
    w.rail.set_fraction_digits(bolt11.clone(), Some(11));

    let mut endpoints = BTreeMap::new();
    endpoints.insert(
        p2tr.clone(),
        PaymentEndpointPayload::new("bc1q-8digit").unwrap(),
    );
    endpoints.insert(
        bolt11.clone(),
        PaymentEndpointPayload::new("lnbc-11digit").unwrap(),
    );
    let req = request_from(
        &mut shop,
        payer.identity(),
        RequestDraft::new(
            btc("0.000000001"),
            paykit_lib::PaymentReference::new("ref-mixed").unwrap(),
            RequestDestination::Endpoints(endpoints),
        )
        .with_proposal_expires_at_ms(w.clock.now_ms() + HOUR_MS),
    )
    .await;
    payer.receive(None).await.unwrap();

    // When the rail only supports the 8-digit endpoint, no payable candidate fits the cap
    // so authorization must be skipped.
    w.rail.set_endpoint_identifiers(vec![p2tr.clone()]);
    let called_unpayable = Arc::new(AtomicBool::new(false));
    let called_unpayable_cb = Arc::clone(&called_unpayable);
    let err = payer
        .pay_under_allowance_with(&req, &key, move |_ctx| async move {
            called_unpayable_cb.store(true, Ordering::SeqCst);
            ExecutorDecision::Allow(ExecutorPayOptions::default())
        })
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(err.refusal(), Some(Refusal::NotAutomatic(_))),
        "{err:?}"
    );
    assert!(!called_unpayable.load(Ordering::SeqCst));

    // Once the rail also supports the 11-digit endpoint (which transfers 0.000000001 BTC),
    // the hook runs and can select it to pay within the 0.000000005 BTC cap.
    w.rail.set_endpoint_identifiers(vec![p2tr, bolt11.clone()]);
    let called_payable = Arc::new(AtomicBool::new(false));
    let called_payable_cb = Arc::clone(&called_payable);
    let choose = bolt11.clone();
    let outcome = payer
        .pay_under_allowance_with(&req, &key, move |_ctx| async move {
            called_payable_cb.store(true, Ordering::SeqCst);
            ExecutorDecision::Allow(ExecutorPayOptions::default().with_endpoint(choose))
        })
        .await
        .outcome
        .unwrap();
    assert!(called_payable.load(Ordering::SeqCst));
    let PayOutcome::Paid { attempt_id, .. } = outcome else {
        panic!("expected Paid, got {outcome:?}");
    };
    assert_eq!(w.rail.paid_amount(&attempt_id), Some(btc("0.000000001")));
}

#[tokio::test]
async fn test_executor_hook_skips_authorization_when_only_errored_endpoint_fits_cap() {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, Ordering};

    let terms = AllowanceTerms::from_json(&json!({
        "asset": "btc",
        "lifetime_amount_limit": "0.000000005",
        "period_limits": [],
        "per_payment_amount": null,
        "active_from": null,
        "expires_at": null,
        "allowed_payment_endpoint_identifiers": null
    }))
    .unwrap();
    let (w, mut payer, mut shop, key) = setup_allowance(terms).await;
    let p2tr = endpoint("btc-bitcoin-p2tr");
    let bolt11 = endpoint("btc-lightning-bolt11");
    w.rail.set_fraction_digits(p2tr.clone(), Some(8));
    w.rail.set_fraction_digits(bolt11.clone(), Some(11));

    // Mark the 8-digit endpoint payable and the 11-digit endpoint as errored in rail selection.
    let p2tr_sel = p2tr.clone();
    let bolt11_sel = bolt11.clone();
    w.rail.set_selection(move |candidates, _| {
        let mut payable = Vec::new();
        let mut sel_err = None;
        for c in candidates {
            if c.endpoint_id == p2tr_sel {
                payable.push(c.id);
            } else if c.endpoint_id == bolt11_sel {
                sel_err = Some(c.id);
            }
        }
        let mut selection = paykit_sdk::EndpointSelection::new(payable);
        if let Some(id) = sel_err {
            selection = selection.with_undecided(
                id,
                paykit_sdk::RailError::Unavailable("channel offline".into()),
            );
        }
        Ok(selection)
    });

    let mut endpoints = BTreeMap::new();
    endpoints.insert(
        p2tr,
        PaymentEndpointPayload::new("bc1q-8digit-payable").unwrap(),
    );
    endpoints.insert(
        bolt11,
        PaymentEndpointPayload::new("lnbc-11digit-errored").unwrap(),
    );
    let req = request_from(
        &mut shop,
        payer.identity(),
        RequestDraft::new(
            btc("0.000000001"),
            paykit_lib::PaymentReference::new("ref-errored-cand").unwrap(),
            RequestDestination::Endpoints(endpoints),
        )
        .with_proposal_expires_at_ms(w.clock.now_ms() + HOUR_MS),
    )
    .await;
    payer.receive(None).await.unwrap();

    let called = Arc::new(AtomicBool::new(false));
    let called_cb = Arc::clone(&called);
    let err = payer
        .pay_under_allowance_with(&req, &key, move |_ctx| async move {
            called_cb.store(true, Ordering::SeqCst);
            ExecutorDecision::Allow(ExecutorPayOptions::default())
        })
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(err.refusal(), Some(Refusal::NotAutomatic(_))),
        "{err:?}"
    );
    assert!(
        !called.load(Ordering::SeqCst),
        "hook must not run when only an errored rail candidate fits the cap"
    );
}

#[tokio::test]
async fn test_executor_hook_excludes_consumed_private_list_version_from_eligibility() {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, Ordering};

    let terms = AllowanceTerms::from_json(&json!({
        "asset": "btc",
        "lifetime_amount_limit": "0.000000005",
        "period_limits": [],
        "per_payment_amount": null,
        "active_from": null,
        "expires_at": null,
        "allowed_payment_endpoint_identifiers": null
    }))
    .unwrap();
    let world = World::new();
    let mut payer = Box::pin(world.join(
        &world.alice,
        "wallet",
        AppScopes::new().pay().allowance_execute().build().unwrap(),
    ))
    .await;
    let mut shop = Box::pin(world.join(
        &world.bob,
        "shop",
        AppScopes::new().allowance().request().build().unwrap(),
    ))
    .await;
    let mut shop_b = Box::pin(world.join(
        &world.bob,
        "shop_b",
        AppScopes::new().request().build().unwrap(),
    ))
    .await;
    payer.app_mut().invite(&shop.identity()).await.unwrap();
    shop.app_mut().invite(&payer.identity()).await.unwrap();
    shop_b.app_mut().invite(&payer.identity()).await.unwrap();

    let _proposal =
        Box::pin(payer.propose_executable_allowance(shop.identity(), terms, UserConfirmed::new()))
            .await
            .unwrap();
    Box::pin(shop.receive(None)).await.unwrap();
    let offer = shop.allowances().await.unwrap().entries.pop().unwrap();
    Box::pin(shop.accept_allowance(&offer.record))
        .await
        .unwrap();
    Box::pin(payer.receive(None)).await.unwrap();
    let key = payer
        .allowances()
        .await
        .unwrap()
        .entries
        .pop()
        .unwrap()
        .record;
    Box::pin(payer.resume_allowance_executor(&key))
        .await
        .unwrap();
    world.rail.set_history_payer(payer.identity());

    let p2wpkh = endpoint("btc-bitcoin-p2wpkh");
    let p2tr = endpoint("btc-bitcoin-p2tr");
    let bolt11 = endpoint("btc-lightning-bolt11");
    world.rail.set_fraction_digits(p2wpkh.clone(), Some(8));
    world.rail.set_fraction_digits(p2tr.clone(), Some(8));
    world.rail.set_fraction_digits(bolt11.clone(), Some(11));

    // App 1 (`shop`) publishes list version (0, 1) with a single-use endpoint and a
    // reusable 11-digit endpoint.
    let mut list_a = BTreeMap::new();
    list_a.insert(
        p2wpkh.clone(),
        paykit_lib::bodies::ListEndpoint {
            payload: PaymentEndpointPayload::new("bc1q-single-use").unwrap(),
            single_use: true,
        },
    );
    list_a.insert(
        bolt11,
        paykit_lib::bodies::ListEndpoint {
            payload: PaymentEndpointPayload::new("lnbc-reusable-11digit").unwrap(),
            single_use: false,
        },
    );
    let version = paykit_lib::ListVersion::new(1, 1).unwrap();
    world
        .list_to_alice_with(&mut shop, &[payer.app().app_id()], version, list_a)
        .await;

    // App 2 (`shop_b`) publishes a live list with only an 8-digit endpoint.
    let mut list_b = BTreeMap::new();
    list_b.insert(
        p2tr,
        paykit_lib::bodies::ListEndpoint {
            payload: PaymentEndpointPayload::new("bc1q-other-app-8digit").unwrap(),
            single_use: false,
        },
    );
    let body_b = paykit_lib::bodies::PrivatePaymentList {
        version,
        payment_endpoints: list_b,
        expires_at: world.clock.now_ms() + 30 * 24 * HOUR_MS,
    }
    .to_body()
    .unwrap();
    world.inject(
        &world.bob,
        "shop_b",
        &world.alice,
        &[payer.app().app_id()],
        "paykit.private_payment_list",
        Vec::new(),
        body_b,
    );
    payer.receive(None).await.unwrap();

    // Consume `shop`'s single-use endpoint, which consumes all of `shop`'s version (0, 1),
    // including its reusable 11-digit endpoint (Paykit spec 8.4).
    let paid = payer
        .pay_without_request(
            paykit_sdk::UnrequestedPayment::new(shop.identity(), btc("0.00000001")).with_options(
                PayOptions::default()
                    .with_list_app(shop.app().app_id())
                    .with_endpoint(p2wpkh),
            ),
        )
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");

    // Now send a request using the payee's Private Payment Lists (`RequestDestination::Any`).
    // Only `shop_b`'s 8-digit endpoint remains usable, rounding to 0.00000001 > 0.000000005.
    let req = request_from(
        &mut shop,
        payer.identity(),
        RequestDraft::new(
            btc("0.000000001"),
            paykit_lib::PaymentReference::new("ref-consumed-list").unwrap(),
            RequestDestination::Any,
        )
        .with_proposal_expires_at_ms(world.clock.now_ms() + HOUR_MS),
    )
    .await;
    payer.receive(None).await.unwrap();

    let called = Arc::new(AtomicBool::new(false));
    let called_cb = Arc::clone(&called);
    let err = payer
        .pay_under_allowance_with(&req, &key, move |_ctx| async move {
            called_cb.store(true, Ordering::SeqCst);
            ExecutorDecision::Allow(ExecutorPayOptions::default())
        })
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(err.refusal(), Some(Refusal::NotAutomatic(_))),
        "{err:?}"
    );
    assert!(
        !called.load(Ordering::SeqCst),
        "hook must not run when only a consumed private-list version fits the cap"
    );
}

#[tokio::test]
async fn test_executor_hook_skips_authorization_when_only_incompatible_transfer_fits_cap() {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, Ordering};

    let terms = AllowanceTerms::from_json(&json!({
        "asset": "btc",
        "lifetime_amount_limit": "0.000000005",
        "period_limits": [],
        "per_payment_amount": null,
        "active_from": null,
        "expires_at": null,
        "allowed_payment_endpoint_identifiers": null
    }))
    .unwrap();
    let (w, mut payer, mut shop, key) = setup_allowance(terms).await;
    let p2tr = endpoint("btc-bitcoin-p2tr");
    let bolt11 = endpoint("btc-lightning-bolt11");
    w.rail.set_fraction_digits(p2tr.clone(), Some(8));
    w.rail.set_fraction_digits(bolt11.clone(), Some(11));

    // 11-digit endpoint fixes its transfer at 0.000000002 BTC (incompatible with the
    // 0.000000001 BTC request); 8-digit endpoint is compatible but rounds to 0.00000001 BTC,
    // which exceeds the 0.000000005 BTC lifetime cap.
    let mut endpoints = BTreeMap::new();
    endpoints.insert(
        bolt11,
        PaymentEndpointPayload::new("lnbc-11digit?amount=0.000000002").unwrap(),
    );
    endpoints.insert(p2tr, PaymentEndpointPayload::new("bc1q-8digit").unwrap());

    // 1. One-time direct hook.
    let one_time = request_from(
        &mut shop,
        payer.identity(),
        RequestDraft::new(
            btc("0.000000001"),
            paykit_lib::PaymentReference::new("ref-incompat-1").unwrap(),
            RequestDestination::Endpoints(endpoints.clone()),
        )
        .with_proposal_expires_at_ms(w.clock.now_ms() + HOUR_MS),
    )
    .await;
    payer.receive(None).await.unwrap();

    let called = Arc::new(AtomicBool::new(false));
    let called_cb = Arc::clone(&called);
    let err = payer
        .pay_under_allowance_with(&one_time, &key, move |_ctx| async move {
            called_cb.store(true, Ordering::SeqCst);
            ExecutorDecision::Allow(ExecutorPayOptions::default())
        })
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(err.refusal(), Some(Refusal::NotAutomatic(_))),
        "{err:?}"
    );
    assert!(!called.load(Ordering::SeqCst));

    // 2. One-time staged hook.
    let called_staged = Arc::new(AtomicBool::new(false));
    let called_staged_cb = Arc::clone(&called_staged);
    let commit_called = Arc::new(AtomicBool::new(false));
    let commit_called_cb = Arc::clone(&commit_called);
    let err = payer
        .pay_under_allowance_staged(
            &one_time,
            &key,
            move |_ctx| async move {
                called_staged_cb.store(true, Ordering::SeqCst);
                ExecutorDecision::Allow(ExecutorPayOptions::default())
            },
            move |_staged| async move {
                commit_called_cb.store(true, Ordering::SeqCst);
                CommitOutcome::Proceed
            },
        )
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(err.refusal(), Some(Refusal::NotAutomatic(_))),
        "{err:?}"
    );
    assert!(!called_staged.load(Ordering::SeqCst));
    assert!(!commit_called.load(Ordering::SeqCst));

    // 3 & 4. Recurring Billing Period direct and staged hooks.
    let start = w.clock.now_ms() / 1_000 * 1_000;
    let schedule = Recurrence::new(
        AnchoredRule::new(start, 1, Unit::Hour).unwrap(),
        start,
        None,
    )
    .unwrap();
    let period = PeriodRef::from(schedule.periods(1).unwrap()[0]);
    let recurring = request_from(
        &mut shop,
        payer.identity(),
        RequestDraft::new(
            btc("0.000000001"),
            paykit_lib::PaymentReference::new("ref-incompat-period").unwrap(),
            RequestDestination::Endpoints(endpoints),
        )
        .with_proposal_expires_at_ms(start + HOUR_MS)
        .with_recurrence(schedule),
    )
    .await;
    payer.receive(None).await.unwrap();
    payer
        .accept_subscription_under_allowance(&recurring, &key)
        .await
        .unwrap();
    shop.receive(None).await.unwrap();

    let called_period = Arc::new(AtomicBool::new(false));
    let called_period_cb = Arc::clone(&called_period);
    let err = payer
        .pay_period_under_allowance_with(&recurring, &period, move |_ctx| async move {
            called_period_cb.store(true, Ordering::SeqCst);
            ExecutorDecision::Allow(ExecutorPayOptions::default())
        })
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(err.refusal(), Some(Refusal::NotAutomatic(_))),
        "{err:?}"
    );
    assert!(!called_period.load(Ordering::SeqCst));

    let called_period_staged = Arc::new(AtomicBool::new(false));
    let called_period_staged_cb = Arc::clone(&called_period_staged);
    let period_commit_called = Arc::new(AtomicBool::new(false));
    let period_commit_called_cb = Arc::clone(&period_commit_called);
    let err = payer
        .pay_period_under_allowance_staged(
            &recurring,
            &period,
            move |_ctx| async move {
                called_period_staged_cb.store(true, Ordering::SeqCst);
                ExecutorDecision::Allow(ExecutorPayOptions::default())
            },
            move |_staged| async move {
                period_commit_called_cb.store(true, Ordering::SeqCst);
                CommitOutcome::Proceed
            },
        )
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(err.refusal(), Some(Refusal::NotAutomatic(_))),
        "{err:?}"
    );
    assert!(!called_period_staged.load(Ordering::SeqCst));
    assert!(!period_commit_called.load(Ordering::SeqCst));
}

// ---------------------------------------------------------------------------------------
// The handoff window of an attempt that waits before its handoff (Paykit spec 7.2 step 1)

/// A payment of `draft` by hand, journaled waiting on a staged commit, with a two-day
/// `orphan_after`. Returns the wallet, the shop, the request and the attempt.
async fn waiting(
    w: &World,
    draft: RequestDraft,
) -> (
    paykit_sdk::Paykit,
    paykit_sdk::Paykit,
    paykit_sdk::RequestRef,
    AttemptId,
) {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft).await;
    wallet.receive(None).await.unwrap();
    let outcome = wallet
        .pay_request_staged(
            &request,
            PayOptions::default().with_orphan_after_s(2 * 86_400),
            |_staged| async { CommitOutcome::Pending },
        )
        .await
        .outcome
        .unwrap();
    let PayOutcome::Pending { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };
    (wallet, shop, request, attempt_id)
}

/// The payer record of `request` holds no acceptance and no proof: nothing was sent.
async fn no_acceptance(wallet: &mut paykit_sdk::Paykit, request: &paykit_sdk::RequestRef) {
    wallet.flush().await.unwrap();
    let value = crate::outcome_record::record_value(wallet, request)
        .await
        .unwrap();
    assert!(value["response"].is_null(), "{value}");
    assert!(value["proof"].is_null(), "{value}");
}

/// The shop cancels its one sent request, and the wallet receives the cancellation.
async fn shop_cancels(wallet: &mut paykit_sdk::Paykit, shop: &mut paykit_sdk::Paykit) {
    let record = shop.payee_activity().await.unwrap()[0].record;
    shop.cancel_sent_request(&record, None).await.unwrap();
    wallet.receive(None).await.unwrap();
}

fn attempt_failed_for(error: &PaykitError, why: &Refusal) -> bool {
    matches!(error.refusal(), Some(Refusal::AttemptFailed(inner)) if **inner == *why)
}

#[tokio::test]
async fn test_handoff_window_wait_ended_after_the_allowance_hands_off_once() {
    // (c): the attempt waits past the allowance before the handoff; another own app told to
    // pay meanwhile finds it open; told to go on, the wallet renews its view and pays once,
    // and only then does the payee see the acceptance.
    let w = World::new();
    let (mut wallet, mut shop, request, attempt_id) =
        waiting(&w, draft("0.08", w.clock.now_ms())).await;
    let mut phone = w.wallet("phone").await;
    phone.receive(None).await.unwrap();
    let other = phone
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(other.refusal().is_some(), "{other:?}");
    assert!(w.rail.all_executions().is_empty());
    no_acceptance(&mut wallet, &request).await;
    w.clock.advance_ms(20 * 60_000);
    let funded = wallet.fund_staged_attempt(attempt_id).await.unwrap();
    assert!(
        matches!(funded, PayOutcome::Paid { attempt_id: id, .. } if id == attempt_id),
        "{funded:?}"
    );
    assert_eq!(w.rail.executions(&attempt_id), 1);
    assert_eq!(w.rail.all_executions().len(), 1);
    wallet.flush().await.unwrap();
    let value = crate::outcome_record::record_value(&mut wallet, &request)
        .await
        .unwrap();
    assert!(!value["response"].is_null(), "{value}");
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        PayeeStatus::ProofReceived
    );
}

#[tokio::test]
async fn test_handoff_window_wait_cancelled_before_going_on_written_failed() {
    // (g): the payee's cancellation reaches the wallet while the attempt waits, before the
    // allowance has passed: the handoff that ends the wait is never made.
    let w = World::new();
    let (mut wallet, mut shop, request, attempt_id) =
        waiting(&w, draft("0.09", w.clock.now_ms())).await;
    shop_cancels(&mut wallet, &mut shop).await;
    let refused = wallet.fund_staged_attempt(attempt_id).await.unwrap_err();
    assert!(
        attempt_failed_for(&refused, &Refusal::Cancelled),
        "{refused:?}"
    );
    assert_eq!(w.rail.executions(&attempt_id), 0);
    let view = wallet.payments().await.unwrap().remove(0);
    assert_eq!(view.stage, Stage::Finished);
    assert!(!view.commit_pending);
    no_acceptance(&mut wallet, &request).await;
}

#[tokio::test]
async fn test_handoff_window_wait_cancelled_written_failed_at_the_resume() {
    // (d): the wallet starts again after the allowance, and the cancellation has reached it:
    // the resume writes the waiting attempt `failed`, and nothing goes on.
    let w = World::new();
    let (mut wallet, mut shop, request, attempt_id) =
        waiting(&w, draft("0.10", w.clock.now_ms())).await;
    w.clock.advance_ms(20 * 60_000);
    shop_cancels(&mut wallet, &mut shop).await;
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Failed { attempt_id: id, .. }] if *id == attempt_id),
        "{resumed:?}"
    );
    let again = wallet.fund_staged_attempt(attempt_id).await.unwrap();
    assert!(resolved(&again, attempt_id), "{again:?}");
    assert_eq!(w.rail.executions(&attempt_id), 0);
    no_acceptance(&mut wallet, &request).await;
}

#[tokio::test]
async fn test_handoff_window_wait_past_the_payment_deadline_written_failed() {
    // (f): the request's payment deadline passes while the attempt waits: the payee would
    // credit nothing, so the funding pays nothing and writes the attempt `failed`.
    let w = World::new();
    let now = w.clock.now_ms();
    let (mut wallet, _, request, attempt_id) = waiting(
        &w,
        draft("0.11", now).with_payment_deadline_ms(now + 30 * 60_000),
    )
    .await;
    w.clock.advance_ms(31 * 60_000);
    let refused = wallet.fund_staged_attempt(attempt_id).await.unwrap_err();
    assert!(
        attempt_failed_for(&refused, &Refusal::DeadlinePassed),
        "{refused:?}"
    );
    assert_eq!(w.rail.executions(&attempt_id), 0);
    no_acceptance(&mut wallet, &request).await;
}

#[tokio::test]
async fn test_handoff_window_wait_past_the_payment_deadline_written_failed_at_the_resume() {
    let w = World::new();
    let now = w.clock.now_ms();
    let (mut wallet, _, _, attempt_id) = waiting(
        &w,
        draft("0.12", now).with_payment_deadline_ms(now + 30 * 60_000),
    )
    .await;
    // Before the deadline the resume leaves it waiting.
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Pending { attempt_id: id, .. }] if *id == attempt_id),
        "{resumed:?}"
    );
    w.clock.advance_ms(31 * 60_000);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Failed { attempt_id: id, .. }] if *id == attempt_id),
        "{resumed:?}"
    );
    assert_eq!(w.rail.executions(&attempt_id), 0);
}

#[tokio::test]
async fn test_handoff_window_wait_past_the_proposal_expiry_hands_off() {
    // (j): a proposal expiry that passes after the `attempt` stops nothing; the payment
    // deadline hasn't passed, so the wait ends with the handoff.
    let w = World::new();
    let now = w.clock.now_ms();
    let (mut wallet, mut shop, _, attempt_id) = waiting(
        &w,
        draft("0.13", now)
            .with_proposal_expires_at_ms(now + 10 * 60_000)
            .with_payment_deadline_ms(now + 2 * HOUR_MS),
    )
    .await;
    w.clock.advance_ms(20 * 60_000);
    let funded = wallet.fund_staged_attempt(attempt_id).await.unwrap();
    assert!(
        matches!(funded, PayOutcome::Paid { attempt_id: id, .. } if id == attempt_id),
        "{funded:?}"
    );
    assert_eq!(w.rail.executions(&attempt_id), 1);
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        PayeeStatus::ProofReceived
    );
}

#[tokio::test]
async fn test_handoff_window_agreement_after_the_allowance_renews_the_view() {
    // The agreement comes after the allowance since the `attempt`: the wait ends on a view
    // renewed after it, so the handoff goes.
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "0.14").await;
    let clock = Arc::clone(&w.clock);
    let outcome = wallet
        .pay_request_staged(
            &request,
            PayOptions::default().with_orphan_after_s(2 * 86_400),
            move |_staged| async move {
                clock.advance_ms(20 * 60_000);
                CommitOutcome::Proceed
            },
        )
        .await
        .outcome
        .unwrap();
    let PayOutcome::Paid { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_handoff_window_agreement_after_the_payment_deadline_written_failed() {
    let w = World::new();
    let now = w.clock.now_ms();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(
        &mut shop,
        w.alice_id(),
        draft("0.15", now).with_payment_deadline_ms(now + 60_000),
    )
    .await;
    wallet.receive(None).await.unwrap();
    let clock = Arc::clone(&w.clock);
    let refused = wallet
        .pay_request_staged(
            &request,
            PayOptions::default().with_orphan_after_s(2 * 86_400),
            move |_staged| async move {
                clock.advance_ms(2 * 60_000);
                CommitOutcome::Proceed
            },
        )
        .await
        .outcome
        .unwrap_err();
    assert!(
        attempt_failed_for(&refused, &Refusal::DeadlinePassed),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    no_acceptance(&mut wallet, &request).await;
}

#[tokio::test]
async fn test_handoff_window_unknown_waiting_attempt_written_failed_on_its_claim() {
    // Another own app resolved the orphaned waiting attempt `unknown`: its owner, which
    // never handed it off, reports it `failed` on the claim.
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "0.16").await;
    let floor = orphan_floor_s(&w.rail.declaration());
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request_staged(
            &request,
            PayOptions::default().with_orphan_after_s(floor),
            |_staged| async { CommitOutcome::Pending },
        )
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let mut phone = w.wallet("phone").await;
    phone.receive(None).await.unwrap();
    w.clock.advance_ms(floor * 1000 + 60_000);
    phone
        .resolve_attempt(
            &obligation,
            attempt_id,
            paykit_sdk::Resolution::Unknown,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    let refused = wallet.fund_staged_attempt(attempt_id).await.unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::AttemptFailed(_))),
        "{refused:?}"
    );
    let claim = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        claim.view.attempt(&attempt_id.to_bytes()).unwrap().outcome,
        pubky_dispatch_core::claims::Outcome::Failed
    );
    assert_eq!(w.rail.executions(&attempt_id), 0);
}

#[tokio::test]
async fn test_handoff_window_ended_allowance_fails_the_waiting_attempt() {
    let (w, mut payer, mut shop, key) = setup_allowance(allowance_terms(None)).await;
    let request = request_from(&mut shop, payer.identity(), draft("60", w.clock.now_ms())).await;
    payer.receive(None).await.unwrap();
    let PayOutcome::Pending { attempt_id, .. } = payer
        .pay_under_allowance_staged(
            &request,
            &key,
            |_ctx| async { ExecutorDecision::Allow(ExecutorPayOptions::default()) },
            |_staged| async { CommitOutcome::Pending },
        )
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    payer.end_allowance(&key).await.unwrap();
    let resumed = payer.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Failed { attempt_id: id, .. }] if *id == attempt_id),
        "{resumed:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_handoff_window_waiting_attempt_past_its_deadline_frees_the_allowance() {
    // A waiting attempt past its payment deadline is written `failed` at the resume, which
    // frees its reservation: a second payment the reservation would have left over the
    // lifetime limit is made.
    let (w, mut payer, mut shop, key) = setup_allowance(allowance_terms(None)).await;
    let now = w.clock.now_ms();
    let first = request_from(
        &mut shop,
        payer.identity(),
        draft("60", now).with_payment_deadline_ms(now + 30 * 60_000),
    )
    .await;
    payer.receive(None).await.unwrap();
    let PayOutcome::Pending { attempt_id, .. } = payer
        .pay_under_allowance_staged(
            &first,
            &key,
            |_ctx| async {
                ExecutorDecision::Allow(
                    ExecutorPayOptions::default().with_orphan_after_s(2 * 86_400),
                )
            },
            |_staged| async { CommitOutcome::Pending },
        )
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    w.clock.advance_ms(31 * 60_000);
    let resumed = payer.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Failed { attempt_id: id, .. }] if *id == attempt_id),
        "{resumed:?}"
    );
    let second = request_from(&mut shop, payer.identity(), draft("60", w.clock.now_ms())).await;
    payer.receive(None).await.unwrap();
    let paid = payer
        .pay_under_allowance(&second, &key)
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.executions(&attempt_id), 0);
}

#[tokio::test]
async fn test_handoff_window_earlier_attempt_found_paid_ends_the_waiting_retry() {
    // An earlier attempt the method reported failed is found made while its retry waits:
    // the obligation is paid, and the retry is written `failed` without a call (Paykit spec
    // 7.1, No new attempt once paid).
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "0.17").await;
    w.rail.next(paykit_sdk::rail::Behaviour::Fail);
    let PayOutcome::Failed {
        attempt_id: first, ..
    } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("failed");
    };
    let PayOutcome::Pending {
        attempt_id: retry, ..
    } = wallet
        .pay_request_staged(
            &request,
            PayOptions::default().with_orphan_after_s(2 * 86_400),
            |_staged| async { CommitOutcome::Pending },
        )
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    w.rail.complete_after_failure(&first);
    let refused = wallet.fund_staged_attempt(retry).await.unwrap_err();
    assert!(
        attempt_failed_for(&refused, &Refusal::AlreadyPaid),
        "{refused:?}"
    );
    assert_eq!(w.rail.pay_calls(&retry), 0);
    assert_eq!(w.rail.executions(&first), 1);
}

#[tokio::test]
async fn test_handoff_window_kept_cancellation_not_yet_recorded_written_failed() {
    // The cancellation reached the wallet during the wait, but its placement in the record
    // was refused, and the record no longer reads: the kept stop ends the wait as the
    // record would (Paykit spec 8.1).
    let w = World::new();
    let (mut wallet, mut shop, request, attempt_id) =
        waiting(&w, draft("0.19", w.clock.now_ms())).await;
    let record = shop.payee_activity().await.unwrap()[0].record;
    shop.cancel_sent_request(&record, None).await.unwrap();
    refuse_batches(&w, 1);
    wallet.receive(None).await.unwrap();
    // Another own app writes a value over the record that doesn't read: the kept stop
    // still ends the wait.
    let mut phone = w.wallet("phone").await;
    crate::outcome_record::phone_writes(&mut phone, &request, Some(crate::outcome_record::INVALID))
        .await;
    let refused = wallet.fund_staged_attempt(attempt_id).await.unwrap_err();
    assert!(
        attempt_failed_for(&refused, &Refusal::Cancelled),
        "{refused:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
}

/// The next `n` batches alice's Dispatch is sent are refused.
fn refuse_batches(w: &World, n: usize) {
    for _ in 0..n {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
                current: Value::Null,
            });
    }
}

#[tokio::test]
async fn test_handoff_window_deadline_passed_by_service_time_alone_written_failed() {
    // The device clock stands before the payment deadline; the service time read with the
    // claim is past it.
    let w = World::new();
    let now = w.clock.now_ms();
    let store = crate::common::store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&store)).await;
    let app_id = wallet.app_id();
    let mut shop = w.shop().await;
    let request = request_from(
        &mut shop,
        w.alice_id(),
        draft("0.20", now).with_payment_deadline_ms(now + 60_000),
    )
    .await;
    wallet.receive(None).await.unwrap();
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request_staged(
            &request,
            PayOptions::default().with_orphan_after_s(2 * 86_400),
            |_staged| async { CommitOutcome::Pending },
        )
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    drop(wallet);
    w.clock.advance_ms(60_001);
    let mut wallet = w
        .load_on_clock(&w.alice, store, app_id, w.device_clock(now))
        .await;
    let refused = wallet.fund_staged_attempt(attempt_id).await.unwrap_err();
    assert!(
        attempt_failed_for(&refused, &Refusal::DeadlinePassed),
        "{refused:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
}

#[tokio::test]
async fn test_handoff_window_wait_ended_at_the_deadline_millisecond_hands_off() {
    let w = World::new();
    let now = w.clock.now_ms();
    let (mut wallet, _, _, attempt_id) = waiting(
        &w,
        draft("0.21", now).with_payment_deadline_ms(now + 30 * 60_000),
    )
    .await;
    w.clock.advance_ms(30 * 60_000);
    let funded = wallet.fund_staged_attempt(attempt_id).await.unwrap();
    assert!(matches!(funded, PayOutcome::Paid { .. }), "{funded:?}");
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

/// An automatic payment of `amount` under the Allowance, waiting on a staged commit.
async fn waiting_under_allowance(
    payer: &mut paykit_sdk::Paykit,
    shop: &mut paykit_sdk::Paykit,
    key: &[u8; 32],
    draft: RequestDraft,
) -> (paykit_sdk::RequestRef, AttemptId) {
    let request = request_from(shop, payer.identity(), draft).await;
    payer.receive(None).await.unwrap();
    let attempt_id = staged_under_allowance(payer, &request, key).await;
    (request, attempt_id)
}

/// `payer`'s automatic payment of `request` under the Allowance at `key`, staged and waiting
/// for its go-ahead.
async fn staged_under_allowance(
    payer: &mut paykit_sdk::Paykit,
    request: &paykit_sdk::RequestRef,
    key: &[u8; 32],
) -> AttemptId {
    let PayOutcome::Pending { attempt_id, .. } = payer
        .pay_under_allowance_staged(
            request,
            key,
            |_ctx| async {
                ExecutorDecision::Allow(
                    ExecutorPayOptions::default().with_orphan_after_s(2 * 86_400),
                )
            },
            |_staged| async { CommitOutcome::Pending },
        )
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    attempt_id
}

#[tokio::test]
async fn test_handoff_window_allowance_ended_by_another_app_fails_the_waiting_attempt() {
    let (w, mut payer, mut shop, key) = setup_allowance(allowance_terms(None)).await;
    let (_, attempt_id) =
        waiting_under_allowance(&mut payer, &mut shop, &key, draft("60", w.clock.now_ms())).await;
    let mut phone = Box::pin(w.join(
        &w.alice,
        "phone",
        AppScopes::new().allowance().build().unwrap(),
    ))
    .await;
    let record = phone
        .allowances()
        .await
        .unwrap()
        .entries
        .pop()
        .unwrap()
        .record;
    phone.end_allowance(&record).await.unwrap();
    let refused = payer.fund_staged_attempt(attempt_id).await.unwrap_err();
    assert!(
        attempt_failed_for(&refused, &Refusal::AllowanceEnded),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_handoff_window_manual_only_mark_fails_the_waiting_automatic_attempt() {
    // Another own app marks the request manual only while the automatic payment waits: no
    // automatic handoff can end the wait any more (Paykit spec 8.3).
    let (w, mut payer, mut shop, key) = setup_allowance(allowance_terms(None)).await;
    let (request, attempt_id) =
        waiting_under_allowance(&mut payer, &mut shop, &key, draft("60", w.clock.now_ms())).await;
    let mut phone = w.wallet("phone").await;
    phone.receive(None).await.unwrap();
    let mut value = crate::outcome_record::record_value(&mut phone, &request)
        .await
        .unwrap();
    value["manual_only"] = Value::Bool(true);
    let marked = serde_json::to_vec(&value).unwrap();
    crate::outcome_record::phone_writes(&mut phone, &request, Some(&marked)).await;
    let resumed = payer.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Failed { attempt_id: id, .. }] if *id == attempt_id),
        "{resumed:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_handoff_window_request_left_to_the_user_fails_the_waiting_automatic_attempt() {
    // Bob's request is dated a day ahead, and its automatic payment waits when a `missed`
    // item tells of entries that ended an hour before it was accepted. No hold covers it, but
    // it may be an old one sent again: no automatic handoff ends the wait any more (Paykit
    // spec 7.2), and the user may still pay it by hand.
    let (w, mut payer, _shop, key) = setup_allowance(allowance_terms(None)).await;
    let now = w.clock.now_ms();
    w.clock.set_ms(now + 24 * HOUR_MS);
    let body = json!({
        "amount": { "asset": "btc", "value": "60" },
        "payment_reference": "order-1",
        "proposal_expires_at": null,
        "payment_endpoints": { "btc-lightning-bolt11": "lnbc1invoice" }
    });
    let signed = w.sign_as(
        &w.bob,
        "shop",
        &w.alice,
        "paykit.payment_request",
        vec![],
        body.as_object().cloned().unwrap(),
    );
    w.clock.set_ms(now);
    w.deliver(&w.bob, "shop", &w.alice, &[payer.app_id()], &signed);
    payer.receive(None).await.unwrap();
    let request = paykit_sdk::RequestRef {
        payee: w.bob_id(),
        request_hash: signed.hash(),
    };
    let attempt_id = staged_under_allowance(&mut payer, &request, &key).await;
    w.alice
        .dispatch()
        .push_missed(1, now - 2 * HOUR_MS, now - HOUR_MS);
    crate::common::finish_listing(&mut payer).await;
    let view = payer.request(&request).await.unwrap();
    assert!(view.held.is_none(), "{view:?}");
    let refused = payer.fund_staged_attempt(attempt_id).await.unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::AttemptFailed(why))
            if crate::common::may_be_sent_again(why)),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    let paid = payer
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
}

#[tokio::test]
async fn test_handoff_window_automatic_window_passed_fails_the_waiting_period_payment() {
    let (w, mut payer, mut shop, key) = setup_allowance(allowance_terms(None)).await;
    let start = w.clock.now_ms() / 1_000 * 1_000;
    let schedule = Recurrence::new(
        AnchoredRule::new(start, 1, Unit::Hour).unwrap(),
        start,
        None,
    )
    .unwrap();
    let period = PeriodRef::from(schedule.periods(1).unwrap()[0]);
    let request = request_from(
        &mut shop,
        payer.identity(),
        draft("20", start).with_recurrence(schedule),
    )
    .await;
    payer.receive(None).await.unwrap();
    payer
        .accept_subscription_under_allowance(&request, &key)
        .await
        .unwrap();
    let PayOutcome::Pending { attempt_id, .. } = payer
        .pay_period_under_allowance_staged(
            &request,
            &period,
            |_ctx| async {
                ExecutorDecision::Allow(
                    ExecutorPayOptions::default().with_orphan_after_s(2 * 86_400),
                )
            },
            |_staged| async { CommitOutcome::Pending },
        )
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    w.clock.advance_ms(HOUR_MS);
    let resumed = payer.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Failed { attempt_id: id, .. }] if *id == attempt_id),
        "{resumed:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

/// A first attempt the method failed, then a retry by hand waiting on a staged commit,
/// under a payment deadline a minute away; the method's history of the first then can't be
/// read, and the deadline passes.
async fn retry_past_its_deadline_unanswered(w: &World) -> (paykit_sdk::Paykit, AttemptId) {
    let now = w.clock.now_ms();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let draft = draft("0.22", now).with_payment_deadline_ms(now + 60_000);
    let request = request_from(&mut shop, w.alice_id(), draft).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(paykit_sdk::rail::Behaviour::Fail);
    let first = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
        .attempt_id();
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request_staged(
            &request,
            PayOptions::default().with_orphan_after_s(2 * 86_400),
            |_staged| async { CommitOutcome::Pending },
        )
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    w.rail.set_lookup_unavailable(&first, true);
    w.clock.advance_ms(60_001);
    (wallet, attempt_id)
}

#[tokio::test]
async fn test_handoff_window_unanswered_history_doesnt_keep_a_wait_past_its_deadline() {
    // A stop that needs no answer from the method is judged before it is asked.
    let w = World::new();
    let (mut wallet, attempt_id) = retry_past_its_deadline_unanswered(&w).await;
    let refused = wallet.fund_staged_attempt(attempt_id).await.unwrap_err();
    assert!(
        attempt_failed_for(&refused, &Refusal::DeadlinePassed),
        "{refused:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
}

#[tokio::test]
async fn test_handoff_window_unanswered_history_doesnt_keep_a_wait_past_its_deadline_at_resume() {
    let w = World::new();
    let (mut wallet, attempt_id) = retry_past_its_deadline_unanswered(&w).await;
    let resumed = wallet.resume_payments().await;
    let failed = wallet
        .payments()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.attempt_id == attempt_id)
        .unwrap();
    assert_eq!(failed.stage, Stage::Finished, "{resumed:?}");
    assert!(!failed.commit_pending);
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
}

#[tokio::test]
async fn test_handoff_window_resume_asks_the_method_once_about_an_earlier_failure() {
    // A failed attempt beside its waiting retry: the resume asks the method about it once
    // (Paykit spec 7.2).
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "0.24").await;
    w.rail.next(paykit_sdk::rail::Behaviour::Fail);
    let first = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
        .attempt_id();
    wallet
        .pay_request_staged(
            &request,
            PayOptions::default().with_orphan_after_s(2 * 86_400),
            |_staged| async { CommitOutcome::Pending },
        )
        .await
        .outcome
        .unwrap();
    let before = w.rail.lookups_asked(&first);
    wallet.resume_payments().await.unwrap();
    assert_eq!(w.rail.lookups_asked(&first) - before, 1);
}

#[tokio::test]
async fn test_handoff_window_kept_period_cancellation_ends_the_wait_over_an_unreadable_record() {
    // A Billing Period's payment waits; the seller's cancellation is kept but can't be
    // placed, and another own app leaves the subscription record unreadable: the kept stop
    // still ends the wait (Paykit spec 8.1).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let start = w.clock.now_ms() / 1_000 * 1_000;
    let schedule = Recurrence::new(
        AnchoredRule::new(start, 1, Unit::Hour).unwrap(),
        start,
        None,
    )
    .unwrap();
    let period = PeriodRef::from(schedule.periods(1).unwrap()[0]);
    let request = request_from(
        &mut shop,
        w.alice_id(),
        draft("0.23", start).with_recurrence(schedule),
    )
    .await;
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&request).await.unwrap();
    shop.receive(None).await.unwrap();
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_period_staged(
            &request,
            &period,
            PayOptions::default().with_orphan_after_s(2 * 86_400),
            |_staged| async { CommitOutcome::Pending },
        )
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    let record = shop.payee_activity().await.unwrap()[0].record;
    shop.cancel_sent_request(&record, None).await.unwrap();
    refuse_batches(&w, 1);
    wallet.receive(None).await.unwrap();
    let mut phone = w.wallet("phone").await;
    crate::outcome_record::phone_writes(&mut phone, &request, Some(crate::outcome_record::INVALID))
        .await;
    let refused = wallet.fund_staged_attempt(attempt_id).await.unwrap_err();
    assert!(
        attempt_failed_for(&refused, &Refusal::Cancelled),
        "{refused:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
}

#[tokio::test]
async fn test_handoff_window_floor_kept_past_the_request_ends_the_automatic_wait() {
    // An automatic payment waits; another own app unblocks a sender, raising the block floor
    // past the request's creation, and the paying app keeps that floor: the floor never comes
    // down, so the wait ends and the attempt is written `failed` (Paykit wire 5.6).
    let (w, mut payer, mut shop, key) = setup_allowance(allowance_terms(None)).await;
    let (_, attempt_id) =
        waiting_under_allowance(&mut payer, &mut shop, &key, draft("61", w.clock.now_ms())).await;
    let mut contacts = Box::pin(w.join(
        &w.alice,
        "contacts",
        AppScopes::new().pay().manage_contacts().build().unwrap(),
    ))
    .await;
    contacts.app_mut().invite(&w.bob_id()).await.unwrap();
    contacts.app_mut().deny(&w.bob_id()).await.unwrap();
    contacts.receive(None).await.unwrap();
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    contacts.receive(None).await.unwrap();
    w.clock.advance_ms(11 * 60_000);
    contacts.unblock(&w.bob_id()).await.unwrap();
    contacts.receive(None).await.unwrap();
    payer.receive(None).await.unwrap();
    let refused = payer.fund_staged_attempt(attempt_id).await.unwrap_err();
    assert!(
        attempt_failed_for(
            &refused,
            &Refusal::HeldForUser(paykit_sdk::HeldForUserReason::HeldFromAutomatic)
        ),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_handoff_window_floor_settled_request_ends_the_automatic_wait() {
    // An automatic payment waits; an own write of the block floor then settles its request as
    // dated before the floor (`fh/`), before the check after a read marks the record. The
    // floor holds it from automatic payment for good, so the wait ends and the attempt is
    // written `failed` (Paykit wire 5.6, Rewriting the floor).
    let (w, mut payer, mut shop, key) = setup_allowance(allowance_terms(None)).await;
    let (request, attempt_id) =
        waiting_under_allowance(&mut payer, &mut shop, &key, draft("63", w.clock.now_ms())).await;
    crate::common::put_floor_note(&mut payer, "fh/", &request).await;
    let refused = payer.fund_staged_attempt(attempt_id).await.unwrap_err();
    assert!(
        attempt_failed_for(
            &refused,
            &Refusal::HeldForUser(paykit_sdk::HeldForUserReason::HeldFromAutomatic)
        ),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_handoff_window_allowance_conflicted_by_another_app_fails_the_waiting_attempt() {
    // While the payment waits, another own app receives a conflicting response from the
    // shop and records the Allowance conflicted: the executor's read when the wait ends
    // finds it, and the wait ends as for an end (Paykit spec 8.3, "Conflicted").
    let (w, mut payer, mut shop, key) = setup_allowance(allowance_terms(None)).await;
    let (_, attempt_id) =
        waiting_under_allowance(&mut payer, &mut shop, &key, draft("62", w.clock.now_ms())).await;
    let mut phone = Box::pin(w.join(
        &w.alice,
        "phone",
        AppScopes::new().allowance().build().unwrap(),
    ))
    .await;
    let record = phone
        .allowances()
        .await
        .unwrap()
        .entries
        .pop()
        .unwrap()
        .record;
    let held = phone.app().shared_record(&record).await.unwrap().unwrap();
    let allowance = paykit_lib::records::AllowanceRecord::read(
        held.content.value().unwrap(),
        &phone.identity(),
    )
    .unwrap();
    w.inject(
        &w.bob,
        "shop",
        &w.alice,
        &[phone.app_id()],
        "paykit.allowance_rejection",
        vec![allowance.proposal.hash()],
        serde_json::json!({ "allowance_id": allowance.allowance_id.as_str() })
            .as_object()
            .cloned()
            .unwrap(),
    );
    phone.receive(None).await.unwrap();
    assert_eq!(
        phone.allowance(&record).await.unwrap().status,
        paykit_sdk::AllowanceStatus::Conflicted
    );
    let refused = payer.fund_staged_attempt(attempt_id).await.unwrap_err();
    assert!(
        attempt_failed_for(&refused, &Refusal::AllowanceConflicted),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_handoff_window_allowance_ended_by_another_app_closes_the_wait_at_the_next_resume() {
    // Another own app ends the Allowance while the payment waits. Once this app receives
    // the end, the first resume writes the waiting attempt failed (Paykit spec 8.3).
    let (w, mut payer, mut shop, key) = setup_allowance(allowance_terms(None)).await;
    let (_, attempt_id) =
        waiting_under_allowance(&mut payer, &mut shop, &key, draft("63", w.clock.now_ms())).await;
    let mut phone = Box::pin(w.join(
        &w.alice,
        "phone",
        AppScopes::new().allowance().build().unwrap(),
    ))
    .await;
    let record = phone
        .allowances()
        .await
        .unwrap()
        .entries
        .pop()
        .unwrap()
        .record;
    phone.end_allowance(&record).await.unwrap();
    payer.receive(None).await.unwrap();
    let resumed = payer.resume_payments().await.unwrap();
    assert!(
        resumed
            .iter()
            .any(|o| matches!(o, PayOutcome::Failed { attempt_id: a, .. } if *a == attempt_id)),
        "{resumed:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

/// Whether `outcome` answers `attempt_id` resolved.
fn resolved(outcome: &PayOutcome, attempt_id: AttemptId) -> bool {
    matches!(outcome, PayOutcome::Resolved { attempt_id: id, .. } if *id == attempt_id)
}

/// Both staged calls answer `attempt_id`, whose wait ended before its handoff, resolved.
async fn both_answer_resolved(wallet: &mut paykit_sdk::Paykit, attempt_id: AttemptId) {
    let funded = wallet.fund_staged_attempt(attempt_id).await.unwrap();
    assert!(resolved(&funded, attempt_id), "{funded:?}");
    let failed = wallet
        .fail_staged_attempt(attempt_id, "again".into())
        .await
        .unwrap();
    assert!(resolved(&failed, attempt_id), "{failed:?}");
}

/// Whether `error` refuses a staged call as a usage error.
fn usage_error(error: &paykit_sdk::PaykitError) -> bool {
    matches!(error.refusal(), Some(Refusal::Usage(_)))
}

#[tokio::test]
async fn test_staged_calls_answer_resolved_after_the_first_funding_ended_the_wait() {
    // The call that ends the wait says why; every staged call after it answers that the
    // attempt is resolved, nothing having been funded (Paykit spec 7.2).
    let w = World::new();
    let now = w.clock.now_ms();
    let (mut wallet, _shop, _request, attempt_id) = waiting(
        &w,
        draft("0.27", now).with_payment_deadline_ms(now + 60_000),
    )
    .await;
    w.clock.advance_ms(60_001);
    let refused = wallet.fund_staged_attempt(attempt_id).await.unwrap_err();
    assert!(
        attempt_failed_for(&refused, &Refusal::DeadlinePassed),
        "{refused:?}"
    );
    both_answer_resolved(&mut wallet, attempt_id).await;
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
}

#[tokio::test]
async fn test_staged_calls_answer_resolved_after_a_resume_ended_the_wait() {
    let w = World::new();
    let now = w.clock.now_ms();
    let (mut wallet, _shop, _request, attempt_id) = waiting(
        &w,
        draft("0.28", now).with_payment_deadline_ms(now + 60_000),
    )
    .await;
    w.clock.advance_ms(60_001);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        resumed
            .iter()
            .any(|o| matches!(o, PayOutcome::Failed { attempt_id: a, .. } if *a == attempt_id)),
        "{resumed:?}"
    );
    both_answer_resolved(&mut wallet, attempt_id).await;
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
}

#[tokio::test]
async fn test_staged_calls_answer_resolved_after_another_app_resolved_the_attempt() {
    // Another own app resolved the waiting attempt on its claim, and this app learns it from
    // the first staged call, or from a resume (Paykit spec 7.2).
    for resume_first in [false, true] {
        let w = World::new();
        let (mut wallet, _shop, _request, attempt_id) =
            waiting(&w, draft("0.31", w.clock.now_ms())).await;
        let mut phone = w.wallet("phone").await;
        phone.receive(None).await.unwrap();
        let payment = wallet.payments().await.unwrap().remove(0);
        w.clock.advance_ms(2 * 86_400_000 + 60_000);
        phone
            .resolve_attempt(
                &payment.obligation,
                attempt_id,
                paykit_sdk::Resolution::Done,
                UserConfirmed::new(),
            )
            .await
            .unwrap();
        if resume_first {
            wallet.resume_payments().await.unwrap();
        }
        both_answer_resolved(&mut wallet, attempt_id).await;
        assert_eq!(w.rail.pay_calls(&attempt_id), 0);
    }
}

#[tokio::test]
async fn test_staged_attempt_not_marked_paid_by_its_own_user() {
    // No payment started for an attempt that waits for its go-ahead, so the user can't mark it
    // paid here: refused, with nothing written, on time or past its orphan age. It is still
    // funded or ended as before (Paykit spec 7.2 step 1, "Waiting before the handoff").
    for funded in [true, false] {
        let w = World::new();
        let (mut wallet, _shop, _request, attempt_id) =
            waiting(&w, draft("0.35", w.clock.now_ms())).await;
        let obligation = wallet.payments().await.unwrap()[0].obligation;
        if !funded {
            w.clock.advance_ms(2 * 86_400_000 + 60_000);
        }
        let applied = w.alice.dispatch().applied().len();
        let done = paykit_sdk::Resolution::Done;
        let refused = wallet
            .resolve_attempt(&obligation, attempt_id, done, UserConfirmed::new())
            .await
            .unwrap_err();
        assert!(usage_error(&refused), "{refused:?}");
        assert_eq!(w.alice.dispatch().applied().len(), applied);
        let entry = wallet.payments().await.unwrap().remove(0);
        assert_eq!(entry.stage, Stage::Attempted);
        if funded {
            let paid = wallet.fund_staged_attempt(attempt_id).await.unwrap();
            assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
            assert_eq!(w.rail.pay_calls(&attempt_id), 1);
        } else {
            let failed = paykit_sdk::Resolution::Failed;
            wallet
                .resolve_attempt(&obligation, attempt_id, failed, UserConfirmed::new())
                .await
                .unwrap();
            // Ended with no payment started, it is no more paid than before.
            let refused = wallet
                .resolve_attempt(&obligation, attempt_id, done, UserConfirmed::new())
                .await
                .unwrap_err();
            assert!(usage_error(&refused), "{refused:?}");
            assert_eq!(w.rail.pay_calls(&attempt_id), 0);
        }
    }
}

#[tokio::test]
async fn test_staged_calls_answer_resolved_after_its_own_user_resolved_the_attempt() {
    for resolution in [
        paykit_sdk::Resolution::Failed,
        paykit_sdk::Resolution::Unknown,
    ] {
        let w = World::new();
        let (mut wallet, _shop, _request, attempt_id) =
            waiting(&w, draft("0.32", w.clock.now_ms())).await;
        let payment = wallet.payments().await.unwrap().remove(0);
        w.clock.advance_ms(2 * 86_400_000 + 60_000);
        wallet
            .resolve_attempt(
                &payment.obligation,
                attempt_id,
                resolution,
                UserConfirmed::new(),
            )
            .await
            .unwrap();
        both_answer_resolved(&mut wallet, attempt_id).await;
        assert_eq!(w.rail.pay_calls(&attempt_id), 0);
    }
}

#[tokio::test]
async fn test_staged_calls_answer_resolved_while_the_failed_is_still_being_written() {
    // `fail_staged_attempt` journals the failure, and the batch that writes `failed` is
    // refused, as a crash before it would leave it: the entry still writes its `failed`, and
    // both calls answer it resolved.
    let w = World::new();
    let (mut wallet, _shop, _request, attempt_id) =
        waiting(&w, draft("0.29", w.clock.now_ms())).await;
    refuse_batches(&w, 1);
    assert!(wallet
        .fail_staged_attempt(attempt_id, "not_found".into())
        .await
        .is_err());
    let entry = wallet
        .payments()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.attempt_id == attempt_id)
        .unwrap();
    assert_eq!(entry.stage, Stage::RailFailed);
    both_answer_resolved(&mut wallet, attempt_id).await;
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
}

#[tokio::test]
async fn test_staged_calls_answer_resolved_after_the_commit_stage_refused() {
    // The commit stage refused the swap, so the attempt ended before its handoff: both
    // staged calls answer it resolved, once its `failed` is written and while it is still
    // being written (Paykit spec 7.2).
    for refuse_the_failed in [false, true] {
        let w = World::new();
        let (mut wallet, _shop, request) = received_request(&w, "0.33").await;
        let outcome = wallet
            .pay_request_staged(&request, PayOptions::default(), |_staged| {
                if refuse_the_failed {
                    refuse_batches(&w, 1);
                }
                async { CommitOutcome::Refused("liquidity_unavailable".into()) }
            })
            .await
            .outcome;
        let attempt_id = wallet.payments().await.unwrap().remove(0).attempt_id;
        if refuse_the_failed {
            assert!(outcome.is_err(), "{outcome:?}");
            let entry = wallet.payments().await.unwrap().remove(0);
            assert_eq!(entry.stage, Stage::RailFailed);
        } else {
            assert!(
                matches!(outcome, Ok(PayOutcome::Failed { .. })),
                "{outcome:?}"
            );
        }
        both_answer_resolved(&mut wallet, attempt_id).await;
        assert_eq!(w.rail.pay_calls(&attempt_id), 0);
    }
}

#[tokio::test]
async fn test_staged_calls_answer_resolved_while_a_kept_failed_batch_waits() {
    // The wait ends past the payment deadline, by a funding call or by a resume, and the
    // batch that writes `failed` can't connect, so it is kept. The journal shows the wait
    // ended before that batch is built: the entry is never left fundable beside it, and both
    // staged calls answer it resolved (Paykit spec 7.2).
    for by_resume in [false, true] {
        let w = World::new();
        let now = w.clock.now_ms();
        let (mut wallet, _shop, _request, attempt_id) = waiting(
            &w,
            draft("0.34", now).with_payment_deadline_ms(now + 60_000),
        )
        .await;
        w.clock.advance_ms(60_001);
        // A resume submits the kept batch again before it returns: it can't connect then
        // either.
        for _ in 0..if by_resume { 4 } else { 1 } {
            w.alice
                .dispatch()
                .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                    path: "/ops".into(),
                    after: 0,
                });
        }
        if by_resume {
            let _ = wallet.resume_payments().await;
        } else {
            let kept = wallet.fund_staged_attempt(attempt_id).await.unwrap_err();
            assert!(kept.kept_batch().is_some(), "{kept:?}");
        }
        let entry = wallet
            .payments()
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.attempt_id == attempt_id)
            .unwrap();
        assert_eq!(entry.stage, Stage::RailFailed, "by resume: {by_resume}");
        both_answer_resolved(&mut wallet, attempt_id).await;
        assert_eq!(w.rail.pay_calls(&attempt_id), 0);
    }
}

/// A user's payment of a fresh request, handed off and then reported failed by the method,
/// as a resume writes it. Returns the wallet, the request and the failed attempt.
async fn manual_payment_failed(
    w: &World,
    amount: &str,
) -> (paykit_sdk::Paykit, paykit_sdk::RequestRef, AttemptId) {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft(amount, w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let first = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
        .attempt_id();
    w.rail.settle(&first, false);
    wallet.resume_payments().await.unwrap();
    (wallet, request, first)
}

#[tokio::test]
async fn test_staged_manual_retry_ends_on_a_doubt_found_during_its_wait() {
    // The user's retry is staged while the earlier attempt reads failed, so no doubt was
    // confirmed. The method then reports that payment pending: funding the retry ends it
    // unpaid, held for the user, and the user's next payment shows the doubt for
    // confirmation (Paykit spec 7.1, 7.2 step 1).
    for ends in [CommitOutcome::Proceed, CommitOutcome::Pending] {
        let w = World::new();
        let (mut wallet, request, first) = manual_payment_failed(&w, "0.35").await;
        let rail = Arc::clone(&w.rail);
        let proceed = matches!(ends, CommitOutcome::Proceed);
        let staged = wallet
            .pay_request_staged(&request, PayOptions::default(), move |_staged| {
                rail.report_lookup_pending(&first);
                async move { ends }
            })
            .await
            .outcome;
        let retry = wallet
            .payments()
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.attempt_id)
            .find(|id| *id != first)
            .unwrap();
        let ended = if proceed {
            staged.unwrap_err()
        } else {
            assert!(
                matches!(staged, Ok(PayOutcome::Pending { .. })),
                "{staged:?}"
            );
            wallet.fund_staged_attempt(retry).await.unwrap_err()
        };
        assert!(
            attempt_failed_for(
                &ended,
                &Refusal::HeldForUser(paykit_sdk::HeldForUserReason::AttemptCheck(
                    "Paykit spec 7.1: an earlier attempt's payment became doubtful while the payment waited",
                )),
            ),
            "{ended:?}"
        );
        assert_eq!(w.rail.pay_calls(&retry), 0);
        both_answer_resolved(&mut wallet, retry).await;
        let doubt = match wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap_err()
            .refusal()
        {
            Some(Refusal::MayBePaid {
                doubt: Some(doubt), ..
            }) => *doubt.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(doubt.pending_at_method, vec![first]);
    }
}

#[tokio::test]
async fn test_staged_manual_retry_pays_over_the_doubt_confirmed_when_staged() {
    // The user confirmed the earlier attempt's pending payment when the retry was staged:
    // the same doubt, found again when the wait ends, doesn't stop it (Paykit spec 7.1).
    let w = World::new();
    let (mut wallet, request, first) = manual_payment_failed(&w, "0.36").await;
    w.rail.report_lookup_pending(&first);
    let doubt = match wallet
        .pay_request_staged(&request, PayOptions::default(), |_staged| async {
            CommitOutcome::Pending
        })
        .await
        .outcome
        .unwrap_err()
        .refusal()
    {
        Some(Refusal::MayBePaid {
            doubt: Some(doubt), ..
        }) => *doubt.clone(),
        other => panic!("{other:?}"),
    };
    let staged = wallet
        .pay_request_staged(
            &request,
            PayOptions::default().with_may_be_paid_confirmed(doubt),
            |_staged| async { CommitOutcome::Pending },
        )
        .await
        .outcome
        .unwrap();
    let PayOutcome::Pending { attempt_id, .. } = staged else {
        panic!("{staged:?}");
    };
    let funded = wallet.fund_staged_attempt(attempt_id).await.unwrap();
    assert!(matches!(funded, PayOutcome::Paid { .. }), "{funded:?}");
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_staged_calls_answer_resolved_while_a_kept_resolution_waits() {
    // The user resolves a waiting attempt and the batch that writes the resolution can't
    // connect, so it is kept. The journal shows the wait ended before that batch went:
    // funding it meanwhile hands nothing off, and both staged calls answer it resolved
    // (Paykit spec 7.2).
    for resolution in [
        paykit_sdk::Resolution::Failed,
        paykit_sdk::Resolution::Unknown,
    ] {
        let w = World::new();
        let (mut wallet, _shop, _request, attempt_id) =
            waiting(&w, draft("0.37", w.clock.now_ms())).await;
        let payment = wallet.payments().await.unwrap().remove(0);
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                path: "/ops".into(),
                after: 0,
            });
        let kept = wallet
            .resolve_attempt(
                &payment.obligation,
                attempt_id,
                resolution,
                UserConfirmed::new(),
            )
            .await
            .unwrap_err();
        assert!(kept.kept_batch().is_some(), "{kept:?}");
        let funded = wallet.fund_staged_attempt(attempt_id).await.unwrap();
        assert!(resolved(&funded, attempt_id), "{resolution:?}: {funded:?}");
        assert_eq!(w.rail.pay_calls(&attempt_id), 0, "{resolution:?}");
        both_answer_resolved(&mut wallet, attempt_id).await;
        assert_eq!(w.rail.pay_calls(&attempt_id), 0, "{resolution:?}");
    }
}

#[tokio::test]
async fn test_staged_manual_retry_pays_over_a_confirmed_unknown_that_reads_failed() {
    // The user confirmed an earlier attempt the claim showed `unknown` when the retry was
    // staged. During the wait the user resolves it failed, and the method still reports it
    // pending: that is the doubt already confirmed, so the retry is paid (Paykit spec 7.1).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let now = w.clock.now_ms();
    let request = request_from(
        &mut shop,
        w.alice_id(),
        draft("0.38", now).with_proposal_expires_at_ms(now + 10 * 24 * HOUR_MS),
    )
    .await;
    wallet.receive(None).await.unwrap();
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let first = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
        .attempt_id();
    let obligation = wallet.payments().await.unwrap().remove(0).obligation;
    w.clock.advance_ms(2 * 86_400_000 + 60_000);
    wallet
        .resolve_attempt(
            &obligation,
            first,
            paykit_sdk::Resolution::Unknown,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    let doubt = match wallet
        .pay_request_staged(&request, PayOptions::default(), |_staged| async {
            CommitOutcome::Pending
        })
        .await
        .outcome
        .unwrap_err()
        .refusal()
    {
        Some(Refusal::MayBePaid {
            doubt: Some(doubt), ..
        }) => *doubt.clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(doubt.unknown, vec![first]);
    assert!(doubt.pending_at_method.is_empty(), "{doubt:?}");
    let staged = wallet
        .pay_request_staged(
            &request,
            PayOptions::default()
                .with_may_be_paid_confirmed(doubt)
                .with_orphan_after_s(2 * 86_400),
            |_staged| async { CommitOutcome::Pending },
        )
        .await
        .outcome
        .unwrap();
    let PayOutcome::Pending { attempt_id, .. } = staged else {
        panic!("{staged:?}");
    };
    wallet
        .resolve_attempt(
            &obligation,
            first,
            paykit_sdk::Resolution::Failed,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    let funded = wallet.fund_staged_attempt(attempt_id).await.unwrap();
    assert!(matches!(funded, PayOutcome::Paid { .. }), "{funded:?}");
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_staged_calls_refuse_an_attempt_that_went_to_its_handoff() {
    // Handed to the method, which refused it, so nothing started; and one in flight. The
    // journal shows the handoff, so neither is answered resolved (Paykit spec 7.2).
    for behaviour in [
        paykit_sdk::rail::Behaviour::Refuse,
        paykit_sdk::rail::Behaviour::Hang,
    ] {
        let w = World::new();
        let (mut wallet, _shop, _request, attempt_id) =
            waiting(&w, draft("0.30", w.clock.now_ms())).await;
        w.rail.next(behaviour);
        let _ = wallet.fund_staged_attempt(attempt_id).await;
        assert_eq!(w.rail.pay_calls(&attempt_id), 1);
        let funded = wallet.fund_staged_attempt(attempt_id).await.unwrap_err();
        assert!(usage_error(&funded), "{funded:?}");
        let failed = wallet
            .fail_staged_attempt(attempt_id, "again".into())
            .await
            .unwrap_err();
        assert!(usage_error(&failed), "{failed:?}");
    }
}

/// The commit stage of a staged executor payment whose host records its own funding before
/// it asks for the handoff, as a swap does: the method's account inventory lists the
/// waiting attempt pending. The wait then ends in the commit when `proceed`, or stays for
/// `fund_staged_attempt`.
fn funding_recorded_first(
    rail: Arc<paykit_sdk::rail::FakeRail>,
    proceed: bool,
) -> impl FnOnce(StagedAttempt) -> std::future::Ready<CommitOutcome> + Send {
    move |staged| {
        rail.report_history_funding(&staged.attempt_id, staged.amount.clone());
        std::future::ready(if proceed {
            CommitOutcome::Proceed
        } else {
            CommitOutcome::Pending
        })
    }
}

/// What a staged executor payment ended with: its commit's answer when `proceed`, else
/// `fund_staged_attempt`'s.
async fn funded_unless_proceeded(
    payer: &mut paykit_sdk::Paykit,
    staged: Result<PayOutcome, PaykitError>,
    proceed: bool,
) -> Result<PayOutcome, PaykitError> {
    match staged {
        Ok(PayOutcome::Pending { attempt_id, .. }) if !proceed => {
            payer.fund_staged_attempt(attempt_id).await
        }
        other => other,
    }
}

#[tokio::test]
async fn test_handoff_window_executor_pays_once_over_its_own_funding_record() {
    // The method's account inventory lists the waiting attempt itself pending, from the
    // host's own funding record: that is the attempt being handed off, not an earlier one,
    // so the payment goes, once (Paykit spec 7.1, 8.3).
    for proceed in [true, false] {
        let (w, mut payer, mut shop, key) = setup_allowance(allowance_terms(None)).await;
        let request = request_from(&mut shop, payer.identity(), draft("7", w.clock.now_ms())).await;
        payer.receive(None).await.unwrap();
        let staged = payer
            .pay_under_allowance_staged(
                &request,
                &key,
                |_ctx| async {
                    ExecutorDecision::Allow(
                        ExecutorPayOptions::default().with_orphan_after_s(2 * 86_400),
                    )
                },
                funding_recorded_first(Arc::clone(&w.rail), proceed),
            )
            .await
            .outcome;
        let paid = funded_unless_proceeded(&mut payer, staged, proceed).await;
        let Ok(PayOutcome::Paid { attempt_id, .. }) = paid else {
            panic!("{proceed}: {paid:?}");
        };
        assert_eq!(w.rail.pay_calls(&attempt_id), 1, "{proceed}");
        assert_eq!(w.rail.all_pay_calls().len(), 1, "{proceed}");
    }
}

#[tokio::test]
async fn test_handoff_window_executor_pays_a_period_once_over_its_own_funding_record() {
    // As for a request, a Billing Period's waiting attempt the inventory lists pending from
    // the host's own funding record is handed off, once (Paykit spec 7.1, 8.3).
    for proceed in [true, false] {
        let (w, mut payer, mut shop, key) = setup_allowance(allowance_terms(None)).await;
        let start = w.clock.now_ms() / 1_000 * 1_000;
        let schedule = Recurrence::new(
            AnchoredRule::new(start, 1, Unit::Hour).unwrap(),
            start,
            None,
        )
        .unwrap();
        let period = PeriodRef::from(schedule.periods(1).unwrap()[0]);
        let request = request_from(
            &mut shop,
            payer.identity(),
            draft("20", start).with_recurrence(schedule),
        )
        .await;
        payer.receive(None).await.unwrap();
        payer
            .accept_subscription_under_allowance(&request, &key)
            .await
            .unwrap();
        let staged = payer
            .pay_period_under_allowance_staged(
                &request,
                &period,
                |_ctx| async {
                    ExecutorDecision::Allow(
                        ExecutorPayOptions::default().with_orphan_after_s(2 * 86_400),
                    )
                },
                funding_recorded_first(Arc::clone(&w.rail), proceed),
            )
            .await
            .outcome;
        let paid = funded_unless_proceeded(&mut payer, staged, proceed).await;
        let Ok(PayOutcome::Paid { attempt_id, .. }) = paid else {
            panic!("{proceed}: {paid:?}");
        };
        assert_eq!(w.rail.pay_calls(&attempt_id), 1, "{proceed}");
        assert_eq!(w.rail.all_pay_calls().len(), 1, "{proceed}");
    }
}

#[tokio::test]
async fn test_handoff_window_floor_kept_ends_the_automatic_wait_over_an_unreadable_record() {
    // As above, the paying app keeps a block floor past the request's creation; then another
    // own app leaves the request's record unreadable. The floor is judged on the signed
    // request kept with the attempt, so the unreadable record can't hide it: the wait ends,
    // on a resume or when funded (Paykit spec 7.2; wire 5.6).
    for resume in [true, false] {
        let (w, mut payer, mut shop, key) = setup_allowance(allowance_terms(None)).await;
        let (request, attempt_id) =
            waiting_under_allowance(&mut payer, &mut shop, &key, draft("63", w.clock.now_ms()))
                .await;
        let mut contacts = Box::pin(w.join(
            &w.alice,
            "contacts",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
        ))
        .await;
        contacts.app_mut().invite(&w.bob_id()).await.unwrap();
        contacts.app_mut().deny(&w.bob_id()).await.unwrap();
        contacts.receive(None).await.unwrap();
        request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        contacts.receive(None).await.unwrap();
        w.clock.advance_ms(11 * 60_000);
        contacts.unblock(&w.bob_id()).await.unwrap();
        contacts.receive(None).await.unwrap();
        payer.receive(None).await.unwrap();
        let mut phone = w.wallet("phone").await;
        crate::outcome_record::phone_writes(
            &mut phone,
            &request,
            Some(crate::outcome_record::INVALID),
        )
        .await;
        if resume {
            let resumed = payer.resume_payments().await.unwrap();
            assert!(
                matches!(resumed.as_slice(), [PayOutcome::Failed { attempt_id: id, .. }] if *id == attempt_id),
                "{resumed:?}"
            );
        } else {
            let refused = payer.fund_staged_attempt(attempt_id).await.unwrap_err();
            assert!(
                attempt_failed_for(
                    &refused,
                    &Refusal::HeldForUser(paykit_sdk::HeldForUserReason::HeldFromAutomatic)
                ),
                "{refused:?}"
            );
        }
        assert!(w.rail.all_executions().is_empty(), "{resume}");
    }
}

#[tokio::test]
async fn test_handoff_window_floor_kept_ends_the_automatic_wait_while_the_record_cant_be_read() {
    // As above, but the request's record can't be reached when the wait ends: a read that
    // fails can't lift the floor kept past the request, so the wait still ends, on a resume
    // or when funded, and the Allowance's reservation is freed (Paykit spec 7.2; wire 5.6).
    for resume in [true, false] {
        let (w, mut payer, mut shop, key) = setup_allowance(allowance_terms(None)).await;
        let (request, attempt_id) =
            waiting_under_allowance(&mut payer, &mut shop, &key, draft("64", w.clock.now_ms()))
                .await;
        let mut contacts = Box::pin(w.join(
            &w.alice,
            "contacts",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
        ))
        .await;
        contacts.app_mut().invite(&w.bob_id()).await.unwrap();
        contacts.app_mut().deny(&w.bob_id()).await.unwrap();
        contacts.receive(None).await.unwrap();
        request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        contacts.receive(None).await.unwrap();
        w.clock.advance_ms(11 * 60_000);
        contacts.unblock(&w.bob_id()).await.unwrap();
        contacts.receive(None).await.unwrap();
        payer.receive(None).await.unwrap();
        let record = payer
            .app()
            .record_key(&crate::outcome_record::payer_record(&request))
            .unwrap();
        for _ in 0..4 {
            w.alice
                .dispatch()
                .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                    path: format!("records/{}", pubky_dispatch_core::enc::b64(&record)),
                    after: 0,
                });
        }
        if resume {
            let resumed = payer.resume_payments().await.unwrap();
            assert!(
                matches!(resumed.as_slice(), [PayOutcome::Failed { attempt_id: id, .. }] if *id == attempt_id),
                "{resumed:?}"
            );
        } else {
            let refused = payer.fund_staged_attempt(attempt_id).await.unwrap_err();
            assert!(
                attempt_failed_for(
                    &refused,
                    &Refusal::HeldForUser(paykit_sdk::HeldForUserReason::HeldFromAutomatic)
                ),
                "{refused:?}"
            );
        }
        assert!(w.rail.all_executions().is_empty(), "{resume}");
    }
}

#[tokio::test]
async fn test_fail_staged_attempt_without_claim_records_failed_payment_outcome() {
    // When `fail_staged_attempt` finds no claim entry (None branch) and ends the attempt as
    // `Abandoned`, it must still persist the `Failed` payment outcome atomically (normalizing an
    // empty reason) instead of leaving a stale `Pending` outcome behind (Paykit spec 7.2).
    let w = World::new();
    let kept = std::sync::Arc::new(crate::allowance_executor::ForgetfulStore::default());
    let storage = std::sync::Arc::clone(&kept)
        as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>;
    let mut wallet = w.wallet_on("wallet", storage).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("0.29", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request_staged(&request, PayOptions::default(), |_| async {
            CommitOutcome::Pending
        })
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected pending staged attempt");
    };
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Pending { attempt_id: id, .. }] if *id == attempt_id),
        "{resumed:?}"
    );
    let before = wallet.payment_outcome(&attempt_id).await.unwrap();
    assert!(
        matches!(before, Some(PayOutcome::Pending { attempt_id: id, .. }) if id == attempt_id),
        "{before:?}"
    );
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    kept.forget_claim(&obligation);
    crate::provider_loss::declare_loss(&w);
    crate::provider_loss::follow_loss(&mut wallet).await;
    assert!(wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .is_none());
    let outcome = wallet
        .fail_staged_attempt(attempt_id, String::new())
        .await
        .unwrap();
    let PayOutcome::Failed {
        attempt_id: id,
        reason: returned_reason,
        ..
    } = outcome
    else {
        panic!("expected Failed, got {outcome:?}");
    };
    assert_eq!(id, attempt_id);
    assert!(!returned_reason.is_empty());
    let after = wallet.payment_outcome(&attempt_id).await.unwrap();
    assert!(
        matches!(
            after,
            Some(PayOutcome::Failed {
                attempt_id: id,
                ref reason,
                ..
            }) if id == attempt_id && reason == &returned_reason
        ),
        "{after:?}"
    );
}

#[tokio::test]
async fn test_fail_staged_allowance_attempt_without_claim_preserves_never_dispatched() {
    // When `fail_staged_attempt` ends a non-restored staged Allowance attempt whose claim is
    // gone (`None` branch), it must preserve `never_dispatched` via `end_before_the_call()` /
    // `enter_stage(Stage::Abandoned)` and return the same normalized failure reason it stores
    // atomically in `p/po/` (Paykit spec 7.2, 8.3).
    let w = World::new();
    let kept = std::sync::Arc::new(crate::allowance_executor::ForgetfulStore::default());
    let storage = std::sync::Arc::clone(&kept)
        as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>;
    let mut payer = Box::pin(w.join_with(
        &w.alice,
        "wallet",
        AppScopes::new().allowance_execute().build().unwrap(),
        Default::default(),
        storage,
    ))
    .await;
    let mut shop = Box::pin(w.join(
        &w.bob,
        "shop",
        AppScopes::new().allowance().request().build().unwrap(),
    ))
    .await;
    payer.app_mut().invite(&shop.identity()).await.unwrap();
    shop.app_mut().invite(&payer.identity()).await.unwrap();
    let terms = AllowanceTerms::from_json(&json!({
        "asset": "btc",
        "lifetime_amount_limit": "1",
        "period_limits": [],
        "per_payment_amount": null,
        "active_from": null,
        "expires_at": null,
        "allowed_payment_endpoint_identifiers": null
    }))
    .unwrap();
    Box::pin(payer.propose_executable_allowance(shop.identity(), terms, UserConfirmed::new()))
        .await
        .unwrap();
    Box::pin(shop.receive(None)).await.unwrap();
    let offer = shop.allowances().await.unwrap().entries.pop().unwrap();
    Box::pin(shop.accept_allowance(&offer.record))
        .await
        .unwrap();
    Box::pin(payer.receive(None)).await.unwrap();
    let key = payer
        .allowances()
        .await
        .unwrap()
        .entries
        .pop()
        .unwrap()
        .record;
    Box::pin(payer.resume_allowance_executor(&key))
        .await
        .unwrap();
    w.rail.set_history_payer(payer.identity());

    let request = request_from(&mut shop, payer.identity(), draft("0.1", w.clock.now_ms())).await;
    payer.receive(None).await.unwrap();
    let PayOutcome::Pending { attempt_id, .. } = payer
        .pay_under_allowance_staged(
            &request,
            &key,
            |_ctx| async { ExecutorDecision::Allow(ExecutorPayOptions::default()) },
            |_staged| async { CommitOutcome::Pending },
        )
        .await
        .outcome
        .unwrap()
    else {
        panic!("expected pending staged allowance attempt");
    };
    let obligation = payer.payments().await.unwrap()[0].obligation;
    kept.forget_claim(&obligation);
    crate::provider_loss::declare_loss(&w);
    crate::provider_loss::follow_loss(&mut payer).await;
    assert!(payer
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .is_none());

    let outcome = payer
        .fail_staged_attempt(attempt_id, String::new())
        .await
        .unwrap();
    let PayOutcome::Failed {
        attempt_id: id,
        reason: returned_reason,
        ..
    } = outcome
    else {
        panic!("expected Failed, got {outcome:?}");
    };
    assert_eq!(id, attempt_id);
    assert!(!returned_reason.is_empty());
    let after = payer.payment_outcome(&attempt_id).await.unwrap();
    assert!(
        matches!(
            after,
            Some(PayOutcome::Failed {
                attempt_id: id,
                ref reason,
                ..
            }) if id == attempt_id && reason == &returned_reason
        ),
        "{after:?}"
    );
    let entry = crate::local_state::held_json(&payer, &format!("j/{}", attempt_id.to_text())).await;
    assert_eq!(entry["d"]["stage"], "abandoned", "{entry}");
    assert_eq!(entry["d"]["ended_unfunded"], true, "{entry}");
    assert_eq!(entry["d"]["never_dispatched"], true, "{entry}");
}

#[tokio::test]
async fn test_release_acceptance_waits_while_payer_record_is_divergent() {
    // An attempt at `Stage::Paying` whose acceptance has not been released yet must not release
    // acceptance during `resume_payments` (neither when the rail still reports `Pending` nor
    // when it reports `Paid`) while its payer record is divergent (Paykit spec 6, 7.2), and
    // must release once the user confirms divergence.
    use pubky_dispatch_client::store::{Fault, FaultStore, StateStore};

    let w = World::new();
    let base = crate::common::store();
    let fault = std::sync::Arc::new(FaultStore::new(std::sync::Arc::clone(&base), Fault::None));
    let storage = std::sync::Arc::clone(&fault) as std::sync::Arc<dyn StateStore>;
    let mut wallet = w.wallet_on("wallet", storage).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let record = wallet.request(&request).await.unwrap().record;

    // Fail the outbox write right after `rail.pay` starts so the entry stops at `Stage::Paying`
    // with `acceptance_released == false`.
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    fault.fail_put_once(b"out/");
    let _ = wallet.pay_request(&request, PayOptions::default()).await;
    let attempt_id = wallet.payments().await.unwrap()[0].attempt_id;
    wallet.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        PayeeStatus::Requested
    );
    let before =
        crate::local_state::held_json(&wallet, &format!("j/{}", attempt_id.to_text())).await;
    assert_eq!(before["d"]["stage"], "paying", "{before}");
    assert_eq!(before["d"]["acceptance_released"], false, "{before}");

    crate::divergent::set_divergent(&base, &wallet, &record, true);

    // While the rail still reports `Pending`, resume must hold acceptance behind divergence.
    let pending = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            pending.as_slice(),
            [PayOutcome::Pending { attempt_id: id, .. }] if *id == attempt_id
        ),
        "{pending:?}"
    );
    wallet.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        PayeeStatus::Requested
    );

    // Once the rail reports `Paid`, resume must still hold acceptance behind divergence.
    w.rail.settle(&attempt_id, true);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [PayOutcome::RecordDivergent { attempt_id: id, record: rec, .. }] if *id == attempt_id && *rec == record
        ),
        "{resumed:?}"
    );
    wallet.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        PayeeStatus::Requested
    );

    // After the user confirms divergence, resume releases acceptance and delivers proof.
    crate::divergent::confirm(&mut wallet, &record)
        .await
        .unwrap();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [PayOutcome::Paid { attempt_id: id, .. }] if *id == attempt_id
        ),
        "{resumed:?}"
    );
    wallet.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        PayeeStatus::ProofReceived
    );
}
