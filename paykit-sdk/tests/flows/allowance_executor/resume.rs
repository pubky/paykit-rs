//! Resuming an Allowance after a restore on its user's confirmation (Paykit spec 8.3,
//! Resuming on confirmation): a restored executor whose wallet supplies no complete history
//! pays nothing automatically until its user confirms the usage the ledger shows, and every
//! attempt that confirmation counts spent stays spent for good.

use paykit_sdk::{
    AllowanceResume, AllowanceResumeOffer, HeldForUserReason, PayOutcome, Paykit, Refusal,
    RequestRef, ResumeOutcome, ResumeUnavailable,
};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_client::clock::Clock;

use super::{
    assert_pay_refused, assert_pays_under, finish_restored_reconciliation, first_grant_in,
    restore_funded_wallet, terms,
};
use crate::common::{draft, request_from, store, World};

/// A wallet restored from `backup` into a new store, its reconciliation after the restore
/// finished.
async fn restored_from(world: &World, backup: &paykit_sdk::PaykitBackup) -> Paykit {
    let mut wallet = Box::pin(restore_funded_wallet(world, store(), backup)).await;
    Box::pin(finish_restored_reconciliation(&mut wallet)).await;
    wallet
}

/// `request`, whose attempt the method answered failed, paid again under the Allowance at
/// `key` once the wallet has finished that attempt and the user confirmed the request a
/// restore held: refused as not automatic, the obligation held by the resume, and nothing
/// reaches the method.
async fn assert_paid_only_by_hand(
    world: &World,
    wallet: &mut Paykit,
    request: &RequestRef,
    key: &[u8; 32],
) {
    Box::pin(wallet.resume_payments()).await.unwrap();
    if let Some(held) = wallet.request(request).await.unwrap().held {
        Box::pin(wallet.confirm_possibly_cancelled(request, &held, UserConfirmed::new()))
            .await
            .unwrap();
    }
    let before = world.rail.all_executions();
    let result = Box::pin(wallet.pay_under_allowance(request, key)).await;
    assert!(
        matches!(
            result.outcome.as_ref().map_err(|e| e.refusal()),
            Err(Some(Refusal::NotAutomatic(_)))
        ),
        "{result:?}"
    );
    assert_eq!(world.rail.all_executions(), before);
}

/// The offer a resume stands at now.
async fn offered(wallet: &mut Paykit, key: &[u8; 32]) -> AllowanceResumeOffer {
    match Box::pin(wallet.allowance_resume(key)).await.unwrap() {
        AllowanceResume::Offered(offer) => *offer,
        other => panic!("no resume offered: {other:?}"),
    }
}

/// Why no resume is offered now.
async fn not_offered(wallet: &mut Paykit, key: &[u8; 32]) -> ResumeUnavailable {
    match Box::pin(wallet.allowance_resume(key)).await.unwrap() {
        AllowanceResume::NotOffered(why) => why,
        other => panic!("a resume offered: {other:?}"),
    }
}

/// The lifetime usage the executor's own read counts now.
async fn lifetime(wallet: &mut Paykit, key: &[u8; 32]) -> String {
    Box::pin(wallet.reconcile_allowance(key))
        .await
        .unwrap()
        .expect("usage known")
        .lifetime()
        .as_str()
        .to_string()
}

/// A restored wallet's read is held until its user confirms a resume.
async fn assert_held_for_resume(wallet: &mut Paykit, key: &[u8; 32]) {
    let held = Box::pin(wallet.reconcile_allowance(key)).await.unwrap_err();
    assert_eq!(
        held.refusal(),
        Some(&Refusal::HeldForUser(
            HeldForUserReason::AllowanceNotResumedAfterRestore
        )),
        "{held:?}"
    );
}

/// An attempt of `amount` under the Allowance at `key`, handed off and left unanswered,
/// with the request it pays.
async fn open_attempt(
    world: &World,
    payer: &mut Paykit,
    shop: &mut Paykit,
    key: &[u8; 32],
    amount: &str,
) -> (paykit_lib::AttemptId, RequestRef) {
    let request = Box::pin(request_from(
        shop,
        payer.identity(),
        draft(amount, world.clock.now_ms()),
    ))
    .await;
    Box::pin(payer.receive(None)).await.unwrap();
    world.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let pending = Box::pin(payer.pay_under_allowance(&request, key))
        .await
        .outcome
        .unwrap();
    let PayOutcome::Pending { attempt_id, .. } = pending else {
        panic!("{pending:?}");
    };
    (attempt_id, request)
}

/// An executor that paid 7 and left an attempt of 5 handed off and unanswered. Returns the
/// open attempt and the request it pays.
async fn paid_and_open(
    world: &World,
    payer: &mut Paykit,
    shop: &mut Paykit,
    key: &[u8; 32],
) -> (paykit_lib::AttemptId, RequestRef) {
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(world, shop, payer, key, "7")).await;
    world.clock.advance_ms(60_001);
    Box::pin(open_attempt(world, payer, shop, key, "5")).await
}

#[tokio::test]
async fn test_allowance_resume_holds_until_confirmed_then_counts_unsettled_spent() {
    // Before the confirmation nothing is handed to the method under the Allowance; the
    // figures count the open attempt spent; after it the executor pays within the limits,
    // the open attempt stays spent once its method answers failed, and its obligation is
    // never paid automatically again (Paykit spec 8.3, Resuming on confirmation).
    let installed = store();
    let (world, mut payer, mut shop, key) =
        Box::pin(first_grant_in(installed.clone(), terms())).await;
    let (open, request) = Box::pin(paid_and_open(&world, &mut payer, &mut shop, &key)).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    world.rail.set_history_payer(shop.identity());
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    assert_held_for_resume(&mut restored, &key).await;
    Box::pin(assert_pay_refused(&world, &mut restored, &mut shop, &key)).await;
    let offer = offered(&mut restored, &key).await;
    assert_eq!(offer.usage.lifetime().as_str(), "12");
    assert_eq!(offer.usage.reserved(), 0);
    assert_eq!(
        Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::NotHeld
    );
    assert_eq!(lifetime(&mut restored, &key).await, "12");
    // The method now answers the open attempt failed: it stays spent, and its obligation
    // isn't paid automatically.
    world.rail.settle(&open, false);
    assert_eq!(lifetime(&mut restored, &key).await, "12");
    Box::pin(assert_paid_only_by_hand(
        &world,
        &mut restored,
        &request,
        &key,
    ))
    .await;
    // A new obligation is paid within the limits, answered by the executor's own lookups.
    world.clock.advance_ms(60_001);
    Box::pin(assert_pays_under(
        &world,
        &mut shop,
        &mut restored,
        &key,
        "3",
    ))
    .await;
    assert_eq!(lifetime(&mut restored, &key).await, "15");
}

#[tokio::test]
async fn test_allowance_resume_refuses_a_ledger_write_after_the_figures() {
    // A ledger write landing between the figures shown and the confirmation refuses it and
    // shows new figures; nothing is kept, and the new figures can be confirmed. An attempt
    // the other installation of the App ID writes after the confirmation stays reserved,
    // its obligation not paid automatically, and usage stays known (Paykit spec 8.3,
    // Resuming on confirmation).
    let installed = store();
    let (world, mut payer, mut shop, key) =
        Box::pin(first_grant_in(installed.clone(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    world.rail.set_history_payer(shop.identity());
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    let first = offered(&mut restored, &key).await;
    assert_eq!(first.usage.lifetime().as_str(), "7");
    // The installation the backup came from pays on from its own lookups.
    world.clock.advance_ms(60_001);
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "2")).await;
    let ResumeOutcome::Changed(AllowanceResume::Offered(second)) =
        Box::pin(restored.confirm_allowance_resume(&first, UserConfirmed::new()))
            .await
            .unwrap()
    else {
        panic!("the changed ledger didn't refuse the confirmation");
    };
    assert_eq!(second.usage.lifetime().as_str(), "9");
    assert_held_for_resume(&mut restored, &key).await;
    assert_eq!(
        Box::pin(restored.confirm_allowance_resume(&second, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    assert_eq!(lifetime(&mut restored, &key).await, "9");
    // The other installation opens an attempt after the confirmation: reserved, not
    // looked up, and its obligation not paid here.
    world.clock.advance_ms(60_001);
    let (other, _) = Box::pin(open_attempt(&world, &mut payer, &mut shop, &key, "4")).await;
    assert_eq!(lifetime(&mut restored, &key).await, "13");
    assert_eq!(world.rail.lookups_asked(&other), 0);
    let usage = Box::pin(restored.reconcile_allowance(&key))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(usage.reserved(), 1);
}

#[tokio::test]
async fn test_allowance_resume_from_an_older_backup_keeps_what_was_counted_spent() {
    // A restore from a backup older than an earlier confirmation asks again: the ledger at
    // that moment still lists, or keeps in its totals, every attempt the earlier one counted
    // spent, so the new confirmation counts them spent again, with what was paid since, and
    // their obligations stay held. A backup taken after the confirmation keeps its set, and
    // asks again too (Paykit spec 8.3, Resuming on confirmation).
    let installed = store();
    let (world, mut payer, mut shop, key) =
        Box::pin(first_grant_in(installed.clone(), terms())).await;
    let (open, request) = Box::pin(paid_and_open(&world, &mut payer, &mut shop, &key)).await;
    let older = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    world.rail.set_history_payer(shop.identity());
    let mut first = Box::pin(restored_from(&world, &older)).await;
    let offer = offered(&mut first, &key).await;
    assert_eq!(
        Box::pin(first.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    world.rail.settle(&open, false);
    world.clock.advance_ms(60_001);
    Box::pin(assert_pays_under(&world, &mut shop, &mut first, &key, "3")).await;
    assert_eq!(lifetime(&mut first, &key).await, "15");
    let newer = Box::pin(first.backup()).await.unwrap();
    drop(first);

    // The older backup holds no confirmation: asked again, the figures are no lower.
    let mut second = Box::pin(restored_from(&world, &older)).await;
    assert_held_for_resume(&mut second, &key).await;
    let again = offered(&mut second, &key).await;
    assert_eq!(again.usage.lifetime().as_str(), "15");
    assert_eq!(
        Box::pin(second.confirm_allowance_resume(&again, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    assert_eq!(lifetime(&mut second, &key).await, "15");
    // This restore isn't clean, so the Allowance's consent is confirmed again too.
    let hold = second.allowance(&key).await.unwrap().hold;
    Box::pin(second.confirm_allowance_executor(&hold, UserConfirmed::new()))
        .await
        .unwrap();
    Box::pin(assert_paid_only_by_hand(
        &world,
        &mut second,
        &request,
        &key,
    ))
    .await;
    drop(second);

    // The newer backup kept the confirmation's set, and a restore still asks again.
    let mut third = Box::pin(restored_from(&world, &newer)).await;
    assert_held_for_resume(&mut third, &key).await;
    assert_eq!(
        offered(&mut third, &key).await.usage.lifetime().as_str(),
        "15"
    );
}

#[tokio::test]
async fn test_allowance_resume_not_offered_outside_its_conditions() {
    // No confirmation is offered to an executor never restored, while the wallet's complete
    // history answers, while a complete history it supplies can't be read, or once the
    // Allowance has ended; absent claims don't refuse one (Paykit spec 8.3, Resuming on
    // confirmation).
    let installed = store();
    let (world, mut payer, mut shop, key) =
        Box::pin(first_grant_in(installed.clone(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    assert_eq!(
        not_offered(&mut payer, &key).await,
        ResumeUnavailable::NotHeld
    );
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    world.rail.set_history_payer(restored.identity());
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::NotHeld
    );
    world.rail.set_history_unavailable(true);
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::HistoryUnreadable
    );
    world.rail.set_history_unavailable(false);
    world.rail.set_history_payer(shop.identity());
    let offer = offered(&mut restored, &key).await;
    assert_eq!(offer.usage.lifetime().as_str(), "7");
    // The user ends the Allowance instead: the offer shown is refused, nothing kept.
    Box::pin(restored.end_allowance(&key)).await.unwrap();
    assert_eq!(
        Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Changed(AllowanceResume::NotOffered(ResumeUnavailable::Inactive))
    );
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::Inactive
    );
}

#[tokio::test]
async fn test_allowance_resume_pays_a_new_period_obligation_after_confirmation() {
    // An obligation not yet attempted when the old installation was lost is paid within the
    // limits after the confirmation, once (Paykit spec 8.3, Resuming on confirmation).
    let installed = store();
    let (world, mut payer, mut shop, key) =
        Box::pin(first_grant_in(installed.clone(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    world.clock.advance_ms(60_001);
    let request = Box::pin(request_from(
        &mut shop,
        world.alice_id(),
        draft("6", world.clock.now_ms()),
    ))
    .await;
    world.rail.set_history_payer(shop.identity());
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    Box::pin(restored.receive(None)).await.unwrap();
    let held = Box::pin(restored.pay_under_allowance(&request, &key)).await;
    assert!(held.outcome.is_err(), "{held:?}");
    let offer = offered(&mut restored, &key).await;
    Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
        .await
        .unwrap();
    let paid = Box::pin(restored.pay_under_allowance(&request, &key)).await;
    assert!(
        matches!(paid.outcome, Ok(PayOutcome::Paid { .. })),
        "{paid:?}"
    );
    assert_eq!(lifetime(&mut restored, &key).await, "13");
}
