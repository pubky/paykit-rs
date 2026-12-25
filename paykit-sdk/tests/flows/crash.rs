//! A crash at every commit point (Paykit spec 7.2, Dispatch spec 8.2): the app stops before or
//! after each commit, is reloaded from what was committed, and resumes.
//!
//! - **Paying:** the rail sees each idempotency key once, the request is paid once, and its
//!   claim is settled once.
//! - **Receiving:** a received message's record write and the cursor move go in one batch,
//!   so the effect is applied once, with no second record write; a receipt settles its
//!   claim once, in that batch.
//! - **Sending:** a request and its record, and a rejection and its record, are written in
//!   one batch: the payee never holds a record of a request the payer never gets, and the
//!   payer never sends a rejection it didn't record, or records one it didn't send.

use std::sync::Arc;

use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AppScopes, PayOptions, PayOutcome, PayeeActivity, PayeeStatus, Paykit, PaykitConfig,
    PaymentReference, Rail, RequestStatus,
};
use pubky_dispatch_client::app::{AppEvent, KEPT_BATCH_ANSWER_MS};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::{Fault, FaultStore, StateStore};
use pubky_dispatch_client::testing::{Fault as DispatchFault, TestSigner};
use pubky_dispatch_core::claims::{Basis, ClaimStatus, EntryKind, Outcome};
use pubky_dispatch_core::http::ErrorCode;
use pubky_dispatch_core::ops::OpKind;

use crate::common::{draft, request_from, store, World};

/// Load app `app_id` of `signer` from `store`.
async fn load(
    w: &World,
    signer: &TestSigner,
    store: Arc<dyn StateStore>,
    app_id: [u8; 16],
) -> Paykit {
    Paykit::load(
        w.env(signer, store),
        PaykitConfig::default(),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap()
}

/// Run `fault` at every commit point, stopping after and before each, until the call under
/// test finishes without reaching it. `run` returns whether the fault was hit.
async fn every_commit<F, Fut>(run: F) -> u64
where
    F: Fn(Fault) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let mut points = 0;
    for stop in [Fault::StopAfter as fn(u64) -> Fault, Fault::StopBefore] {
        let mut n = 1;
        while run(stop(n)).await {
            n += 1;
            assert!(n < 64, "the call never finished");
        }
        points = points.max(n);
    }
    points
}

/// Pay with the wallet's store stopping at `fault`, reload and resume. Returns whether the
/// fault was hit.
async fn crash_and_resume(fault: Fault) -> bool {
    let w = World::new();
    let base = store();
    let wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let wallet_id = wallet.app_id();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    drop(wallet);
    let mut wallet = load(&w, &w.alice, Arc::clone(&base), wallet_id).await;
    wallet.receive(None).await.unwrap();
    drop(wallet);

    let faulty = Arc::new(FaultStore::new(Arc::clone(&base), fault));
    let mut crashing = load(
        &w,
        &w.alice,
        Arc::clone(&faulty) as Arc<dyn StateStore>,
        wallet_id,
    )
    .await;
    let first = crashing
        .pay_request(&request, PayOptions::default())
        .await
        .outcome;
    let hit = faulty.stopped();
    drop(crashing);
    if !hit {
        assert!(
            matches!(first, Ok(PayOutcome::Paid { .. })),
            "{fault:?}: {first:?}"
        );
    }

    // Reopen from what was committed, resume, and pay if nothing did.
    let mut wallet = load(&w, &w.alice, Arc::clone(&base), wallet_id).await;
    wallet.resume_payments().await.unwrap();
    wallet.flush().await.unwrap();
    wallet.receive(None).await.unwrap();
    if wallet.request(&request).await.unwrap().status != RequestStatus::Paid {
        let again = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome;
        assert!(
            matches!(again, Ok(PayOutcome::Paid { .. })),
            "{fault:?}: {again:?}"
        );
    }

    // Paid once: one key with money moved, once; one attempt done on a SETTLED claim.
    let executions = w.rail.all_executions();
    assert_eq!(executions.len(), 1, "{fault:?}: {executions:?}");
    assert!(
        executions.values().all(|n| *n == 1),
        "{fault:?}: {executions:?}"
    );
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let claim = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.view.status, ClaimStatus::Settled, "{fault:?}");
    let done = claim
        .view
        .attempts
        .iter()
        .filter(|a| a.outcome == Outcome::Done)
        .count();
    assert_eq!(done, 1, "{fault:?}: {:?}", claim.view.attempts);
    assert!(
        wallet.payments().await.unwrap().iter().all(|p| !matches!(
            p.stage,
            paykit_sdk::Stage::Paying | paykit_sdk::Stage::RailPaid
        )),
        "{fault:?}"
    );
    // The proof went with `done`: the payee has it.
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        PayeeStatus::ProofReceived,
        "{fault:?}"
    );
    hit
}

#[tokio::test]
async fn test_crash_after_every_commit_pays_once() {
    let mut n = 1;
    while crash_and_resume(Fault::StopAfter(n)).await {
        n += 1;
        assert!(n < 64, "the payment never finished");
    }
    assert!(n > 3, "the payment commits at several points: {n}");
}

#[tokio::test]
async fn test_crash_before_every_commit_pays_once() {
    let mut n = 1;
    while crash_and_resume(Fault::StopBefore(n)).await {
        n += 1;
        assert!(n < 64, "the payment never finished");
    }
    assert!(n > 3, "the payment commits at several points: {n}");
}

/// The wallet receives bob's request with its store stopping at `fault`, is reloaded and
/// reads again: the request record is written once, with the cursor move past it.
async fn crash_receiving_a_request(fault: Fault) -> bool {
    let w = World::new();
    let base = store();
    let wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let wallet_id = wallet.app_id();
    drop(wallet);
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;

    let faulty = Arc::new(FaultStore::new(Arc::clone(&base), fault));
    let mut crashing = load(
        &w,
        &w.alice,
        Arc::clone(&faulty) as Arc<dyn StateStore>,
        wallet_id,
    )
    .await;
    let first = crashing.receive(None).await;
    let hit = faulty.stopped();
    drop(crashing);
    if !hit {
        assert_eq!(first.unwrap().applied.len(), 1, "{fault:?}");
    }

    let mut wallet = load(&w, &w.alice, Arc::clone(&base), wallet_id).await;
    wallet.receive(None).await.unwrap();
    let view = wallet.request(&request).await.unwrap();
    assert_eq!(view.status, RequestStatus::Open, "{fault:?}");
    assert_eq!(w.record_writes(&w.alice, &view.record), 1, "{fault:?}");
    // The cursor is past the request: reading again applies nothing and writes nothing.
    let again = wallet.receive(None).await.unwrap();
    assert!(again.applied.is_empty(), "{fault:?}: {again:?}");
    assert_eq!(w.record_writes(&w.alice, &view.record), 1, "{fault:?}");
    hit
}

#[tokio::test]
async fn test_crash_receiving_applies_the_effect_with_the_cursor_once() {
    let points = every_commit(crash_receiving_a_request).await;
    assert!(points > 1, "receiving commits at several points: {points}");
}

/// The wallet's payment is in flight when bob's receipt for it arrives; the wallet receives
/// the receipt with its store stopping at `fault`, is reloaded and reads again. The receipt
/// settles the claim by evidence once, in the batch that moves the cursor past it, and the
/// payment, once the rail reports it, is paid once.
async fn crash_receiving_a_receipt(fault: Fault) -> bool {
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let wallet_id = wallet.app_id();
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
    crate::receipts::deliver_proved_receipt(&w, &mut wallet, &shop, &request, attempt_id).await;
    drop(wallet);

    let faulty = Arc::new(FaultStore::new(Arc::clone(&base), fault));
    let mut crashing = load(
        &w,
        &w.alice,
        Arc::clone(&faulty) as Arc<dyn StateStore>,
        wallet_id,
    )
    .await;
    let first = crashing.receive(None).await;
    let hit = faulty.stopped();
    drop(crashing);
    if !hit {
        first.unwrap();
    }

    let mut wallet = load(&w, &w.alice, Arc::clone(&base), wallet_id).await;
    wallet.receive(None).await.unwrap();
    let claim = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.view.status, ClaimStatus::Settled, "{fault:?}");
    // One `done` by evidence reached the Dispatch, whatever the crash.
    let evidence = w
        .alice
        .dispatch()
        .applied()
        .iter()
        .filter_map(|op| match &op.body().kind {
            OpKind::Claim(fields) => fields.check().ok(),
            _ => None,
        })
        .filter(|entry| {
            matches!(
                entry.kind,
                EntryKind::Done {
                    basis: Basis::Evidence,
                    ..
                }
            )
        })
        .count();
    assert_eq!(evidence, 1, "{fault:?}");
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Paid,
        "{fault:?}"
    );

    // The rail reports the payment: it is reported once, and nothing is paid again.
    w.rail.settle(&attempt_id, true);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Paid { .. }]),
        "{fault:?}: {resumed:?}"
    );
    let claim = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    let done = claim
        .view
        .attempts
        .iter()
        .filter(|a| a.outcome == Outcome::Done)
        .count();
    assert_eq!(done, 1, "{fault:?}");
    assert_eq!(w.rail.executions(&attempt_id), 1, "{fault:?}");
    assert_eq!(w.rail.all_executions().len(), 1, "{fault:?}");
    hit
}

#[tokio::test]
async fn test_crash_receiving_a_receipt_settles_its_claim_once() {
    let points = every_commit(crash_receiving_a_receipt).await;
    assert!(points > 1, "receiving commits at several points: {points}");
}

/// Bob's shop sends a request with its store stopping at `fault`, and is loaded again from
/// what was committed. Returns it, and whether the fault was hit.
async fn stop_sending(w: &World, fault: Fault) -> (Paykit, bool) {
    let base = store();
    let shop = w
        .join_with(
            &w.bob,
            "shop",
            AppScopes::new().request().build().unwrap(),
            PaykitConfig::default(),
            Arc::clone(&base),
        )
        .await;
    let shop_id = shop.app_id();
    drop(shop);
    let faulty = Arc::new(FaultStore::new(Arc::clone(&base), fault));
    let mut crashing = load(
        w,
        &w.bob,
        Arc::clone(&faulty) as Arc<dyn StateStore>,
        shop_id,
    )
    .await;
    let first = crashing
        .send_request(w.alice_id(), draft("1", w.clock.now_ms()))
        .await;
    let hit = faulty.stopped();
    drop(crashing);
    if !hit {
        assert!(first.is_ok(), "{fault:?}: {first:?}");
    }
    (load(w, &w.bob, base, shop_id).await, hit)
}

/// Receive to the end of the feed. Returns the events reported.
async fn read_to_the_end(app: &mut Paykit) -> Vec<AppEvent> {
    let mut events = Vec::new();
    loop {
        let report = app.receive(None).await.unwrap().report;
        assert!(!report.stopped);
        events.extend(report.events);
        if !report.more {
            return events;
        }
    }
}

/// The sales recorded for a request with the reference `draft` gives it.
async fn sales_of_the_order(shop: &Paykit) -> Vec<PayeeActivity> {
    let mut sales = shop.payee_activity().await.unwrap().entries;
    sales.retain(|sale| {
        sale.payment_reference
            .as_ref()
            .map(PaymentReference::as_str)
            == Some("order-1")
    });
    sales
}

/// How many requests alice's wallet holds once `shop` flushed and the wallet received.
async fn requests_delivered(shop: &mut Paykit, wallet: &mut Paykit) -> usize {
    shop.flush().await.unwrap();
    wallet.receive(None).await.unwrap();
    wallet.requests().await.unwrap().len()
}

fn keeps_waiting(events: &[AppEvent]) -> bool {
    events
        .iter()
        .any(|event| matches!(event, AppEvent::KeptBatchesWaiting { .. }))
}

/// Bob's shop sends a request with its store stopping at `fault`, is reloaded and receives.
/// The request and its record were written together: either both or neither, and the record
/// shows the request's reference.
async fn crash_sending_a_request(fault: Fault) -> bool {
    let w = World::new();
    // The entries alice's inbox accepted are counted after her wallet passed them.
    w.alice.dispatch().keep_passed_entries();
    let mut wallet = w.wallet("wallet").await;
    let (mut shop, hit) = stop_sending(&w, fault).await;
    let events = read_to_the_end(&mut shop).await;
    assert!(!keeps_waiting(&events), "{fault:?}");
    if sales_of_the_order(&shop).await.is_empty() {
        // Nothing was written: the request never goes out, and is sent again.
        let delivered = requests_delivered(&mut shop, &mut wallet).await;
        assert_eq!(delivered, 0, "{fault:?}");
        shop.send_request(w.alice_id(), draft("1", w.clock.now_ms()))
            .await
            .unwrap();
    }
    let delivered = requests_delivered(&mut shop, &mut wallet).await;
    assert_eq!(delivered, 1, "{fault:?}");
    let sales = sales_of_the_order(&shop).await;
    assert_eq!(sales.len(), 1, "{fault:?}");
    assert_eq!(w.record_writes(&w.bob, &sales[0].record), 1, "{fault:?}");
    let sent = draft("1", w.clock.now_ms());
    assert_eq!(sales[0].destination, Some(sent.destination), "{fault:?}");
    let requests = wallet.requests().await.unwrap();
    assert_eq!(
        Some(requests[0].request.request_hash),
        sales[0].request_hash
    );
    assert_eq!(w.alice.dispatch().entries_from(&w.bob_id()), 1, "{fault:?}");
    hit
}

#[tokio::test]
async fn test_crash_sending_a_request_keeps_it_and_its_record_together() {
    let points = every_commit(crash_sending_a_request).await;
    assert!(points > 1, "sending commits at several points: {points}");
}

#[tokio::test]
async fn test_crash_sending_a_request_reference_tells_whether_it_went_out() {
    // The call's first commit keeps the batch, the second stamps its first send, and the
    // third records the answer. Each stop, with the record writes bob's Dispatch applied by
    // then, and whether a read then finds the request.
    for (fault, applied, found) in [
        (Fault::StopBefore(1), 0, false),
        (Fault::StopAfter(1), 0, true),
        (Fault::StopAfter(2), 0, true),
        (Fault::StopBefore(3), 1, true),
        (Fault::StopAfter(3), 1, true),
    ] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let (mut shop, hit) = stop_sending(&w, fault).await;
        assert!(hit, "{fault:?}");
        assert_eq!(record_puts(&w), applied, "{fault:?}");
        read_to_the_end(&mut shop).await;
        let sales = sales_of_the_order(&shop).await.len();
        assert_eq!(sales, usize::from(found), "{fault:?}");
        let delivered = requests_delivered(&mut shop, &mut wallet).await;
        assert_eq!(delivered, usize::from(found), "{fault:?}");
    }
}

/// How many record writes bob's Dispatch applied.
fn record_puts(w: &World) -> usize {
    w.bob
        .dispatch()
        .applied()
        .iter()
        .filter(|op| matches!(op.body().kind, OpKind::RecordPut(_)))
        .count()
}

#[tokio::test]
async fn test_crash_sending_a_request_refused_when_sent_again_never_goes_out() {
    // The shop stops with its batch kept, and the Dispatch refuses it for good when the read
    // sends it: the batch is dropped, no record shows the reference, and no later read or
    // flush sends the request.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let (mut shop, _) = stop_sending(&w, Fault::StopAfter(1)).await;
    w.bob.dispatch().fail_next(DispatchFault::Error {
        path: "/ops".into(),
        code: ErrorCode::PermissionMissing,
        current: serde_json::Value::Null,
    });
    let events = read_to_the_end(&mut shop).await;
    assert!(events
        .iter()
        .any(|event| matches!(event, AppEvent::BatchRefused { .. })));
    for _ in 0..2 {
        assert!(sales_of_the_order(&shop).await.is_empty());
        assert_eq!(requests_delivered(&mut shop, &mut wallet).await, 0);
        read_to_the_end(&mut shop).await;
    }
    assert_eq!(record_puts(&w), 0);
}

#[tokio::test]
async fn test_crash_sending_a_request_kept_through_a_read_is_not_shown_and_goes_later() {
    // The read reaches the end of the feed though the kept batch can't be sent: no record
    // shows the reference yet, and the request still goes out with the next read. The read
    // says so with `KeptBatchesWaiting`.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let (mut shop, _) = stop_sending(&w, Fault::StopAfter(1)).await;
    w.bob.dispatch().fail_next(DispatchFault::Unreachable {
        path: "/ops".into(),
        after: 0,
    });
    let events = read_to_the_end(&mut shop).await;
    assert!(keeps_waiting(&events));
    assert!(sales_of_the_order(&shop).await.is_empty());
    let events = read_to_the_end(&mut shop).await;
    assert!(!keeps_waiting(&events));
    assert_eq!(sales_of_the_order(&shop).await.len(), 1);
    assert_eq!(requests_delivered(&mut shop, &mut wallet).await, 1);
}

#[tokio::test]
async fn test_crash_sending_a_request_unanswered_past_the_window_is_shown_and_never_goes() {
    // The batch was applied, its answer never recorded, and the shop comes back once no
    // resend can tell: the client drops the batch with the message it would have queued. The
    // feed still brings the record.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let (mut shop, _) = stop_sending(&w, Fault::StopBefore(3)).await;
    assert_eq!(record_puts(&w), 1);
    w.clock.advance_ms(KEPT_BATCH_ANSWER_MS);
    let events = read_to_the_end(&mut shop).await;
    assert!(events
        .iter()
        .any(|event| matches!(event, AppEvent::KeptBatchDropped { .. })));
    assert_eq!(sales_of_the_order(&shop).await.len(), 1);
    assert_eq!(requests_delivered(&mut shop, &mut wallet).await, 0);
}

/// The wallet rejects bob's request with its store stopping at `fault`, is reloaded and
/// flushes. The rejection and its record were written together: either both or neither.
async fn crash_rejecting(fault: Fault) -> bool {
    let w = World::new();
    // The entries bob's inbox accepted are counted after his shop passed them.
    w.bob.dispatch().keep_passed_entries();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let wallet_id = wallet.app_id();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    drop(wallet);

    let faulty = Arc::new(FaultStore::new(Arc::clone(&base), fault));
    let mut crashing = load(
        &w,
        &w.alice,
        Arc::clone(&faulty) as Arc<dyn StateStore>,
        wallet_id,
    )
    .await;
    let first = crashing.reject_request(&request, None).await;
    let hit = faulty.stopped();
    drop(crashing);
    if !hit {
        assert!(first.is_ok(), "{fault:?}: {first:?}");
    }

    let mut wallet = load(&w, &w.alice, Arc::clone(&base), wallet_id).await;
    wallet.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    if wallet.request(&request).await.unwrap().status != RequestStatus::Rejected {
        // Nothing was written: no rejection went out either, and the user rejects again.
        assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), 0, "{fault:?}");
        wallet.reject_request(&request, None).await.unwrap();
        shop.receive(None).await.unwrap();
    }
    assert_eq!(
        shop.payee_activity().await.unwrap()[0].status,
        PayeeStatus::Rejected,
        "{fault:?}"
    );
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), 1, "{fault:?}");
    let record = wallet.request(&request).await.unwrap().record;
    // The request record by the receive step, then the rejection: two writes.
    assert_eq!(w.record_writes(&w.alice, &record), 2, "{fault:?}");
    hit
}

#[tokio::test]
async fn test_crash_rejecting_keeps_the_rejection_and_its_record_together() {
    let points = every_commit(crash_rejecting).await;
    assert!(points > 1, "rejecting commits at several points: {points}");
}
