//! One-time requests (Paykit spec 8.1): sent, received, accepted, paid, proven and
//! receipted; rejected and cancelled from each side.

use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    MessageDelivery, PayOptions, PayOutcome, PayeeStatus, Paykit, PaykitError, Refusal, RequestRef,
    RequestStatus, StoppedBy,
};
use pubky_dispatch_client::clock::Clock;

use crate::common::{
    draft, pay_hanging, received_request, request_from, FailingRecordReads, FinishRestore, World,
    HOUR_MS,
};

#[tokio::test]
async fn test_one_time_credit_requires_the_requested_endpoint() {
    use paykit_lib::bodies::PaymentProof;
    use paykit_lib::{AttemptId, PaymentEndpointPayload};
    use paykit_sdk::rail::RailOutcome;

    use crate::common::{btc, endpoint};

    for permitted in [false, true] {
        let w = World::new();
        let (mut wallet, mut shop, request) = received_request(&w, "1").await;
        let id = endpoint(if permitted {
            "btc-lightning-bolt11"
        } else {
            "btc-onchain-address"
        });
        let attempt_id = AttemptId::from_bytes([12; 16]);
        let outcome = w
            .rail
            .pay_outside(
                id.clone(),
                PaymentEndpointPayload::new("lnbc1invoice").unwrap(),
                btc("1"),
                attempt_id,
            )
            .await
            .unwrap();
        let RailOutcome::Paid(paid) = outcome else {
            panic!("{outcome:?}")
        };
        let body = PaymentProof {
            attempt_id,
            billing_period: None,
            payment_endpoint_identifier: id,
            payment_app_id: shop.app_id(),
            list_version: None,
            amount: None,
            allowance_id: None,
            label: None,
            payment_reference: None,
            proof: paid.proof,
        }
        .to_body(1)
        .unwrap();
        w.inject(
            &w.alice,
            "wallet",
            &w.bob,
            &[shop.app_id()],
            "paykit.payment_proof",
            vec![request.request_hash],
            body,
        );
        shop.receive(None).await.unwrap();
        let record = shop.payee_activity().await.unwrap()[0].record;
        assert_eq!(
            shop.verify_payment(&record).await.unwrap().is_some(),
            permitted
        );
        assert_eq!(
            shop.confirm_payment(&record).await.unwrap().is_some(),
            permitted
        );
        assert_eq!(
            shop.payee_activity().await.unwrap()[0].status == PayeeStatus::Receipted,
            permitted
        );
        // This external payment's proof was sent without the wallet's own record of
        // paying. Check delivery; its receipt is stored only alongside a held proof.
        let summary = wallet.receive(None).await.unwrap();
        let received = summary.report.events.iter().any(|event| {
            matches!(
                event,
                pubky_dispatch_client::app::AppEvent::MessageReceived { kind, .. }
                    if kind == "paykit.payment_receipt"
            )
        });
        assert_eq!(received, permitted);
    }
}

#[tokio::test]
async fn test_one_time_request_paid_proven_and_receipted() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("0.00025", w.clock.now_ms())).await;

    // The payer's wallet receives the request and shows it open.
    let summary = wallet.receive(None).await.unwrap();
    assert_eq!(summary.applied.len(), 1, "{summary:?}");
    let view = wallet.request(&request).await.unwrap();
    assert_eq!(view.status, RequestStatus::Open);
    assert_eq!(view.amount, crate::common::btc("0.00025"));

    // It pays: attempt, rail, done, acceptance and proof.
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let PayOutcome::Paid { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(w.rail.executions(&attempt_id), 1);
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Paid
    );

    // The payee records the acceptance and the proof, verifies it and sends a receipt.
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1);
    assert_eq!(sales[0].status, PayeeStatus::ProofReceived);
    assert_eq!(sales[0].attempt_id, Some(attempt_id));
    let receipt = shop.confirm_payment(&sales[0].record).await.unwrap();
    assert!(receipt.is_some());
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        PayeeStatus::Receipted
    );

    // The payer stores the receipt.
    wallet.receive(None).await.unwrap();
    let held = wallet.request(&request).await.unwrap();
    assert_eq!(held.status, RequestStatus::Paid);
}

#[tokio::test]
async fn test_requests_view_carries_signed_created_at() {
    // The view carries the request's signed `created_at`, the payee app's time, not the
    // time the payer received it.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let sent_at = w.clock.now_ms();
    let request = request_from(&mut shop, w.alice_id(), draft("0.00025", sent_at)).await;
    w.clock.advance_ms(60_000);
    wallet.receive(None).await.unwrap();
    let view = wallet.request(&request).await.unwrap();
    assert_eq!(view.status, RequestStatus::Open);
    assert_eq!(view.created_at_ms, sent_at);
    assert_ne!(view.created_at_ms, w.clock.now_ms());
}

#[tokio::test]
async fn test_requests_unrecorded_view_carries_signed_created_at() {
    // A request whose record write the Dispatch refused for good shows its signed
    // `created_at` too.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let sent_at = w.clock.now_ms();
    let request = request_from(&mut shop, w.alice_id(), draft("0.00025", sent_at)).await;
    w.clock.advance_ms(60_000);
    crate::common::refuse_writes(&w.alice, 2);
    wallet.receive(None).await.unwrap();
    let view = wallet.request(&request).await.unwrap();
    assert_eq!(view.status, RequestStatus::Unrecorded);
    assert_eq!(view.created_at_ms, sent_at);
}

#[tokio::test]
async fn test_requests_views_carry_the_signed_terms() {
    // Both sides' views carry the request's own terms as signed, one-time or recurring, with
    // every optional term set or none, and so does a request the payer couldn't record.
    use paykit_lib::bodies::{Conversion, PaymentDeadline};
    use paykit_lib::{Asset, Decimal, Rate};

    use crate::common::{endpoint, refuse_writes};
    use crate::periods::monthly;

    let now = pubky_dispatch_client::testing::START_MS;
    let deadline = now + 48 * HOUR_MS;
    let rate = Rate::new(Asset::new("usd").unwrap(), Decimal::new("0.25").unwrap()).unwrap();
    let mut metadata = serde_json::Map::new();
    metadata.insert("order".into(), serde_json::json!({ "lines": [7, "tea"] }));
    let full = |draft: paykit_sdk::RequestDraft, conversion| {
        draft
            .with_accepted_endpoint_identifiers(vec![
                endpoint("btc-lightning-bolt11"),
                endpoint("usd-ach-account"),
            ])
            .with_conversion(conversion)
            .with_metadata(metadata.clone())
    };
    let bare = |mut draft: paykit_sdk::RequestDraft| {
        draft.proposal_expires_at_ms = None;
        draft
    };
    let cases = [
        (
            full(draft("1", now), Conversion::Fixed(vec![rate])).with_payment_deadline_ms(deadline),
            Some(PaymentDeadline::At(deadline)),
        ),
        (
            full(monthly(now, None), Conversion::PerPeriod)
                .with_period_deadline_s(3_600)
                .with_per_period_endpoints(),
            Some(PaymentDeadline::PeriodStart { seconds: 3_600 }),
        ),
        (bare(draft("1", now)), None),
        (bare(monthly(now, None)), None),
    ];
    for recorded in [true, false] {
        for (draft, payment_deadline) in &cases {
            let w = World::new();
            let mut wallet = w.wallet("wallet").await;
            let mut shop = w.shop().await;
            let sent_at = w.clock.now_ms();
            let request = request_from(&mut shop, w.alice_id(), draft.clone()).await;
            w.clock.advance_ms(1_000);
            if !recorded {
                refuse_writes(&w.alice, 2);
            }
            wallet.receive(None).await.unwrap();

            let view = wallet.request(&request).await.unwrap();
            assert_eq!(view.status == RequestStatus::Unrecorded, !recorded);
            assert_eq!(view.created_at_ms, sent_at);
            assert_eq!(view.proposal_expires_at_ms, draft.proposal_expires_at_ms);
            assert_eq!(view.payment_deadline, *payment_deadline);
            assert_eq!(view.recurrence, draft.recurrence);
            assert_eq!(view.destination, draft.destination);
            assert_eq!(view.per_period_endpoints, draft.per_period_endpoints);
            assert_eq!(
                view.accepted_endpoint_identifiers,
                draft.accepted_endpoint_identifiers
            );
            assert_eq!(view.conversion, draft.conversion);
            assert_eq!(view.metadata, draft.metadata);

            let sales = shop.payee_activity().await.unwrap();
            let [sale] = sales.entries.as_slice() else {
                panic!("{sales:?}");
            };
            assert_eq!(sale.created_at_ms, Some(sent_at));
            assert_eq!(sale.proposal_expires_at_ms, draft.proposal_expires_at_ms);
            assert_eq!(sale.payment_deadline, *payment_deadline);
            assert_eq!(sale.recurrence, draft.recurrence);
            assert_eq!(sale.destination.as_ref(), Some(&draft.destination));
            assert_eq!(sale.per_period_endpoints, draft.per_period_endpoints);
            assert_eq!(
                sale.accepted_endpoint_identifiers,
                draft.accepted_endpoint_identifiers
            );
            assert_eq!(sale.conversion, draft.conversion);
            assert_eq!(sale.metadata, draft.metadata);
        }
    }
}

#[tokio::test]
async fn test_requests_views_carry_who_stopped_and_the_other_sides_reason() {
    // Each side's view says who stopped the request, whichever side did. It carries the reason
    // the other side gave, and none when no reason was given or its own side stopped it.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Stop {
        PayeeCancels,
        PayerRejects,
        PayerCancels,
    }
    let now = pubky_dispatch_client::testing::START_MS;
    for draft in [draft("1", now), crate::periods::monthly(now, None)] {
        for stop in [Stop::PayeeCancels, Stop::PayerRejects, Stop::PayerCancels] {
            for reason in [Some("sold out".to_owned()), None] {
                let w = World::new();
                let mut wallet = w.wallet("wallet").await;
                let mut shop = w.shop().await;
                let request = request_from(&mut shop, w.alice_id(), draft.clone()).await;
                wallet.receive(None).await.unwrap();
                let view = wallet.request(&request).await.unwrap();
                assert_eq!((view.stop_reason, view.stopped_by), (None, None));
                let sale = shop.payee_activity().await.unwrap().entries.remove(0);
                assert_eq!((sale.stop_reason, sale.stopped_by), (None, None));

                match stop {
                    Stop::PayeeCancels => {
                        shop.cancel_sent_request(&sale.record, reason.clone())
                            .await
                            .unwrap();
                        wallet.receive(None).await.unwrap();
                    }
                    Stop::PayerRejects => {
                        wallet
                            .reject_request(&request, reason.clone())
                            .await
                            .unwrap();
                        shop.receive(None).await.unwrap();
                    }
                    Stop::PayerCancels => {
                        wallet
                            .cancel_request(&request, reason.clone())
                            .await
                            .unwrap();
                        shop.receive(None).await.unwrap();
                    }
                }
                let view = wallet.request(&request).await.unwrap();
                let sale = shop.payee_activity().await.unwrap().entries.remove(0);
                let (payer_status, payee_status) = match stop {
                    Stop::PayerRejects => (RequestStatus::Rejected, PayeeStatus::Rejected),
                    _ => (RequestStatus::Cancelled, PayeeStatus::Cancelled),
                };
                assert_eq!(view.status, payer_status, "{stop:?}");
                assert_eq!(sale.status, payee_status, "{stop:?}");
                let (to_payer, to_payee) = match stop {
                    Stop::PayeeCancels => (reason, None),
                    _ => (None, reason),
                };
                assert_eq!(view.stop_reason, to_payer, "{stop:?}");
                assert_eq!(sale.stop_reason, to_payee, "{stop:?}");
                let by = match stop {
                    Stop::PayeeCancels => StoppedBy::Payee,
                    Stop::PayerRejects | Stop::PayerCancels => StoppedBy::Payer,
                };
                assert_eq!(view.stopped_by, Some(by), "{stop:?}");
                assert_eq!(sale.stopped_by, Some(by), "{stop:?}");
            }
        }
    }
}

#[tokio::test]
async fn test_requests_stop_reason_when_the_payees_cancellation_crosses_a_rejection_or_payment() {
    for paid in [false, true] {
        let w = World::new();
        let (mut wallet, mut shop, request) = received_request(&w, "1").await;
        let record = shop.payee_activity().await.unwrap()[0].record;

        let (payer_status, payee_status) = if paid {
            let outcome = wallet
                .pay_request(&request, PayOptions::default())
                .await
                .outcome
                .unwrap();
            assert!(matches!(outcome, PayOutcome::Paid { .. }));
            (
                (RequestStatus::Paid, None),
                (PayeeStatus::ProofReceived, None),
            )
        } else {
            wallet
                .reject_request(&request, Some("too expensive".into()))
                .await
                .unwrap();
            // Each view names who sent the message its own status comes from.
            (
                (RequestStatus::Rejected, Some(StoppedBy::Payer)),
                (PayeeStatus::Cancelled, Some(StoppedBy::Payee)),
            )
        };
        let cancellation = shop
            .cancel_sent_request(&record, Some("sold out".into()))
            .await
            .unwrap();
        let received = wallet.receive(None).await.unwrap();
        assert!(received.applied.contains(&cancellation), "{received:?}");
        shop.receive(None).await.unwrap();

        let view = wallet.request(&request).await.unwrap();
        assert_eq!((view.status, view.stopped_by), payer_status);
        assert_eq!(view.stop_reason, None);
        let sale = shop.payee_activity().await.unwrap().entries.remove(0);
        assert_eq!((sale.status, sale.stopped_by), payee_status);
        assert_eq!(sale.stop_reason, None);
    }
}

#[tokio::test]
async fn test_requests_stop_reason_when_a_proof_follows_the_payers_cancellation() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (request, attempt) = crate::paid_after_failure::handed_off_with(
        &w,
        &mut wallet,
        &mut shop,
        draft("1", w.clock.now_ms()),
    )
    .await;
    w.rail.settle(&attempt, false);
    wallet.resume_payments().await.unwrap();
    wallet
        .cancel_request(&request, Some("payment failed".into()))
        .await
        .unwrap();
    shop.receive(None).await.unwrap();
    let sale = shop.payee_activity().await.unwrap().entries.remove(0);
    assert_eq!(sale.status, PayeeStatus::Cancelled);
    assert_eq!(sale.stop_reason.as_deref(), Some("payment failed"));
    assert_eq!(sale.stopped_by, Some(StoppedBy::Payer));

    w.rail.complete_after_failure(&attempt);
    wallet.resume_payments().await.unwrap();
    shop.receive(None).await.unwrap();
    let sale = shop.payee_activity().await.unwrap().entries.remove(0);
    assert_eq!(sale.status, PayeeStatus::ProofReceived);
    assert_eq!(sale.stop_reason, None);
    assert!(shop.confirm_payment(&sale.record).await.unwrap().is_some());
    let sale = shop.payee_activity().await.unwrap().entries.remove(0);
    assert_eq!(sale.status, PayeeStatus::Receipted);
    assert_eq!((sale.stop_reason, sale.stopped_by), (None, None));
}

#[tokio::test]
async fn test_one_time_payer_rejects_and_the_payee_sees_it() {
    let w = World::new();
    let (mut wallet, mut shop, request) = received_request(&w, "1").await;

    wallet
        .reject_request(&request, Some("user_rejected".into()))
        .await
        .unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Rejected
    );
    // A rejected request isn't paid, and isn't rejected twice.
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Rejected));
    let again = wallet.reject_request(&request, None).await.unwrap_err();
    assert_eq!(again.refusal(), Some(&Refusal::Rejected));

    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        PayeeStatus::Rejected
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_one_time_payer_cancels_and_the_payee_sees_it() {
    let w = World::new();
    let (mut wallet, mut shop, request) = received_request(&w, "1").await;

    wallet.cancel_request(&request, None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Cancelled
    );
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        PayeeStatus::Cancelled
    );
}

#[tokio::test]
async fn test_one_time_payee_cancels_and_the_payer_makes_no_attempt() {
    let w = World::new();
    let (mut wallet, mut shop, request) = received_request(&w, "1").await;

    let record = shop.payee_activity().await.unwrap()[0].record;
    shop.cancel_sent_request(&record, None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        PayeeStatus::Cancelled
    );
    let twice = shop.cancel_sent_request(&record, None).await.unwrap_err();
    assert_eq!(twice.refusal(), Some(&Refusal::Cancelled));

    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Cancelled
    );
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Cancelled));
    assert!(w.rail.all_executions().is_empty());
}

/// Bob cancels after Alice's wallet commits `Paying` and before it calls the payment
/// method (Paykit spec 8.1, "Messages that cross").
async fn pay_across_cancellation(
    w: &World,
    behaviour: Behaviour,
) -> (Paykit, Paykit, RequestRef, PayOutcome) {
    let store = std::sync::Arc::new(crate::period_payments::StageStore::default());
    let mut wallet = w.wallet_on("wallet", store.clone()).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();

    let record = shop.payee_activity().await.unwrap()[0].record;
    let rail = std::sync::Arc::clone(&w.rail);
    let (finished, seller) = std::sync::mpsc::channel();
    store.on_stage("paying", move || {
        assert!(rail.all_pay_calls().is_empty());
        let cancelled = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(async move {
                    let id = shop.cancel_sent_request(&record, None).await.unwrap();
                    (shop, id)
                })
        })
        .join()
        .unwrap();
        assert!(finished.send(cancelled).is_ok());
    });
    w.rail.next(behaviour);
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert_eq!(w.rail.all_pay_calls(), [(outcome.attempt_id(), 1)].into());
    let (shop, cancellation) = seller.try_recv().unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        PayeeStatus::Cancelled
    );
    let got = wallet.receive(None).await.unwrap();
    assert!(got.applied.contains(&cancellation), "{got:?}");
    (wallet, shop, request, outcome)
}

#[tokio::test]
async fn test_one_time_payees_cancellation_crossing_a_payment_is_paid_and_credited() {
    let w = World::new();
    let (mut wallet, mut shop, request, outcome) =
        Box::pin(pay_across_cancellation(&w, Behaviour::Succeed)).await;
    let PayOutcome::Paid { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Paid
    );
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::AlreadyPaid));
    assert_eq!(w.rail.all_pay_calls(), [(attempt_id, 1)].into());

    shop.receive(None).await.unwrap();
    let sale = &shop.payee_activity().await.unwrap()[0];
    assert_eq!(sale.status, PayeeStatus::ProofReceived);
    assert_eq!(sale.attempt_id, Some(attempt_id));
    let receipt = shop.confirm_payment(&sale.record).await.unwrap().unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        PayeeStatus::Receipted
    );
    wallet.receive(None).await.unwrap();
    let held = wallet.request(&request).await.unwrap();
    assert_eq!(held.receipt.unwrap().msg_id, receipt);
}

#[tokio::test]
async fn test_one_time_payees_cancellation_crossing_a_failed_payment_shows_cancelled() {
    let w = World::new();
    let (mut wallet, mut shop, request, outcome) =
        Box::pin(pay_across_cancellation(&w, Behaviour::Fail)).await;
    assert!(matches!(outcome, PayOutcome::Failed { .. }), "{outcome:?}");
    assert!(w.rail.all_executions().is_empty());
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Cancelled
    );
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Cancelled));
    assert_eq!(w.rail.all_pay_calls(), [(outcome.attempt_id(), 1)].into());

    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        PayeeStatus::Cancelled
    );
}

#[tokio::test]
async fn test_one_time_rejection_refused_while_a_payment_is_in_progress() {
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;

    w.rail.next(Behaviour::Hang);
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let PayOutcome::Pending { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(
        crate::common::as_listed(&wallet, &request).await.status,
        RequestStatus::BeingPaidHere
    );
    let refused = wallet.reject_request(&request, None).await.unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::PaymentInProgress));

    // The payment settles late; resuming reports it, once.
    w.rail.settle(&attempt_id, true);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Paid { .. }]),
        "{resumed:?}"
    );
    assert_eq!(w.rail.executions(&attempt_id), 1);
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Paid
    );
}

#[tokio::test]
async fn test_one_time_expired_request_refused() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut short = draft("1", w.clock.now_ms());
    short.proposal_expires_at_ms = Some(w.clock.now_ms() + HOUR_MS);
    let request = request_from(&mut shop, w.alice_id(), short).await;
    wallet.receive(None).await.unwrap();

    // Deadlines are read on the service's clock (Paykit spec 7.1): the wallet learns its
    // time from the next answer it verifies.
    w.clock.advance_ms(2 * HOUR_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(
        crate::common::as_listed(&wallet, &request).await.status,
        RequestStatus::Expired
    );
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::DeadlinePassed));
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_one_time_request_within_its_expiry_is_paid() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut short = draft("1", w.clock.now_ms());
    short.proposal_expires_at_ms = Some(w.clock.now_ms() + HOUR_MS);
    let request = request_from(&mut shop, w.alice_id(), short).await;
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(HOUR_MS / 2);
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

#[tokio::test]
async fn test_one_time_failed_payment_writes_failed_and_may_be_paid_again() {
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;

    w.rail.next(Behaviour::Fail);
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Failed { .. }), "{outcome:?}");
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Open
    );
    let again = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(again, PayOutcome::Paid { .. }), "{again:?}");
}

#[tokio::test]
async fn test_one_time_rail_refusal_writes_failed_and_may_be_paid_again() {
    // A refusal says nothing was and nothing will be submitted (Paykit spec 7.2, "Failed
    // means definitively not paid"): the attempt is written `failed` and the journal entry
    // finished, so a resume repeats nothing and a replacement payment goes ahead.
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;

    w.rail.next(Behaviour::Refuse);
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Failed { .. }), "{outcome:?}");
    wallet.acknowledge_payment_outcome(&outcome).await.unwrap();
    assert!(wallet.resume_payments().await.unwrap().is_empty());
    assert!(w.rail.all_executions().is_empty());
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Open
    );
    let again = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let PayOutcome::Paid { attempt_id, .. } = again else {
        panic!("{again:?}");
    };
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_one_time_transfer_of_another_amount_refused() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut fixed = draft("1", w.clock.now_ms());
    let mut endpoints = std::collections::BTreeMap::new();
    endpoints.insert(
        crate::common::endpoint("btc-lightning-bolt11"),
        paykit_lib::PaymentEndpointPayload::new("lnbc?amount=2").unwrap(),
    );
    fixed.destination = paykit_lib::bodies::RequestDestination::Endpoints(endpoints);
    let request = request_from(&mut shop, w.alice_id(), fixed).await;
    wallet.receive(None).await.unwrap();
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::Transfer { .. })),
        "{refused:?}"
    );
    assert!(wallet.payments().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_one_time_payee_activity_store_failure_is_an_error() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let failing = std::sync::Arc::new(FailingRecordReads::default());
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            paykit_sdk::AppScopes::new().request().build().unwrap(),
            paykit_sdk::PaykitConfig::default(),
            std::sync::Arc::clone(&failing)
                as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
        )
        .await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let sold = shop.payee_activity().await.unwrap();
    assert_eq!(sold.len(), 1);
    // The list reads each record once: a second read of the one record would fail.
    let record = pubky_dispatch_core::enc::b64(&sold[0].record);
    failing.fail_get_after(format!("rec/{record}").as_bytes(), 1);
    assert_eq!(shop.payee_activity().await.unwrap().len(), 1);
    failing.heal();
    // A record or a listing that can't be read is the answer, never a list that silently
    // leaves records out.
    for fail in [FailingRecordReads::arm, FailingRecordReads::arm_scans] {
        fail(&failing);
        let error = shop.payee_activity().await.unwrap_err();
        assert!(
            matches!(
                error,
                paykit_sdk::PaykitError::Client(pubky_dispatch_client::app::AppError::Store(_))
            ),
            "{error:?}"
        );
        failing.heal();
    }
}

/// A one-time request from bob's `shop` to alice, signed and not delivered, with its hash.
fn unsent_request(w: &World) -> (pubky_dispatch_core::message::MessagePlaintext, [u8; 32]) {
    let body = serde_json::json!({
        "amount": { "asset": "btc", "value": "1" },
        "payment_reference": "order-1",
        "proposal_expires_at": null,
        "payment_endpoints": { "btc-lightning-bolt11": "lnbc1invoice" }
    });
    let serde_json::Value::Object(body) = body else {
        unreachable!()
    };
    let plaintext = w.sign_as(
        &w.bob,
        "shop",
        &w.alice,
        "paykit.payment_request",
        vec![],
        body,
    );
    let hash = plaintext.hash();
    (plaintext, hash)
}

/// Bob's cancellation of the request `hash`, entered for alice's apps `targets`.
pub(crate) fn cancel_to(w: &World, targets: &[[u8; 16]], hash: [u8; 32]) -> String {
    let body = paykit_lib::bodies::RequestReply {
        reason: None,
        label: None,
    }
    .to_body()
    .unwrap();
    w.inject(
        &w.bob,
        "shop",
        &w.alice,
        targets,
        "paykit.payment_request_cancellation",
        vec![hash],
        body,
    )
}

#[tokio::test]
async fn test_one_time_cancellation_before_its_request_keeps_it_cancelled() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    // The request reaches the wallet unopenable, so it holds no record of it; then bob's
    // cancellation of it arrives, and the cursor moves past it.
    let (request, hash) = unsent_request(&w);
    let cancellation = cancel_to(&w, &[wallet.app_id()], hash);
    let got = wallet.receive(None).await.unwrap();
    assert!(got.applied.contains(&cancellation), "{got:?}");
    // The request is re-sent and opened: it is cancelled, and never payable (Paykit spec
    // 8.1).
    w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &request);
    let got = wallet.receive(None).await.unwrap();
    assert_eq!(got.applied.len(), 1, "{got:?}");
    let request = paykit_sdk::RequestRef {
        payee: w.bob_id(),
        request_hash: hash,
    };
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Cancelled
    );
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Cancelled));
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_one_time_cancellation_kept_applies_to_another_wallets_record() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let _shop = w.shop().await;
    // The wallet gets bob's cancellation before the request; the phone gets only the
    // request, and writes its record without the cancellation.
    let (request, hash) = unsent_request(&w);
    cancel_to(&w, &[wallet.app_id()], hash);
    wallet.receive(None).await.unwrap();
    w.deliver(&w.bob, "shop", &w.alice, &[phone.app_id()], &request);
    phone.receive(None).await.unwrap();
    let request = paykit_sdk::RequestRef {
        payee: w.bob_id(),
        request_hash: hash,
    };
    assert_eq!(
        phone.request(&request).await.unwrap().status,
        RequestStatus::Open
    );
    // The wallet pays from the phone's record: the cancellation it kept goes into the record
    // first, and the payment is refused.
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Cancelled));
    assert!(w.rail.all_executions().is_empty());
    phone.receive(None).await.unwrap();
    assert_eq!(
        phone.request(&request).await.unwrap().status,
        RequestStatus::Cancelled
    );
}

#[tokio::test]
async fn test_one_time_receipt_naming_another_proof_leaves_the_proof_recordable() {
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    let attempt_id = pay_hanging(&w, &mut wallet, &request).await;
    // This receipt names a different proof. The attempt stays open for the method's report.
    let body = paykit_lib::bodies::PaymentReceipt {
        attempt_id,
        billing_period: None,
        metadata: None,
        payment_reference: None,
    }
    .to_body(2)
    .unwrap();
    w.inject(
        &w.bob,
        "shop",
        &w.alice,
        &[wallet.app_id()],
        "paykit.payment_receipt",
        vec![[7; 32], request.request_hash],
        body,
    );
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::BeingPaidHere
    );
    // The payment completes: its proof is still recorded, in a record readers take (Paykit
    // wire 5.3), and sent.
    w.rail.settle(&attempt_id, true);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [PayOutcome::Paid {
                proof_msg_id: Some(_),
                ..
            }]
        ),
        "{resumed:?}"
    );
    let key = wallet.request(&request).await.unwrap().record;
    let held = wallet.app().shared_record(&key).await.unwrap().unwrap();
    let value: serde_json::Value = serde_json::from_slice(held.content.value().unwrap()).unwrap();
    assert!(!value["proof"].is_null());
    assert!(value["receipt"].is_null());
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"pr/")
            .await
            .unwrap()
            .len(),
        1
    );
}

// ---------------------------------------------------------------------------------------
// The kept-copy stop (Paykit spec 8.1): a payee's cancellation that can't be placed in its
// record still refuses every new attempt

/// The next `n` batches the wallet's Dispatch is sent are refused, `403`: the app's
/// placements of a kept cancellation among them.
pub(crate) fn refuse_batches(w: &World, n: usize) {
    for _ in 0..n {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
                current: serde_json::Value::Null,
            });
    }
}

/// Alice's wallet on `store`, holding bob's request, which bob then cancels; the wallet
/// receives the cancellation, and its placement in the record is refused.
async fn cancelled_unplaced(
    w: &World,
    store: std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
) -> (paykit_sdk::Paykit, paykit_sdk::RequestRef) {
    let mut wallet = w.wallet_on("wallet", store).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let record = shop.payee_activity().await.unwrap()[0].record;
    shop.cancel_sent_request(&record, Some("sold out".into()))
        .await
        .unwrap();
    refuse_batches(w, 1);
    wallet.receive(None).await.unwrap();
    (wallet, request)
}

/// The record holds no cancellation: the placement failed.
async fn record_uncancelled(wallet: &paykit_sdk::Paykit, request: &paykit_sdk::RequestRef) {
    assert!(
        !is_cancelled_in_its_record(wallet, request).await,
        "the cancellation was placed"
    );
}

/// Whether the record `wallet` holds of `request` has a cancellation.
pub(crate) async fn is_cancelled_in_its_record(
    wallet: &paykit_sdk::Paykit,
    request: &paykit_sdk::RequestRef,
) -> bool {
    let key = wallet.request(request).await.unwrap().record;
    let held = wallet.app().shared_record(&key).await.unwrap().unwrap();
    let value: serde_json::Value = serde_json::from_slice(held.content.value().unwrap()).unwrap();
    !value["cancellation"].is_null()
}

#[tokio::test]
async fn test_one_time_kept_stop_reads_its_record_again_only_with_a_kept_copy() {
    // The request's view reads the record for a kept stop only when a kept copy exists: here
    // one does, so the list binds the record twice, and shows the request cancelled.
    let w = World::new();
    let (wallet, request) = cancelled_unplaced(&w, crate::common::store()).await;
    record_uncancelled(&wallet, &request).await;
    let before = wallet.activity_binds();
    let shown = wallet.requests().await.unwrap();
    assert_eq!(wallet.activity_binds() - before, 2);
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].status, RequestStatus::Cancelled);
    assert_eq!(shown[0].stop_reason.as_deref(), Some("sold out"));
}

#[tokio::test]
async fn test_one_time_kept_stop_shows_over_the_attempt_it_crosses() {
    // The payment is still under way when bob's cancellation comes: the request shows cancelled
    // before the cancellation can be recorded, as it does after. A payment made still counts.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let attempt_id = crate::common::pay_hanging(&w, &mut wallet, &request).await;
    let record = shop.payee_activity().await.unwrap()[0].record;
    let reason = Some("sold out".into());
    shop.cancel_sent_request(&record, reason).await.unwrap();
    refuse_batches(&w, 1);
    wallet.receive(None).await.unwrap();
    record_uncancelled(&wallet, &request).await;
    let kept = crate::common::as_listed(&wallet, &request).await;
    wallet.receive(None).await.unwrap();
    assert!(is_cancelled_in_its_record(&wallet, &request).await);
    let recorded = crate::common::as_listed(&wallet, &request).await;
    for shown in [kept, recorded] {
        assert_eq!(shown.status, RequestStatus::Cancelled);
        assert_eq!(shown.stopped_by, Some(StoppedBy::Payee));
        assert_eq!(shown.stop_reason.as_deref(), Some("sold out"));
    }
    w.rail.settle(&attempt_id, true);
    wallet.resume_payments().await.unwrap();
    let paid = crate::common::as_listed(&wallet, &request).await;
    assert_eq!(paid.status, RequestStatus::Paid);
}

#[tokio::test]
async fn test_one_time_list_refuses_an_unreadable_cancellation_key() {
    let w = World::new();
    let (mut wallet, request) = cancelled_unplaced(&w, crate::common::store()).await;
    record_uncancelled(&wallet, &request).await;
    assert_eq!(
        wallet.requests().await.unwrap()[0].status,
        RequestStatus::Cancelled
    );
    crate::local_state::damage_stop_key(&mut wallet, b"kc/").await;
    let error = wallet.request(&request).await.unwrap_err();
    assert!(crate::local_state::corrupt(&error), "{error:?}");
    let error = wallet.requests().await.unwrap_err();
    assert!(crate::local_state::corrupt(&error), "{error:?}");
}

#[tokio::test]
async fn test_one_time_kept_stop_in_a_list_is_its_own_requests_alone() {
    // A list shows each request as the request alone is shown, the kept stop on its own.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let stopped = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let record = shop.payee_activity().await.unwrap()[0].record;
    let open = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    shop.cancel_sent_request(&record, None).await.unwrap();
    refuse_batches(&w, 1);
    wallet.receive(None).await.unwrap();
    record_uncancelled(&wallet, &stopped).await;
    let shown = wallet.requests().await.unwrap();
    assert_eq!(shown.len(), 2);
    for (request, status) in [
        (stopped, RequestStatus::Cancelled),
        (open, RequestStatus::Open),
    ] {
        let alone = wallet.request(&request).await.unwrap();
        assert_eq!(alone.status, status);
        assert!(shown.entries.contains(&alone), "{shown:?}");
    }

    // A kept copy that doesn't read says nothing of another record's request, and is a
    // corrupt store for its own.
    let kept = wallet.app().protocol_scan("paykit", b"kc/").await.unwrap();
    let [(key, _)] = &kept[..] else {
        panic!("one kept copy: {kept:?}");
    };
    let key = String::from_utf8(key.clone()).unwrap();
    let own = pubky_dispatch_core::enc::b64(&wallet.request(&stopped).await.unwrap().record);
    let other = key.replace(&own, &pubky_dispatch_core::enc::b64(&[3; 32]));
    assert_ne!(other, key);
    let damaged = serde_json::json!({});
    crate::local_state::put(&mut wallet, &other, &damaged).await;
    assert_eq!(wallet.requests().await.unwrap(), shown);
    crate::local_state::put(&mut wallet, &key, &damaged).await;
    let error = wallet.requests().await.unwrap_err();
    assert!(crate::local_state::corrupt(&error), "{error:?}");
    let error = wallet.request(&stopped).await.unwrap_err();
    assert!(crate::local_state::corrupt(&error), "{error:?}");
    wallet.request(&open).await.unwrap();
}

#[tokio::test]
async fn test_one_time_kept_stop_refuses_a_first_payment_it_couldnt_place() {
    let w = World::new();
    let (mut wallet, request) = cancelled_unplaced(&w, crate::common::store()).await;
    record_uncancelled(&wallet, &request).await;
    // The placement before the payment is refused too: the kept stop refuses it.
    refuse_batches(&w, 1);
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Cancelled));
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_one_time_kept_stop_refuses_a_payment_after_a_resume() {
    let w = World::new();
    let store = crate::common::store();
    let (wallet, request) = cancelled_unplaced(&w, std::sync::Arc::clone(&store)).await;
    let app_id = wallet.app_id();
    drop(wallet);
    // Restarted: the resume's placement and the one before the payment are refused.
    let mut wallet = w
        .load_on_clock(&w.alice, store, app_id, std::sync::Arc::clone(&w.clock))
        .await;
    refuse_batches(&w, 1);
    let _ = wallet.resume_payments().await;
    record_uncancelled(&wallet, &request).await;
    refuse_batches(&w, 1);
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Cancelled));
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_one_time_kept_stop_refuses_a_payment_after_a_restore() {
    let w = World::new();
    let (mut wallet, request) = cancelled_unplaced(&w, crate::common::store()).await;
    // A backup holding the kept stop, restored; its placements are refused.
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut app = paykit_sdk::Paykit::restore(
        w.env(&w.alice, crate::common::store()),
        paykit_sdk::PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    // Establish the restored client's first page before refusing the SDK's placement.
    crate::common::first_client_read(&mut app).await;
    assert!(app.app().restore_held_cursor().is_some());
    // Refused at the reconciliation, at the finish's receive and at the finish.
    refuse_batches(&w, 3);
    let _ = app.reconcile().await;
    app.finish_restore().await.unwrap();
    record_uncancelled(&app, &request).await;
    refuse_batches(&w, 1);
    let refused = app
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Cancelled));
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_one_time_request_waits_for_the_payer_to_admit_the_payee() {
    // Alice's wallet hasn't invited bob: her Dispatch doesn't admit his request, which waits
    // for her, not for the shop's certificate. Once she invites him, it goes.
    let w = World::new();
    let mut wallet = w
        .join(
            &w.alice,
            "wallet",
            paykit_sdk::AppScopes::new().pay().build().unwrap(),
        )
        .await;
    let mut shop = w.shop().await;
    let sent = shop
        .send_request(w.alice_id(), draft("1", w.clock.now_ms()))
        .await
        .unwrap();
    let since = w.clock.now_ms();
    assert!(
        matches!(
            sent.delivery,
            MessageDelivery::WaitingForAdmission { since_ms, tries: 1 } if since_ms == since
        ),
        "{:?}",
        sent.delivery
    );
    assert_eq!(
        shop.message_delivery(&sent.msg_id).await.unwrap(),
        Some(sent.delivery.clone())
    );
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    shop.flush().await.unwrap();
    assert!(
        matches!(
            shop.message_delivery(&sent.msg_id).await.unwrap(),
            Some(MessageDelivery::Accepted { .. })
        ),
        "{:?}",
        shop.message_delivery(&sent.msg_id).await
    );
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_one_time_request_kept_is_sent_once_by_the_next_write() {
    // The request's batch can't connect: the client keeps it. The call reports the request
    // sent and kept, not a failure a host would answer with a second request; the next
    // flush sends the kept batch, and alice gets one request.
    let w = World::new();
    w.alice.dispatch().keep_passed_entries();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/ops".into(),
            after: 0,
        });
    let sent = shop
        .send_request(w.alice_id(), draft("1", w.clock.now_ms()))
        .await
        .unwrap();
    assert!(
        matches!(sent.delivery, MessageDelivery::Kept { .. }),
        "{:?}",
        sent.delivery
    );
    assert_eq!(
        shop.message_delivery(&sent.msg_id).await.unwrap(),
        Some(sent.delivery.clone())
    );
    shop.flush().await.unwrap();
    assert!(
        matches!(
            shop.message_delivery(&sent.msg_id).await.unwrap(),
            Some(MessageDelivery::Accepted { .. })
        ),
        "{:?}",
        shop.message_delivery(&sent.msg_id).await
    );
    wallet.receive(None).await.unwrap();
    let requests = wallet.requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(Some(requests[0].request), sent.request);
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), 1);
}

/// Bob's shop on `store`.
async fn shop_on(
    w: &World,
    store: std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
) -> paykit_sdk::Paykit {
    w.join_with(
        &w.bob,
        "shop",
        paykit_sdk::AppScopes::new().request().build().unwrap(),
        paykit_sdk::PaykitConfig::default(),
        store,
    )
    .await
}

#[tokio::test]
async fn test_one_time_send_finds_its_request_when_the_store_loses_the_batchs_state() {
    // The store fails around the request's own batch, kept or applied, and answers again: the
    // call looks, and reports the one request sent.
    for recurring in [false, true] {
        for applied in [false, true] {
            let w = World::new();
            w.alice.dispatch().keep_passed_entries();
            let _wallet = w.wallet("wallet").await;
            let store = std::sync::Arc::new(crate::common::FailNextKeep::default());
            let mut shop = shop_on(&w, std::sync::Arc::clone(&store) as _).await;
            let asked = if recurring {
                crate::periods::monthly(w.clock.now_ms(), None)
            } else {
                draft("1", w.clock.now_ms())
            };
            if applied {
                store.lose_settle_answer();
            } else {
                store.lose_keep_answer();
                store.fail_next_pending_read();
            }
            let sent = shop.send_request(w.alice_id(), asked).await.unwrap();
            assert_eq!(
                matches!(sent.delivery, MessageDelivery::Kept { .. }),
                !applied,
                "{:?}",
                sent.delivery
            );
            while shop.receive(None).await.unwrap().report.more {}
            shop.flush().await.unwrap();
            let listed = shop.payee_activity().await.unwrap();
            assert_eq!(listed.left_out, 0);
            assert_eq!(listed.len(), 1, "recurring {recurring}, applied {applied}");
            assert_eq!(listed[0].request_hash, sent.request.map(|r| r.request_hash));
            assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), 1);
        }
    }
}

#[tokio::test]
async fn test_one_time_send_says_maybe_while_the_store_cant_say() {
    // The store loses the answer of the commit that keeps the batch, and nothing of the batch
    // reads after it: the answer isn't a plain store failure, and the look the docs name finds
    // the one request.
    let w = World::new();
    w.alice.dispatch().keep_passed_entries();
    let _wallet = w.wallet("wallet").await;
    let store = std::sync::Arc::new(crate::common::FailNextKeep::default());
    let mut shop = shop_on(&w, std::sync::Arc::clone(&store) as _).await;
    let asked = draft("1", w.clock.now_ms());
    let reference = asked.payment_reference.clone();
    store.lose_keep_answer();
    store.fail_pending_reads();
    let error = shop.send_request(w.alice_id(), asked).await.unwrap_err();
    assert!(matches!(error, PaykitError::MaybeSent(_)), "{error:?}");
    assert!(!error.is_wait());
    store.heal_pending();
    while shop.receive(None).await.unwrap().report.more {}
    shop.flush().await.unwrap();
    let listed = shop.payee_activity().await.unwrap();
    assert_eq!((listed.len(), listed.left_out), (1, 0));
    assert_eq!(listed[0].payment_reference, Some(reference));
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), 1);
}

/// Bob's shop asks with its batch refused for good, `stale` by its data epoch, and the store
/// then failing: the client dropped the batch, so nothing is recorded or queued. The call fails
/// as a store failure, and made again it sends the one request.
async fn send_fails_once_its_batch_is_dropped(stale: bool) {
    let w = World::new();
    w.alice.dispatch().keep_passed_entries();
    let _wallet = w.wallet("wallet").await;
    let store = std::sync::Arc::new(crate::common::FailNextKeep::default());
    let mut shop = shop_on(&w, std::sync::Arc::clone(&store) as _).await;
    if stale {
        // The batch is sealed again at the new data epoch, and never kept.
        w.bob.next_doc(|body| body.data_epoch += 1).unwrap();
        let cert = shop.app().cert().clone();
        crate::unrequested::store_bundle_at(&w.bob, w.bob.dispatch(), shop.app_id(), &cert, 1);
        store.fail_keep_after_settle();
    } else {
        // The drop's own commit applies and its answer is lost.
        w.bob
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::BadRequest,
                current: serde_json::Value::Null,
            });
        store.lose_settle_answer();
    }
    let sent = shop
        .send_request(w.alice_id(), draft("1", w.clock.now_ms()))
        .await;
    assert!(
        matches!(
            sent,
            Err(PaykitError::Client(
                pubky_dispatch_client::app::AppError::Store(_)
            ))
        ),
        "{sent:?}"
    );
    while shop.receive(None).await.unwrap().report.more {}
    shop.flush().await.unwrap();
    let listed = shop.payee_activity().await.unwrap();
    assert_eq!((listed.len(), listed.left_out), (0, 0));
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), 0);

    shop.send_request(w.alice_id(), draft("1", w.clock.now_ms()))
        .await
        .unwrap();
    shop.flush().await.unwrap();
    assert_eq!(shop.payee_activity().await.unwrap().len(), 1);
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), 1);
}

#[tokio::test]
async fn test_one_time_send_fails_when_the_store_fails_as_its_batch_is_sealed_again() {
    send_fails_once_its_batch_is_dropped(true).await;
}

#[tokio::test]
async fn test_one_time_send_fails_when_the_answer_of_its_batchs_drop_is_lost() {
    send_fails_once_its_batch_is_dropped(false).await;
}

#[tokio::test]
async fn test_one_time_send_reports_a_queued_request_when_the_delivery_doesnt_read() {
    // The request is recorded and queued, and the store then fails: the call still reports it
    // sent, so the host doesn't send a second one.
    let w = World::new();
    w.alice.dispatch().keep_passed_entries();
    let _wallet = w.wallet("wallet").await;
    let store = std::sync::Arc::new(crate::common::FailNextKeep::default());
    let mut shop = shop_on(&w, std::sync::Arc::clone(&store) as _).await;
    store.fail_outbox_after_queue();
    let sent = shop
        .send_request(w.alice_id(), draft("1", w.clock.now_ms()))
        .await
        .unwrap();
    assert_eq!(
        sent.delivery,
        MessageDelivery::Queued {
            tries: 0,
            last_error: None
        }
    );
    store.heal_outbox();
    shop.flush().await.unwrap();
    assert!(matches!(
        shop.message_delivery(&sent.msg_id).await.unwrap(),
        Some(MessageDelivery::Accepted { .. })
    ));
    let listed = shop.payee_activity().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed[0].request_hash,
        Some(sent.request.unwrap().request_hash)
    );
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), 1);
}

#[tokio::test]
async fn test_one_time_send_whose_batch_isnt_kept_leaves_no_request() {
    // The store fails the commit that would keep the batch, applying nothing, and answers
    // again: it comes as a plain store failure, no request exists, and none goes out.
    let w = World::new();
    w.alice.dispatch().keep_passed_entries();
    let _wallet = w.wallet("wallet").await;
    let store = std::sync::Arc::new(crate::common::FailNextKeep::default());
    let mut shop = shop_on(&w, std::sync::Arc::clone(&store) as _).await;
    store.fail_before_keep();
    let error = shop
        .send_request(w.alice_id(), draft("1", w.clock.now_ms()))
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            PaykitError::Client(pubky_dispatch_client::app::AppError::Store(_))
        ),
        "{error:?}"
    );
    while shop.receive(None).await.unwrap().report.more {}
    shop.flush().await.unwrap();
    let listed = shop.payee_activity().await.unwrap();
    assert_eq!((listed.len(), listed.left_out), (0, 0));
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), 0);
}

/// `app`'s message `msg_id`, recorded and queued by a call that reported no failure when the
/// try to deliver it failed, goes out once `store` answers again.
async fn goes_out_later(
    app: &mut paykit_sdk::Paykit,
    store: &crate::common::FailNextKeep,
    msg_id: &str,
) {
    store.heal_outbox();
    app.flush().await.unwrap();
    assert!(matches!(
        app.message_delivery(msg_id).await.unwrap(),
        Some(MessageDelivery::Accepted { .. })
    ));
}

#[tokio::test]
async fn test_one_time_answer_recorded_and_queued_is_no_failure_of_the_call() {
    // The payer's rejection and cancellation are recorded and queued, and the try to deliver
    // them fails: the call answers with the message, never as if nothing was sent.
    for cancel in [false, true] {
        let w = World::new();
        let store = std::sync::Arc::new(crate::common::FailNextKeep::default());
        let mut wallet = w
            .wallet_on("wallet", std::sync::Arc::clone(&store) as _)
            .await;
        let mut shop = w.shop().await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        store.fail_outbox_after_queue();
        let msg_id = if cancel {
            wallet.cancel_request(&request, None).await
        } else {
            wallet.reject_request(&request, None).await
        }
        .unwrap();
        goes_out_later(&mut wallet, &store, &msg_id).await;
        shop.receive(None).await.unwrap();
        assert_eq!(
            shop.payee_activity().await.unwrap()[0].status,
            if cancel {
                PayeeStatus::Cancelled
            } else {
                PayeeStatus::Rejected
            }
        );
    }
}

#[tokio::test]
async fn test_one_time_sent_request_cancelled_is_no_failure_when_its_delivery_fails() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let store = std::sync::Arc::new(crate::common::FailNextKeep::default());
    let mut shop = shop_on(&w, std::sync::Arc::clone(&store) as _).await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let record = shop.payee_activity().await.unwrap()[0].record;
    store.fail_outbox_after_queue();
    let msg_id = shop.cancel_sent_request(&record, None).await.unwrap();
    goes_out_later(&mut shop, &store, &msg_id).await;
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Cancelled
    );
}

#[tokio::test]
async fn test_one_time_receipt_recorded_and_queued_is_no_failure_when_its_delivery_fails() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let store = std::sync::Arc::new(crate::common::FailNextKeep::default());
    let mut shop = shop_on(&w, std::sync::Arc::clone(&store) as _).await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    shop.receive(None).await.unwrap();
    let record = shop.payee_activity().await.unwrap()[0].record;
    store.fail_outbox_after_queue();
    let msg_id = shop.confirm_payment(&record).await.unwrap().unwrap();
    goes_out_later(&mut shop, &store, &msg_id).await;
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        PayeeStatus::Receipted
    );
}

#[tokio::test]
async fn test_one_time_resend_request_queued_is_no_failure_when_its_delivery_fails() {
    let w = World::new();
    let store = std::sync::Arc::new(crate::common::FailNextKeep::default());
    let mut wallet = w
        .wallet_on("wallet", std::sync::Arc::clone(&store) as _)
        .await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    store.fail_outbox_after_queue();
    let ask =
        paykit_sdk::ResendSelection::default().with_request_hashes(vec![request.request_hash]);
    let msg_id = wallet.request_resend(w.bob_id(), ask).await.unwrap();
    goes_out_later(&mut wallet, &store, &msg_id).await;
}

fn unreachable_ops() -> pubky_dispatch_client::testing::Fault {
    pubky_dispatch_client::testing::Fault::Unreachable {
        path: "/ops".into(),
        after: 0,
    }
}

#[tokio::test]
async fn test_one_time_attempt_kept_unsent_stays_recorded_through_a_resume() {
    // The attempt's batch can't connect and is kept. A resume whose flush still can't send
    // it leaves the entry as it was: the claim can't show the attempt yet. Once the batch
    // goes, the resume finds the attempt open with no payment started and writes `failed`,
    // and the user pays once.
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    w.alice.dispatch().fail_next(unreachable_ops());
    let kept = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(kept.kept_batch().is_some(), "{kept:?}");
    let stage = |payments: Vec<paykit_sdk::PaymentView>| payments[0].stage;
    assert_eq!(
        stage(wallet.payments().await.unwrap()),
        paykit_sdk::Stage::Recorded
    );
    w.alice.dispatch().fail_next(unreachable_ops());
    w.alice.dispatch().fail_next(unreachable_ops());
    wallet.resume_payments().await.unwrap();
    assert_eq!(
        stage(wallet.payments().await.unwrap()),
        paykit_sdk::Stage::Recorded
    );
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Failed { .. }]),
        "{resumed:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    let paid = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_one_time_attempt_repeat_answered_with_an_unknown_code_is_never_taken_as_unpaid() {
    // The attempt's batch was applied and its answer lost, and its repeat is refused with a code
    // the client doesn't know, which tells nothing of the first send (Dispatch wire 7.6): the
    // attempt stays as it was, nothing is written over it and a second payment doesn't start.
    // Once the batch is answered, the resume finds the attempt open with no payment started
    // and writes `failed`, and the user pays once.
    for status in [403, 409] {
        let w = World::new();
        let (mut wallet, _shop, request) = received_request(&w, "1").await;
        let unknown_code = || pubky_dispatch_client::testing::Fault::UnknownCode {
            path: "/ops".into(),
            status,
            code: "a_later_code".into(),
            retry_after: None,
        };
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::LoseAnswer {
                path: "/ops".into(),
            });
        let lost = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap_err();
        let batch_id = lost.kept_batch().expect("the attempt's batch is kept");
        w.alice.dispatch().fail_next(unknown_code());
        w.alice.dispatch().fail_next(unknown_code());
        wallet.resume_payments().await.unwrap();
        assert_eq!(
            wallet.payments().await.unwrap()[0].stage,
            paykit_sdk::Stage::Recorded,
            "{status}"
        );
        assert!(
            matches!(
                wallet.app().kept_batch(batch_id).await.unwrap(),
                Some(pubky_dispatch_client::app::KeptBatchStatus::Kept { .. })
            ),
            "{status}"
        );
        let held = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome;
        assert!(
            matches!(
                held,
                Err(paykit_sdk::PaykitError::Refused(
                    paykit_sdk::Refusal::PaymentInProgress
                ))
            ),
            "{status}: {held:?}"
        );
        assert!(w.rail.all_executions().is_empty(), "{status}");
        let resumed = wallet.resume_payments().await.unwrap();
        assert!(
            matches!(resumed.as_slice(), [PayOutcome::Failed { .. }]),
            "{status}: {resumed:?}"
        );
        assert!(w.rail.all_executions().is_empty(), "{status}");
        let paid = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap();
        assert!(
            matches!(paid, PayOutcome::Paid { .. }),
            "{status}: {paid:?}"
        );
        assert_eq!(w.rail.all_executions().len(), 1, "{status}");
    }
}

#[tokio::test]
async fn test_one_time_request_kept_then_refused_reads_as_failed() {
    // The request's batch is kept, then refused for good when it is sent again: the
    // request never went out, and reads as failed, not as one delivered and forgotten.
    let w = World::new();
    let mut shop = w.shop().await;
    w.bob.dispatch().fail_next(unreachable_ops());
    let sent = shop
        .send_request(w.alice_id(), draft("1", w.clock.now_ms()))
        .await
        .unwrap();
    let MessageDelivery::Kept { batch_id } = sent.delivery else {
        panic!("{:?}", sent.delivery);
    };
    assert_eq!(
        shop.message_delivery(&sent.msg_id).await.unwrap(),
        Some(MessageDelivery::Kept { batch_id })
    );
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
            current: serde_json::Value::Null,
        });
    shop.flush().await.unwrap();
    assert!(
        matches!(
            shop.message_delivery(&sent.msg_id).await.unwrap(),
            Some(MessageDelivery::Failed { .. })
        ),
        "{:?}",
        shop.message_delivery(&sent.msg_id).await
    );
    assert!(shop.payee_activity().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_one_time_request_kept_then_refused_at_a_read_reads_as_failed_once_acknowledged() {
    // The read sends the kept batch again and the Dispatch refuses it: the receive takes the
    // client's event from its report, so the request reads as failed even after the host
    // acknowledged that event.
    let w = World::new();
    let mut shop = w.shop().await;
    w.bob.dispatch().fail_next(unreachable_ops());
    let sent = shop
        .send_request(w.alice_id(), draft("1", w.clock.now_ms()))
        .await
        .unwrap();
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
            current: serde_json::Value::Null,
        });
    let summary = shop.receive(None).await.unwrap();
    let refused = summary
        .report
        .events
        .iter()
        .find_map(|event| match event {
            pubky_dispatch_client::app::AppEvent::BatchRefused { id, .. } => Some(*id),
            _ => None,
        })
        .expect("the refusal is reported");
    shop.app_mut().ack_events(refused).await.unwrap();
    shop.flush().await.unwrap();
    assert!(
        matches!(
            shop.message_delivery(&sent.msg_id).await.unwrap(),
            Some(MessageDelivery::Failed { .. })
        ),
        "{:?}",
        shop.message_delivery(&sent.msg_id).await
    );
}

/// A request bob's shop sends to alice while his Dispatch can't be reached: the client keeps
/// its batch. Returns the request's `msg_id` and the kept batch's ID.
async fn kept_request(w: &World, shop: &mut paykit_sdk::Paykit) -> (String, [u8; 16]) {
    w.bob.dispatch().fail_next(unreachable_ops());
    let sent = shop
        .send_request(w.alice_id(), draft("1", w.clock.now_ms()))
        .await
        .unwrap();
    let MessageDelivery::Kept { batch_id } = sent.delivery else {
        panic!("{:?}", sent.delivery);
    };
    (sent.msg_id, batch_id)
}

#[tokio::test]
async fn test_one_time_request_kept_reads_as_kept_after_a_store_failure_and_a_reload() {
    // The call's commits are the client's own: the one that keeps the request's batch,
    // indexing its message, and the stamp before sending it. The store fails the next
    // commit, which records that the transport did not carry the batch. The reloaded shop
    // still reads the request kept, and its next flush sends it.
    let w = World::new();
    let _wallet = w.wallet("wallet").await;
    let base = crate::common::store();
    let shop = w
        .join_with(
            &w.bob,
            "shop",
            paykit_sdk::AppScopes::new().request().build().unwrap(),
            paykit_sdk::PaykitConfig::default(),
            std::sync::Arc::clone(&base),
        )
        .await;
    let me = shop.app_id();
    drop(shop);
    let fault = std::sync::Arc::new(pubky_dispatch_client::store::FaultStore::new(
        std::sync::Arc::clone(&base),
        pubky_dispatch_client::store::Fault::FailBefore(3),
    ));
    let mut shop = w
        .load_on_clock(
            &w.bob,
            std::sync::Arc::clone(&fault)
                as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
            me,
            std::sync::Arc::clone(&w.clock),
        )
        .await;
    assert_eq!(fault.commits(), 0, "a load commits nothing here");
    let (msg_id, batch_id) = kept_request(&w, &mut shop).await;
    assert_eq!(fault.commits(), 3, "the attempted third commit failed");
    assert_eq!(
        shop.message_delivery(&msg_id).await.unwrap(),
        Some(MessageDelivery::Kept { batch_id })
    );
    drop(shop);
    let mut shop = w
        .load_on_clock(&w.bob, base, me, std::sync::Arc::clone(&w.clock))
        .await;
    assert_eq!(
        shop.message_delivery(&msg_id).await.unwrap(),
        Some(MessageDelivery::Kept { batch_id })
    );
    shop.flush().await.unwrap();
    assert!(
        matches!(
            shop.message_delivery(&msg_id).await.unwrap(),
            Some(MessageDelivery::Accepted { .. })
        ),
        "{:?}",
        shop.message_delivery(&msg_id).await
    );
}

#[tokio::test]
async fn test_one_time_request_kept_past_the_retention_then_refused_reads_as_failed() {
    // The request's batch stays kept longer than the sent-message retention, then is
    // refused for good: the request reads as failed from the drop's time, for the
    // retention after it, not as one delivered and forgotten.
    let w = World::new();
    let mut shop = w.shop().await;
    let (msg_id, _) = kept_request(&w, &mut shop).await;
    w.clock
        .advance_ms(pubky_dispatch_client::app::SENT_RETENTION_MS + HOUR_MS);
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
            current: serde_json::Value::Null,
        });
    shop.flush().await.unwrap();
    let dropped_at = w.clock.now_ms();
    shop.flush().await.unwrap();
    assert!(
        matches!(
            shop.message_delivery(&msg_id).await.unwrap(),
            Some(MessageDelivery::Failed { failed_at_ms, .. }) if failed_at_ms == dropped_at
        ),
        "{:?}",
        shop.message_delivery(&msg_id).await
    );
}

/// A request alice's wallet has received, open for 60 days.
async fn long_request(
    w: &World,
    wallet: &mut paykit_sdk::Paykit,
    shop: &mut paykit_sdk::Paykit,
) -> paykit_sdk::RequestRef {
    let draft = draft("1", w.clock.now_ms())
        .with_proposal_expires_at_ms(w.clock.now_ms() + 60 * 24 * HOUR_MS);
    let request = request_from(shop, w.alice_id(), draft).await;
    wallet.receive(None).await.unwrap();
    request
}

#[tokio::test]
async fn test_one_time_attempt_kept_then_forgotten_reads_the_claim_and_pays_once() {
    // The attempt's batch is kept, then refused for good, and its end forgotten past the
    // retention: the client knows no batch of the attempt. That says nothing of the claim,
    // so the resume reads it, finds no attempt and closes the entry. Nothing was paid, and
    // the user's next payment pays once.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = long_request(&w, &mut wallet, &mut shop).await;
    w.alice.dispatch().fail_next(unreachable_ops());
    let kept = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let batch_id = kept.kept_batch().expect("the attempt's batch is kept");
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
            current: serde_json::Value::Null,
        });
    wallet.flush().await.unwrap();
    assert!(
        matches!(
            wallet.app().kept_batch(batch_id).await.unwrap(),
            Some(pubky_dispatch_client::app::KeptBatchStatus::Dropped { .. })
        ),
        "the refusal drops the batch"
    );
    w.clock
        .advance_ms(pubky_dispatch_client::app::SENT_RETENTION_MS + HOUR_MS);
    wallet.flush().await.unwrap();
    assert_eq!(wallet.app().kept_batch(batch_id).await.unwrap(), None);
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Recorded
    );
    wallet.resume_payments().await.unwrap();
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Abandoned
    );
    assert!(w.rail.all_executions().is_empty());
    let paid = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_one_time_attempt_kept_at_the_backup_restored_never_pays_again() {
    // The backup is taken while the attempt's batch is kept. The wallet goes on: the batch
    // goes, its attempt is written `failed`, and the user pays. The restored app's client
    // knows no batch of the backup's attempt: it reads the claim, which shows the attempt
    // ended, and pays nothing; the request reads paid.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = long_request(&w, &mut wallet, &mut shop).await;
    w.alice.dispatch().fail_next(unreachable_ops());
    let kept = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(kept.kept_batch().is_some(), "{kept:?}");
    let backup = wallet.backup().await.unwrap();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Failed { .. }]),
        "{resumed:?}"
    );
    let paid = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    drop(wallet);
    let mut restored = paykit_sdk::Paykit::restore(
        w.env(&w.alice, crate::common::store()),
        paykit_sdk::PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    restored.reconcile().await.unwrap();
    restored.finish_restore().await.unwrap();
    restored.resume_payments().await.unwrap();
    assert!(
        restored.payments().await.unwrap().iter().all(|p| !matches!(
            p.stage,
            paykit_sdk::Stage::Recorded | paykit_sdk::Stage::Attempted | paykit_sdk::Stage::Paying
        )),
        "{:?}",
        restored.payments().await
    );
    assert_eq!(w.rail.all_executions().len(), 1);
    let again = restored
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(again.refusal(), Some(&Refusal::AlreadyPaid), "{again:?}");
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_one_time_expired_request_not_found_at_the_dispatch_is_not_found() {
    // Past the request's expiry the Dispatch answers the record's read `404`, though the
    // wallet keeps its open copy: nothing shows the request open, so it isn't refused as
    // expired, and nothing is paid.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut short = draft("1", w.clock.now_ms());
    short.proposal_expires_at_ms = Some(w.clock.now_ms() + HOUR_MS);
    let request = request_from(&mut shop, w.alice_id(), short).await;
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(2 * HOUR_MS);
    wallet.receive(None).await.unwrap();
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/records/".into(),
            code: pubky_dispatch_core::http::ErrorCode::NotFound,
            current: serde_json::Value::Null,
        });
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::NotFound), "{refused:?}");
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_one_time_attempt_kept_then_refused_reads_the_claim_while_its_end_is_known() {
    // The attempt's batch is kept, then refused for good: the client answers it `Dropped`
    // within the retention. A dropped batch is no batch still kept, so the resume reads the
    // claim at once, finds no attempt and closes the entry, rather than leave it waiting for
    // a batch that never goes; the user's next payment pays once.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = long_request(&w, &mut wallet, &mut shop).await;
    w.alice.dispatch().fail_next(unreachable_ops());
    let batch_id = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err()
        .kept_batch()
        .expect("the attempt's batch is kept");
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
            current: serde_json::Value::Null,
        });
    wallet.flush().await.unwrap();
    wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            wallet.app().kept_batch(batch_id).await.unwrap(),
            Some(pubky_dispatch_client::app::KeptBatchStatus::Dropped { .. })
        ),
        "the client still knows the batch dropped"
    );
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Abandoned
    );
    let paid = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_one_time_attempt_kept_then_applied_writes_failed_and_pays_once() {
    // The attempt's batch is kept and applied by the next flush: the attempt is open with
    // no payment started, a payment in progress until the resume reads the claim and
    // writes `failed`. The next payment pays once.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = long_request(&w, &mut wallet, &mut shop).await;
    w.alice.dispatch().fail_next(unreachable_ops());
    let batch_id = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err()
        .kept_batch()
        .expect("the attempt's batch is kept");
    wallet.flush().await.unwrap();
    assert!(
        matches!(
            wallet.app().kept_batch(batch_id).await.unwrap(),
            Some(pubky_dispatch_client::app::KeptBatchStatus::Applied { .. })
        ),
        "{:?}",
        wallet.app().kept_batch(batch_id).await
    );
    let busy = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        busy.refusal(),
        Some(&Refusal::PaymentInProgress),
        "{busy:?}"
    );
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Failed { .. }]),
        "{resumed:?}"
    );
    let paid = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_one_time_expired_request_read_refused_by_the_dispatch_keeps_its_code() {
    // Past the request's expiry the Dispatch refuses the record's read for good: the
    // refusal is the answer, with the Dispatch's code, never taken as the record unchanged.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut short = draft("1", w.clock.now_ms());
    short.proposal_expires_at_ms = Some(w.clock.now_ms() + HOUR_MS);
    let request = request_from(&mut shop, w.alice_id(), short).await;
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(2 * HOUR_MS);
    wallet.receive(None).await.unwrap();
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/records/".into(),
            code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
            current: serde_json::Value::Null,
        });
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused.code(),
        Some(pubky_dispatch_core::http::ErrorCode::PermissionMissing),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

/// `n` requests from bob lasting 90 days, whose records the wallet holds sealed under a key
/// it doesn't hold yet: the phone wrote them again under an epoch's key the wallet never got,
/// and the wallet holds only a later one. Returns the requests and the wallet's certificate,
/// for the key bundle that opens them.
async fn sealed_requests(
    w: &World,
    wallet: &mut paykit_sdk::Paykit,
    phone: &mut paykit_sdk::Paykit,
    shop: &mut paykit_sdk::Paykit,
    n: usize,
) -> (
    Vec<paykit_sdk::RequestRef>,
    pubky_dispatch_core::records::AppCert,
) {
    let days = pubky_dispatch_core::records::DAY_MS;
    let mut requests = Vec::new();
    for i in 0..n {
        let mut lasting =
            draft("1", w.clock.now_ms()).with_proposal_expires_at_ms(w.clock.now_ms() + 90 * days);
        lasting.payment_reference =
            paykit_lib::PaymentReference::new(&format!("order-{}", i + 1)).unwrap();
        requests.push(request_from(shop, w.alice_id(), lasting).await);
    }
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    crate::unrequested::store_bundle(w, phone.app_id(), &phone.app().cert().clone());
    phone.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    for request in &requests {
        let value = crate::outcome_record::record_value(phone, request)
            .await
            .unwrap();
        crate::outcome_record::phone_writes(
            phone,
            request,
            Some(&serde_json::to_vec(&value).unwrap()),
        )
        .await;
    }
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    let newest = w.alice.dispatch().identity_doc().unwrap().data_epoch();
    let cert = wallet.app().cert().clone();
    crate::unrequested::store_bundle_from(w, wallet.app_id(), &cert, newest);
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    for request in &requests {
        let key = wallet
            .app()
            .record_key(&crate::outcome_record::payer_record(request))
            .unwrap();
        let held = wallet.app().shared_record(&key).await.unwrap().unwrap();
        assert!(
            matches!(
                held.content,
                pubky_dispatch_client::app::RecordContent::Unreadable(
                    pubky_dispatch_client::app::Unopened::KeyNotHeld { .. }
                )
            ),
            "{:?}",
            held.content
        );
    }
    (requests, cert)
}

/// Bob's shop cancels `request`.
async fn shop_cancels(shop: &mut paykit_sdk::Paykit, request: &paykit_sdk::RequestRef) {
    let record = shop
        .payee_activity()
        .await
        .unwrap()
        .into_iter()
        .find(|a| a.request_hash == Some(request.request_hash))
        .unwrap()
        .record;
    shop.cancel_sent_request(&record, None).await.unwrap();
}

#[tokio::test]
async fn test_one_time_cancellation_while_its_record_awaits_its_key_stops_it_past_30_days() {
    // The wallet holds the request's record sealed under a key it doesn't hold yet. Bob
    // cancels. The stop is kept at once, the entry waiting for no key, and 30 days on no
    // give-up or bound takes it: once the key comes, the request is cancelled and never
    // payable (Paykit spec 8.1).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let (requests, cert) = sealed_requests(&w, &mut wallet, &mut phone, &mut shop, 1).await;
    let request = requests[0];
    shop_cancels(&mut shop, &request).await;
    let got = wallet.receive(None).await.unwrap();
    assert!(got.key_epochs_awaited.is_empty(), "{got:?}");
    // Past 30 days from its acceptance, nothing is given up: the stop stands.
    w.clock
        .advance_ms(paykit_sdk::KEPT_MESSAGE_MS + pubky_dispatch_core::records::DAY_MS);
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    assert!(wallet.notices().await.unwrap().is_empty());
    // The key comes: the record opens, and the stop goes into it.
    crate::unrequested::store_bundle(&w, wallet.app_id(), &cert);
    for _ in 0..3 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Cancelled
    );
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Cancelled));
    assert!(w.rail.all_executions().is_empty());
    let value = crate::outcome_record::record_value(&mut wallet, &request)
        .await
        .unwrap();
    assert!(!value["cancellation"].is_null(), "{value}");
}

#[tokio::test]
async fn test_request_to_answer_refuses_as_the_answer_while_the_record_awaits_its_key() {
    // The wallet holds the request's record and can't read it yet, so it never says that there is
    // no such request.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let (requests, _) = sealed_requests(&w, &mut wallet, &mut phone, &mut shop, 1).await;
    let refused = wallet.reject_request(&requests[0], None).await.unwrap_err();
    let waits = Refusal::NotNow(paykit_sdk::NotNowReason::ValueAwaitsKey);
    assert_eq!(refused.refusal(), Some(&waits));
    let refused = wallet.request_to_answer(&requests[0]).await.unwrap_err();
    assert_eq!(refused.refusal(), Some(&waits));

    let unknown = paykit_sdk::RequestRef {
        request_hash: [0; 32],
        ..requests[0]
    };
    let refused = wallet.request_to_answer(&unknown).await.unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::NotFound));
}

#[tokio::test]
async fn test_request_to_answer_reads_a_request_only_another_own_app_received() {
    // The phone alone received the request and wrote its record. The wallet's records are listed
    // and its copy lacks that one: a mere read says that there is no such request, and the call
    // before an answer reads it from the Dispatch, as the answer would.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    wallet.receive(None).await.unwrap();
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    phone.receive(None).await.unwrap();
    let unheld = wallet.request(&request).await.unwrap_err();
    assert_eq!(unheld.refusal(), Some(&Refusal::NotFound));

    let asked = wallet.request_to_answer(&request).await.unwrap();
    assert!(asked == phone.request(&request).await.unwrap());
    assert_eq!(asked.request, request);
    assert_eq!(asked.status, RequestStatus::Open);
    wallet.reject_request(&request, None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Rejected
    );
}

#[tokio::test]
async fn test_request_to_answer_needs_the_scope_of_an_answer() {
    let w = World::new();
    let scopes = paykit_sdk::AppScopes::new().contacts();
    let mut wallet = w.join(&w.alice, "contacts", scopes.build().unwrap()).await;
    let request = paykit_sdk::RequestRef {
        payee: w.bob_id(),
        request_hash: [0; 32],
    };
    let refused = wallet.reject_request(&request, None).await.unwrap_err();
    let missing = Refusal::ScopeMissing("paykit_pay".into());
    assert_eq!(refused.refusal(), Some(&missing));
    let refused = wallet.request_to_answer(&request).await.unwrap_err();
    assert_eq!(refused.refusal(), Some(&missing));
}

/// Whether `wallet` keeps a stop for bob's request `hash`, from any of bob's apps: one copy is
/// kept per original signing certificate (Paykit spec 8.1).
async fn keeps_stop(w: &World, wallet: &paykit_sdk::Paykit, hash: [u8; 32]) -> bool {
    let request = paykit_sdk::RequestRef {
        payee: w.bob_id(),
        request_hash: hash,
    };
    let key = wallet
        .app()
        .record_key(&crate::outcome_record::payer_record(&request))
        .unwrap();
    let stops = format!("kc/{}/", pubky_dispatch_core::enc::b64(&key));
    wallet
        .app()
        .protocol_scan("paykit", stops.as_bytes())
        .await
        .unwrap()
        .iter()
        .any(|(found, _)| found.starts_with(stops.as_bytes()))
}

#[tokio::test]
async fn test_one_time_stops_for_requests_not_held_bounded_per_sender() {
    // Bob cancels a request the wallet holds sealed, then 64 it holds no record of, a
    // millisecond apart, then a second one it holds sealed: all are kept, the stops for the
    // requests held counting in no bound. A 65th cancellation of a request not held drops
    // the earliest of those, never a stop for a request held (Paykit spec 8.1).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let (held, _) = sealed_requests(&w, &mut wallet, &mut phone, &mut shop, 2).await;
    shop_cancels(&mut shop, &held[0]).await;
    wallet.receive(None).await.unwrap();
    let unknown = |i: usize| [u8::try_from(i + 1).unwrap(); 32];
    for i in 0..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
        w.clock.advance_ms(1);
        cancel_to(&w, &[wallet.app_id()], unknown(i));
    }
    wallet.receive(None).await.unwrap();
    shop_cancels(&mut shop, &held[1]).await;
    wallet.receive(None).await.unwrap();
    let all = paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER + 2;
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"kc/")
            .await
            .unwrap()
            .len(),
        all
    );
    w.clock.advance_ms(1);
    cancel_to(
        &w,
        &[wallet.app_id()],
        unknown(paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER),
    );
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"kc/")
            .await
            .unwrap()
            .len(),
        all
    );
    for request in &held {
        assert!(keeps_stop(&w, &wallet, request.request_hash).await);
    }
    assert!(!keeps_stop(&w, &wallet, unknown(0)).await);
    assert!(keeps_stop(&w, &wallet, unknown(1)).await);
    assert!(
        keeps_stop(
            &w,
            &wallet,
            unknown(paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER)
        )
        .await
    );
}

#[tokio::test]
async fn test_one_time_stop_dropped_for_the_bounds_kept_again_when_sent_again() {
    // Bob cancels 64 requests the wallet holds no record of, a millisecond apart: a 65th
    // drops the earliest stop for the bounds, as one never processed, and the wallet asks
    // bob once to send again from that stop's acceptance, not again within the day. Bob
    // sends that first cancellation again, the same message: it is taken as new and kept
    // again, so the request it cancels never becomes payable (Paykit spec 8.1).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    // Bob's Dispatch admits the wallet's asks by an invite.
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let unknown = |i: usize| [u8::try_from(i + 1).unwrap(); 32];
    let body = paykit_lib::bodies::RequestReply {
        reason: None,
        label: None,
    }
    .to_body()
    .unwrap();
    let first = w.sign_as(
        &w.bob,
        "shop",
        &w.alice,
        "paykit.payment_request_cancellation",
        vec![unknown(0)],
        body,
    );
    let first_at = w.clock.now_ms();
    w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &first);
    for i in 1..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
        w.clock.advance_ms(1);
        cancel_to(&w, &[wallet.app_id()], unknown(i));
    }
    wallet.receive(None).await.unwrap();
    let all = paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER;
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"kc/")
            .await
            .unwrap()
            .len(),
        all
    );
    w.clock.advance_ms(1);
    cancel_to(&w, &[wallet.app_id()], unknown(all));
    let asked = w.bob.dispatch().entries_from(&w.alice_id());
    let got = wallet.receive(None).await.unwrap();
    assert!(!keeps_stop(&w, &wallet, unknown(0)).await);
    assert!(keeps_stop(&w, &wallet, unknown(all)).await);
    assert_eq!(got.resends, 1, "{got:?}");
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), asked + 1);
    let again = wallet.receive(None).await.unwrap();
    assert_eq!(again.resends, 0, "{again:?}");
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), asked + 1);
    assert_eq!(
        crate::common::asked(&wallet, &w.bob_id()).await,
        vec![(Some(first_at), None)]
    );
    // The same cancellation, sent again.
    w.clock.advance_ms(1);
    w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &first);
    wallet.receive(None).await.unwrap();
    assert!(keeps_stop(&w, &wallet, unknown(0)).await);
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"kc/")
            .await
            .unwrap()
            .len(),
        all
    );
    assert!(!keeps_stop(&w, &wallet, unknown(1)).await);
}

#[tokio::test]
async fn test_one_time_stop_for_a_request_not_held_goes_30_days_after_its_acceptance() {
    // Bob cancels a request the wallet holds no record of: the stop is kept a day short of 30
    // days from its acceptance, and goes at 30 days, on the service time verified.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let hash = [7; 32];
    cancel_to(&w, &[wallet.app_id()], hash);
    wallet.receive(None).await.unwrap();
    assert!(keeps_stop(&w, &wallet, hash).await);
    let day = pubky_dispatch_core::records::DAY_MS;
    w.clock.advance_ms(paykit_sdk::KEPT_MESSAGE_MS - day);
    wallet.receive(None).await.unwrap();
    assert!(keeps_stop(&w, &wallet, hash).await);
    w.clock.advance_ms(day);
    wallet.receive(None).await.unwrap();
    assert!(!keeps_stop(&w, &wallet, hash).await);
}

/// Send the wallet's own housekeeping now, its next receive key's registration and a
/// deferred cursor move (Dispatch spec 3.6, 8.2), so that its next receive sends the Dispatch
/// only Paykit's writes, which the Dispatch is set to refuse.
async fn housekeeping(wallet: &mut paykit_sdk::Paykit) {
    wallet.app_mut().rotate().await.unwrap();
    wallet.app_mut().flush_cursor().await.unwrap();
}

/// Bob's cancellation of a request the wallet holds no record of yet, then, 20 days on, the
/// request itself, whose write the Dispatch refuses: the wallet keeps a stop for it and the
/// request to write later. Returns the request.
async fn stop_then_request_stored(w: &World, wallet: &mut paykit_sdk::Paykit) -> [u8; 32] {
    let (request, hash) = unsent_request(w);
    cancel_to(w, &[wallet.app_id()], hash);
    wallet.receive(None).await.unwrap();
    assert!(keeps_stop(w, wallet, hash).await);
    w.clock
        .advance_ms(20 * pubky_dispatch_core::records::DAY_MS);
    w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &request);
    // The receive step's write, and the app's first write of it, are refused.
    housekeeping(wallet).await;
    crate::common::refuse_writes(&w.alice, 2);
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"se/")
            .await
            .unwrap()
            .len(),
        1,
        "the request is kept to write later"
    );
    hash
}

#[tokio::test]
async fn test_one_time_stop_for_a_request_kept_to_write_stays_past_30_days() {
    // 30 days after the cancellation's acceptance, the request still waits to be written:
    // the stop stays, and once room frees the request is written cancelled, never payable
    // (Paykit spec 8.1).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let hash = stop_then_request_stored(&w, &mut wallet).await;
    let day = pubky_dispatch_core::records::DAY_MS;
    w.clock
        .advance_ms(paykit_sdk::KEPT_MESSAGE_MS - 20 * day + day);
    housekeeping(&mut wallet).await;
    crate::common::refuse_writes(&w.alice, 1);
    wallet.receive(None).await.unwrap();
    assert!(keeps_stop(&w, &wallet, hash).await);
    // Room frees: the request is written, the stop placed in its record.
    wallet.receive(None).await.unwrap();
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"se/")
        .await
        .unwrap()
        .is_empty());
    assert!(!keeps_stop(&w, &wallet, hash).await);
    let request = paykit_sdk::RequestRef {
        payee: w.bob_id(),
        request_hash: hash,
    };
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Cancelled
    );
    assert!(wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .is_err());
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_one_time_stop_for_a_request_given_up_goes_past_30_days() {
    // The request arrives a day after its cancellation and is never written: 30 days after
    // its acceptance it is given up, and the stop, no longer kept for a message to write,
    // goes with it, 30 days having passed since its own acceptance.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let (request, hash) = unsent_request(&w);
    cancel_to(&w, &[wallet.app_id()], hash);
    wallet.receive(None).await.unwrap();
    let day = pubky_dispatch_core::records::DAY_MS;
    w.clock.advance_ms(day);
    w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &request);
    housekeeping(&mut wallet).await;
    crate::common::refuse_writes(&w.alice, 2);
    wallet.receive(None).await.unwrap();
    // A day short of 30 days since the request's acceptance, both stay.
    w.clock.advance_ms(paykit_sdk::KEPT_MESSAGE_MS - day);
    housekeeping(&mut wallet).await;
    crate::common::refuse_writes(&w.alice, 1);
    wallet.receive(None).await.unwrap();
    assert!(keeps_stop(&w, &wallet, hash).await);
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"se/")
            .await
            .unwrap()
            .len(),
        1
    );
    // At 30 days the request is given up, and the stop goes.
    w.clock.advance_ms(day);
    housekeeping(&mut wallet).await;
    crate::common::refuse_writes(&w.alice, 1);
    wallet.receive(None).await.unwrap();
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"se/")
        .await
        .unwrap()
        .is_empty());
    assert!(!keeps_stop(&w, &wallet, hash).await);
}

#[tokio::test]
async fn test_one_time_stops_bound_never_drops_a_stop_for_a_request_kept_to_write() {
    // Bob's stop for a request kept to write is his earliest. 65 cancellations of requests
    // the wallet holds no record of follow: the bound drops the earliest of those, never
    // the stop kept for the request, which counts in no bound (Paykit spec 8.1).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let hash = stop_then_request_stored(&w, &mut wallet).await;
    let unknown = |i: usize| [u8::try_from(i + 1).unwrap(); 32];
    let max = paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER;
    for i in 0..max {
        w.clock.advance_ms(1);
        cancel_to(&w, &[wallet.app_id()], unknown(i));
    }
    housekeeping(&mut wallet).await;
    crate::common::refuse_writes(&w.alice, 1);
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"kc/")
            .await
            .unwrap()
            .len(),
        max + 1
    );
    w.clock.advance_ms(1);
    cancel_to(&w, &[wallet.app_id()], unknown(max));
    housekeeping(&mut wallet).await;
    crate::common::refuse_writes(&w.alice, 1);
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"kc/")
            .await
            .unwrap()
            .len(),
        max + 1
    );
    assert!(keeps_stop(&w, &wallet, hash).await);
    assert!(!keeps_stop(&w, &wallet, unknown(0)).await);
    assert!(keeps_stop(&w, &wallet, unknown(max)).await);
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"se/")
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn test_one_time_cancellation_of_a_request_not_held_kept_as_stop_and_reply_at_an_app_paying_and_requesting(
) {
    // Both apps can pay and sell. Bob cancels a request the recipient holds on neither side:
    // it keeps the cancellation as the stop and as a payer's reply, one of each.
    let w = World::new();
    let seller_wallet = w
        .join(
            &w.alice,
            "seller-wallet",
            paykit_sdk::AppScopes::new()
                .pay()
                .request()
                .build()
                .unwrap(),
        )
        .await;
    let mut seller_wallet = seller_wallet;
    seller_wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let _shop = w
        .join(
            &w.bob,
            "shop",
            paykit_sdk::AppScopes::new()
                .pay()
                .request()
                .build()
                .unwrap(),
        )
        .await;
    let hash = [7; 32];
    crate::common::finish_listing(&mut seller_wallet).await;
    let id = cancel_to(&w, &[seller_wallet.app_id()], hash);
    assert!(seller_wallet
        .receive(None)
        .await
        .unwrap()
        .applied
        .contains(&id));
    assert!(keeps_stop(&w, &seller_wallet, hash).await);
    assert_eq!(
        seller_wallet
            .app()
            .protocol_scan("paykit", b"pr/")
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        seller_wallet
            .app()
            .protocol_scan("paykit", b"kc/")
            .await
            .unwrap()
            .len(),
        1
    );
}

/// `app` pays `request`: the acceptance goes with the handoff, then the method reports the
/// payment failed, so the claim is free again and the record keeps the acceptance.
async fn failed_after_acceptance(
    w: &World,
    app: &mut paykit_sdk::Paykit,
    request: &paykit_sdk::RequestRef,
) {
    let attempt_id = pay_hanging(w, app, request).await;
    w.rail.settle(&attempt_id, false);
    app.resume_payments().await.unwrap();
}

/// Whether `refused` is the refusal of a rejection of a request accepted.
fn accepted_refusal(refused: &paykit_sdk::PaykitError) -> bool {
    refused.refusal() == Some(&Refusal::AlreadyAccepted)
}

#[tokio::test]
async fn test_one_time_rejection_after_a_failed_payments_acceptance_refused_and_cancelled() {
    // The wallet's payment failed after its acceptance went: the request is open again, but
    // after an acceptance the payer may only cancel (Paykit spec 8.1, "Rejecting and
    // cancelling"), so a rejection is refused and the cancellation goes.
    let w = World::new();
    let (mut wallet, mut shop, request) = received_request(&w, "1").await;
    failed_after_acceptance(&w, &mut wallet, &request).await;
    let refused = wallet.reject_request(&request, None).await.unwrap_err();
    assert!(accepted_refusal(&refused), "{refused:?}");
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        PayeeStatus::Accepted
    );
    wallet.cancel_request(&request, None).await.unwrap();
    wallet.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        PayeeStatus::Cancelled
    );
}

#[tokio::test]
async fn test_one_time_rejection_after_another_own_apps_acceptance_refused() {
    // The phone's acceptance went; the wallet holds the record with it.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    phone.receive(None).await.unwrap();
    failed_after_acceptance(&w, &mut phone, &request).await;
    wallet.receive(None).await.unwrap();
    let refused = wallet.reject_request(&request, None).await.unwrap_err();
    assert!(accepted_refusal(&refused), "{refused:?}");
    // Cancelling is what the payer does instead.
    wallet.cancel_request(&request, None).await.unwrap();
}

#[tokio::test]
async fn test_one_time_rejection_of_a_request_not_accepted_sent() {
    // A request with no acceptance is rejected as before; then no payment accepts it.
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    wallet.reject_request(&request, None).await.unwrap();
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Rejected));
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_one_time_rejection_while_the_records_are_not_listed_refused_as_not_now() {
    // After a `missed` item whose listing fails, the copy may lack the acceptance another
    // app recorded: no response is decided from it.
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    let now = w.clock.now_ms();
    w.alice.dispatch().push_missed(1, now - 1_000, now);
    let unlisted = |after| pubky_dispatch_client::testing::Fault::Unreachable {
        path: "records?collection".into(),
        after,
    };
    // The client lists right after the item, the wallet's four collections, before Paykit's
    // own listing at the end of the receive, which fails.
    w.alice.dispatch().fail_next(unlisted(4));
    assert!(wallet
        .receive(None)
        .await
        .unwrap()
        .records_unlisted
        .is_some());
    w.alice.dispatch().fail_next(unlisted(0));
    let refused = wallet.reject_request(&request, None).await.unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::NotNow(_))),
        "{refused:?}"
    );
}

#[tokio::test]
async fn test_one_time_missed_item_asks_wait_for_a_sealed_records_key() {
    // The wallet's only record of bob's open request is sealed under a key it doesn't hold
    // yet: after a `missed` item it can't tell bob is a counterparty to ask, so the asks and
    // their mark wait; once the key comes, bob is asked (Paykit spec 9).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let (_, cert) = sealed_requests(&w, &mut wallet, &mut phone, &mut shop, 1).await;
    let now = w.clock.now_ms();
    w.alice.dispatch().push_missed(1, now - 1_000, now);
    wallet.receive(None).await.unwrap();
    assert!(crate::common::asked(&wallet, &w.bob_id()).await.is_empty());
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"mi/")
            .await
            .unwrap()
            .len(),
        1
    );
    crate::unrequested::store_bundle(&w, wallet.app_id(), &cert);
    for _ in 0..3 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(crate::common::asked(&wallet, &w.bob_id()).await.len(), 1);
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"mi/")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn test_one_time_restore_asks_wait_for_a_sealed_records_key() {
    // The wallet's only record of bob's open request is sealed under a key it doesn't hold
    // yet. Restored, its reconcile can't tell bob is a counterparty to ask: the restore's
    // asks wait, and go once the key comes (Paykit spec 7.2).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let (_, cert) = sealed_requests(&w, &mut wallet, &mut phone, &mut shop, 1).await;
    let backup = wallet.backup().await.unwrap();
    let app_id = wallet.app_id();
    drop(wallet);
    let mut restored = paykit_sdk::Paykit::restore(
        w.env(&w.alice, crate::common::store()),
        paykit_sdk::PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::restore_with_unknown_cursor(&mut restored).await;
    restored.reconcile().await.unwrap();
    restored.finish_restore().await.unwrap();
    restored.receive(None).await.unwrap();
    assert!(crate::common::asked(&restored, &w.bob_id())
        .await
        .is_empty());
    crate::unrequested::store_bundle(&w, app_id, &cert);
    for _ in 0..3 {
        restored.receive(None).await.unwrap();
    }
    assert_eq!(crate::common::asked(&restored, &w.bob_id()).await.len(), 1);
}

/// The stop key at `wallet` of bob's shop's cancellation of his request `hash`.
pub(crate) fn stop_key(w: &World, wallet: &paykit_sdk::Paykit, hash: [u8; 32]) -> Vec<u8> {
    let request = paykit_sdk::RequestRef {
        payee: w.bob_id(),
        request_hash: hash,
    };
    let key = wallet
        .app()
        .record_key(&crate::outcome_record::payer_record(&request))
        .unwrap();
    let shop = w.bob.identity().app_keys("shop").app_id_bytes();
    format!(
        "kc/{}/{}/{:020}",
        pubky_dispatch_core::enc::b64(&key),
        pubky_dispatch_core::enc::b64(&w.bob.dispatch().app(&shop).cert.unwrap().hash()),
        wallet.app().own_identity().generation(),
    )
    .into_bytes()
}

/// Receive a cancellation before its request and read the copy kept by the wallet.
pub(crate) async fn receive_stop(
    w: &World,
    wallet: &mut paykit_sdk::Paykit,
    hash: [u8; 32],
) -> Vec<u8> {
    let id = cancel_to(w, &[wallet.app_id()], hash);
    let summary = wallet.receive(None).await.unwrap();
    assert!(summary.applied.contains(&id), "{summary:?}");
    wallet
        .app()
        .protocol_get("paykit", &stop_key(w, wallet, hash))
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn test_one_time_stop_naming_another_request_refused_as_corrupt() {
    // The stop kept for one request is found at another request's key: a corrupt store. The
    // receive fails rather than place it in the other request's record, and the request
    // isn't shown cancelled by it (Paykit spec 8.1).
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    let other = [7; 32];
    let value = receive_stop(&w, &mut wallet, other).await;
    let key = stop_key(&w, &wallet, request.request_hash);
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put { key, value }],
        )
        .await
        .unwrap();
    let failed = wallet.receive(None).await.unwrap_err();
    assert!(crate::common::is_corrupt(&failed), "{failed:?}");
    let failed = wallet.request(&request).await.unwrap_err();
    assert!(crate::common::is_corrupt(&failed), "{failed:?}");
    let value = crate::outcome_record::record_value(&mut wallet, &request)
        .await
        .unwrap();
    assert!(value["cancellation"].is_null(), "{value}");
}

#[tokio::test]
async fn test_one_time_no_response_after_the_payers_own_cancellation() {
    // After the payer's cancellation, nothing more goes for the request: no rejection, no
    // second cancellation, no payment (Paykit spec 8.1, one response per request).
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    wallet.cancel_request(&request, None).await.unwrap();
    for refused in [
        wallet.reject_request(&request, None).await.unwrap_err(),
        wallet.cancel_request(&request, None).await.unwrap_err(),
        wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap_err(),
    ] {
        assert_eq!(refused.refusal(), Some(&Refusal::Cancelled), "{refused:?}");
    }
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_one_time_no_response_after_the_payees_cancellation() {
    let w = World::new();
    let (mut wallet, mut shop, request) = received_request(&w, "1").await;
    shop_cancels(&mut shop, &request).await;
    wallet.receive(None).await.unwrap();
    for refused in [
        wallet.reject_request(&request, None).await.unwrap_err(),
        wallet.cancel_request(&request, None).await.unwrap_err(),
    ] {
        assert_eq!(refused.refusal(), Some(&Refusal::Cancelled), "{refused:?}");
    }
}

#[tokio::test]
async fn test_one_time_no_cancellation_after_a_rejection() {
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    wallet.reject_request(&request, None).await.unwrap();
    let refused = wallet.cancel_request(&request, None).await.unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Rejected), "{refused:?}");
}

#[tokio::test]
async fn test_one_time_no_response_over_a_record_sealed_at_a_key_not_held() {
    // The wallet holds the request's record sealed under a key it doesn't hold yet: it may
    // hold a response or a cancellation, so no response and no payment is decided from it,
    // refused as not now rather than as no request.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let (requests, _) = sealed_requests(&w, &mut wallet, &mut phone, &mut shop, 1).await;
    let request = requests[0];
    for refused in [
        wallet.reject_request(&request, None).await.unwrap_err(),
        wallet.cancel_request(&request, None).await.unwrap_err(),
        wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap_err(),
    ] {
        assert!(
            matches!(refused.refusal(), Some(Refusal::NotNow(_))),
            "{refused:?}"
        );
    }
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_one_time_payers_cancellation_before_its_record_placed_at_an_app_paying_and_requesting(
) {
    // Bob's dual app holds `paykit_pay` and `paykit_request`. Bob's wallet sends alice a request and
    // writes its record; alice cancels it. The dual app reads the record and alice's cancellation
    // in one read: the payee's record shows alice's cancellation (Paykit spec 8.1, "Replies before
    // their record"), the seller wallet never reading it.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut dual = w
        .join(
            &w.bob,
            "dual",
            paykit_sdk::AppScopes::new()
                .pay()
                .request()
                .build()
                .unwrap(),
        )
        .await;
    let mut seller_wallet = w
        .join(
            &w.bob,
            "seller-wallet",
            paykit_sdk::AppScopes::new().request().build().unwrap(),
        )
        .await;
    let request = request_from(
        &mut seller_wallet,
        w.alice_id(),
        draft("1", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    wallet.cancel_request(&request, None).await.unwrap();
    wallet.flush().await.unwrap();
    dual.receive(None).await.unwrap();
    dual.receive(None).await.unwrap();
    let sales = dual.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].status, PayeeStatus::Cancelled, "{sales:?}");
    assert!(dual
        .app()
        .protocol_scan("paykit", b"pr/")
        .await
        .unwrap()
        .is_empty());
}

/// Carol's shop, with a request to alice `wallet` takes at its next receive, each side
/// admitting the other.
async fn carols_request(w: &World, wallet: &mut paykit_sdk::Paykit) -> paykit_sdk::Paykit {
    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
    let mut carol = w
        .join(
            &w.carol,
            "shop",
            paykit_sdk::AppScopes::new().request().build().unwrap(),
        )
        .await;
    carol.app_mut().invite(&w.alice_id()).await.unwrap();
    request_from(&mut carol, w.alice_id(), draft("2", w.clock.now_ms())).await;
    carol
}

#[tokio::test]
async fn test_one_time_missed_item_asks_the_readable_now_and_the_sealed_once_open() {
    // Carol's open request reads; bob's is sealed under a key the wallet doesn't hold yet.
    // A `missed` item asks carol at once, and keeps its mark for the sealed record; once
    // the key comes, bob is asked, and carol isn't asked again (Paykit spec 9).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let _carol = carols_request(&w, &mut wallet).await;
    let (_, cert) = sealed_requests(&w, &mut wallet, &mut phone, &mut shop, 1).await;
    let now = w.clock.now_ms();
    w.alice.dispatch().push_missed(1, now - 1_000, now);
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(crate::common::asked(&wallet, &w.carol_id()).await.len(), 1);
    assert!(crate::common::asked(&wallet, &w.bob_id()).await.is_empty());
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"mi/")
            .await
            .unwrap()
            .len(),
        1
    );
    crate::unrequested::store_bundle(&w, wallet.app_id(), &cert);
    for _ in 0..3 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(crate::common::asked(&wallet, &w.bob_id()).await.len(), 1);
    assert_eq!(crate::common::asked(&wallet, &w.carol_id()).await.len(), 1);
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"mi/")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn test_one_time_restore_asks_the_readable_now_and_the_sealed_once_open() {
    // As after a `missed` item: restored, the wallet asks carol at once, and bob, whose
    // record is sealed, once the key comes; carol once.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let _carol = carols_request(&w, &mut wallet).await;
    let (_, cert) = sealed_requests(&w, &mut wallet, &mut phone, &mut shop, 1).await;
    let backup = wallet.backup().await.unwrap();
    let app_id = wallet.app_id();
    drop(wallet);
    let mut restored = paykit_sdk::Paykit::restore(
        w.env(&w.alice, crate::common::store()),
        paykit_sdk::PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::restore_with_unknown_cursor(&mut restored).await;
    restored.reconcile().await.unwrap();
    restored.finish_restore().await.unwrap();
    restored.receive(None).await.unwrap();
    restored.receive(None).await.unwrap();
    assert_eq!(
        crate::common::asked(&restored, &w.carol_id()).await.len(),
        1
    );
    assert!(crate::common::asked(&restored, &w.bob_id())
        .await
        .is_empty());
    crate::unrequested::store_bundle(&w, app_id, &cert);
    for _ in 0..3 {
        restored.receive(None).await.unwrap();
    }
    assert_eq!(crate::common::asked(&restored, &w.bob_id()).await.len(), 1);
    assert_eq!(
        crate::common::asked(&restored, &w.carol_id()).await.len(),
        1
    );
}

#[tokio::test]
async fn test_one_time_confirming_a_request_over_a_sealed_record_refused_as_not_now() {
    // The user's confirmation that a request may be cancelled is refused as not now over a
    // record sealed under a key the wallet doesn't hold yet, as a response is: the record
    // may show a stop, so it isn't refused as no request either.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    let now = w.clock.now_ms();
    w.alice.dispatch().push_missed(1, now - 1_000, now);
    wallet.receive(None).await.unwrap();
    let held = crate::common::held(&wallet, &request).await;
    // A later key rotation makes this same request unreadable to the wallet.
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    crate::unrequested::store_bundle(&w, phone.app_id(), &phone.app().cert().clone());
    phone.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    let value = crate::outcome_record::record_value(&mut phone, &request)
        .await
        .unwrap();
    crate::outcome_record::phone_writes(
        &mut phone,
        &request,
        Some(&serde_json::to_vec(&value).unwrap()),
    )
    .await;
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    let newest = w.alice.dispatch().identity_doc().unwrap().data_epoch();
    let cert = wallet.app().cert().clone();
    crate::unrequested::store_bundle_from(&w, wallet.app_id(), &cert, newest);
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    let key = wallet
        .app()
        .record_key(&crate::outcome_record::payer_record(&request))
        .unwrap();
    assert!(matches!(
        wallet
            .app()
            .shared_record(&key)
            .await
            .unwrap()
            .unwrap()
            .content,
        pubky_dispatch_client::app::RecordContent::Unreadable(
            pubky_dispatch_client::app::Unopened::KeyNotHeld { .. }
        )
    ));
    let refused = wallet
        .confirm_possibly_cancelled(
            &request,
            &held,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::NotNow(_))),
        "{refused:?}"
    );
}

#[tokio::test]
async fn test_one_time_cancellation_of_a_request_missing_from_a_copy_not_listed_held_until_listed()
{
    // After a `missed` item whose listing fails, bob cancels a request the copy holds no
    // record of: its absence decides nothing, so the entry is held, no stop kept, until
    // Paykit lists; then the stop is kept (Paykit spec 8.1, "Records not listed yet").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    wallet.receive(None).await.unwrap();
    let now = w.clock.now_ms();
    w.alice.dispatch().push_missed(1, now - 1_000, now);
    let hash = [7; 32];
    let cancellation = cancel_to(&w, &[wallet.app_id()], hash);
    // The client lists right after the item, the wallet's four collections, before Paykit's
    // own listing at the end of the receive, which fails.
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "records?collection".into(),
            after: 4,
        });
    let got = wallet.receive(None).await.unwrap();
    assert!(got.records_unlisted.is_some(), "{got:?}");
    assert!(!got.applied.contains(&cancellation), "{got:?}");
    assert!(!keeps_stop(&w, &wallet, hash).await);
    let mut applied = Vec::new();
    for _ in 0..2 {
        applied.extend(wallet.receive(None).await.unwrap().applied);
    }
    assert!(applied.contains(&cancellation), "{applied:?}");
    assert!(keeps_stop(&w, &wallet, hash).await);
}

#[tokio::test]
async fn test_one_time_stop_at_another_key_refuses_the_receive_steps_bounds() {
    // A stop is found at another request's key when a new cancellation, of a request the
    // wallet holds no record of, is taken: the receive step reads the stops for their bounds,
    // bound to their keys, and refuses the misplaced one as corrupt, keeping nothing new.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let value = receive_stop(&w, &mut wallet, [7; 32]).await;
    let key = stop_key(&w, &wallet, [8; 32]);
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put { key, value }],
        )
        .await
        .unwrap();
    cancel_to(&w, &[wallet.app_id()], [9; 32]);
    let _ = wallet.receive(None).await;
    assert!(!keeps_stop(&w, &wallet, [9; 32]).await);
}

/// `wallet` backed up, dropped and restored from that backup, reconciled.
async fn wallet_restored(w: &World, mut wallet: paykit_sdk::Paykit) -> paykit_sdk::Paykit {
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut wallet = paykit_sdk::Paykit::restore(
        w.env(&w.alice, crate::common::store()),
        paykit_sdk::PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    wallet.reconcile().await.unwrap();
    wallet.finish_restore().await.unwrap();
    wallet
}

#[tokio::test]
async fn test_one_time_stop_gone_at_30_days_stays_gone_after_a_restore() {
    // A stop for a request the wallet holds no record of goes at 30 days. A restore from a
    // backup taken then keeps none: the receive and the listing after it bring nothing back.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let hash = [7; 32];
    cancel_to(&w, &[wallet.app_id()], hash);
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(paykit_sdk::KEPT_MESSAGE_MS);
    wallet.receive(None).await.unwrap();
    assert!(!keeps_stop(&w, &wallet, hash).await);
    let mut wallet = wallet_restored(&w, wallet).await;
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    assert!(!keeps_stop(&w, &wallet, hash).await);
}

#[tokio::test]
async fn test_one_time_credit_requires_the_fixed_endpoint_owner() {
    use paykit_lib::bodies::PaymentProof;
    use paykit_lib::{AttemptId, PaymentEndpointPayload};
    use paykit_sdk::rail::RailOutcome;
    use paykit_sdk::AppScopes;

    use crate::common::{btc, endpoint};

    for correct_owner in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let mut seller_wallet = w
            .join(
                &w.bob,
                "seller-wallet",
                AppScopes::new().request().build().unwrap(),
            )
            .await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        let attempt_id = AttemptId::from_bytes([13; 16]);
        let RailOutcome::Paid(paid) = w
            .rail
            .pay_outside(
                endpoint("btc-lightning-bolt11"),
                PaymentEndpointPayload::new("lnbc1invoice").unwrap(),
                btc("1"),
                attempt_id,
            )
            .await
            .unwrap()
        else {
            panic!("payment must complete")
        };
        let body = PaymentProof {
            attempt_id,
            billing_period: None,
            payment_endpoint_identifier: endpoint("btc-lightning-bolt11"),
            payment_app_id: if correct_owner {
                shop.app_id()
            } else {
                seller_wallet.app_id()
            },
            list_version: None,
            amount: None,
            allowance_id: None,
            label: None,
            payment_reference: None,
            proof: paid.proof,
        }
        .to_body(1)
        .unwrap();
        // The app crediting the proof differs from the signed endpoint owner.
        w.inject(
            &w.alice,
            "wallet",
            &w.bob,
            &[seller_wallet.app_id()],
            "paykit.payment_proof",
            vec![request.request_hash],
            body,
        );
        seller_wallet.receive(None).await.unwrap();
        let record = seller_wallet.payee_activity().await.unwrap()[0].record;
        let verified = seller_wallet
            .verify_payment(&record)
            .await
            .unwrap()
            .is_some();
        let confirmed = seller_wallet
            .confirm_payment(&record)
            .await
            .unwrap()
            .is_some();
        let credited =
            seller_wallet.payee_activity().await.unwrap()[0].status == PayeeStatus::Receipted;
        let summary = wallet.receive(None).await.unwrap();
        let receipt = summary.report.events.iter().any(|event| matches!(event,
            pubky_dispatch_client::app::AppEvent::MessageReceived { kind, .. } if kind == "paykit.payment_receipt"));
        assert_eq!(
            (verified, confirmed, credited, receipt),
            (correct_owner, correct_owner, correct_owner, correct_owner)
        );
        assert_eq!(
            w.rail.proof_checks().len(),
            if correct_owner { 2 } else { 0 }
        );
    }
}

#[tokio::test]
async fn test_one_time_cancellation_kept_after_an_old_backup_survives_its_in_place_restore() {
    // The wallet is backed up, and over a month later bob's cancellation of a request it
    // holds no record of yet arrives: the installation keeps it as the stop. Restored in
    // place from the month-old backup, the stop keeps the time it was accepted at, a month
    // after the backup, so it isn't given up as stale at the first read: once the request
    // is delivered it is cancelled, never payable (Paykit spec 8.1).
    let w = World::new();
    let storage = crate::common::store();
    let mut wallet = w.wallet_on("wallet", std::sync::Arc::clone(&storage)).await;
    let _shop = w.shop().await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    w.clock.advance_ms(31 * 24 * crate::common::HOUR_MS);
    let (request, hash) = unsent_request(&w);
    let cancellation = cancel_to(&w, &[wallet.app_id()], hash);
    let got = wallet.receive(None).await.unwrap();
    assert!(got.applied.contains(&cancellation), "{got:?}");
    wallet.app_mut().flush_cursor().await.unwrap();
    drop(wallet);
    let mut wallet = paykit_sdk::Paykit::restore(
        w.env(&w.alice, storage),
        paykit_sdk::PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    wallet.receive(None).await.unwrap();
    // The device ran after the backup: the restore took its key registrations since as its own
    // (Dispatch spec 12.4).
    wallet.reconcile().await.unwrap();
    wallet.finish_restore().await.unwrap();
    w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &request);
    wallet.receive(None).await.unwrap();
    let request = paykit_sdk::RequestRef {
        payee: w.bob_id(),
        request_hash: hash,
    };
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Cancelled
    );
    let options = crate::common::over_hold(&wallet, &request).await;
    let refused = wallet.pay_request(&request, options).await.outcome;
    assert!(
        !matches!(refused, Ok(PayOutcome::Paid { .. })),
        "paid a cancelled request: {refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_one_time_kept_settled_claim_evidence_refuses_payment_when_service_shows_no_claim() {
    // Past a claim's deletion time the service may show no claim while the wallet still keeps
    // its SETTLED claim evidence: paying that obligation is refused as AlreadyPaid even when
    // the activity record holds no proof. Without kept evidence and with no claim shown, the
    // payment goes ahead (Paykit spec 7.2, Kept proofs; Dispatch spec 6.3; Dispatch wire 6.8).
    use paykit_lib::bodies::RequestDestination;
    use paykit_lib::{PaymentEndpointPayload, PaymentReference};
    use paykit_sdk::RequestDraft;
    use pubky_dispatch_client::app::{ClaimOp, ObligationDeadline, OpBatch};
    use pubky_dispatch_core::claims::{Basis, ClaimStatus, RECONCILIATION_MS};

    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let now = w.clock.now_ms();
    let long_deadline = now + 90 * 24 * HOUR_MS;
    let make_draft = |reference: &str| {
        let mut endpoints = std::collections::BTreeMap::new();
        endpoints.insert(
            crate::common::endpoint("btc-lightning-bolt11"),
            PaymentEndpointPayload::new("lnbc1invoice").unwrap(),
        );
        RequestDraft::new(
            crate::common::btc("1"),
            PaymentReference::new(reference).unwrap(),
            RequestDestination::Endpoints(endpoints),
        )
        .with_proposal_expires_at_ms(long_deadline)
    };
    let settled_req = request_from(&mut shop, w.alice_id(), make_draft("order-settled")).await;
    let fresh_req = request_from(&mut shop, w.alice_id(), make_draft("order-fresh")).await;
    wallet.receive(None).await.unwrap();

    // Settle the claim under an earlier pinned deadline without writing a proof to the
    // payer's activity record, and record the wallet's own longer deadline so the kept
    // SETTLED evidence outlives the earlier pin's deletion time.
    let obligation = paykit_lib::derive::request_obligation_blinded(
        &wallet.app().blind(&settled_req.payee),
        &wallet.app().blind(&settled_req.request_hash),
        0,
    );
    let earlier_pin = now + HOUR_MS;
    let attempt = [7u8; 16];
    wallet
        .app_mut()
        .submit_batch(
            OpBatch::new()
                .op(ClaimOp::attempt(obligation, 0, attempt, 300, Some(earlier_pin)).kind()),
        )
        .await
        .unwrap();
    wallet
        .app_mut()
        .submit_batch(
            OpBatch::new().op(
                ClaimOp::done(obligation, 1, attempt, Basis::Owner, Some([3; 32]))
                    .unwrap()
                    .kind(),
            ),
        )
        .await
        .unwrap();
    wallet
        .app_mut()
        .set_obligation_deadline(&obligation, ObligationDeadline::At(long_deadline))
        .await
        .unwrap();

    // Advance past the earlier pin's deletion time, while the request's own deadline has not
    // passed: the service shows no claim, while the wallet still keeps SETTLED evidence.
    w.clock.set_ms(earlier_pin + RECONCILIATION_MS + 1_000);
    assert!(wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .is_none());
    let evidence = wallet
        .app()
        .claim_evidence(&obligation)
        .await
        .unwrap()
        .expect("kept SETTLED evidence remains");
    assert_eq!(evidence.view.status, ClaimStatus::Settled);
    assert!(evidence.settled_proof.is_some());

    // Positive path: refused as AlreadyPaid, never handed to the payment method.
    let refused = wallet
        .pay_request(&settled_req, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::AlreadyPaid),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());

    // Failure path: with no claim shown and no kept evidence, the payment goes ahead.
    let fresh_obligation = paykit_lib::derive::request_obligation_blinded(
        &wallet.app().blind(&fresh_req.payee),
        &wallet.app().blind(&fresh_req.request_hash),
        0,
    );
    assert!(wallet
        .app_mut()
        .read_claim(&fresh_obligation)
        .await
        .unwrap()
        .is_none());
    assert!(wallet
        .app()
        .claim_evidence(&fresh_obligation)
        .await
        .unwrap()
        .is_none());
    let paid = wallet
        .pay_request(&fresh_req, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_one_time_kept_settled_claim_evidence_refuses_payment_when_service_shows_free() {
    // Paykit spec 7.2 (Kept proofs): a service showing FREE for an obligation this app holds
    // a SETTLED proof for must never pay again:
    // - Past the kept tombstone's deletion bound (e.g., another app without the evidence
    //   attempted on the recreated claim and failed): refused as AlreadyPaid with no alarm.
    // - Before the deletion bound (e.g., a rolled-back service showing an earlier FREE view):
    //   raises a rollback alarm and stops the app.
    use std::sync::Arc;

    use paykit_lib::bodies::RequestDestination;
    use paykit_lib::{PaymentEndpointPayload, PaymentReference};
    use paykit_sdk::{Paykit, PaykitConfig, PaykitError, RequestDraft};
    use pubky_dispatch_client::app::{Alarm, AppError, ClaimOp, ObligationDeadline, OpBatch};
    use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport};
    use pubky_dispatch_core::claims::{Basis, ClaimStatus, RECONCILIATION_MS};

    struct ReplayClaimTransport {
        inner: Arc<pubky_dispatch_client::testing::Router>,
        recorded: std::sync::Mutex<Option<Response>>,
        replay_next: std::sync::atomic::AtomicBool,
    }

    impl Transport for ReplayClaimTransport {
        fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
            self.inner.sleep(ms)
        }

        fn send(
            &self,
            request: Request,
        ) -> BoxFuture<'_, Result<Response, pubky_dispatch_client::error::TransportError>> {
            let is_claim_get =
                request.method == "GET" && request.path_and_query.contains("/claims/");
            if is_claim_get
                && self
                    .replay_next
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                let saved = self.recorded.lock().unwrap().clone().expect("saved claim");
                return Box::pin(async move { Ok(saved) });
            }
            Box::pin(async move {
                let answer = self.inner.send(request).await;
                if is_claim_get {
                    if let Ok(ref resp) = answer {
                        let mut slot = self.recorded.lock().unwrap();
                        if slot.is_none() {
                            *slot = Some(resp.clone());
                        }
                    }
                }
                answer
            })
        }
    }

    let w = World::new();
    let store = crate::common::store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&store)).await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let now = w.clock.now_ms();
    let long_deadline = now + 90 * 24 * HOUR_MS;
    let make_draft = |reference: &str| {
        let mut endpoints = std::collections::BTreeMap::new();
        endpoints.insert(
            crate::common::endpoint("btc-lightning-bolt11"),
            PaymentEndpointPayload::new("lnbc1invoice").unwrap(),
        );
        RequestDraft::new(
            crate::common::btc("1"),
            PaymentReference::new(reference).unwrap(),
            RequestDestination::Endpoints(endpoints),
        )
        .with_proposal_expires_at_ms(long_deadline)
    };
    let expired_req = request_from(&mut shop, w.alice_id(), make_draft("order-free-expired")).await;
    let rolled_req = request_from(&mut shop, w.alice_id(), make_draft("order-free-rollback")).await;
    wallet.receive(None).await.unwrap();

    // Case 1: Past the deletion bound, another own app attempts on the recreated claim and
    // fails (claim is FREE), while `wallet` still holds SETTLED evidence -> AlreadyPaid.
    let expired_obligation = paykit_lib::derive::request_obligation_blinded(
        &wallet.app().blind(&expired_req.payee),
        &wallet.app().blind(&expired_req.request_hash),
        0,
    );
    let earlier_pin = now + HOUR_MS;
    let attempt1 = [11u8; 16];
    wallet
        .app_mut()
        .submit_batch(
            OpBatch::new().op(ClaimOp::attempt(
                expired_obligation,
                0,
                attempt1,
                300,
                Some(earlier_pin),
            )
            .kind()),
        )
        .await
        .unwrap();
    wallet
        .app_mut()
        .submit_batch(
            OpBatch::new().op(ClaimOp::done(
                expired_obligation,
                1,
                attempt1,
                Basis::Owner,
                Some([4; 32]),
            )
            .unwrap()
            .kind()),
        )
        .await
        .unwrap();
    wallet
        .app_mut()
        .set_obligation_deadline(&expired_obligation, ObligationDeadline::At(long_deadline))
        .await
        .unwrap();
    w.clock.set_ms(earlier_pin + RECONCILIATION_MS + 1_000);
    // Reading past the deletion bound lets the service sweep the expired tombstone.
    assert!(wallet
        .app_mut()
        .read_claim(&expired_obligation)
        .await
        .unwrap()
        .is_none());

    // Another own app creates a new attempt on the recreated claim and fails it -> FREE.
    let attempt2 = [12u8; 16];
    phone
        .app_mut()
        .submit_batch(
            OpBatch::new().op(ClaimOp::attempt(
                expired_obligation,
                0,
                attempt2,
                300,
                Some(long_deadline),
            )
            .kind()),
        )
        .await
        .unwrap();
    phone
        .app_mut()
        .submit_batch(OpBatch::new().op(ClaimOp::failed(expired_obligation, 1, attempt2).kind()))
        .await
        .unwrap();
    assert_eq!(
        wallet
            .app_mut()
            .read_claim(&expired_obligation)
            .await
            .unwrap()
            .expect("recreated FREE claim")
            .view
            .status,
        ClaimStatus::Free
    );
    let refused = wallet
        .pay_request(&expired_req, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::AlreadyPaid),
        "{refused:?}"
    );
    assert!(
        wallet.app().alarm().is_none(),
        "no rollback alarm past bound"
    );
    assert!(w.rail.all_executions().is_empty());

    // Case 2: Before the deletion bound, a rolled-back service returns a signed FREE view
    // while `wallet` keeps a SETTLED proof -> raises ProtocolRollback and never pays.
    let app_id = wallet.app().app_id();
    drop(wallet);
    let replay = Arc::new(ReplayClaimTransport {
        inner: Arc::clone(&w.router),
        recorded: std::sync::Mutex::new(None),
        replay_next: std::sync::atomic::AtomicBool::new(false),
    });
    let mut env = w.env(&w.alice, Arc::clone(&store));
    env.transport = Arc::clone(&replay) as Arc<dyn Transport>;
    let mut wallet = Paykit::load(
        env,
        PaykitConfig::default(),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let rolled_obligation = paykit_lib::derive::request_obligation_blinded(
        &wallet.app().blind(&rolled_req.payee),
        &wallet.app().blind(&rolled_req.request_hash),
        0,
    );
    let failed_attempt = [21u8; 16];
    wallet
        .app_mut()
        .submit_batch(
            OpBatch::new().op(ClaimOp::attempt(
                rolled_obligation,
                0,
                failed_attempt,
                300,
                Some(long_deadline),
            )
            .kind()),
        )
        .await
        .unwrap();
    wallet
        .app_mut()
        .submit_batch(
            OpBatch::new().op(ClaimOp::failed(rolled_obligation, 1, failed_attempt).kind()),
        )
        .await
        .unwrap();
    // Record the genuine signed FREE answer at step 2.
    assert_eq!(
        wallet
            .app_mut()
            .read_claim(&rolled_obligation)
            .await
            .unwrap()
            .unwrap()
            .view
            .status,
        ClaimStatus::Free
    );
    // Now settle the claim at step 4.
    let paid_attempt = [22u8; 16];
    wallet
        .app_mut()
        .submit_batch(OpBatch::new().op(
            ClaimOp::attempt(rolled_obligation, 2, paid_attempt, 300, Some(long_deadline)).kind(),
        ))
        .await
        .unwrap();
    wallet
        .app_mut()
        .submit_batch(
            OpBatch::new().op(ClaimOp::done(
                rolled_obligation,
                3,
                paid_attempt,
                Basis::Owner,
                Some([5; 32]),
            )
            .unwrap()
            .kind()),
        )
        .await
        .unwrap();
    // Replay the earlier signed FREE answer while still well before `long_deadline + 30d`.
    replay
        .replay_next
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let err = wallet
        .pay_request(&rolled_req, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            err,
            PaykitError::Client(AppError::Alarm(Alarm::ProtocolRollback { .. }))
        ),
        "{err:?}"
    );
    assert!(matches!(
        wallet.app().alarm(),
        Some(Alarm::ProtocolRollback { .. })
    ));
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_one_time_proofless_settled_tombstone_view_refuses_payment_when_recreated_free_at_same_step(
) {
    // Paykit spec 7.2 (Kept proofs): another own app that only read the SETTLED tombstone
    // holds a proofless SETTLED view (`settled_proof: None`) at step 2. When the tombstone is
    // later swept and recreated as FREE at step 2, `payable_claim` must check the pre-read
    // `claim_evidence` snapshot before `read_claim` can overwrite the kept SETTLED view:
    // - Past the deletion bound: refused as `AlreadyPaid` with no alarm.
    // - Before the deletion bound (rolled-back service replaying FREE at step 2): raises
    //   `ProtocolRollback` and never pays.
    use std::sync::Arc;

    use paykit_lib::bodies::RequestDestination;
    use paykit_lib::{PaymentEndpointPayload, PaymentReference};
    use paykit_sdk::{Paykit, PaykitConfig, PaykitError, RequestDraft};
    use pubky_dispatch_client::app::{Alarm, AppError, ClaimOp, OpBatch};
    use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport};
    use pubky_dispatch_core::claims::{Basis, ClaimStatus, RECONCILIATION_MS};

    struct ReplayClaimTransport {
        inner: Arc<pubky_dispatch_client::testing::Router>,
        recorded: std::sync::Mutex<Option<Response>>,
        replay_next: std::sync::atomic::AtomicBool,
    }

    impl Transport for ReplayClaimTransport {
        fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
            self.inner.sleep(ms)
        }

        fn send(
            &self,
            request: Request,
        ) -> BoxFuture<'_, Result<Response, pubky_dispatch_client::error::TransportError>> {
            let is_claim_get =
                request.method == "GET" && request.path_and_query.contains("/claims/");
            if is_claim_get
                && self
                    .replay_next
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                let saved = self.recorded.lock().unwrap().clone().expect("saved claim");
                return Box::pin(async move { Ok(saved) });
            }
            Box::pin(async move {
                let answer = self.inner.send(request).await;
                if is_claim_get {
                    if let Ok(ref resp) = answer {
                        let mut slot = self.recorded.lock().unwrap();
                        if slot.is_none() {
                            *slot = Some(resp.clone());
                        }
                    }
                }
                answer
            })
        }
    }

    let w = World::new();
    let phone_store = crate::common::store();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet_on("phone", Arc::clone(&phone_store)).await;
    let mut shop = w.shop().await;
    let now = w.clock.now_ms();
    let long_deadline = now + 90 * 24 * HOUR_MS;
    let make_draft = |reference: &str| {
        let mut endpoints = std::collections::BTreeMap::new();
        endpoints.insert(
            crate::common::endpoint("btc-lightning-bolt11"),
            PaymentEndpointPayload::new("lnbc1invoice").unwrap(),
        );
        RequestDraft::new(
            crate::common::btc("1"),
            PaymentReference::new(reference).unwrap(),
            RequestDestination::Endpoints(endpoints),
        )
        .with_proposal_expires_at_ms(long_deadline)
    };
    let expired_req = request_from(
        &mut shop,
        w.alice_id(),
        make_draft("order-tombstone-expired"),
    )
    .await;
    let rolled_req = request_from(
        &mut shop,
        w.alice_id(),
        make_draft("order-tombstone-rollback"),
    )
    .await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();

    // Case 1: Wallet settles at step 2 with an earlier pin; phone only reads the tombstone
    // (proofless SETTLED view at step 2). After the tombstone expires, wallet creates a failed
    // attempt -> FREE at step 2. Phone must still refuse as AlreadyPaid without paying.
    let expired_obligation = paykit_lib::derive::request_obligation_blinded(
        &phone.app().blind(&expired_req.payee),
        &phone.app().blind(&expired_req.request_hash),
        0,
    );
    let earlier_pin = now + HOUR_MS;
    let attempt1 = [31u8; 16];
    wallet
        .app_mut()
        .submit_batch(
            OpBatch::new().op(ClaimOp::attempt(
                expired_obligation,
                0,
                attempt1,
                300,
                Some(earlier_pin),
            )
            .kind()),
        )
        .await
        .unwrap();
    wallet
        .app_mut()
        .submit_batch(
            OpBatch::new().op(ClaimOp::done(
                expired_obligation,
                1,
                attempt1,
                Basis::Owner,
                Some([7; 32]),
            )
            .unwrap()
            .kind()),
        )
        .await
        .unwrap();

    // Phone reads the tombstone via pay_request -> refused AlreadyPaid, keeping a proofless
    // SETTLED view at step 2.
    let first_refusal = phone
        .pay_request(&expired_req, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        first_refusal.refusal(),
        Some(&Refusal::AlreadyPaid),
        "{first_refusal:?}"
    );
    let kept = phone
        .app()
        .claim_evidence(&expired_obligation)
        .await
        .unwrap()
        .expect("kept tombstone view");
    assert_eq!(kept.view.status, ClaimStatus::Settled);
    assert_eq!(kept.view.step, 2);
    assert!(kept.settled_proof.is_none());

    // Advance past the tombstone deletion bound so the service sweeps it, then recreate FREE
    // at step 2 via wallet.
    w.clock.set_ms(earlier_pin + RECONCILIATION_MS + 1_000);
    assert!(wallet
        .app_mut()
        .read_claim(&expired_obligation)
        .await
        .unwrap()
        .is_none());
    let attempt2 = [32u8; 16];
    wallet
        .app_mut()
        .submit_batch(
            OpBatch::new().op(ClaimOp::attempt(
                expired_obligation,
                0,
                attempt2,
                300,
                Some(long_deadline),
            )
            .kind()),
        )
        .await
        .unwrap();
    wallet
        .app_mut()
        .submit_batch(OpBatch::new().op(ClaimOp::failed(expired_obligation, 1, attempt2).kind()))
        .await
        .unwrap();

    // Phone attempts to pay: `read_claim` returns FREE at step 2 (which overwrites Dispatch's
    // proofless SETTLED view at step 2), but Paykit's durable mark catches it and refuses on
    // both the first and a repeated `pay_request`, and after a routine `receive()`.
    for _ in 0..2 {
        let refused = phone
            .pay_request(&expired_req, PayOptions::default())
            .await
            .outcome
            .unwrap_err();
        assert_eq!(
            refused.refusal(),
            Some(&Refusal::AlreadyPaid),
            "{refused:?}"
        );
        assert!(
            phone.app().alarm().is_none(),
            "no rollback alarm past bound"
        );
        assert!(w.rail.all_executions().is_empty());
    }
    phone.receive(None).await.unwrap();
    let refused_after_receive = phone
        .pay_request(&expired_req, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused_after_receive.refusal(),
        Some(&Refusal::AlreadyPaid),
        "{refused_after_receive:?}"
    );
    assert!(phone.app().alarm().is_none());
    assert!(w.rail.all_executions().is_empty());

    // Case 2: Before the deletion bound, phone holds a proofless SETTLED tombstone view at
    // step 2 and a rolled-back service replays a signed FREE view at step 2 -> raises
    // ProtocolRollback and never pays.
    let phone_id = phone.app().app_id();
    drop(phone);
    let replay = Arc::new(ReplayClaimTransport {
        inner: Arc::clone(&w.router),
        recorded: std::sync::Mutex::new(None),
        replay_next: std::sync::atomic::AtomicBool::new(false),
    });
    let mut env = w.env(&w.alice, Arc::clone(&phone_store));
    env.transport = Arc::clone(&replay) as Arc<dyn Transport>;
    let mut phone = Paykit::load(
        env,
        PaykitConfig::default(),
        phone_id,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let rolled_obligation = paykit_lib::derive::request_obligation_blinded(
        &phone.app().blind(&rolled_req.payee),
        &phone.app().blind(&rolled_req.request_hash),
        0,
    );
    // Wallet writes a failed attempt -> FREE at step 2; phone reads it so ReplayClaimTransport
    // records that signed FREE response at step 2.
    let failed_attempt = [41u8; 16];
    wallet
        .app_mut()
        .submit_batch(
            OpBatch::new().op(ClaimOp::attempt(
                rolled_obligation,
                0,
                failed_attempt,
                300,
                Some(long_deadline),
            )
            .kind()),
        )
        .await
        .unwrap();
    wallet
        .app_mut()
        .submit_batch(
            OpBatch::new().op(ClaimOp::failed(rolled_obligation, 1, failed_attempt).kind()),
        )
        .await
        .unwrap();
    assert_eq!(
        phone
            .app_mut()
            .read_claim(&rolled_obligation)
            .await
            .unwrap()
            .unwrap()
            .view
            .status,
        ClaimStatus::Free
    );
    // Wallet settles at step 4; phone reads the tombstone (proofless SETTLED view at step 4).
    let paid_attempt = [42u8; 16];
    wallet
        .app_mut()
        .submit_batch(OpBatch::new().op(
            ClaimOp::attempt(rolled_obligation, 2, paid_attempt, 300, Some(long_deadline)).kind(),
        ))
        .await
        .unwrap();
    wallet
        .app_mut()
        .submit_batch(
            OpBatch::new().op(ClaimOp::done(
                rolled_obligation,
                3,
                paid_attempt,
                Basis::Owner,
                Some([8; 32]),
            )
            .unwrap()
            .kind()),
        )
        .await
        .unwrap();
    assert_eq!(
        phone
            .app_mut()
            .read_claim(&rolled_obligation)
            .await
            .unwrap()
            .unwrap()
            .view
            .status,
        ClaimStatus::Settled
    );
    let kept_rolled = phone
        .app()
        .claim_evidence(&rolled_obligation)
        .await
        .unwrap()
        .expect("kept rolled tombstone view");
    assert_eq!(kept_rolled.view.status, ClaimStatus::Settled);
    assert!(kept_rolled.settled_proof.is_none());

    // Replay the earlier signed FREE answer while still well before `long_deadline + 30d`.
    replay
        .replay_next
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let err = phone
        .pay_request(&rolled_req, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            err,
            PaykitError::Client(AppError::Alarm(Alarm::ProtocolRollback { .. }))
        ),
        "{err:?}"
    );
    assert!(matches!(
        phone.app().alarm(),
        Some(Alarm::ProtocolRollback { .. })
    ));
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_one_time_proofless_settled_no_deadline_tombstone_survives_receive_and_repeat_pay() {
    // Paykit spec 7.2 (Kept proofs): for a one-time request with NO deadline, a second app
    // that only saw the SETTLED tombstone (proofless view at step 2) must keep refusing as
    // `AlreadyPaid` even after the tombstone is dropped, recreated as FREE at step 2 by
    // another app, seen in a routine `receive()` before paying, and attempted repeatedly.
    use paykit_lib::bodies::RequestDestination;
    use paykit_lib::{PaymentEndpointPayload, PaymentReference};
    use paykit_sdk::{AppScopes, RequestDraft};
    use pubky_dispatch_client::app::{ClaimOp, OpBatch};
    use pubky_dispatch_core::claims::{Basis, ClaimStatus, MAX_CLAIM_AGE_MS};

    let w = World::new();
    let start = w.clock.now_ms();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let mut endpoints = std::collections::BTreeMap::new();
    endpoints.insert(
        crate::common::endpoint("btc-lightning-bolt11"),
        PaymentEndpointPayload::new("lnbc1invoice").unwrap(),
    );
    let draft = RequestDraft::new(
        crate::common::btc("1"),
        PaymentReference::new("order-no-deadline-tombstone").unwrap(),
        RequestDestination::Endpoints(endpoints),
    );
    let req = request_from(&mut shop, w.alice_id(), draft).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();

    let obligation = paykit_lib::derive::request_obligation_blinded(
        &phone.app().blind(&req.payee),
        &phone.app().blind(&req.request_hash),
        0,
    );
    let attempt1 = [51u8; 16];
    wallet
        .app_mut()
        .submit_batch(
            OpBatch::new().op(ClaimOp::attempt(obligation, 0, attempt1, 300, None).kind()),
        )
        .await
        .unwrap();
    wallet
        .app_mut()
        .submit_batch(
            OpBatch::new().op(
                ClaimOp::done(obligation, 1, attempt1, Basis::Owner, Some([11; 32]))
                    .unwrap()
                    .kind(),
            ),
        )
        .await
        .unwrap();

    // Phone's first pay sees the SETTLED tombstone (proofless view at step 2) and refuses.
    let first = phone
        .pay_request(&req, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(first.refusal(), Some(&Refusal::AlreadyPaid), "{first:?}");
    let kept = phone
        .app()
        .claim_evidence(&obligation)
        .await
        .unwrap()
        .expect("kept tombstone view");
    assert_eq!(kept.view.status, ClaimStatus::Settled);
    assert_eq!(kept.view.step, 2);
    assert!(kept.settled_proof.is_none());

    // Renew certificates at day 200 so all apps stay current past the 400-day tombstone sweep.
    w.clock.set_ms(start + 200 * 24 * HOUR_MS);
    let payer_scopes = AppScopes::new().pay().build().unwrap();
    let shop_scopes = AppScopes::new().request().build().unwrap();
    for (signer, name, app, scopes) in [
        (&w.alice, "wallet", &mut wallet, &payer_scopes),
        (&w.alice, "phone", &mut phone, &payer_scopes),
        (&w.bob, "shop", &mut shop, &shop_scopes),
    ] {
        let old = app.app().cert().clone();
        let renewed = crate::certificate::renew_for(&w, signer, name, app.app_id(), scopes, 1_000);
        app.receive(None).await.unwrap();
        crate::certificate::list_for(signer, app.app_id(), &old, &renewed);
        app.receive(None).await.unwrap();
        assert_eq!(app.app().cert().hash(), renewed.hash());
    }

    // Advance past 400 days so the service sweeps the pin-to-"none" tombstone honestly, then
    // wallet recreates the claim with a failed attempt -> FREE at step 2.
    w.clock.set_ms(start + MAX_CLAIM_AGE_MS + HOUR_MS);
    assert!(wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .is_none());
    let attempt2 = [52u8; 16];
    wallet
        .app_mut()
        .submit_batch(
            OpBatch::new().op(ClaimOp::attempt(obligation, 0, attempt2, 300, None).kind()),
        )
        .await
        .unwrap();
    wallet
        .app_mut()
        .submit_batch(OpBatch::new().op(ClaimOp::failed(obligation, 1, attempt2).kind()))
        .await
        .unwrap();

    // Routine receive runs BEFORE pay_request, walking wallet's recreated FREE claim entries.
    phone.receive(None).await.unwrap();

    // Repeated pay_request calls both refuse as AlreadyPaid with no alarm and no rail calls.
    for _ in 0..2 {
        let refused = phone
            .pay_request(&req, PayOptions::default())
            .await
            .outcome
            .unwrap_err();
        assert_eq!(
            refused.refusal(),
            Some(&Refusal::AlreadyPaid),
            "{refused:?}"
        );
        assert!(phone.app().alarm().is_none());
        assert!(w.rail.all_executions().is_empty());
    }
}

#[tokio::test]
async fn test_one_time_payment_refused_by_the_records_proof_beside_its_kept_mark() {
    // An ordinary payment's `done` goes in the batch that puts the proof on the payer
    // record, and its SETTLED mark is committed with it. A payment by hand right after it,
    // with no read in between, is refused by the record's proof before the claim is read,
    // and the mark stays as it was (Paykit spec 7.2, Kept proofs).
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let mark = format!("so/{}", pubky_dispatch_core::enc::b64(&obligation));
    let kept = crate::local_state::held(&wallet, &mark).await;
    assert!(kept.is_some());
    let again = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(again.refusal(), Some(&Refusal::AlreadyPaid), "{again:?}");
    assert_eq!(crate::local_state::held(&wallet, &mark).await, kept);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
    // The next read of the feed keeps it.
    wallet.receive(None).await.unwrap();
    assert!(crate::paid_after_failure::holds(&wallet, &mark).await);
}

/// The request hashes the payee's list shows.
async fn listed(shop: &Paykit) -> Vec<[u8; 32]> {
    let mut hashes: Vec<_> = shop
        .payee_activity()
        .await
        .unwrap()
        .iter()
        .filter_map(|sale| sale.request_hash)
        .collect();
    hashes.sort_unstable();
    hashes
}

#[tokio::test]
async fn test_payee_activity_left_out_zero_when_every_record_opens() {
    let w = World::new();
    let mut shop = w.shop().await;
    assert_eq!(shop.payee_activity().await.unwrap().left_out, 0);
    let first = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let second = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    let mut both = [first.request_hash, second.request_hash];
    both.sort_unstable();
    assert_eq!(listed(&shop).await, both);
    assert_eq!(shop.payee_activity().await.unwrap().left_out, 0);
}

#[tokio::test]
async fn test_payee_activity_left_out_counts_a_record_that_doesnt_bind() {
    let w = World::new();
    let mut shop = w.shop().await;
    let kept = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let damaged = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    let other = request_from(&mut shop, w.alice_id(), draft("3", w.clock.now_ms())).await;
    let value = serde_json::to_vec(&serde_json::json!({ "v": 99 })).unwrap();
    for request in [&damaged, &other] {
        crate::periods::writes_value(
            &mut shop,
            &crate::periods::payee_request_at(request),
            &value,
        )
        .await;
    }
    assert_eq!(listed(&shop).await, [kept.request_hash]);
    assert_eq!(shop.payee_activity().await.unwrap().left_out, 2);
}

#[tokio::test]
async fn test_requests_left_out_counts_a_payer_record_that_doesnt_bind() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let kept = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let damaged = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let listed = wallet.requests().await.unwrap();
    assert_eq!((listed.len(), listed.left_out), (2, 0));
    let value = serde_json::to_vec(&serde_json::json!({ "v": 99 })).unwrap();
    crate::periods::writes_value(
        &mut wallet,
        &crate::periods::payer_request_at(&damaged),
        &value,
    )
    .await;
    let listed = wallet.requests().await.unwrap();
    assert_eq!((listed.len(), listed.left_out), (1, 1));
    assert_eq!(listed[0].request, kept);
}

#[tokio::test]
async fn test_payee_activity_left_out_counts_a_record_awaiting_its_key_until_it_opens() {
    // The data epoch rotates and bob's other selling app writes the request record again at
    // the new epoch, which the shop holds unopened until its own key comes.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut other = w
        .join(
            &w.bob,
            "other",
            paykit_sdk::AppScopes::new().request().build().unwrap(),
        )
        .await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    other.receive(None).await.unwrap();
    w.bob.next_doc(|body| body.data_epoch += 1).unwrap();
    crate::periods::store_bob_bundle(&w, other.app_id(), &other.app().cert().clone());
    other.receive(None).await.unwrap();
    crate::periods::rewrites(&mut other, &crate::periods::payee_request_at(&request)).await;
    shop.receive(None).await.unwrap();

    assert!(listed(&shop).await.is_empty());
    assert_eq!(shop.payee_activity().await.unwrap().left_out, 1);

    crate::periods::store_bob_bundle(&w, shop.app_id(), &shop.app().cert().clone());
    shop.receive(None).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(listed(&shop).await, [request.request_hash]);
    assert_eq!(shop.payee_activity().await.unwrap().left_out, 0);
}

#[tokio::test]
async fn test_payee_activity_incomplete_while_records_are_unlisted() {
    let w = World::new();
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let mut shop = crate::periods::bob_restored(&w, &backup).await;
    let unlisted = shop.payee_activity().await.unwrap();
    assert!(unlisted.is_empty() && !unlisted.complete);
    shop.receive(None).await.unwrap();
    let listed = shop.payee_activity().await.unwrap();
    assert_eq!((listed.len(), listed.left_out), (1, 0));
    assert!(listed.complete);
}
