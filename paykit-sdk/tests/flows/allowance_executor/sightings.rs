//! What this installation keeps of an attempt beside its journal entry (`jf/`) once the
//! Allowance ledger stops listing it: the facts only grow, whenever the write that drops the
//! attempt lands, and go only once a ledger this installation accepts no longer lists the
//! attempt (Paykit spec 7.2, 8.3).

use paykit_sdk::{PayOutcome, Paykit};
use pubky_dispatch_client::app::LocalWrite;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::Fault;
use serde_json::{json, Value};

use super::{first_grant_in, only_ledger, terms};
use crate::common::{draft, request_from, store};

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
/// this installation accepts.
async fn facts_once_the_ledger_drops_the_attempt(journaled: bool) -> [Option<Value>; 3] {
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
    put(&mut payer, &facts_key, &facts).await;
    if !journaled {
        commit(
            &mut payer,
            LocalWrite::Delete {
                key: entry_key.into_bytes(),
            },
        )
        .await;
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
    [grown, answered, held(&payer, &facts_key).await]
}

#[tokio::test]
async fn test_attempt_facts_keep_what_grew_after_a_dropping_write_was_staged() {
    paykit_sdk::with_early_ledger_compaction(async {
        let [grown, answered, read] = Box::pin(facts_once_the_ledger_drops_the_attempt(true)).await;
        // The kept batch carries none of them: what grew while it was kept stays, and the
        // accepted read that no longer lists the attempt marks the facts, keeping all they
        // held, so they go with the journal entry. The read that answers the batch may
        // accept the ledger already.
        let mut expected = grown.unwrap();
        expected["d"]["ledger_dropped"] = json!(true);
        let mut answered = answered.unwrap();
        answered["d"]["ledger_dropped"] = json!(true);
        assert_eq!(answered, expected);
        assert_eq!(read, Some(expected));
    })
    .await;
}

#[tokio::test]
async fn test_attempt_facts_of_an_unjournaled_sighting_go_once_the_ledger_drops_the_attempt() {
    paykit_sdk::with_early_ledger_compaction(async {
        let [grown, _, read] = Box::pin(facts_once_the_ledger_drops_the_attempt(false)).await;
        assert!(grown.is_some());
        // With no journal entry beside them, the facts go at the accepted read that no
        // longer lists the attempt, whichever installation's write dropped it.
        assert_eq!(read, None);
    })
    .await;
}
