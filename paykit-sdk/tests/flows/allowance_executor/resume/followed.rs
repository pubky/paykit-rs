//! What a restored executor reads once it has resumed (Paykit spec 8.3, Resuming the same
//! executor): the first read with the wallet's complete history takes every settled entry's
//! claim and payer record again, once, and later ones read as an executor never restored,
//! until another restore, or a read that ends the continuation.

use paykit_lib::allowances::EntryOutcome;
use paykit_sdk::{PayOutcome, Paykit, ResumeOutcome, UserConfirmed};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_core::enc::b64;

use super::super::{only_ledger, pays_under, restore_funded_wallet};
use super::{
    assert_pays_under, finish_restored_reconciliation, first_grant_in, lifetime, offered,
    open_attempt, restored_from, terms,
};
use crate::common::{store, World};

/// A wallet that paid `settled` requests of 1 under the Allowance, supplying the complete
/// history.
async fn paid(settled: usize) -> (World, Paykit, Paykit, [u8; 32]) {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    for _ in 0..settled {
        Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "1")).await;
        world.clock.advance_ms(60_001);
    }
    Box::pin(payer.receive(None)).await.unwrap();
    (world, payer, shop, key)
}

/// The obligations of the ledger's settled entries.
async fn settled(app: &Paykit) -> Vec<[u8; 32]> {
    let entries = only_ledger(app).await.0.entries;
    let done = entries
        .iter()
        .filter(|entry| entry.outcome == Some(EntryOutcome::Done));
    done.map(|entry| entry.obligation).collect()
}

/// How often each claim of `claims` was read one by one since the request `from`.
fn reads_of(world: &World, from: usize, claims: &[[u8; 32]]) -> Vec<usize> {
    let log = world.router.log();
    let count = |claim: &[u8; 32]| {
        let path = format!("/claims/{}", b64(claim));
        let reads = log[from..]
            .iter()
            .filter(|line| line.starts_with("GET ") && line.contains(&path));
        reads.count()
    };
    claims.iter().map(count).collect()
}

/// How often one full read of the ledger, which counts `usage` spent, takes each of `claims`.
async fn full_read(
    world: &World,
    app: &mut Paykit,
    key: &[u8; 32],
    claims: &[[u8; 32]],
    usage: &str,
) -> Vec<usize> {
    let from = world.router.log().len();
    assert_eq!(lifetime(app, key).await, usage);
    reads_of(world, from, claims)
}

#[tokio::test]
async fn test_allowance_restored_ledger_is_read_in_full_once() {
    // Restored with 2 and with 6 settled entries: the first full read takes each claim once,
    // the next ones none, and a payment then costs what it costs a wallet never restored. A
    // second restore, of a backup taken after the first resume, reads each once again.
    for entries in [2_usize, 6] {
        let (world, mut payer, _shop, key) = Box::pin(paid(entries)).await;
        let claims = settled(&payer).await;
        assert_eq!(claims.len(), entries);
        let usage = entries.to_string();
        let mut backup = Box::pin(payer.backup()).await.unwrap();
        drop(payer);
        for restore in ["first", "second"] {
            let case = format!("{entries} entries, {restore} restore");
            let mut wallet = Box::pin(restore_funded_wallet(&world, store(), &backup)).await;
            Box::pin(finish_restored_reconciliation(&mut wallet)).await;
            let first = full_read(&world, &mut wallet, &key, &claims, &usage).await;
            assert_eq!(first, vec![1; entries], "{case}");
            for _ in 0..2 {
                let later = full_read(&world, &mut wallet, &key, &claims, &usage).await;
                assert_eq!(later, vec![0; entries], "{case}");
            }
            backup = Box::pin(wallet.backup()).await.unwrap();
        }
    }
}

/// The requests of a wallet's second payment, the first behind it, with `entries` settled
/// before both; `restored`: from a backup taken before both. The read of its own directory,
/// which a restored wallet makes again, isn't counted: it doesn't depend on the ledger.
async fn second_payment(entries: usize, restored: bool) -> usize {
    let (world, mut payer, mut shop, key) = Box::pin(paid(entries)).await;
    if restored {
        let backup = Box::pin(payer.backup()).await.unwrap();
        drop(payer);
        payer = Box::pin(restored_from(&world, &backup)).await;
    }
    let mut from = 0;
    for _ in 0..2 {
        from = world.router.log().len();
        let paid = Box::pin(pays_under(&world, &mut shop, &mut payer, &key, "1")).await;
        assert!(
            matches!(paid.outcome, Ok(PayOutcome::Paid { .. })),
            "{paid:?}"
        );
        world.clock.advance_ms(60_001);
    }
    world.router.log()[from..]
        .iter()
        .filter(|line| !line.contains("/directory"))
        .count()
}

#[tokio::test]
async fn test_allowance_resumed_wallet_pays_with_the_requests_of_one_never_restored() {
    let mut counts = Vec::new();
    for entries in [2, 6] {
        for restored in [false, true] {
            counts.push(Box::pin(second_payment(entries, restored)).await);
        }
    }
    assert!(
        counts.windows(2).all(|pair| pair[0] == pair[1]),
        "{counts:?}"
    );
}

#[tokio::test]
async fn test_allowance_restored_ledger_is_read_again_after_a_read_that_failed() {
    // The first full read after the restore can't reach the last claim: nothing is kept as
    // resumed, and the next one takes every claim again.
    let (world, mut payer, _shop, key) = Box::pin(paid(3)).await;
    let claims = settled(&payer).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    let mut wallet = Box::pin(restored_from(&world, &backup)).await;
    world.alice.dispatch().fail_next(Fault::Unreachable {
        path: format!("/claims/{}", b64(&claims[2])),
        after: 0,
    });
    let failed = Box::pin(wallet.reconcile_allowance(&key)).await;
    assert!(!matches!(failed, Ok(Some(_))), "{failed:?}");
    let next = full_read(&world, &mut wallet, &key, &claims, "3").await;
    assert_eq!(next, vec![1; 3]);
    let later = full_read(&world, &mut wallet, &key, &claims, "3").await;
    assert_eq!(later, vec![0; 3]);
}

#[tokio::test]
async fn test_allowance_restored_ledger_is_read_again_once_the_continuation_ended() {
    // The wallet gives no complete history for one read, which ends the continuation it had
    // resumed on: the next read with that history takes every claim once again.
    let (world, mut payer, shop, key) = Box::pin(paid(3)).await;
    let claims = settled(&payer).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    let mut wallet = Box::pin(restored_from(&world, &backup)).await;
    let first = full_read(&world, &mut wallet, &key, &claims, "3").await;
    assert_eq!(first, vec![1; 3]);
    world.rail.set_history_payer(shop.identity());
    assert!(Box::pin(wallet.reconcile_allowance(&key)).await.is_err());
    world.rail.set_history_payer(wallet.identity());
    let next = full_read(&world, &mut wallet, &key, &claims, "3").await;
    assert_eq!(next, vec![1; 3]);
    let later = full_read(&world, &mut wallet, &key, &claims, "3").await;
    assert_eq!(later, vec![0; 3]);
}

#[tokio::test]
async fn test_allowance_resumed_wallet_reads_an_unsettled_claim_every_time() {
    // One attempt in flight and one failed beside a settled one: a resumed wallet's full reads
    // take the claims of those two each time.
    let (world, mut payer, mut shop, key) = Box::pin(paid(1)).await;
    let done = settled(&payer).await;
    for behaviour in [
        paykit_sdk::rail::Behaviour::Fail,
        paykit_sdk::rail::Behaviour::Hang,
    ] {
        let request = Box::pin(crate::common::request_from(
            &mut shop,
            payer.identity(),
            crate::common::draft("5", world.clock.now_ms()),
        ))
        .await;
        Box::pin(payer.receive(None)).await.unwrap();
        world.rail.next(behaviour);
        Box::pin(payer.pay_under_allowance(&request, &key))
            .await
            .outcome
            .unwrap();
        world.clock.advance_ms(60_001);
    }
    let entries = only_ledger(&payer).await.0.entries;
    let unsettled: Vec<_> = entries
        .iter()
        .filter(|entry| entry.outcome != Some(EntryOutcome::Done))
        .map(|entry| entry.obligation)
        .collect();
    assert_eq!(unsettled.len(), 2);
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    let mut wallet = Box::pin(restored_from(&world, &backup)).await;
    let usage = lifetime(&mut wallet, &key).await;
    for _ in 0..2 {
        let from = world.router.log().len();
        let read = full_read(&world, &mut wallet, &key, &unsettled, &usage).await;
        assert_eq!(read, vec![1; 2]);
        assert_eq!(reads_of(&world, from, &done), vec![0]);
    }
}

/// The requests of the resume that finishes `open` attempts the method answered failed, opened
/// after a restored wallet's user confirmed its resume.
async fn resume_of(open: usize) -> usize {
    let (world, mut payer, mut shop, key) = Box::pin(paid(1)).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    world.rail.set_history_payer(shop.identity());
    let mut wallet = Box::pin(restored_from(&world, &backup)).await;
    let offer = offered(&mut wallet, &key).await;
    let confirmed = Box::pin(wallet.confirm_allowance_resume(&offer, UserConfirmed::new())).await;
    assert_eq!(confirmed.unwrap(), ResumeOutcome::Resumed);
    let mut attempts = Vec::new();
    for _ in 0..open {
        attempts.push(
            Box::pin(open_attempt(&world, &mut wallet, &mut shop, &key, "1"))
                .await
                .0,
        );
        world.clock.advance_ms(60_001);
    }
    for id in &attempts {
        world.rail.settle(id, false);
    }
    let from = world.router.log().len();
    Box::pin(wallet.resume_payments()).await.unwrap();
    let ledger = only_ledger(&wallet).await.0;
    let failed = ledger
        .entries
        .iter()
        .filter(|entry| entry.outcome == Some(EntryOutcome::Failed));
    assert_eq!(failed.count(), open);
    world.router.log().len() - from
}

#[tokio::test]
async fn test_allowance_resumed_wallet_finishes_attempts_with_no_square_of_requests() {
    let counts = [
        Box::pin(resume_of(2)).await,
        Box::pin(resume_of(4)).await,
        Box::pin(resume_of(6)).await,
    ];
    assert_eq!(counts[1] - counts[0], counts[2] - counts[1], "{counts:?}");
}
