//! What an automatic payment takes from the copies the app holds, with no request (Paykit spec
//! 8.3, Outcomes in the ledger and Last ledger version): the ledger and the claim its own batch
//! wrote, which the batch's answer proves, and the ledger it accepted last as the base of an
//! outcome. A copy that may be old or another installation's is never taken: the service is
//! read, and an outcome's batch names the exact versions it builds on.

use std::sync::Arc;

use paykit_lib::allowances::EntryOutcome;
use paykit_lib::AttemptId;
use paykit_sdk::{PayOutcome, Paykit};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_core::enc::b64;

use super::receive_read::{another_installation, ledger_key, outcome_of, prepared};
use super::resume::{lifetime, open_attempt, restored_from};
use super::{assert_pays_under, first_grant, first_grant_on, only_ledger};
use crate::common::{draft, request_from, FailNextKeep, World};

/// The requests sent since the request `from`, as `"METHOD origin path"`.
fn since(world: &World, from: usize) -> Vec<String> {
    world.router.log()[from..].to_vec()
}

/// How many of `requests` read `object`, a record or a claim, by its key.
fn reads(requests: &[String], object: &[u8; 32]) -> usize {
    let name = format!("/{}", b64(object));
    let read = |line: &&String| line.starts_with("GET ") && line.contains(&name);
    requests.iter().filter(read).count()
}

/// How many of `requests` send the payer's operation batches.
fn batches(world: &World, requests: &[String]) -> usize {
    let sent = format!("POST {}", world.alice.origin());
    let batch = |line: &&String| line.starts_with(&sent) && line.ends_with("/ops");
    requests.iter().filter(batch).count()
}

/// How often the ledger lists `attempt`.
async fn listed(app: &Paykit, attempt: &AttemptId) -> usize {
    let ledger = only_ledger(app).await.0;
    let entries = ledger.entries.iter();
    entries.filter(|e| e.attempt_id == *attempt).count()
}

#[tokio::test]
async fn test_allowance_payment_reads_back_no_batch_it_wrote() {
    // The ledger is read once in a payment, for the reservation. Its claim is read before the
    // reservation, and neither is read after either batch, although the payment's `done`
    // settles the claim and the next reservation compacts the entry: the outcome is accepted,
    // and nothing waits for a later read.
    paykit_sdk::with_early_ledger_compaction(Box::pin(async {
        let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
        world.rail.set_history_payer(payer.identity());
        for spent in ["1", "2", "3"] {
            let request = Box::pin(request_from(
                &mut shop,
                payer.identity(),
                draft("1", world.clock.now_ms()),
            ))
            .await;
            Box::pin(payer.receive(None)).await.unwrap();
            let from = world.router.log().len();
            let paid = Box::pin(payer.pay_under_allowance(&request, &key)).await;
            let Ok(PayOutcome::Paid { attempt_id, .. }) = paid.outcome else {
                panic!("{paid:?}");
            };
            let sent = since(&world, from);
            assert_eq!(batches(&world, &sent), 2, "{spent}: {sent:#?}");
            let ledger = ledger_key(&payer).await;
            assert_eq!(reads(&sent, &ledger), 1, "{spent}: {sent:#?}");
            let entries = only_ledger(&payer).await.0.entries;
            let entry = entries.iter().find(|e| e.attempt_id == attempt_id).unwrap();
            assert_eq!(entry.outcome, Some(EntryOutcome::Done), "{spent}");
            assert_eq!(reads(&sent, &entry.obligation), 1, "{spent}: {sent:#?}");
            assert!(!prepared(&payer).await, "{spent}");
            assert_eq!(lifetime(&mut payer, &key).await, spent);
            world.clock.advance_ms(60_001);
        }
    }))
    .await;
}

#[tokio::test]
async fn test_allowance_outcome_on_a_ledger_changed_since_is_read_again() {
    // Another installation reserves 3 after this one's reservation of 7. This one writes its
    // outcome on the copy it holds: the service refuses that batch, the ledger is read, and the
    // outcome goes in once, beside the other's reservation.
    let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
    let (own, _) = Box::pin(open_attempt(&world, &mut payer, &mut shop, &key, "7")).await;
    world.clock.advance_ms(60_001);
    let mut other = Box::pin(another_installation(&world, &mut payer, &key)).await;
    let ledger = ledger_key(&payer).await;
    let (theirs, _) = Box::pin(open_attempt(&world, &mut other, &mut shop, &key, "3")).await;
    let changed = only_ledger(&other).await.1;
    assert!(only_ledger(&payer).await.1.version < changed.version);

    world.rail.settle(&own, true);
    let from = world.router.log().len();
    let resumed = Box::pin(payer.resume_payments()).await.unwrap();
    assert!(
        matches!(&resumed[..], [PayOutcome::Paid { attempt_id, .. }] if *attempt_id == own),
        "{resumed:?}"
    );
    let sent = since(&world, from);
    assert_eq!(batches(&world, &sent), 2, "{sent:#?}");
    assert!(reads(&sent, &ledger) > 0, "{sent:#?}");
    assert_eq!(outcome_of(&payer, &own).await, Some(EntryOutcome::Done));
    assert_eq!(outcome_of(&payer, &theirs).await, None);
    assert_eq!(listed(&payer, &own).await, 1);
    let from = world.router.log().len();
    Box::pin(payer.resume_payments()).await.unwrap();
    assert_eq!(batches(&world, &since(&world, from)), 0);
}

#[tokio::test]
async fn test_allowance_outcome_batch_sent_again_counts_once() {
    // Guards that a lost answer never adds a second outcome: applied or never arrived, the
    // same batch goes again, and the payment is counted once.
    for applied in [true, false] {
        let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
        world.rail.set_history_payer(payer.identity());
        let (own, _) = Box::pin(open_attempt(&world, &mut payer, &mut shop, &key, "7")).await;
        world.rail.settle(&own, true);
        let path = "/ops".into();
        world.alice.dispatch().fail_next(if applied {
            Fault::LoseAnswer { path }
        } else {
            Fault::Unreachable { path, after: 0 }
        });
        let from = world.router.log().len();
        let _ = Box::pin(payer.resume_payments()).await;
        Box::pin(payer.resume_payments()).await.unwrap();
        let sent = since(&world, from);
        assert_eq!(batches(&world, &sent), 2, "applied: {applied}: {sent:#?}");
        assert_eq!(
            outcome_of(&payer, &own).await,
            Some(EntryOutcome::Done),
            "applied: {applied}"
        );
        assert_eq!(listed(&payer, &own).await, 1, "applied: {applied}");
        let from = world.router.log().len();
        Box::pin(payer.resume_payments()).await.unwrap();
        let sent = since(&world, from);
        assert_eq!(batches(&world, &sent), 0, "applied: {applied}: {sent:#?}");
        assert_eq!(lifetime(&mut payer, &key).await, "7", "applied: {applied}");
        world.clock.advance_ms(60_001);
        Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "1")).await;
        assert_eq!(lifetime(&mut payer, &key).await, "8", "applied: {applied}");
    }
}

#[tokio::test]
async fn test_allowance_resume_writes_every_outcome_on_the_ledger_held() {
    // A resume that finishes several attempts writes each outcome on the ledger the one
    // before left held: it reads the ledger as often for three attempts as for one.
    for paid in [true, false] {
        let mut counts = Vec::new();
        for attempts in [1, 3] {
            let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
            world.rail.set_history_payer(payer.identity());
            let mut open = Vec::new();
            for _ in 0..attempts {
                let opened = open_attempt(&world, &mut payer, &mut shop, &key, "5");
                open.push(Box::pin(opened).await.0);
                world.clock.advance_ms(60_001);
            }
            for attempt in &open {
                world.rail.settle(attempt, paid);
            }
            let ledger = ledger_key(&payer).await;
            let from = world.router.log().len();
            Box::pin(payer.resume_payments()).await.unwrap();
            let sent = since(&world, from);
            assert_eq!(batches(&world, &sent), attempts, "{paid}: {sent:#?}");
            counts.push(reads(&sent, &ledger));
            let outcome = if paid {
                EntryOutcome::Done
            } else {
                EntryOutcome::Failed
            };
            for attempt in &open {
                assert_eq!(outcome_of(&payer, attempt).await, Some(outcome), "{paid}");
            }
            let spent = if paid { 5 * attempts } else { 0 };
            assert_eq!(lifetime(&mut payer, &key).await, spent.to_string());
        }
        assert_eq!(counts[0], counts[1], "paid: {paid}");
    }
}

#[tokio::test]
async fn test_allowance_executor_goes_on_after_a_stop_before_its_write_is_accepted() {
    // The app stops once a batch's answer is in its store and before the executor accepted the
    // ledger the batch wrote: at the reservation, whose payment never started, and at the
    // outcome. Started again, it accepts that write and pays the next request.
    for outcome in [false, true] {
        let case = format!("at the outcome: {outcome}");
        let store = Arc::new(FailNextKeep::default());
        let (world, mut payer, mut shop, key) =
            Box::pin(first_grant_on(Arc::clone(&store) as _, Default::default())).await;
        world.rail.set_history_payer(payer.identity());
        if outcome {
            let (own, _) = Box::pin(open_attempt(&world, &mut payer, &mut shop, &key, "7")).await;
            world.rail.settle(&own, true);
            store.lose_settle_answer();
            let _ = Box::pin(payer.resume_payments()).await;
        } else {
            let request = Box::pin(request_from(
                &mut shop,
                payer.identity(),
                draft("7", world.clock.now_ms()),
            ))
            .await;
            Box::pin(payer.receive(None)).await.unwrap();
            store.lose_settle_answer();
            let stopped = Box::pin(payer.pay_under_allowance(&request, &key)).await;
            assert!(stopped.outcome.is_err(), "{case}: {stopped:?}");
            assert!(world.rail.all_executions().is_empty(), "{case}");
        }
        assert!(prepared(&payer).await, "{case}");
        let app_id = payer.app_id();
        drop(payer);
        let mut payer = Box::pin(world.load_on_clock(
            &world.alice,
            Arc::clone(&store) as _,
            app_id,
            Arc::clone(&world.clock),
        ))
        .await;
        Box::pin(payer.resume_payments()).await.unwrap();
        world.clock.advance_ms(60_001);
        Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "1")).await;
        assert!(!prepared(&payer).await, "{case}");
        let spent = if outcome { "8" } else { "1" };
        assert_eq!(lifetime(&mut payer, &key).await, spent, "{case}");
    }
}

#[tokio::test]
async fn test_allowance_restored_wallet_reads_the_base_of_an_outcome() {
    // An attempt of 7 is in flight at the backup, and settles after the restore. The wallet
    // supplies no complete history and its user confirmed no resume yet, so nothing shows that
    // the copy it holds followed the ledger: it reads the ledger, and writes no outcome into
    // it. The wallet that never lost its state writes the outcome on the copy it holds.
    for restored in [false, true] {
        let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
        world.rail.set_history_payer(shop.identity());
        let (own, _) = Box::pin(open_attempt(&world, &mut payer, &mut shop, &key, "7")).await;
        let ledger = ledger_key(&payer).await;
        if restored {
            let backup = Box::pin(payer.backup()).await.unwrap();
            drop(payer);
            payer = Box::pin(restored_from(&world, &backup)).await;
        }
        world.rail.settle(&own, true);
        let from = world.router.log().len();
        Box::pin(payer.resume_payments()).await.unwrap();
        let sent = since(&world, from);
        assert_eq!(batches(&world, &sent), 1, "restored: {restored}: {sent:#?}");
        assert_eq!(
            reads(&sent, &ledger) > 0,
            restored,
            "restored: {restored}: {sent:#?}"
        );
        assert_eq!(
            outcome_of(&payer, &own).await,
            (!restored).then_some(EntryOutcome::Done),
            "restored: {restored}"
        );
    }
}
