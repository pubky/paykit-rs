//! What a restored executor reads once it has resumed (Paykit spec 8.3, Resuming the same
//! executor): the first read with the wallet's complete history takes every settled entry's
//! claim and payer record again, once, and later ones read as an executor never restored,
//! until another restore, or a read that ends the continuation. A resume the user confirmed
//! reads nothing less: the first full read still takes every one.

use paykit_lib::allowances::EntryOutcome;
use paykit_sdk::{PayOutcome, Paykit, Resolution, ResumeOutcome, ResumeUnavailable, UserConfirmed};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_core::enc::b64;

use super::super::{only_ledger, pays_under, restore_funded_wallet};
use super::{
    assert_pays_under, finish_restored_reconciliation, first_grant_in, lifetime, not_offered,
    offered, open_attempt, restored_from, terms,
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

/// The user confirms the resume of `wallet`'s Allowance at `key`.
async fn confirm(wallet: &mut Paykit, key: &[u8; 32]) {
    let offer = offered(wallet, key).await;
    let confirmed = Box::pin(wallet.confirm_allowance_resume(&offer, UserConfirmed::new())).await;
    assert_eq!(confirmed.unwrap(), ResumeOutcome::Resumed);
}

/// A wallet restored with 3 settled entries, each seen paid before the backup, whose user
/// confirmed its resume while it gave no complete history; with the entries' obligations.
async fn confirmed_without_a_history() -> (World, Paykit, Paykit, [u8; 32], Vec<[u8; 32]>) {
    let (world, mut payer, shop, key) = Box::pin(paid(3)).await;
    let claims = settled(&payer).await;
    assert_eq!(lifetime(&mut payer, &key).await, "3");
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    world.rail.set_history_payer(shop.identity());
    let mut wallet = Box::pin(restored_from(&world, &backup)).await;
    let from = world.router.log().len();
    confirm(&mut wallet, &key).await;
    assert_eq!(reads_of(&world, from, &claims), vec![0; 3]);
    (world, wallet, shop, key, claims)
}

/// That wallet restored once more, from a backup taken after the confirmation, now with a
/// complete history: what was confirmed is kept, and its user is asked again.
async fn restored_after_a_confirmation() -> (World, Paykit, [u8; 32], Vec<[u8; 32]>) {
    let (world, mut wallet, _shop, key, claims) = Box::pin(confirmed_without_a_history()).await;
    let backup = Box::pin(wallet.backup()).await.unwrap();
    drop(wallet);
    let wallet = Box::pin(restored_from(&world, &backup)).await;
    world.rail.set_history_payer(wallet.identity());
    (world, wallet, key, claims)
}

#[tokio::test]
async fn test_allowance_confirmed_resume_after_another_restore_reads_every_settled_claim() {
    // Resumed once and restored again: the offer reads each claim, and so does the
    // confirmation, which judges afresh. That read ended well, so later ones take none.
    let (world, mut wallet, key, claims) = Box::pin(restored_after_a_confirmation()).await;
    assert!(Box::pin(wallet.reconcile_allowance(&key)).await.is_err());
    let from = world.router.log().len();
    let offer = offered(&mut wallet, &key).await;
    assert_eq!(reads_of(&world, from, &claims), vec![1; 3]);
    let from = world.router.log().len();
    let confirmed = Box::pin(wallet.confirm_allowance_resume(&offer, UserConfirmed::new())).await;
    assert_eq!(confirmed.unwrap(), ResumeOutcome::Resumed);
    assert_eq!(reads_of(&world, from, &claims), vec![1; 3]);
    let later = full_read(&world, &mut wallet, &key, &claims, "3").await;
    assert_eq!(later, vec![0; 3]);
}

#[tokio::test]
async fn test_allowance_resume_is_not_offered_on_a_settled_claim_in_doubt() {
    // The claim of an entry the ledger holds `done`, which this wallet saw paid before the
    // backup, shows divergent or rebuilt after the restore: usage isn't established, and no
    // resume is offered (Paykit spec 8.3, Resuming the same executor).
    for rebuilt in [false, true] {
        let (world, mut wallet, key, claims) = Box::pin(restored_after_a_confirmation()).await;
        let claim = wallet.app_mut().read_claim(&claims[1]).await;
        let mut view = claim.unwrap().unwrap().view;
        view.rebuilt = rebuilt;
        view.divergent = !rebuilt;
        world.alice.dispatch().fail_next(Fault::Replace {
            path: format!("/claims/{}", b64(&claims[1])),
            member: "claim".into(),
            value: view.to_value(),
        });
        assert_eq!(
            not_offered(&mut wallet, &key).await,
            ResumeUnavailable::UsageNotEstablished,
            "rebuilt: {rebuilt}"
        );
    }
}

#[tokio::test]
async fn test_allowance_complete_history_after_a_confirmed_resume_is_read_in_full_once() {
    // The resume was confirmed without a complete history, so nothing was read in full for
    // it: once the wallet gives one, the first read takes every claim, whether it
    // reconciles the Allowance or writes the outcome its user states, and later ones none.
    for states_outcome in [false, true] {
        let case = format!("the user states an outcome: {states_outcome}");
        let (world, mut wallet, mut shop, key, claims) =
            Box::pin(confirmed_without_a_history()).await;
        let mut usage = "3";
        if states_outcome {
            let (id, _) = Box::pin(open_attempt(&world, &mut wallet, &mut shop, &key, "1")).await;
            let entries = only_ledger(&wallet).await.0.entries;
            let open = entries.iter().find(|entry| entry.attempt_id == id).unwrap();
            world.rail.set_history_payer(wallet.identity());
            let from = world.router.log().len();
            Box::pin(wallet.resolve_attempt(
                &open.obligation,
                id,
                Resolution::Failed,
                UserConfirmed::new(),
            ))
            .await
            .unwrap();
            assert_eq!(reads_of(&world, from, &claims), vec![1; 3], "{case}");
            usage = "4";
        } else {
            world.rail.set_history_payer(wallet.identity());
            let first = full_read(&world, &mut wallet, &key, &claims, usage).await;
            assert_eq!(first, vec![1; 3], "{case}");
        }
        let later = full_read(&world, &mut wallet, &key, &claims, usage).await;
        assert_eq!(later, vec![0; 3], "{case}");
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
    confirm(&mut wallet, &key).await;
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
