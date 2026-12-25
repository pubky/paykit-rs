//! What this installation keeps of an attempt beside its journal entry (`jf/`) once the
//! Allowance ledger stops listing it: the facts only grow, whenever the write that drops the
//! attempt lands, and go only once a ledger this installation accepts no longer lists the
//! attempt (Paykit spec 7.2, 8.3). And which sightings of a payment stand against its
//! failure: only a strong one keeps a failed attempt counted (Paykit spec 7.2, "Failed means
//! definitively not paid"; 8.3, `failed` releases).

use paykit_lib::allowances::EntryOutcome;
use paykit_sdk::{PayOutcome, Paykit};
use pubky_dispatch_client::app::LocalWrite;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_core::enc::b64;
use serde_json::{json, Value};

use super::{first_grant, first_grant_in, only_ledger, open_funded_request, terms};
use crate::common::{draft, keep_sighting, request_from, store};

/// The JSON Paykit keeps at `key`, `None` where nothing is.
async fn held(wallet: &Paykit, key: &str) -> Option<Value> {
    wallet
        .app()
        .protocol_get("paykit", key.as_bytes())
        .await
        .unwrap()
        .map(|bytes| serde_json::from_slice(&bytes).unwrap())
}

/// Put `value` at `key` of Paykit's state.
async fn put(wallet: &mut Paykit, key: &str, value: &Value) {
    commit(
        wallet,
        LocalWrite::Put {
            key: key.as_bytes().to_vec(),
            value: serde_json::to_vec(value).unwrap(),
        },
    )
    .await;
}

/// Commit `write` to Paykit's state.
async fn commit(wallet: &mut Paykit, write: LocalWrite) {
    wallet
        .app_mut()
        .protocol_commit("paykit", &[write])
        .await
        .unwrap();
}

/// What the wallet keeps beside a paid attempt the Allowance ledger compacts into its totals.
/// The reservation that compacts it is built while the facts don't yet hold the `msg_id` its
/// proof was sent under; it applies at the service and its answer is lost, so the client
/// keeps the batch. The `msg_id` is then recorded, as the outcome that sent the proof records
/// it in a later commit, and, where `journaled` is false, the attempt's journal entry goes,
/// as for an attempt another installation journaled. Returns the facts as they then stand,
/// once the read that sends the kept batch again is done, and after a later ledger read
/// this installation accepts. The inventory that builds the reservation names the
/// obligation paid (`ps/`) with the payment's signed `done`. Where `named`, the facts hold a
/// sighting from the method's history and that record names the attempt with no deadline;
/// otherwise the record is gone, as once pruned past its deadline. Where `running`, the facts
/// hold instead only the doubt a payment the method showed running left (`running_seen`).
async fn facts_once_the_ledger_drops_the_attempt(
    journaled: bool,
    named: bool,
    running: bool,
) -> [Option<Value>; 3] {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    let identity = payer.identity();
    world.rail.set_history_payer(identity);
    let first = Box::pin(request_from(
        &mut shop,
        identity,
        draft("7", world.clock.now_ms()),
    ))
    .await;
    Box::pin(payer.receive(None)).await.unwrap();
    let paid = Box::pin(payer.pay_under_allowance(&first, &key))
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    let attempt = paid.attempt_id();
    let entry_key = format!("j/{}", attempt.to_text());
    let facts_key = format!("jf/{}", attempt.to_text());
    let sent = held(&payer, &facts_key).await.unwrap()["d"]["proof_msg_id"].clone();
    assert!(sent.is_string(), "{sent:?}");

    // The next reservation compacts the finished payment into the ledger's totals, built
    // while the facts hold no `msg_id` yet; it applies, and its answer is lost.
    world.clock.advance_ms(60_001);
    let next = Box::pin(request_from(
        &mut shop,
        identity,
        draft("1", world.clock.now_ms()),
    ))
    .await;
    Box::pin(payer.receive(None)).await.unwrap();
    let mut facts = held(&payer, &facts_key).await.unwrap();
    facts["d"]["proof_msg_id"] = Value::Null;
    put(&mut payer, &facts_key, &facts).await;
    world.alice.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    let lost = Box::pin(payer.pay_under_allowance(&next, &key))
        .await
        .outcome
        .unwrap_err();
    assert!(lost.kept_batch().is_some(), "{lost:?}");

    // Before the kept batch is answered, the facts grow: the `msg_id` is recorded.
    let mut facts = held(&payer, &facts_key).await.unwrap();
    facts["d"]["proof_msg_id"] = sent;
    let mut named_record = None;
    let obligation = only_ledger(&payer)
        .await
        .0
        .entries
        .iter()
        .find(|e| e.attempt_id == attempt)
        .expect("the ledger lists the attempt")
        .obligation;
    let record_key = format!("ps/{}", b64(&obligation));
    assert!(held(&payer, &record_key).await.is_some());
    if named {
        facts["d"]["paid_seen"] = json!({
            "source": {"kind": "paid_history"},
            "obligation": b64(&obligation),
            "first_seen_ms": world.clock.now_ms(),
        });
        let mut record = facts.clone();
        record["d"] = json!({"attempts": [attempt.to_text()], "deadline": null});
        put(&mut payer, &record_key, &record).await;
        named_record = Some(record_key);
    } else {
        commit(
            &mut payer,
            LocalWrite::Delete {
                key: record_key.into_bytes(),
            },
        )
        .await;
    }
    if running {
        facts["d"] = json!({
            "attempt_id": attempt.to_text(),
            "proof": null,
            "paid_at_ms": null,
            "proof_msg_id": null,
            "method_failed": false,
            "failed_on_claim": false,
            "ask_again": false,
            "paid_seen": null,
            "ledger_dropped": false,
            "running_seen": {"obligation": b64(&obligation)},
        });
    }
    put(&mut payer, &facts_key, &facts).await;
    if !journaled {
        // The entry goes with its row, as the SDK deletes them.
        let row_key = format!("jo/{}/{}", b64(&obligation), attempt.to_text());
        for key in [entry_key, row_key] {
            assert!(held(&payer, &key).await.is_some());
            commit(
                &mut payer,
                LocalWrite::Delete {
                    key: key.into_bytes(),
                },
            )
            .await;
        }
    }
    let grown = held(&payer, &facts_key).await;

    // The next read sends the kept batch again and its answer lands.
    Box::pin(payer.receive(None)).await.unwrap();
    let (ledger, _) = only_ledger(&payer).await;
    assert!(
        ledger.entries.iter().all(|e| e.attempt_id != attempt),
        "{ledger:?}"
    );
    assert_eq!(ledger.count, 1);
    let answered = held(&payer, &facts_key).await;

    Box::pin(payer.reconcile_allowance(&key))
        .await
        .unwrap()
        .expect("the ledger reads");
    let read = held(&payer, &facts_key).await;
    if let Some(record_key) = named_record {
        // Once the record's deadline and the 30 days after it are past, a resume deletes it
        // and the marked facts it named in one commit: neither stays without the other.
        let mut record = held(&payer, &record_key).await.unwrap();
        record["d"]["deadline"] = json!(1);
        put(&mut payer, &record_key, &record).await;
        Box::pin(payer.resume_payments()).await.unwrap();
        assert_eq!(held(&payer, &record_key).await, None);
        assert_eq!(held(&payer, &facts_key).await, None);
    }
    [grown, answered, read]
}

#[tokio::test]
async fn test_attempt_facts_keep_what_grew_after_a_dropping_write_was_staged() {
    paykit_sdk::with_early_ledger_compaction(async {
        let [grown, answered, read] =
            Box::pin(facts_once_the_ledger_drops_the_attempt(true, false, false)).await;
        // The kept batch carries none of them: what grew while it was kept stays, and the
        // accepted read that no longer lists the attempt marks the facts, keeping all they
        // held, so they go with the journal entry. The read that answers the batch accepts
        // the ledger already.
        let mut expected = grown.unwrap();
        assert_eq!(expected["d"]["ledger_dropped"], json!(false));
        expected["d"]["ledger_dropped"] = json!(true);
        assert_eq!(answered, Some(expected.clone()));
        assert_eq!(read, Some(expected));
    })
    .await;
}

#[tokio::test]
async fn test_attempt_facts_of_an_unjournaled_sighting_stay_while_their_obligation_is_named_paid() {
    paykit_sdk::with_early_ledger_compaction(async {
        let [grown, _, read] =
            Box::pin(facts_once_the_ledger_drops_the_attempt(false, true, false)).await;
        // The record of the obligation seen paid names the attempt: its
        // facts stay, marked, so the record never names an attempt with no facts, and go
        // with the record once it is pruned.
        let mut expected = grown.unwrap();
        expected["d"]["ledger_dropped"] = json!(true);
        assert_eq!(read, Some(expected));
    })
    .await;
}

#[tokio::test]
async fn test_attempt_facts_of_an_unjournaled_sighting_go_once_the_ledger_drops_the_attempt() {
    paykit_sdk::with_early_ledger_compaction(async {
        let [grown, _, read] =
            Box::pin(facts_once_the_ledger_drops_the_attempt(false, false, false)).await;
        assert!(grown.is_some());
        // With no journal entry beside them, the facts go at the accepted read that no
        // longer lists the attempt, whichever installation's write dropped it.
        assert_eq!(read, None);
    })
    .await;
}

#[tokio::test]
async fn test_attempt_facts_of_an_unjournaled_running_payment_stay_once_the_ledger_drops_the_attempt(
) {
    paykit_sdk::with_early_ledger_compaction(async {
        let [grown, _, read] =
            Box::pin(facts_once_the_ledger_drops_the_attempt(false, false, true)).await;
        // With no journal entry beside them, facts that keep the doubt a running payment
        // left stay, marked, at the accepted read that no longer lists the attempt: the
        // ledger's drop says nothing of whether the money moved (Paykit spec 8.3, Pending
        // holds a failure).
        let mut expected = grown.unwrap();
        assert!(expected["d"]["running_seen"].is_object(), "{expected}");
        expected["d"]["ledger_dropped"] = json!(true);
        assert_eq!(read, Some(expected));
    })
    .await;
}

#[tokio::test]
async fn test_attempt_facts_are_marked_once_another_installation_drops_the_attempt() {
    paykit_sdk::with_early_ledger_compaction(async {
        let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
        let identity = payer.identity();
        world.rail.set_history_payer(identity);
        let first = Box::pin(request_from(
            &mut shop,
            identity,
            draft("7", world.clock.now_ms()),
        ))
        .await;
        Box::pin(payer.receive(None)).await.unwrap();
        let paid = Box::pin(payer.pay_under_allowance(&first, &key))
            .await
            .outcome
            .unwrap();
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
        let attempt = paid.attempt_id();
        let facts_key = format!("jf/{}", attempt.to_text());

        // A copy of this wallet restored on a new device takes up the same Allowance, and
        // its next reservation compacts the finished payment into the ledger's totals.
        let backup = Box::pin(payer.backup()).await.unwrap();
        let mut other = Box::pin(super::restored_on_a_new_device(&world, &backup)).await;
        assert_eq!(other.app_id(), payer.app_id());
        Box::pin(other.resume_allowance_executor(&key))
            .await
            .unwrap();
        let hold = other.allowance(&key).await.unwrap().hold;
        Box::pin(
            other.confirm_allowance_executor(
                &hold,
                pubky_dispatch_client::app::UserConfirmed::new(),
            ),
        )
        .await
        .unwrap();
        // This installation reads the ledger as the copy left it, which still lists the
        // attempt.
        Box::pin(payer.reconcile_allowance(&key))
            .await
            .unwrap()
            .expect("the ledger reads");
        let before = held(&payer, &facts_key).await.unwrap();
        assert_eq!(before["d"]["ledger_dropped"], json!(false));
        assert!(before["d"]["paid_seen"].is_object(), "{before}");
        world.clock.advance_ms(60_001);
        let next = Box::pin(request_from(
            &mut shop,
            identity,
            draft("1", world.clock.now_ms()),
        ))
        .await;
        Box::pin(other.receive(None)).await.unwrap();
        // Its payment stays pending, so the reservation is the only ledger write between
        // this installation's reads: a read accepts only the direct successor.
        world.rail.next(paykit_sdk::rail::Behaviour::Hang);
        let pending = Box::pin(other.pay_under_allowance(&next, &key))
            .await
            .outcome
            .unwrap();
        assert!(matches!(pending, PayOutcome::Pending { .. }), "{pending:?}");
        let (ledger, _) = only_ledger(&other).await;
        assert!(
            ledger.entries.iter().all(|e| e.attempt_id != attempt),
            "{ledger:?}"
        );
        assert_eq!(held(&payer, &facts_key).await, Some(before.clone()));

        // This installation's next accepted read no longer lists the attempt: its facts are
        // marked, keeping all they held, so they go with the journal entry.
        Box::pin(payer.reconcile_allowance(&key))
            .await
            .unwrap()
            .expect("the ledger reads");
        let mut expected = before;
        expected["d"]["ledger_dropped"] = json!(true);
        assert_eq!(held(&payer, &facts_key).await, Some(expected));
    })
    .await;
}

/// Record `failed` for `attempt` on its claim, as any own app may.
async fn fail_on_claim(wallet: &mut Paykit, attempt: paykit_lib::AttemptId, obligation: [u8; 32]) {
    use pubky_dispatch_client::app::{ClaimOp, OpBatch};
    let claim = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    let op = ClaimOp::failed(obligation, claim.view.step, attempt.to_bytes());
    wallet
        .app_mut()
        .submit_batch(OpBatch::new().op(op.kind()))
        .await
        .unwrap();
}

#[tokio::test]
async fn test_allowance_release_gives_back_a_failure_only_a_weak_sighting_showed_paid() {
    for source in [
        json!({ "kind": "claim_shows_done" }),
        json!({ "kind": "payer_proof", "dated": false }),
    ] {
        let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
        world.rail.set_history_payer(payer.identity());
        let attempt = Box::pin(open_funded_request(
            &world, &mut payer, &mut shop, &key, "7",
        ))
        .await;
        let obligation = only_ledger(&payer).await.0.entries[0].obligation;
        keep_sighting(
            &mut payer,
            attempt,
            obligation,
            source.clone(),
            world.clock.now_ms(),
        )
        .await;
        // The method answers for good that the payment failed: the weak sighting doesn't
        // stand against it. The failure is recorded and the reservation comes back.
        world.rail.settle(&attempt, false);
        let resumed = Box::pin(payer.resume_payments()).await.unwrap();
        assert!(
            matches!(resumed.as_slice(), [PayOutcome::Failed { attempt_id, .. }] if *attempt_id == attempt),
            "{source}: {resumed:?}"
        );
        let (ledger, _) = only_ledger(&payer).await;
        assert_eq!(
            ledger.entries[0].outcome,
            Some(EntryOutcome::Failed),
            "{source}"
        );
        let usage = Box::pin(payer.reconcile_allowance(&key))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (usage.lifetime().as_str(), usage.released()),
            ("0", 1),
            "{source}"
        );
        assert_eq!(world.rail.executions(&attempt), 1);
    }
}

#[tokio::test]
async fn test_allowance_release_holds_a_failure_pending_at_the_method_over_a_weak_sighting() {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
    world.rail.set_history_payer(payer.identity());
    let attempt = Box::pin(open_funded_request(
        &world, &mut payer, &mut shop, &key, "7",
    ))
    .await;
    let (reserved, revision) = only_ledger(&payer).await;
    let obligation = reserved.entries[0].obligation;
    keep_sighting(
        &mut payer,
        attempt,
        obligation,
        json!({ "kind": "claim_shows_done" }),
        world.clock.now_ms(),
    )
    .await;
    // A failure is recorded on the claim while the method still reports the payment
    // pending: the weak sighting changes nothing, the 7 stay reserved and nothing is copied
    // into the ledger (Paykit spec 8.3, Pending holds a failure).
    Box::pin(fail_on_claim(&mut payer, attempt, obligation)).await;
    Box::pin(payer.receive(None)).await.unwrap();
    Box::pin(payer.resume_payments()).await.unwrap();
    let (held_ledger, held_revision) = only_ledger(&payer).await;
    assert_eq!(held_revision, revision, "nothing is copied while pending");
    assert_eq!(held_ledger.entries[0].outcome, None);
    let usage = Box::pin(payer.reconcile_allowance(&key))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            usage.lifetime().as_str(),
            usage.reserved_amount().as_str(),
            usage.released()
        ),
        ("7", "7", 0)
    );
    assert_eq!(world.rail.executions(&attempt), 1);
}

#[tokio::test]
async fn test_allowance_sighting_of_a_strong_source_replaces_a_weak_one_kept_before() {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
    world.rail.set_history_payer(payer.identity());
    let attempt = Box::pin(open_funded_request(
        &world, &mut payer, &mut shop, &key, "7",
    ))
    .await;
    let (reserved, revision) = only_ledger(&payer).await;
    let obligation = reserved.entries[0].obligation;
    let facts_key = format!("jf/{}", attempt.to_text());
    // A weak sighting is held first, as a record kept from before holds one.
    keep_sighting(
        &mut payer,
        attempt,
        obligation,
        json!({ "kind": "claim_shows_done" }),
        world.clock.now_ms(),
    )
    .await;
    let weak = held(&payer, &facts_key).await.unwrap()["d"]["paid_seen"].clone();
    // The method's history then shows the payment made: that strong sighting takes the weak
    // one's place, so it stands against a failure once the history no longer shows it
    // (Paykit spec 7.2, "Failed means definitively not paid"; 8.3, `failed` releases).
    world.clock.advance_ms(1_000);
    world.rail.settle(&attempt, true);
    let usage = Box::pin(payer.reconcile_allowance(&key))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(usage.lifetime().as_str(), "7");
    let strong = held(&payer, &facts_key).await.unwrap()["d"]["paid_seen"].clone();
    assert_eq!(strong["source"], json!({ "kind": "paid_history" }));
    assert_eq!(strong["obligation"], weak["obligation"]);
    assert_ne!(strong["first_seen_ms"], weak["first_seen_ms"]);
    // A failure then recorded on the claim is not copied over it, and the 7 stay counted.
    Box::pin(fail_on_claim(&mut payer, attempt, obligation)).await;
    Box::pin(payer.receive(None)).await.unwrap();
    let (ledger, ledger_revision) = only_ledger(&payer).await;
    assert_eq!(ledger_revision, revision, "no failure is copied");
    assert_eq!(ledger.entries[0].outcome, None);
    let usage = Box::pin(payer.reconcile_allowance(&key))
        .await
        .unwrap()
        .unwrap();
    assert_eq!((usage.lifetime().as_str(), usage.released()), ("7", 0));
    assert_eq!(
        held(&payer, &facts_key).await.unwrap()["d"]["paid_seen"],
        strong,
        "a strong sighting is never replaced"
    );
    assert_eq!(world.rail.executions(&attempt), 1);
}

#[tokio::test]
async fn test_allowance_sighting_independent_of_the_proof_replaces_it_and_outlives_the_entry() {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
    let (request, attempt) = Box::pin(super::executor_payment_failed(
        &world, &mut payer, &mut shop, &key,
    ))
    .await;
    let facts_key = format!("jf/{}", attempt.to_text());
    let source =
        |facts: Option<Value>| facts.map(|facts| facts["d"]["paid_seen"]["source"].clone());
    // The failed payment completes after all. A payment by hand finds it paid: the method's
    // proof is learned on the failed claim, kept as the sighting, and the obligation named
    // paid.
    world.rail.complete_after_failure(&attempt);
    let refused = Box::pin(payer.pay_request(&request, paykit_sdk::PayOptions::default()))
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&paykit_sdk::Refusal::AlreadyPaid),
        "{refused:?}"
    );
    assert_eq!(
        source(held(&payer, &facts_key).await),
        Some(json!({ "kind": "method_proof" }))
    );
    // The account inventory then shows it paid too: that sighting, independent of the
    // proof, takes the proof's place, so it keeps the facts while the ledger lists the
    // attempt (Paykit spec 8.3, `failed` releases).
    let usage = Box::pin(payer.reconcile_allowance(&key))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(usage.lifetime().as_str(), "7");
    assert_eq!(
        source(held(&payer, &facts_key).await),
        Some(json!({ "kind": "paid_history" }))
    );

    // The proof is sent and the seller receipts it, which ends the entry's wait; the
    // request's deadline and the 30 days after it pass, and a resume prunes the entry and the
    // record. The facts stay: the ledger still lists the attempt.
    Box::pin(payer.resume_payments()).await.unwrap();
    Box::pin(crate::common::finish_listing(&mut shop)).await;
    let sale = shop
        .payee_activity()
        .await
        .unwrap()
        .into_iter()
        .find(|sale| sale.attempt_id == Some(attempt))
        .unwrap();
    Box::pin(shop.confirm_payment(&sale.record))
        .await
        .unwrap()
        .expect("the seller's receipt");
    Box::pin(crate::common::finish_listing(&mut payer)).await;
    Box::pin(payer.resume_payments()).await.unwrap();
    world.clock.advance_ms(32 * 24 * crate::common::HOUR_MS);
    Box::pin(payer.receive(None)).await.unwrap();
    Box::pin(payer.resume_payments()).await.unwrap();
    assert!(payer
        .payments()
        .await
        .unwrap()
        .iter()
        .all(|payment| payment.attempt_id != attempt));
    let (ledger, _) = only_ledger(&payer).await;
    assert!(
        ledger.entries.iter().any(|e| e.attempt_id == attempt),
        "{ledger:?}"
    );
    assert_eq!(
        source(held(&payer, &facts_key).await),
        Some(json!({ "kind": "paid_history" }))
    );
    // The count still has it, from the kept sighting as from the history.
    let usage = Box::pin(payer.reconcile_allowance(&key))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(usage.lifetime().as_str(), "7");
    assert_eq!(world.rail.all_pay_calls().len(), 1);
}
