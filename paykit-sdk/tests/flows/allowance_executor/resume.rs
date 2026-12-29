//! Resuming an Allowance after a restore on its user's confirmation (Paykit spec 8.3,
//! Resuming on confirmation): a restored executor whose wallet supplies no complete history
//! pays nothing automatically until its user confirms the usage the ledger shows, and every
//! attempt that confirmation counts spent stays spent for good.

use paykit_sdk::{
    AllowanceResume, AllowanceResumeOffer, CommitOutcome, ExecutorDecision, ExecutorPayOptions,
    HeldForUserReason, PayOutcome, Paykit, Refusal, RequestRef, ResumeOutcome, ResumeUnavailable,
};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;

use super::own_lookups::{claimed_and_recorded, FAILED_ALONE};
use super::{
    assert_pay_refused, assert_pays_under, finish_restored_reconciliation, first_grant_in,
    restore_funded_wallet, terms,
};
use crate::common::{draft, request_from, share_keys, store, World, HOUR_MS};

mod followed;
mod trial;

/// A wallet restored from `backup` into a new store, its reconciliation after the restore
/// finished.
pub(super) async fn restored_from(world: &World, backup: &paykit_sdk::PaykitBackup) -> Paykit {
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
pub(super) async fn offered(wallet: &mut Paykit, key: &[u8; 32]) -> AllowanceResumeOffer {
    match Box::pin(wallet.allowance_resume(key)).await.unwrap() {
        AllowanceResume::Offered(offer) => *offer,
        other => panic!("no resume offered: {other:?}"),
    }
}

/// Why no resume is offered now.
pub(super) async fn not_offered(wallet: &mut Paykit, key: &[u8; 32]) -> ResumeUnavailable {
    match Box::pin(wallet.allowance_resume(key)).await.unwrap() {
        AllowanceResume::NotOffered(why) => why,
        other => panic!("a resume offered: {other:?}"),
    }
}

/// The lifetime usage the executor's own read counts now.
pub(super) async fn lifetime(wallet: &mut Paykit, key: &[u8; 32]) -> String {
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

#[tokio::test]
async fn test_restore_finishes_a_period_paid_by_hand_outside_its_subscriptions_allowance() {
    // The user pays a Billing Period of a subscription that goes under an Allowance by hand,
    // after the backup. The restored wallet finds the payment in the method's history and
    // finishes it as one made by hand: the seller gets its proof, naming no Allowance (Paykit
    // spec 7.2, 8.3).
    use paykit_lib::periods::PeriodRef;
    use paykit_lib::records::{ActivityRecord, ActivitySide};

    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    let (request, schedule) = Box::pin(super::after_loss::subscription(
        &world, &mut shop, &mut payer,
    ))
    .await;
    Box::pin(payer.accept_subscription_under_allowance(&request, &key))
        .await
        .unwrap();
    Box::pin(shop.receive(None)).await.unwrap();
    let backup = Box::pin(payer.backup()).await.unwrap();
    let period = PeriodRef::from(schedule.periods(1).unwrap()[0]);
    world.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let paid = Box::pin(payer.pay_period(&request, &period, paykit_sdk::PayOptions::default()))
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Pending { .. }), "{paid:?}");
    drop(payer);
    world.rail.settle(&paid.attempt_id(), true);

    let _restored = Box::pin(restored_from(&world, &backup)).await;
    Box::pin(shop.receive(None)).await.unwrap();
    let sale = shop.payee_activity().await.unwrap();
    let period = sale
        .iter()
        .flat_map(|sale| &sale.periods)
        .find(|entry| entry.billing_period == period)
        .expect("the proof reached the seller");
    assert!(period.paid);
    let held = shop.app().shared_record(&period.record).await.unwrap();
    let record = ActivityRecord::read(
        held.unwrap().content.value().unwrap(),
        &shop.identity(),
        ActivitySide::Payee,
    )
    .unwrap();
    let proof = record.proof.unwrap();
    let paykit_lib::Body::PaymentProof(proof) = proof.body() else {
        panic!("not a proof: {proof:?}");
    };
    assert_eq!(proof.attempt_id, paid.attempt_id());
    assert_eq!(proof.allowance_id, None);
    assert_eq!(world.rail.pay_calls(&paid.attempt_id()), 1);
}

/// An attempt of `amount` under the Allowance at `key`, handed off and left unanswered,
/// with the request it pays.
pub(super) async fn open_attempt(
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
pub(super) async fn paid_and_open(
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
    assert!(restored.allowance(&key).await.unwrap().resume_needed);
    Box::pin(assert_pay_refused(&world, &mut restored, &mut shop, &key)).await;
    let offer = offered(&mut restored, &key).await;
    assert_eq!(offer.usage.lifetime().as_str(), "12");
    assert_eq!(offer.usage.reserved(), 0);
    assert!(!offer.confirms_allowance);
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
    Box::pin(share_keys(&mut payer, &restored)).await;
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

    // The older backup holds no confirmation: asked again, the figures are no lower. This
    // restore isn't clean, so the backup may be older than an end: the one confirmation
    // covers the Allowance's own hold too (Ends reach the executor).
    let mut second = Box::pin(restored_from(&world, &older)).await;
    assert_held_for_resume(&mut second, &key).await;
    let shown = second.allowance(&key).await.unwrap();
    assert!(
        shown.resume_needed && shown.confirmation_needed,
        "{shown:?}"
    );
    let again = offered(&mut second, &key).await;
    assert_eq!(again.usage.lifetime().as_str(), "15");
    assert!(again.confirms_allowance);
    assert_eq!(again.hold, shown.hold);
    assert_eq!(
        Box::pin(second.confirm_allowance_resume(&again, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    let shown = second.allowance(&key).await.unwrap();
    assert!(
        !shown.resume_needed && !shown.confirmation_needed,
        "{shown:?}"
    );
    assert_eq!(lifetime(&mut second, &key).await, "15");
    Box::pin(assert_paid_only_by_hand(
        &world,
        &mut second,
        &request,
        &key,
    ))
    .await;
    drop(second);

    // The newer backup kept the confirmation's set, and a restore still asks again; the
    // obligation it counted spent stays held after this confirmation too.
    let mut third = Box::pin(restored_from(&world, &newer)).await;
    assert_held_for_resume(&mut third, &key).await;
    let last = offered(&mut third, &key).await;
    assert_eq!(last.usage.lifetime().as_str(), "15");
    assert_eq!(
        Box::pin(third.confirm_allowance_resume(&last, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    assert!(!third.allowance(&key).await.unwrap().confirmation_needed);
    Box::pin(assert_paid_only_by_hand(&world, &mut third, &request, &key)).await;
    assert_eq!(lifetime(&mut third, &key).await, "15");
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

#[tokio::test]
async fn test_allowance_resume_offered_for_a_ledger_moved_past_the_kept_version() {
    // The installation the backup came from moved the ledger more than one write past the
    // backup's: the restored executor is held, not stopped for good, and the resume is
    // offered. After the confirmation that installation moves it on again the same way,
    // which the read can't check step by step: held, and offered again (Paykit spec 8.3,
    // Resuming on confirmation; Last ledger version).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    world.rail.set_history_payer(shop.identity());
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    Box::pin(share_keys(&mut payer, &restored)).await;
    for amount in ["2", "3"] {
        world.clock.advance_ms(60_001);
        Box::pin(assert_pays_under(
            &world, &mut shop, &mut payer, &key, amount,
        ))
        .await;
    }
    assert_held_for_resume(&mut restored, &key).await;
    let offer = offered(&mut restored, &key).await;
    assert_eq!(offer.usage.lifetime().as_str(), "12");
    assert_eq!(
        Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    assert_eq!(lifetime(&mut restored, &key).await, "12");
    // The other installation opens an attempt and writes its outcome: two writes past the
    // version the confirmation kept.
    world.clock.advance_ms(60_001);
    let (other, _) = Box::pin(open_attempt(&world, &mut payer, &mut shop, &key, "9")).await;
    world.rail.settle(&other, true);
    Box::pin(payer.resume_payments()).await.unwrap();
    assert_held_for_resume(&mut restored, &key).await;
    let again = offered(&mut restored, &key).await;
    assert_eq!(again.usage.lifetime().as_str(), "21");
    assert_eq!(
        Box::pin(restored.confirm_allowance_resume(&again, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::NotHeld
    );
    assert_eq!(lifetime(&mut restored, &key).await, "21");
}

#[tokio::test]
async fn test_allowance_resume_billing_periods_paid_or_open_before_the_loss_stay_unpaid() {
    // A Billing Period the lost installation paid after the backup isn't paid again, one it
    // left in flight is counted spent and isn't paid automatically, and one not attempted
    // is paid once after the confirmation (Paykit spec 8.3, Resuming on confirmation).
    use paykit_lib::periods::{AnchoredRule, PeriodRef, Recurrence, Unit};

    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    let start = world.clock.now_ms() / 1_000 * 1_000;
    let schedule = Recurrence::new(
        AnchoredRule::new(start, 1, Unit::Hour).unwrap(),
        start,
        None,
    )
    .unwrap();
    let periods = schedule.periods(3).unwrap();
    let [paid, open, next] = [0, 1, 2].map(|i| PeriodRef::from(periods[i]));
    let request = Box::pin(request_from(
        &mut shop,
        payer.identity(),
        draft("7", start).with_recurrence(schedule),
    ))
    .await;
    Box::pin(payer.receive(None)).await.unwrap();
    Box::pin(payer.accept_subscription_under_allowance(&request, &key))
        .await
        .unwrap();
    Box::pin(shop.receive(None)).await.unwrap();
    let backup = Box::pin(payer.backup()).await.unwrap();
    let outcome = Box::pin(payer.pay_period_under_allowance(&request, &paid))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    world.clock.set_ms(open.starts_at + 1_000);
    world.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let outcome = Box::pin(payer.pay_period_under_allowance(&request, &open))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Pending { .. }), "{outcome:?}");
    drop(payer);

    world.rail.set_history_payer(shop.identity());
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    Box::pin(restored.receive(None)).await.unwrap();
    let offer = offered(&mut restored, &key).await;
    assert_eq!(offer.usage.lifetime().as_str(), "14");
    Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
        .await
        .unwrap();
    Box::pin(restored.resume_payments()).await.unwrap();
    if let Some(held) = restored.request(&request).await.unwrap().held {
        Box::pin(restored.confirm_possibly_cancelled(&request, &held, UserConfirmed::new()))
            .await
            .unwrap();
    }
    let before = world.rail.all_executions();
    for period in [&paid, &open] {
        let refused = Box::pin(restored.pay_period_under_allowance(&request, period)).await;
        assert!(refused.outcome.is_err(), "{refused:?}");
    }
    assert_eq!(world.rail.all_executions(), before);
    world.clock.set_ms(next.starts_at + 1_000);
    let outcome = Box::pin(restored.pay_period_under_allowance(&request, &next))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(world.rail.all_executions().len(), before.len() + 1);
    assert_eq!(lifetime(&mut restored, &key).await, "21");
}

/// A restored executor whose resume is offered, with the installation the backup came from
/// still running and the shop: it paid `paid` under the Allowance at the returned key
/// before the backup, if anything.
pub(super) async fn restored_with_offer(
    paid: Option<&str>,
) -> (World, Paykit, Paykit, Paykit, [u8; 32]) {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    if let Some(amount) = paid {
        Box::pin(assert_pays_under(
            &world, &mut shop, &mut payer, &key, amount,
        ))
        .await;
    }
    let backup = Box::pin(payer.backup()).await.unwrap();
    world.rail.set_history_payer(shop.identity());
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    Box::pin(share_keys(&mut payer, &restored)).await;
    assert_eq!(
        offered(&mut restored, &key).await.usage.lifetime().as_str(),
        paid.unwrap_or("0")
    );
    (world, payer, shop, restored, key)
}

/// `app` writes the record of `collection` for the Allowance at `key` again with the same
/// value and no condition on the grant, as a faulty or foreign writer could.
pub(super) async fn rewrite(app: &mut Paykit, key: &[u8; 32], collection: paykit_lib::Collection) {
    use pubky_dispatch_client::app::{Collection, OpBatch, RecordTarget};

    let view = app.allowance(key).await.unwrap();
    let natural =
        paykit_lib::derive::natural_key::allowance(&view.counterparty, &view.allowance_id);
    let target = RecordTarget::new(
        Collection::new(collection.name(), collection.fixed_policy()),
        &natural,
    );
    let record = app.app().record_key(&target).unwrap();
    let held = app.app().shared_record(&record).await.unwrap().unwrap();
    let op = app
        .app_mut()
        .record_op(&target, held.content.value(), Vec::new())
        .await
        .unwrap();
    app.app_mut()
        .submit_batch(OpBatch::for_protocol("paykit").entry(op))
        .await
        .unwrap();
}

#[tokio::test]
async fn test_allowance_resume_not_offered_for_a_ledger_write_not_accepted() {
    // A ledger write not built under the exact grant isn't accepted as built on the kept
    // version: no resume, and the Allowance stays held (Paykit spec 8.3, Resuming on
    // confirmation; Building on a version accepts it).
    let (world, mut payer, _shop, mut restored, key) =
        Box::pin(restored_with_offer(Some("7"))).await;
    Box::pin(rewrite(
        &mut payer,
        &key,
        paykit_lib::Collection::AllowanceLedgers,
    ))
    .await;
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::LedgerNotAccepted
    );
    let read = Box::pin(restored.reconcile_allowance(&key)).await;
    assert!(!matches!(read, Ok(Some(_))), "{read:?}");
    assert_eq!(world.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_allowance_resume_not_offered_once_the_allowance_record_changed() {
    // Any later write of the Allowance record refuses the resume, in this release also one
    // keeping the same last grant entry (Paykit spec 8.3, Resuming on confirmation).
    let (_world, mut payer, _shop, mut restored, key) =
        Box::pin(restored_with_offer(Some("7"))).await;
    Box::pin(rewrite(
        &mut payer,
        &key,
        paykit_lib::Collection::Allowances,
    ))
    .await;
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::GrantChanged
    );
}

#[tokio::test]
async fn test_allowance_resume_not_offered_under_a_rollback_alarm() {
    // A rollback alarm stands: no resume (Paykit spec 8.3, Resuming on confirmation).
    let (_world, _payer, _shop, mut restored, key) = Box::pin(restored_with_offer(Some("7"))).await;
    restored
        .app_mut()
        .raise_rollback(
            "paykit",
            "the current service is missing the executor's accepted permanent ledger",
        )
        .await
        .unwrap();
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::RollbackAlarm
    );
}

#[tokio::test]
async fn test_allowance_resume_not_offered_under_a_recovery_notice() {
    // A recovery notice stands: no resume (Paykit spec 8.3, Resuming on confirmation;
    // Pubky Dispatch spec, Section 12.6).
    let (world, _payer, _shop, mut restored, key) = Box::pin(restored_with_offer(Some("7"))).await;
    let generation = restored.app().own_identity().generation();
    world
        .alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/".into(),
            code: pubky_dispatch_core::http::ErrorCode::RecoveryRequired,
            current: serde_json::json!({
                "generation": generation,
                "reason": "behind",
                "permanent": false,
            }),
        });
    let read = Box::pin(restored.receive(None)).await;
    assert!(restored.app().recovery_required().is_some(), "{read:?}");
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::RecoveryNotice
    );
}

#[tokio::test]
async fn test_allowance_resume_not_offered_after_a_provider_loss() {
    // A provider loss since the backup's ledger, on the own identity.json read fresh: no
    // resume, before the app has followed the loss and after (Paykit spec 8.3, Resuming on
    // confirmation; After provider loss).
    let (world, _payer, _shop, mut restored, key) = Box::pin(restored_with_offer(None)).await;
    let _service = crate::provider_loss::declare_loss(&world);
    let fresh = Box::pin(restored.allowance_resume(&key)).await;
    assert!(
        !matches!(fresh, Ok(AllowanceResume::Offered(_))),
        "{fresh:?}"
    );
    let until = Box::pin(crate::provider_loss::follow_loss(&mut restored)).await;
    world
        .clock
        .set_ms(until.max(world.clock.now_ms()) + pubky_dispatch_client::app::DOC_CACHE_MS);
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::ProviderLoss
    );
}

#[tokio::test]
async fn test_allowance_resume_confirmed_before_a_provider_loss_is_asked_again() {
    // After the confirmation a provider loss stops automatic payment as for any executor,
    // and a resume is offered again, since this copy was resumed before it (Paykit spec 8.3,
    // After provider loss).
    let (world, _payer, mut shop, mut restored, key) = Box::pin(restored_with_offer(None)).await;
    let offer = offered(&mut restored, &key).await;
    Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
        .await
        .unwrap();
    let _service = crate::provider_loss::declare_loss(&world);
    let until = Box::pin(crate::provider_loss::follow_loss(&mut restored)).await;
    world
        .clock
        .set_ms(until.max(world.clock.now_ms()) + pubky_dispatch_client::app::DOC_CACHE_MS);
    Box::pin(assert_pay_refused(&world, &mut restored, &mut shop, &key)).await;
    let again = offered(&mut restored, &key).await;
    assert_eq!(again.usage.lifetime(), offer.usage.lifetime());
}

#[tokio::test]
async fn test_allowance_resume_after_confirmation_stops_on_an_end() {
    // After the confirmation an end stops automatic payment, and offers no resume (Paykit
    // spec 8.3, Ending).
    let (world, _payer, mut shop, mut restored, key) =
        Box::pin(restored_with_offer(Some("7"))).await;
    let offer = offered(&mut restored, &key).await;
    Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
        .await
        .unwrap();
    Box::pin(restored.end_allowance(&key)).await.unwrap();
    Box::pin(assert_pay_refused(&world, &mut restored, &mut shop, &key)).await;
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::Inactive
    );
}

#[tokio::test]
async fn test_allowance_resume_counted_attempt_stays_spent_through_compaction() {
    // An attempt the lost installation wrote `failed`, its method still to answer, is
    // counted spent at the confirmation; a later write of this executor that compacts the
    // ledger moves it into `totals.failed`: it stays counted once, and its obligation stays
    // held (Paykit spec 8.3, Resuming on confirmation; Paykit wire 5.5, Counting).
    paykit_sdk::with_early_ledger_compaction(Box::pin(async {
        let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
        world.rail.set_history_payer(payer.identity());
        Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
        world.clock.advance_ms(60_001);
        let request = Box::pin(request_from(
            &mut shop,
            payer.identity(),
            draft("5", world.clock.now_ms()),
        ))
        .await;
        Box::pin(payer.receive(None)).await.unwrap();
        world.rail.next(paykit_sdk::rail::Behaviour::Fail);
        Box::pin(payer.pay_under_allowance(&request, &key))
            .await
            .outcome
            .unwrap();
        let backup = Box::pin(payer.backup()).await.unwrap();
        drop(payer);
        world.rail.set_history_payer(shop.identity());
        let mut restored = Box::pin(restored_from(&world, &backup)).await;
        let offer = offered(&mut restored, &key).await;
        assert_eq!(offer.usage.lifetime().as_str(), "12");
        Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap();
        for amount in ["1", "2"] {
            world.clock.advance_ms(60_001);
            Box::pin(assert_pays_under(
                &world,
                &mut shop,
                &mut restored,
                &key,
                amount,
            ))
            .await;
        }
        let (ledger, _) = super::only_ledger(&restored).await;
        assert_eq!(ledger.failed.len(), 1, "{ledger:?}");
        assert_eq!(lifetime(&mut restored, &key).await, "15");
        Box::pin(assert_paid_only_by_hand(
            &world,
            &mut restored,
            &request,
            &key,
        ))
        .await;
    }))
    .await;
}

#[tokio::test]
async fn test_allowance_resume_after_confirmation_stops_on_an_allowance_record_write() {
    // After the confirmation a later write of the Allowance record, such as a handoff or a
    // grant of another implementation, stops automatic payment as for any executor whose
    // grant changed, and offers no resume (Paykit spec 8.3, Resuming on confirmation).
    let (world, mut payer, mut shop, mut restored, key) =
        Box::pin(restored_with_offer(Some("7"))).await;
    let offer = offered(&mut restored, &key).await;
    Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
        .await
        .unwrap();
    Box::pin(rewrite(
        &mut payer,
        &key,
        paykit_lib::Collection::Allowances,
    ))
    .await;
    Box::pin(assert_pay_refused(&world, &mut restored, &mut shop, &key)).await;
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::GrantChanged
    );
}

#[tokio::test]
async fn test_allowance_resume_not_offered_for_a_ledger_behind_the_kept_version() {
    // A service that lost the writes since an earlier point shows a ledger built before the
    // version the backup kept: no resume (Paykit spec 8.3, Resuming on confirmation; Last
    // ledger version).
    use crate::common::ALICE_ORIGIN;
    use pubky_dispatch_core::records::Inbox;

    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    let earlier = world.alice.dispatch().change_key_into([75; 32]);
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    world.router.add_dispatch(ALICE_ORIGIN, &earlier);
    let doc = world
        .alice
        .sign_next(|body| {
            body.generation += 1;
            body.inbox = Inbox::new(ALICE_ORIGIN, earlier.service_key());
        })
        .unwrap();
    earlier.deliver_identity(&doc).unwrap();
    world.rail.set_history_payer(shop.identity());
    let mut restored = Box::pin(Paykit::restore(
        world.env(&world.alice, store()),
        Default::default(),
        &backup,
        world.rail.clone(),
        world.timer(),
    ))
    .await
    .unwrap();
    // The Dispatch client finds the service behind the chain the backup holds first.
    let mut read = Box::pin(restored.receive(None)).await;
    for _ in 0..8 {
        match &read {
            Ok(summary) if summary.report.more || summary.records_unlisted.is_some() => {
                read = Box::pin(restored.receive(None)).await;
            }
            _ => break,
        }
    }
    assert!(restored.app().alarm().is_some(), "{read:?}");
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::RollbackAlarm
    );
}

/// The obligation the ledger names for `attempt`.
async fn obligation_of(wallet: &Paykit, attempt: &paykit_lib::AttemptId) -> [u8; 32] {
    let (ledger, _) = super::only_ledger(wallet).await;
    ledger
        .entries
        .iter()
        .find(|entry| entry.attempt_id == *attempt)
        .expect("the attempt is listed")
        .obligation
}

#[tokio::test]
async fn test_allowance_resume_counted_attempt_seen_paid_later_counts_once() {
    // An attempt counted spent at the confirmation that the method later shows paid is
    // still counted once, and the user can't confirm it failed (Paykit spec 8.3, Resuming
    // on confirmation; Paykit spec 7.2, "Failed means definitively not paid").
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    let (open, request) = Box::pin(paid_and_open(&world, &mut payer, &mut shop, &key)).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    world.rail.set_history_payer(shop.identity());
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    let offer = offered(&mut restored, &key).await;
    Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
        .await
        .unwrap();
    let obligation = obligation_of(&restored, &open).await;
    world.rail.settle(&open, true);
    Box::pin(restored.resume_payments()).await.unwrap();
    assert_eq!(lifetime(&mut restored, &key).await, "12");
    let refused = Box::pin(restored.resolve_attempt(
        &obligation,
        open,
        paykit_sdk::Resolution::Failed,
        UserConfirmed::new(),
    ))
    .await;
    assert!(refused.is_err(), "{refused:?}");
    let (ledger, _) = super::only_ledger(&restored).await;
    assert!(
        ledger.entries.iter().all(|entry| entry.attempt_id != open
            || entry.outcome != Some(paykit_lib::allowances::EntryOutcome::Failed)),
        "{ledger:?}"
    );
    assert_eq!(lifetime(&mut restored, &key).await, "12");
    let before = world.rail.all_executions();
    let again = Box::pin(restored.pay_under_allowance(&request, &key)).await;
    assert!(again.outcome.is_err(), "{again:?}");
    assert_eq!(world.rail.all_executions(), before);
}

#[tokio::test]
async fn test_allowance_resume_a_restored_proof_gives_no_own_history() {
    // A backup whose journal holds the method's proof of an attempt, learned before it was
    // taken, still restores an executor with no complete history: held until its user
    // confirms a resume (Paykit spec 8.3, Own lookups outside a restore; Resuming on
    // confirmation).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    let (open, _) = Box::pin(paid_and_open(&world, &mut payer, &mut shop, &key)).await;
    world.rail.set_history_payer(shop.identity());
    world.rail.settle(&open, true);
    Box::pin(payer.resume_payments()).await.unwrap();
    assert_eq!(lifetime(&mut payer, &key).await, "12");
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    assert_held_for_resume(&mut restored, &key).await;
    assert!(restored.allowance(&key).await.unwrap().resume_needed);
    assert_eq!(
        offered(&mut restored, &key).await.usage.lifetime().as_str(),
        "12"
    );
}

/// What the other installation leaves pending at the method after the confirmation.
#[derive(Clone, Copy, Debug)]
enum OtherPays {
    OneTime,
    Period,
}

/// Pay `request` under the Allowance at `key`: once, or its Billing Period `period`.
async fn pay_other(
    app: &mut Paykit,
    paying: OtherPays,
    request: &RequestRef,
    period: &paykit_lib::periods::PeriodRef,
    key: &[u8; 32],
) -> paykit_sdk::PayResult {
    match paying {
        OtherPays::OneTime => Box::pin(app.pay_under_allowance(request, key)).await,
        OtherPays::Period => Box::pin(app.pay_period_under_allowance(request, period)).await,
    }
}

/// After its user's confirmation on a restored installation, another installation of the
/// same App ID opens an attempt the method leaves pending, and its user confirms it failed.
/// The resume doesn't release that obligation: the restored executor doesn't pay it
/// automatically, before and after a further confirmation, while an unrelated obligation
/// pays (Paykit spec 7.1; 8.3, Resuming on confirmation; Pending holds a failure; Doubtful
/// obligations). With `lookup_failed` the lookup of that attempt answers failed while the
/// account history shows it pending, so the claim's check passes and only the resume's
/// hold refuses it.
async fn other_installation_pending_stays_held(
    paying: OtherPays,
    lookup_failed: bool,
    complete_history: bool,
) {
    let case =
        format!("{paying:?}, lookup failed: {lookup_failed}, complete history: {complete_history}");
    use paykit_lib::periods::{AnchoredRule, PeriodRef, Recurrence, Unit};

    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    world.clock.advance_ms(60_001);
    let start = world.clock.now_ms() / 1_000 * 1_000;
    let schedule = Recurrence::new(
        AnchoredRule::new(start, 1, Unit::Hour).unwrap(),
        start,
        None,
    )
    .unwrap();
    let period = PeriodRef::from(schedule.periods(1).unwrap()[0]);
    let request = match paying {
        OtherPays::OneTime => {
            Box::pin(request_from(
                &mut shop,
                payer.identity(),
                draft("9", world.clock.now_ms()),
            ))
            .await
        }
        OtherPays::Period => {
            Box::pin(request_from(
                &mut shop,
                payer.identity(),
                draft("9", start).with_recurrence(schedule),
            ))
            .await
        }
    };
    Box::pin(payer.receive(None)).await.unwrap();
    if let OtherPays::Period = paying {
        Box::pin(payer.accept_subscription_under_allowance(&request, &key))
            .await
            .unwrap();
        Box::pin(shop.receive(None)).await.unwrap();
    }
    let backup = Box::pin(payer.backup()).await.unwrap();
    world.rail.set_history_payer(shop.identity());
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    Box::pin(restored.receive(None)).await.unwrap();
    let offer = offered(&mut restored, &key).await;
    assert_eq!(offer.usage.lifetime().as_str(), "7");
    Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
        .await
        .unwrap();
    // From here the wallet may supply a complete history, wallet-wide.
    if complete_history {
        world.rail.set_history_payer(restored.identity());
    }

    // The other installation's attempt, left pending by the method and confirmed failed.
    world.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let pending = Box::pin(pay_other(&mut payer, paying, &request, &period, &key))
        .await
        .outcome
        .unwrap();
    let PayOutcome::Pending { attempt_id, .. } = pending else {
        panic!("{pending:?}");
    };
    let obligation = obligation_of(&payer, &attempt_id).await;
    Box::pin(payer.resolve_attempt(
        &obligation,
        attempt_id,
        paykit_sdk::Resolution::Failed,
        UserConfirmed::new(),
    ))
    .await
    .unwrap();
    if lookup_failed {
        world.rail.settle(&attempt_id, false);
        world.rail.report_history_pending(&attempt_id);
    } else if complete_history {
        // The complete history answers the attempt failed.
        world.rail.settle(&attempt_id, false);
    }

    let before = world.rail.all_executions();
    Box::pin(restored.receive(None)).await.unwrap();
    let _ = Box::pin(restored.resume_payments()).await;
    let held = Box::pin(pay_other(&mut restored, paying, &request, &period, &key)).await;
    assert!(held.outcome.is_err(), "{paying:?}: {held:?}");
    assert_eq!(world.rail.all_executions(), before, "{paying:?}");
    // The resume is offered again on the ledger the other installation wrote, its attempt
    // counted spent in the figures.
    assert!(matches!(
        Box::pin(restored.allowance_resume(&key)).await.unwrap(),
        AllowanceResume::Offered(_)
    ));
    // A further confirmation of the usage the ledger now shows releases nothing of it.
    if let AllowanceResume::Offered(again) =
        Box::pin(restored.allowance_resume(&key)).await.unwrap()
    {
        Box::pin(restored.confirm_allowance_resume(&again, UserConfirmed::new()))
            .await
            .unwrap();
    }
    let held = Box::pin(pay_other(&mut restored, paying, &request, &period, &key)).await;
    assert!(held.outcome.is_err(), "{paying:?}: {held:?}");
    assert_eq!(world.rail.all_executions(), before, "{paying:?}");
    // An unrelated obligation pays within the remaining capacity.
    world.clock.advance_ms(60_001);
    let other = Box::pin(request_from(
        &mut shop,
        world.alice_id(),
        draft("4", world.clock.now_ms()),
    ))
    .await;
    Box::pin(restored.receive(None)).await.unwrap();
    let paid = Box::pin(restored.pay_under_allowance(&other, &key)).await;
    assert!(
        matches!(paid.outcome, Ok(PayOutcome::Paid { .. })),
        "{case}: {paid:?}"
    );
    assert_eq!(lifetime(&mut restored, &key).await, "20", "{case}");
}

/// An attempt another installation writes after this one's confirmed resume, which this
/// one's user confirms failed: the ledger records it, so it outlives the claim, and the
/// attempt stays reserved (Paykit spec 8.3, Resuming on confirmation, Outcomes in the
/// ledger).
#[tokio::test]
async fn test_allowance_resume_records_another_installations_later_failure() {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    let request = Box::pin(request_from(
        &mut shop,
        payer.identity(),
        draft("9", world.clock.now_ms()),
    ))
    .await;
    Box::pin(payer.receive(None)).await.unwrap();
    let backup = Box::pin(payer.backup()).await.unwrap();
    world.rail.set_history_payer(shop.identity());
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    Box::pin(restored.receive(None)).await.unwrap();
    let offer = offered(&mut restored, &key).await;
    Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
        .await
        .unwrap();

    world.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let attempt = Box::pin(payer.pay_under_allowance(&request, &key))
        .await
        .outcome
        .unwrap()
        .attempt_id();
    let obligation = obligation_of(&payer, &attempt).await;
    drop(payer);
    world.rail.forget_history(&attempt);
    Box::pin(restored.receive(None)).await.unwrap();
    Box::pin(restored.resolve_attempt(
        &obligation,
        attempt,
        paykit_sdk::Resolution::Failed,
        UserConfirmed::new(),
    ))
    .await
    .unwrap();
    Box::pin(restored.receive(None)).await.unwrap();
    assert_eq!(lifetime(&mut restored, &key).await, "9");

    world.clock.advance_ms(32 * 24 * HOUR_MS);
    Box::pin(restored.receive(None)).await.unwrap();
    assert_eq!(
        claimed_and_recorded(&mut restored, &obligation).await,
        FAILED_ALONE
    );
    assert_eq!(lifetime(&mut restored, &key).await, "9");
}

#[tokio::test]
async fn test_allowance_resume_keeps_another_installations_pending_request_held() {
    for lookup_failed in [false, true] {
        Box::pin(other_installation_pending_stays_held(
            OtherPays::OneTime,
            lookup_failed,
            false,
        ))
        .await;
    }
}

#[tokio::test]
async fn test_allowance_resume_keeps_another_installations_pending_period_held() {
    for lookup_failed in [false, true] {
        Box::pin(other_installation_pending_stays_held(
            OtherPays::Period,
            lookup_failed,
            false,
        ))
        .await;
    }
}

/// The test terms with `changes` made to them.
fn terms_with(changes: serde_json::Value) -> paykit_lib::allowances::AllowanceTerms {
    let mut json = terms().to_json().unwrap();
    for (key, value) in changes.as_object().unwrap() {
        json[key] = value.clone();
    }
    paykit_lib::allowances::AllowanceTerms::from_json(&json).unwrap()
}

#[tokio::test]
async fn test_allowance_resume_confirmed_spend_stays_spent_under_a_complete_history() {
    // An attempt a confirmation counted spent stays spent after a later restore whose
    // wallet supplies the complete history, even where that history then shows the attempt
    // failed. The restored state holds the confirmation, so the user is asked again; after
    // that the lifetime limit keeps the attempt counted, and nothing more is paid over it
    // (Paykit spec 8.3, Resuming on confirmation: "counted spent for good").
    let limited = terms_with(serde_json::json!({ "lifetime_amount_limit": "10" }));
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), limited)).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "3")).await;
    world.clock.advance_ms(60_001);
    let (open, _) = Box::pin(open_attempt(&world, &mut payer, &mut shop, &key, "7")).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    world.rail.set_history_payer(shop.identity());
    let mut first = Box::pin(restored_from(&world, &backup)).await;
    let offer = offered(&mut first, &key).await;
    assert_eq!(offer.usage.lifetime().as_str(), "10");
    assert_eq!(
        Box::pin(first.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    world.rail.settle(&open, false);
    let confirmed = Box::pin(first.backup()).await.unwrap();
    drop(first);
    world.rail.set_history_payer(world.alice_id());
    let mut second = Box::pin(restored_from(&world, &confirmed)).await;
    assert_held_for_resume(&mut second, &key).await;
    assert!(second.allowance(&key).await.unwrap().resume_needed);
    let again = offered(&mut second, &key).await;
    assert_eq!(again.usage.lifetime().as_str(), "10");
    assert_eq!(
        Box::pin(second.confirm_allowance_resume(&again, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    assert_eq!(lifetime(&mut second, &key).await, "10");
    world.clock.advance_ms(60_001);
    Box::pin(assert_pay_refused(&world, &mut second, &mut shop, &key)).await;
}

#[tokio::test]
async fn test_allowance_resume_refuses_figures_that_changed_since_the_offer() {
    // The confirmation takes only the figures the user saw: once the period they were for
    // has passed, the same ledger shows other figures, and the confirmation is refused with
    // the new offer, nothing kept (Paykit spec 8.3, Resuming on confirmation).
    let daily = terms_with(serde_json::json!({
        "period_limits": [{
            "amount_limit": "50",
            "payment_count_limit": null,
            "period": {"kind": "rolling", "every": 1, "unit": "day"},
        }],
    }));
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), daily)).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    world.rail.set_history_payer(shop.identity());
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    let offer = offered(&mut restored, &key).await;
    assert_eq!(offer.usage.periods()[0].amount().as_str(), "7");
    world.clock.advance_ms(24 * 60 * 60_000 + 120_000);
    let refused = Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
        .await
        .unwrap();
    let ResumeOutcome::Changed(AllowanceResume::Offered(now)) = refused else {
        panic!("{refused:?}");
    };
    assert_eq!(now.usage.periods()[0].amount().as_str(), "0");
    assert!(restored.allowance(&key).await.unwrap().resume_needed);
    assert_eq!(
        Box::pin(restored.confirm_allowance_resume(&now, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
}

#[tokio::test]
async fn test_allowance_resume_only_while_the_terms_are_active() {
    // Outside its active window the Allowance pays nothing, so no resume is offered or
    // taken there: an offer made before `expires_at` is refused after it, and none is
    // offered before `active_from` (Paykit spec 8.3, Resuming on confirmation: "only while
    // the Allowance is active").
    for case in ["expires", "not_yet"] {
        let world_now = World::new().clock.now_ms();
        let changes = match case {
            "expires" => serde_json::json!({
                "expires_at": paykit_lib::allowances::TermsTime::new(world_now + 2 * 3_600_000)
                    .as_str()
            }),
            _ => serde_json::json!({
                "active_from": paykit_lib::allowances::TermsTime::new(world_now + 2 * 3_600_000)
                    .as_str()
            }),
        };
        let (world, mut payer, _shop, key) =
            Box::pin(first_grant_in(store(), terms_with(changes))).await;
        let backup = Box::pin(payer.backup()).await.unwrap();
        drop(payer);
        world.rail.set_history_payer(world.bob_id());
        let mut restored = Box::pin(restored_from(&world, &backup)).await;
        if case == "expires" {
            let offer = offered(&mut restored, &key).await;
            world.clock.set_ms(world_now + 2 * 3_600_000 + 1);
            assert_eq!(
                Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
                    .await
                    .unwrap(),
                ResumeOutcome::Changed(AllowanceResume::NotOffered(ResumeUnavailable::Inactive)),
                "{case}"
            );
            assert!(restored.allowance(&key).await.unwrap().resume_needed);
        } else {
            assert_eq!(
                not_offered(&mut restored, &key).await,
                ResumeUnavailable::Inactive,
                "{case}"
            );
            world.clock.set_ms(world_now + 2 * 3_600_000 + 1);
            offered(&mut restored, &key).await;
        }
    }
}

#[tokio::test]
async fn test_allowance_resume_needs_a_fresh_identity_read_to_confirm() {
    // The confirmation reads the own identity.json afresh: a Homeserver that can't be read
    // then confirms nothing, so a provider loss declared since the offer can't hide behind
    // the earlier read, and the confirmation is refused, retryable, nothing kept (Paykit
    // spec 8.3, Resuming on confirmation: "read fresh").
    let (world, mut payer, _shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    world.rail.set_history_payer(world.bob_id());
    let reads = std::sync::Arc::new(crate::common::ScriptedIdentityReads::new(
        world.homeserver.clone(),
        world.clock.clone(),
    ));
    let mut env = world.env(&world.alice, store());
    env.homeserver = reads.clone();
    let mut restored = Box::pin(Paykit::restore(
        env,
        Default::default(),
        &backup,
        world.rail.clone(),
        world.timer(),
    ))
    .await
    .unwrap();
    Box::pin(crate::common::finish_listing(&mut restored)).await;
    Box::pin(finish_restored_reconciliation(&mut restored)).await;
    let offer = offered(&mut restored, &key).await;
    let _service = crate::provider_loss::declare_loss(&world);
    reads.then(world.alice_id(), 0, true);
    let refused = Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new())).await;
    assert!(
        matches!(
            refused.as_ref().map_err(|e| e.refusal()),
            Err(Some(Refusal::IdentityUnavailable(_)))
        ),
        "{refused:?}"
    );
    assert!(restored.allowance(&key).await.unwrap().resume_needed);
}

#[tokio::test]
async fn test_allowance_resume_not_offered_for_a_method_without_lasting_lookups() {
    // A method whose history doesn't last, or that keeps none, gives no own lookups, so an
    // executor never restored pays nothing automatically with it either: a confirmation
    // would change nothing, and none is offered. A method whose lookups last for good, but
    // whose history doesn't survive the restore, is the one a resume serves: it pays after
    // the confirmation (Paykit spec 8.3, Own lookups outside a restore; Resuming on
    // confirmation).
    for lasting in [false, true] {
        let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
        let mut declaration = paykit_sdk::rail::Rail::declaration(&*world.rail);
        if lasting {
            declaration = declaration.with_history_survives_restore(false);
        } else {
            declaration.history = false;
        }
        world.rail.set_declaration(declaration);
        world.rail.set_history_payer(shop.identity());
        if !lasting {
            Box::pin(assert_pay_refused(&world, &mut payer, &mut shop, &key)).await;
        }
        let backup = Box::pin(payer.backup()).await.unwrap();
        drop(payer);
        let mut restored = Box::pin(restored_from(&world, &backup)).await;
        // The view names a resume needed only where one can be offered.
        assert_eq!(
            restored.allowance(&key).await.unwrap().resume_needed,
            lasting
        );
        if !lasting {
            assert_eq!(
                not_offered(&mut restored, &key).await,
                ResumeUnavailable::NoLastingLookups
            );
            continue;
        }
        let offer = offered(&mut restored, &key).await;
        assert_eq!(
            Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
                .await
                .unwrap(),
            ResumeOutcome::Resumed
        );
        world.clock.advance_ms(60_001);
        Box::pin(assert_pays_under(
            &world,
            &mut shop,
            &mut restored,
            &key,
            "4",
        ))
        .await;
    }
}

#[tokio::test]
async fn test_allowance_resume_reads_no_claim_of_a_compacted_failure_it_counted() {
    // A `totals.failed` item the confirmation counted spent needs no claim read: one that
    // keeps failing holds nothing (Paykit spec 8.3, Resuming on confirmation: "needs no
    // history answer ... whether or not its claim is still there").
    paykit_sdk::with_early_ledger_compaction(Box::pin(async {
        let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
        world.rail.set_history_payer(payer.identity());
        Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
        world.clock.advance_ms(60_001);
        let request = Box::pin(request_from(
            &mut shop,
            payer.identity(),
            draft("5", world.clock.now_ms()),
        ))
        .await;
        Box::pin(payer.receive(None)).await.unwrap();
        world.rail.next(paykit_sdk::rail::Behaviour::Fail);
        let failure = Box::pin(payer.pay_under_allowance(&request, &key))
            .await
            .outcome
            .unwrap();
        let PayOutcome::Failed { attempt_id, .. } = failure else {
            panic!("{failure:?}");
        };
        assert!(world.rail.hold_history_outcome(&attempt_id));
        for amount in ["1", "2"] {
            world.clock.advance_ms(60_001);
            Box::pin(assert_pays_under(
                &world, &mut shop, &mut payer, &key, amount,
            ))
            .await;
        }
        let (ledger, _) = super::only_ledger(&payer).await;
        assert_eq!(ledger.failed.len(), 1, "{ledger:?}");
        let failed = ledger.failed[0].obligation;
        assert_eq!(ledger.failed[0].attempt_id, attempt_id);
        let backup = Box::pin(payer.backup()).await.unwrap();
        world.rail.set_history_payer(shop.identity());
        let mut restored = Box::pin(restored_from(&world, &backup)).await;
        let offer = offered(&mut restored, &key).await;
        Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap();
        for _ in 0..2 {
            world
                .alice
                .dispatch()
                .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                    path: format!("/claims/{}", pubky_dispatch_core::enc::b64(&failed)),
                    after: 0,
                });
            assert_eq!(lifetime(&mut restored, &key).await, "15");
        }
        // The failed payment completes after all, and the other installation gives the payer
        // record its dated proof, with no sighting of it here: the counted failure still
        // needs no claim read, for a sighting either, and counts once.
        world.rail.complete_after_failure(&attempt_id);
        Box::pin(payer.resume_payments()).await.unwrap();
        Box::pin(crate::common::finish_listing(&mut shop)).await;
        for _ in 0..2 {
            world
                .alice
                .dispatch()
                .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                    path: format!("/claims/{}", pubky_dispatch_core::enc::b64(&failed)),
                    after: 0,
                });
            assert_eq!(lifetime(&mut restored, &key).await, "15");
        }
    }))
    .await;
}

#[tokio::test]
async fn test_allowance_resume_covers_a_compaction_the_backup_missed() {
    // The installation the backup came from compacts `done` entries into the paid totals
    // after the backup, so the restored executor holds no receipt for them: the confirmed
    // ledger's totals stand for it, usage is known after the confirmation, and the executor
    // pays. Restored before those writes, the restore is clean; restored after them, it
    // isn't, and the one confirmation also lifts the Allowance's own hold (Paykit spec 8.3,
    // Resuming on confirmation; Paykit wire 5.5).
    for clean in [true, false] {
        paykit_sdk::with_early_ledger_compaction(Box::pin(async {
            let (world, mut payer, mut shop, key) =
                Box::pin(first_grant_in(store(), terms())).await;
            world.rail.set_history_payer(payer.identity());
            Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
            let backup = Box::pin(payer.backup()).await.unwrap();
            world.rail.set_history_payer(shop.identity());
            let mut early = if clean {
                Some(Box::pin(restored_from(&world, &backup)).await)
            } else {
                None
            };
            if let Some(early) = early.as_ref() {
                Box::pin(share_keys(&mut payer, early)).await;
            }
            world.rail.set_history_payer(payer.identity());
            for amount in ["1", "2", "3"] {
                world.clock.advance_ms(60_001);
                Box::pin(assert_pays_under(
                    &world, &mut shop, &mut payer, &key, amount,
                ))
                .await;
            }
            let (ledger, _) = super::only_ledger(&payer).await;
            assert!(ledger.count > 0, "{ledger:?}");
            drop(payer);
            world.rail.set_history_payer(shop.identity());
            let mut restored = match early.take() {
                Some(restored) => restored,
                None => Box::pin(restored_from(&world, &backup)).await,
            };
            let offer = offered(&mut restored, &key).await;
            assert_eq!(offer.usage.lifetime().as_str(), "13");
            assert_eq!(offer.confirms_allowance, !clean);
            let outcome =
                Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new())).await;
            assert!(matches!(outcome, Ok(ResumeOutcome::Resumed)), "{outcome:?}");
            assert!(!restored.allowance(&key).await.unwrap().confirmation_needed);
            assert_eq!(lifetime(&mut restored, &key).await, "13");
            if clean {
                // This installation then reads what the other one received meanwhile, which
                // holds the Allowance for the user as any `missed` item does (Paykit spec 7.2,
                // 8.3); once the user confirms it, the Allowance pays.
                Box::pin(crate::common::finish_listing(&mut restored)).await;
                world.clock.advance_ms(60_001);
                let request = Box::pin(request_from(
                    &mut shop,
                    world.alice_id(),
                    draft("4", world.clock.now_ms()),
                ))
                .await;
                Box::pin(restored.receive(None)).await.unwrap();
                if let Some(held) = restored.request(&request).await.unwrap().held {
                    Box::pin(restored.confirm_possibly_cancelled(
                        &request,
                        &held,
                        UserConfirmed::new(),
                    ))
                    .await
                    .unwrap();
                }
                let shown = restored.allowance(&key).await.unwrap();
                if shown.confirmation_needed {
                    Box::pin(
                        restored.confirm_allowance_executor(&shown.hold, UserConfirmed::new()),
                    )
                    .await
                    .unwrap();
                }
                let paid = Box::pin(restored.pay_under_allowance(&request, &key)).await;
                assert!(
                    matches!(paid.outcome, Ok(PayOutcome::Paid { .. })),
                    "{paid:?}"
                );
                assert_eq!(lifetime(&mut restored, &key).await, "17");
            }
        }))
        .await;
    }
}

#[tokio::test]
async fn test_allowance_resume_reads_a_later_compaction_through_its_receipt() {
    // After the confirmation, before this installation writes, the other installation of
    // the App ID writes one reservation that compacts totals: this installation verifies
    // that write as a direct successor of the version it kept, records the compaction's
    // receipt from it, and knows usage without asking again
    // (Paykit spec 8.3, Resuming on confirmation; Paykit wire 5.5).
    paykit_sdk::with_early_ledger_compaction(Box::pin(async {
        let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
        world.rail.set_history_payer(payer.identity());
        Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
        let backup = Box::pin(payer.backup()).await.unwrap();
        world.rail.set_history_payer(shop.identity());
        let mut restored = Box::pin(restored_from(&world, &backup)).await;
        Box::pin(share_keys(&mut payer, &restored)).await;
        let offer = offered(&mut restored, &key).await;
        assert_eq!(
            Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
                .await
                .unwrap(),
            ResumeOutcome::Resumed
        );
        world.clock.advance_ms(60_001);
        let (ledger, _) = super::only_ledger(&restored).await;
        let compacted = ledger.count;
        Box::pin(crate::common::finish_listing(&mut payer)).await;
        // The other installation sees the restored one's writes as missed, so the request
        // waits for the user there first (Paykit spec 7.2); its wallet keeps a complete
        // history.
        world.rail.set_history_payer(payer.identity());
        let request = Box::pin(request_from(
            &mut shop,
            payer.identity(),
            draft("5", world.clock.now_ms()),
        ))
        .await;
        Box::pin(payer.receive(None)).await.unwrap();
        if let Some(held) = payer.request(&request).await.unwrap().held {
            Box::pin(payer.confirm_possibly_cancelled(&request, &held, UserConfirmed::new()))
                .await
                .unwrap();
        }
        let shown = payer.allowance(&key).await.unwrap();
        if shown.confirmation_needed {
            Box::pin(payer.confirm_allowance_executor(&shown.hold, UserConfirmed::new()))
                .await
                .unwrap();
        }
        world.rail.next(paykit_sdk::rail::Behaviour::Hang);
        let pending = Box::pin(payer.pay_under_allowance(&request, &key)).await;
        assert!(
            matches!(pending.outcome, Ok(PayOutcome::Pending { .. })),
            "{pending:?}"
        );
        world.rail.set_history_payer(shop.identity());
        let (ledger, _) = super::only_ledger(&payer).await;
        assert!(ledger.count > compacted, "{ledger:?}");
        Box::pin(crate::common::finish_listing(&mut restored)).await;
        assert_eq!(lifetime(&mut restored, &key).await, "12");
        assert_eq!(
            not_offered(&mut restored, &key).await,
            ResumeUnavailable::NotHeld
        );
    }))
    .await;
}

/// Confirm `offer` on `restored` with its read held before its last network step, the
/// ledger read, while `land` runs; returns the outcome.
async fn confirm_with_a_write_during_the_read<L: std::future::Future<Output = ()>>(
    restored: &mut Paykit,
    offer: &paykit_sdk::AllowanceResumeOffer,
    land: impl FnOnce() -> L,
) -> paykit_sdk::Result<ResumeOutcome> {
    use std::sync::atomic::{AtomicU8, Ordering};
    let step = std::sync::Arc::new(AtomicU8::new(0));
    let confirm = paykit_sdk::with_pause_before_last_resume_read(
        step.clone(),
        Box::pin(restored.confirm_allowance_resume(offer, UserConfirmed::new())),
    );
    let during = async {
        while step.load(Ordering::SeqCst) != 1 {
            tokio::task::yield_now().await;
        }
        land().await;
        step.store(2, Ordering::SeqCst);
    };
    let (outcome, ()) = tokio::join!(confirm, during);
    outcome
}

#[tokio::test]
async fn test_allowance_resume_refuses_an_end_that_lands_while_it_reads() {
    // Another own app ends the Allowance after the confirmation read the record and before
    // its last read, the ledger: the two reads aren't at one signed head, so the end refuses
    // it (Paykit spec 8.3, Resuming on confirmation: "if either write changed ... it
    // refuses").
    let (_world, mut payer, _shop, mut restored, key) =
        Box::pin(restored_with_offer(Some("7"))).await;
    let offer = offered(&mut restored, &key).await;
    let outcome = confirm_with_a_write_during_the_read(&mut restored, &offer, || async {
        Box::pin(payer.end_allowance(&key)).await.unwrap();
    })
    .await;
    // The read is taken again at one head, and shows what stands now: the end, as a write
    // of the record by another app, never the offer read before it.
    assert!(
        matches!(
            outcome,
            Ok(ResumeOutcome::Changed(AllowanceResume::NotOffered(
                ResumeUnavailable::GrantChanged
            )))
        ),
        "{outcome:?}"
    );
    // The record read took the end in: the next read names the Allowance no longer active.
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::Inactive
    );
}

#[tokio::test]
async fn test_allowance_resume_refuses_terms_that_expire_while_it_reads() {
    // `expires_at` passes while the confirmation reads: service time is taken after the
    // verified answer of its last read, so the window is judged there and the confirmation
    // is refused
    // (Paykit spec 8.3, Resuming on confirmation: "only while the Allowance is active").
    let world_now = World::new().clock.now_ms();
    let ends = world_now + 2 * 3_600_000;
    let (world, mut payer, _shop, key) = Box::pin(first_grant_in(
        store(),
        terms_with(serde_json::json!({
            "expires_at": paykit_lib::allowances::TermsTime::new(ends).as_str()
        })),
    ))
    .await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    world.rail.set_history_payer(world.bob_id());
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    let offer = offered(&mut restored, &key).await;
    let outcome = confirm_with_a_write_during_the_read(&mut restored, &offer, || async {
        world.clock.set_ms(ends + 1)
    })
    .await;
    assert_eq!(
        outcome.unwrap(),
        ResumeOutcome::Changed(AllowanceResume::NotOffered(ResumeUnavailable::Inactive))
    );
    assert!(restored.allowance(&key).await.unwrap().resume_needed);
}

#[tokio::test]
async fn test_allowance_resume_older_backup_with_a_complete_history_keeps_money_in_the_limit() {
    // A backup older than the confirmation, restored again where the wallet's complete
    // history shows the counted attempt failed: that history is the record that the money
    // didn't move, so the attempt is released, and the money that did move stays within the
    // lifetime limit (Paykit spec 8.3, `failed` releases; Resuming on confirmation).
    Box::pin(older_backup_with_a_complete_history(false)).await;
}

#[tokio::test]
async fn test_allowance_resume_older_backup_with_a_complete_history_releases_one_not_listed() {
    // As above, where the complete history doesn't list the counted attempt at all: Not
    // listed releases as Failed does (Paykit spec 8.3, Pending holds a failure; Resuming on
    // confirmation).
    Box::pin(older_backup_with_a_complete_history(true)).await;
}

/// A confirmation counts an attempt of 7 spent, and the backup older than the confirmation is
/// restored into a fresh store where the wallet's complete history answers for it: Failed for
/// a handoff that later fails, or Not listed, when `unlisted`, for a call the method refused
/// before anything was submitted.
async fn older_backup_with_a_complete_history(unlisted: bool) {
    let limited = terms_with(serde_json::json!({ "lifetime_amount_limit": "10" }));
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), limited)).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "3")).await;
    world.clock.advance_ms(60_001);
    let open = if unlisted {
        let request = Box::pin(request_from(
            &mut shop,
            payer.identity(),
            draft("7", world.clock.now_ms()),
        ))
        .await;
        Box::pin(payer.receive(None)).await.unwrap();
        world.rail.next(paykit_sdk::rail::Behaviour::Refuse);
        let refused = Box::pin(payer.pay_under_allowance(&request, &key)).await;
        assert!(
            matches!(refused.outcome, Ok(PayOutcome::Failed { .. })),
            "{refused:?}"
        );
        None
    } else {
        Some(
            Box::pin(open_attempt(&world, &mut payer, &mut shop, &key, "7"))
                .await
                .0,
        )
    };
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    world.rail.set_history_payer(shop.identity());
    let mut first = Box::pin(restored_from(&world, &backup)).await;
    let offer = offered(&mut first, &key).await;
    assert_eq!(offer.usage.lifetime().as_str(), "10");
    assert_eq!(
        Box::pin(first.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    if let Some(open) = &open {
        world.rail.settle(open, false);
    }
    drop(first);
    world.rail.set_history_payer(world.alice_id());
    let mut second = Box::pin(restored_from(&world, &backup)).await;
    assert_eq!(lifetime(&mut second, &key).await, "3");
    // Not clean, since the first copy acted after the backup: the user confirms once, and a
    // request created less than the clock tolerance after the restore stays held.
    let hold = second.allowance(&key).await.unwrap().hold;
    Box::pin(second.confirm_allowance_executor(&hold, UserConfirmed::new()))
        .await
        .unwrap();
    world.clock.advance_ms(CLOCK_TOLERANCE_MS);
    Box::pin(assert_pays_under(&world, &mut shop, &mut second, &key, "7")).await;
    assert_eq!(lifetime(&mut second, &key).await, "10");
    world.clock.advance_ms(60_001);
    Box::pin(assert_pay_refused(&world, &mut second, &mut shop, &key)).await;
    // The money that moved: every executed attempt but the one that failed.
    let moved: u64 = world
        .rail
        .all_executions()
        .keys()
        .filter(|id| Some(**id) != open)
        .filter_map(|id| world.rail.paid_amount(id))
        .map(|amount| amount.value.as_str().parse::<u64>().unwrap())
        .sum();
    assert_eq!(moved, 10);
}

#[tokio::test]
async fn test_allowance_resume_after_a_second_restore_pays_a_new_request_by_itself() {
    // A backup restored on a second new device, after another copy restored from it acted,
    // isn't clean. The user confirms once, whether or not the wallet has a complete history.
    // A request created less than the clock tolerance after the restore can still be an old
    // one and stays held; one created later is paid with no other confirmation (Paykit spec
    // 7.2, What a restore loses; 8.3, Resuming on confirmation).
    for complete in [false, true] {
        let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
        world.rail.set_history_payer(payer.identity());
        Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "3")).await;
        world.clock.advance_ms(60_001);
        let backup = Box::pin(payer.backup()).await.unwrap();
        drop(payer);
        drop(Box::pin(restored_from(&world, &backup)).await);
        world.rail.set_history_payer(if complete {
            world.alice_id()
        } else {
            shop.identity()
        });
        let mut second = Box::pin(restored_from(&world, &backup)).await;
        if complete {
            let hold = second.allowance(&key).await.unwrap().hold;
            Box::pin(second.confirm_allowance_executor(&hold, UserConfirmed::new()))
                .await
                .unwrap();
        } else {
            let offer = offered(&mut second, &key).await;
            assert_eq!(
                Box::pin(second.confirm_allowance_resume(&offer, UserConfirmed::new()))
                    .await
                    .unwrap(),
                ResumeOutcome::Resumed
            );
        }
        for (wait, held) in [(CLOCK_TOLERANCE_MS - 1, true), (1, false)] {
            world.clock.advance_ms(wait);
            let request = Box::pin(request_from(
                &mut shop,
                second.identity(),
                draft("2", world.clock.now_ms()),
            ))
            .await;
            Box::pin(second.receive(None)).await.unwrap();
            assert_eq!(second.request(&request).await.unwrap().held.is_some(), held);
            let paid = Box::pin(second.pay_under_allowance(&request, &key)).await;
            if held {
                assert!(
                    matches!(
                        paid.outcome.as_ref().map_err(|e| e.refusal()),
                        Err(Some(Refusal::HeldAfterRestore { .. }))
                    ),
                    "{paid:?}"
                );
            } else {
                assert!(
                    matches!(paid.outcome, Ok(PayOutcome::Paid { .. })),
                    "{paid:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn test_allowance_resume_confirmed_compaction_then_a_complete_history_restore() {
    // A confirmation covered compacted totals no receipt here accounted for; that confirmed
    // state is backed up and restored where the wallet supplies a complete history. The
    // restored state holds the confirmation, so nothing pays and the user is asked again;
    // the new confirmation covers the totals again, and the executor pays (Paykit spec 8.3,
    // Resuming on confirmation).
    paykit_sdk::with_early_ledger_compaction(Box::pin(async {
        let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
        world.rail.set_history_payer(payer.identity());
        Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
        let backup = Box::pin(payer.backup()).await.unwrap();
        for amount in ["1", "2", "3"] {
            world.clock.advance_ms(60_001);
            Box::pin(assert_pays_under(
                &world, &mut shop, &mut payer, &key, amount,
            ))
            .await;
        }
        drop(payer);
        world.rail.set_history_payer(shop.identity());
        let mut first = Box::pin(restored_from(&world, &backup)).await;
        let offer = offered(&mut first, &key).await;
        assert_eq!(
            Box::pin(first.confirm_allowance_resume(&offer, UserConfirmed::new()))
                .await
                .unwrap(),
            ResumeOutcome::Resumed
        );
        let confirmed = Box::pin(first.backup()).await.unwrap();
        drop(first);
        world.rail.set_history_payer(world.alice_id());
        let mut second = Box::pin(restored_from(&world, &confirmed)).await;
        assert_held_for_resume(&mut second, &key).await;
        assert!(second.allowance(&key).await.unwrap().resume_needed);
        world.clock.advance_ms(60_001);
        Box::pin(assert_pay_refused(&world, &mut second, &mut shop, &key)).await;
        let again = offered(&mut second, &key).await;
        assert_eq!(again.usage.lifetime().as_str(), "13");
        assert_eq!(
            Box::pin(second.confirm_allowance_resume(&again, UserConfirmed::new()))
                .await
                .unwrap(),
            ResumeOutcome::Resumed
        );
        assert!(!second.allowance(&key).await.unwrap().resume_needed);
        assert_eq!(lifetime(&mut second, &key).await, "13");
        world.clock.advance_ms(360_001);
        Box::pin(assert_pays_under(&world, &mut shop, &mut second, &key, "4")).await;
        assert_eq!(lifetime(&mut second, &key).await, "17");
    }))
    .await;
}

#[tokio::test]
async fn test_allowance_resume_refuses_a_ledger_write_that_lands_while_it_reads() {
    // Another installation of the App ID writes the ledger after the confirmation read the
    // record and before its last read: the write is read, so the figures changed, and the
    // confirmation is refused with what stands now (Paykit spec 8.3, Resuming on
    // confirmation: "if either write changed ... it refuses").
    let (world, mut payer, mut shop, mut restored, key) =
        Box::pin(restored_with_offer(Some("7"))).await;
    let offer = offered(&mut restored, &key).await;
    let outcome = confirm_with_a_write_during_the_read(&mut restored, &offer, || async {
        world.clock.advance_ms(60_001);
        world.rail.set_history_payer(payer.identity());
        Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "2")).await;
        world.rail.set_history_payer(shop.identity());
    })
    .await;
    // Read again at one head: the new figures, the later payment counted.
    let Ok(ResumeOutcome::Changed(AllowanceResume::Offered(now))) = &outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(now.usage.lifetime().as_str(), "9");
    assert_ne!(**now, offer);
    assert!(restored.allowance(&key).await.unwrap().resume_needed);
}

#[tokio::test]
async fn test_allowance_resume_expiry_just_after_the_confirmation_pays_nothing() {
    // The confirmation is a local commit bound to the service time of its last read; an
    // expiry that passes just after it is refused at the payment, which carries its own
    // conditions: nothing executes, and no resume is offered (Paykit spec 8.3, Resuming on
    // confirmation; Ends reach the executor).
    let world_now = World::new().clock.now_ms();
    let ends = world_now + 2 * 3_600_000;
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(
        store(),
        terms_with(serde_json::json!({
            "expires_at": paykit_lib::allowances::TermsTime::new(ends).as_str()
        })),
    ))
    .await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    world.rail.set_history_payer(world.bob_id());
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    let offer = offered(&mut restored, &key).await;
    assert_eq!(
        Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    world.clock.set_ms(ends + 1);
    Box::pin(assert_pay_refused(&world, &mut restored, &mut shop, &key)).await;
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::Inactive
    );
}

#[tokio::test]
async fn test_allowance_resume_in_place_restore_keeps_what_was_counted_spent() {
    // Restored, confirmed and paying again, so the installation holds a later checkpoint
    // than the backup, the installation is restored in place from the backup older than its
    // confirmation. The confirmation is protective state the restore keeps: the restore asks
    // again, the figures are no lower, and the obligation the confirmation counted spent is
    // never paid automatically (Paykit spec 8.3, Resuming on confirmation; 7.2, What a
    // restore loses).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    let (open, request) = Box::pin(paid_and_open(&world, &mut payer, &mut shop, &key)).await;
    let older = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    world.rail.set_history_payer(shop.identity());
    let installed = store();
    let mut first = Box::pin(restore_funded_wallet(&world, installed.clone(), &older)).await;
    Box::pin(finish_restored_reconciliation(&mut first)).await;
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
    drop(first);

    let older = crate::common::taken_again(&older);
    let mut second = Box::pin(restore_funded_wallet(&world, installed, &older)).await;
    Box::pin(finish_restored_reconciliation(&mut second)).await;
    assert_held_for_resume(&mut second, &key).await;
    assert!(second.allowance(&key).await.unwrap().resume_needed);
    let again = offered(&mut second, &key).await;
    assert_eq!(again.usage.lifetime().as_str(), "15");
    assert_eq!(
        Box::pin(second.confirm_allowance_resume(&again, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    assert_eq!(lifetime(&mut second, &key).await, "15");
    Box::pin(assert_paid_only_by_hand(
        &world,
        &mut second,
        &request,
        &key,
    ))
    .await;
}

#[tokio::test]
async fn test_allowance_resume_complete_history_keeps_the_allowance_confirmation() {
    // A restore that isn't clean, where the wallet supplies a complete history: no resume
    // confirmation is offered, and the backup may still be older than an end, so the
    // Allowance's own confirmation is asked before anything pays; once it is given, the
    // executor resumes on the complete history (Paykit spec 8.3, Ends reach the executor;
    // Resuming on confirmation).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "3")).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    let mut restored = Box::pin(Paykit::restore(
        world.env(&world.alice, store()),
        paykit_sdk::PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&world.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        world.timer(),
    ))
    .await
    .unwrap();
    crate::common::restore_with_unknown_cursor(&mut restored).await;
    Box::pin(finish_restored_reconciliation(&mut restored)).await;
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::NotHeld
    );
    // The read that verified Resuming the same executor is kept: no resume is named
    // needed, only the Allowance's confirmation.
    let view = restored.allowance(&key).await.unwrap();
    assert!(view.confirmation_needed && !view.resume_needed, "{view:?}");
    // Past the clock tolerance, so no hold of a request made at the restore refuses it.
    world.clock.advance_ms(360_001);
    assert_eq!(
        Box::pin(assert_pay_refused(&world, &mut restored, &mut shop, &key)).await,
        Some(Refusal::AllowanceConfirmationNeeded {
            hold: view.hold.clone()
        })
    );
    Box::pin(restored.confirm_allowance_executor(&view.hold, UserConfirmed::new()))
        .await
        .unwrap();
    assert!(!restored.allowance(&key).await.unwrap().confirmation_needed);
    Box::pin(restored.resume_allowance_executor(&key))
        .await
        .unwrap();
    assert_eq!(lifetime(&mut restored, &key).await, "3");
}

#[tokio::test]
async fn test_allowance_resume_in_place_restore_asks_again_under_a_complete_history() {
    // As the restore in place above, where the wallet's complete history reads and the limit
    // leaves room: the restored state holds the confirmation, so nothing pays until the user
    // confirms again, and the obligation the earlier one counted spent stays held (Paykit
    // spec 8.3, Resuming on confirmation).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    let (open, request) = Box::pin(paid_and_open(&world, &mut payer, &mut shop, &key)).await;
    let older = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    world.rail.set_history_payer(shop.identity());
    let installed = store();
    let mut first = Box::pin(restore_funded_wallet(&world, installed.clone(), &older)).await;
    Box::pin(finish_restored_reconciliation(&mut first)).await;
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
    drop(first);

    world.rail.set_history_payer(world.alice_id());
    let older = crate::common::taken_again(&older);
    let mut second = Box::pin(restore_funded_wallet(&world, installed, &older)).await;
    Box::pin(finish_restored_reconciliation(&mut second)).await;
    assert_held_for_resume(&mut second, &key).await;
    assert!(second.allowance(&key).await.unwrap().resume_needed);
    world.clock.advance_ms(360_001);
    assert_eq!(
        Box::pin(assert_pay_refused(&world, &mut second, &mut shop, &key)).await,
        Some(Refusal::HeldForUser(
            paykit_sdk::HeldForUserReason::AllowanceNotResumedAfterRestore
        ))
    );
    let again = offered(&mut second, &key).await;
    assert_eq!(
        Box::pin(second.confirm_allowance_resume(&again, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    assert!(!second.allowance(&key).await.unwrap().resume_needed);
    Box::pin(assert_paid_only_by_hand(
        &world,
        &mut second,
        &request,
        &key,
    ))
    .await;
    world.clock.advance_ms(360_001);
    Box::pin(assert_pays_under(&world, &mut shop, &mut second, &key, "4")).await;
}

#[tokio::test]
async fn test_allowance_resume_offered_beside_a_complete_history_without_the_continuation() {
    // A backup older than several own ledger writes, restored into a fresh store where the
    // wallet supplies a complete history: the continuation from the backup can't be checked
    // step by step, so Resuming the same executor doesn't hold, and the confirmation is
    // offered; once confirmed, the executor pays (Paykit spec 8.3, Resuming the same
    // executor; Resuming on confirmation).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    for amount in ["1", "2"] {
        world.clock.advance_ms(60_001);
        Box::pin(assert_pays_under(
            &world, &mut shop, &mut payer, &key, amount,
        ))
        .await;
    }
    drop(payer);
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    assert_held_for_resume(&mut restored, &key).await;
    assert!(restored.allowance(&key).await.unwrap().resume_needed);
    let offer = offered(&mut restored, &key).await;
    assert_eq!(offer.usage.lifetime().as_str(), "10");
    assert_eq!(
        Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    assert!(!restored.allowance(&key).await.unwrap().resume_needed);
    assert_eq!(lifetime(&mut restored, &key).await, "10");
    world.clock.advance_ms(360_001);
    Box::pin(assert_pays_under(
        &world,
        &mut shop,
        &mut restored,
        &key,
        "4",
    ))
    .await;
    assert_eq!(lifetime(&mut restored, &key).await, "14");
}

#[tokio::test]
async fn test_allowance_resume_counted_attempt_is_never_repeated_after_the_method_changes() {
    // An attempt this installation handed off after a confirmation is counted spent by a
    // later one, while it is still open. The payment method's declaration then changes to
    // an idempotent one without lasting history, under which an open attempt would be
    // repeated: the counted attempt is never handed off again, whatever the method declares
    // (Paykit spec 8.3, Resuming on confirmation).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    world.rail.set_history_payer(shop.identity());
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    Box::pin(share_keys(&mut payer, &restored)).await;
    let offer = offered(&mut restored, &key).await;
    assert_eq!(
        Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    world.clock.advance_ms(60_001);
    let request = Box::pin(request_from(
        &mut shop,
        restored.identity(),
        draft("5", world.clock.now_ms()),
    ))
    .await;
    Box::pin(crate::common::finish_listing(&mut restored)).await;
    world.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let pending = Box::pin(restored.pay_under_allowance(&request, &key)).await;
    let Ok(PayOutcome::Pending {
        attempt_id: open, ..
    }) = pending.outcome
    else {
        panic!("{pending:?}");
    };
    // The other installation opens an attempt and writes its outcome: two writes past the
    // version the confirmation kept, so the user is asked again, and the open attempt is
    // counted spent.
    world.clock.advance_ms(60_001);
    let request = Box::pin(request_from(
        &mut shop,
        payer.identity(),
        draft("9", world.clock.now_ms()),
    ))
    .await;
    let mut shown = None;
    for _ in 0..8 {
        let summary = Box::pin(payer.receive(None)).await.unwrap();
        match payer.request(&request).await {
            Ok(view) => {
                shown = Some(view);
                break;
            }
            Err(_) => drop(summary),
        }
    }
    // The other installation took up the Allowance again after this one's restore.
    let view = payer.allowance(&key).await.unwrap();
    if view.confirmation_needed {
        Box::pin(payer.confirm_allowance_executor(&view.hold, UserConfirmed::new()))
            .await
            .unwrap();
    }
    if let Some(held) = shown.expect("the request reads").held {
        Box::pin(payer.confirm_possibly_cancelled(&request, &held, UserConfirmed::new()))
            .await
            .unwrap();
    }
    world.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let pending = Box::pin(payer.pay_under_allowance(&request, &key)).await;
    let Ok(PayOutcome::Pending {
        attempt_id: other, ..
    }) = pending.outcome
    else {
        panic!("{pending:?}");
    };
    world.rail.settle(&other, true);
    Box::pin(payer.resume_payments()).await.unwrap();
    let again = offered(&mut restored, &key).await;
    assert_eq!(again.usage.lifetime().as_str(), "21");
    assert_eq!(
        Box::pin(restored.confirm_allowance_resume(&again, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    let calls = world.rail.pay_calls(&open);
    let executions = world.rail.executions(&open);
    world.rail.set_declaration(
        paykit_sdk::rail::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true)
        .with_history(false),
    );
    let _ = Box::pin(restored.resume_payments()).await;
    assert_eq!(world.rail.pay_calls(&open), calls);
    assert_eq!(world.rail.executions(&open), executions);
}

#[tokio::test]
async fn test_allowance_resume_decides_on_one_history_read() {
    // Resuming the same executor holds for this restore: the wallet's complete history and
    // the continuation verify. The method becomes unreachable after one read: the offer
    // decides on the one read it made, so nothing is offered; a read that fails at once
    // offers nothing either (Paykit spec 8.3, Resuming on confirmation: "a complete history
    // the wallet supplies but can't read offers no confirmation").
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "3")).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    world.rail.fail_history_after(1);
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::NotHeld
    );
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::HistoryUnreadable
    );
}

#[tokio::test]
async fn test_allowance_resume_needed_again_once_the_continuation_no_longer_verifies() {
    // A restore with a complete history resumes under Resuming the same executor, and the
    // view names no resume needed. The other installation then moves the ledger more than one
    // write past what this one can follow: the read no longer verifies, so the view names a
    // resume needed again, and, once this copy has the payments' proofs, the confirmation
    // resumes it (Paykit spec 8.3, Resuming the same executor; Resuming on confirmation).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    Box::pin(share_keys(&mut payer, &restored)).await;
    assert_eq!(lifetime(&mut restored, &key).await, "7");
    assert!(!restored.allowance(&key).await.unwrap().resume_needed);
    for amount in ["2", "3"] {
        world.clock.advance_ms(60_001);
        Box::pin(assert_pays_under(
            &world, &mut shop, &mut payer, &key, amount,
        ))
        .await;
    }
    assert_held_for_resume(&mut restored, &key).await;
    assert!(restored.allowance(&key).await.unwrap().resume_needed);
    Box::pin(crate::common::finish_listing(&mut restored)).await;
    let offer = offered(&mut restored, &key).await;
    assert_eq!(offer.usage.lifetime().as_str(), "12");
    assert_eq!(
        Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    assert!(!restored.allowance(&key).await.unwrap().resume_needed);
}

#[tokio::test]
async fn test_allowance_resume_needed_again_once_a_confirmed_resume_falls_behind() {
    // A resume is confirmed; the other installation then moves the ledger more than one write
    // past it. The read refuses for being behind, so the confirmation no longer continues:
    // both views name a resume needed again, and a new one is offered (Paykit spec 8.3,
    // Resuming on confirmation).
    let (world, mut payer, mut shop, mut restored, key) =
        Box::pin(restored_with_offer(Some("7"))).await;
    let offer = offered(&mut restored, &key).await;
    assert_eq!(
        Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    assert!(!shown_resume_needed(&mut restored, &key).await);
    world.rail.set_history_payer(payer.identity());
    for amount in ["2", "3"] {
        world.clock.advance_ms(60_001);
        Box::pin(assert_pays_under(
            &world, &mut shop, &mut payer, &key, amount,
        ))
        .await;
    }
    world.rail.set_history_payer(shop.identity());
    assert_held_for_resume(&mut restored, &key).await;
    assert!(shown_resume_needed(&mut restored, &key).await);
    assert_eq!(
        offered(&mut restored, &key).await.usage.lifetime().as_str(),
        "12"
    );
}

#[tokio::test]
async fn test_allowance_resume_needed_ends_with_a_verifying_payment_read() {
    // A restore with a complete history and nothing to confirm: before any read the view
    // names a resume needed, read from local state; the first payment's read verifies
    // Resuming the same executor, and the view no longer names one (Paykit spec 8.3,
    // Resuming the same executor).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    let mut restored = Box::pin(restore_funded_wallet(&world, store(), &backup)).await;
    assert!(restored.allowance(&key).await.unwrap().resume_needed);
    Box::pin(finish_restored_reconciliation(&mut restored)).await;
    world.clock.advance_ms(360_001);
    Box::pin(assert_pays_under(
        &world,
        &mut shop,
        &mut restored,
        &key,
        "2",
    ))
    .await;
    assert!(!restored.allowance(&key).await.unwrap().resume_needed);
}

#[tokio::test]
async fn test_allowance_resume_keeps_a_payment_seen_made_of_a_counted_attempt() {
    // An attempt the confirmation counted spent that the wallet's complete history later
    // shows paid: counting it spent never stands in for the sighting, so the read keeps the
    // payment as seen made and names its obligation paid, and a payment by hand is refused
    // once nothing else shows it (Paykit spec 7.1, No new attempt once paid; 8.3, Resuming on
    // confirmation).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    let (open, request) = Box::pin(paid_and_open(&world, &mut payer, &mut shop, &key)).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    world.rail.set_history_payer(shop.identity());
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    let offer = offered(&mut restored, &key).await;
    Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
        .await
        .unwrap();
    let obligation = obligation_of(&restored, &open).await;
    world.rail.set_history_payer(restored.identity());
    world.rail.settle(&open, true);
    assert_eq!(lifetime(&mut restored, &key).await, "12");
    let facts = crate::local_state::held_json(&restored, &format!("jf/{}", open.to_text())).await;
    assert_eq!(
        facts["d"]["paid_seen"]["obligation"],
        serde_json::json!(pubky_dispatch_core::enc::b64(&obligation)),
        "{facts}"
    );
    let named = crate::local_state::held_json(
        &restored,
        &format!("ps/{}", pubky_dispatch_core::enc::b64(&obligation)),
    )
    .await;
    assert!(named.is_object(), "{named}");
    // The history then can't be read: the payment by hand is still refused, and nothing is
    // handed to the method.
    world.rail.set_history_unavailable(true);
    let before = world.rail.all_executions();
    let again = Box::pin(restored.pay_request(&request, paykit_sdk::PayOptions::default())).await;
    assert!(again.outcome.is_err(), "{again:?}");
    assert_eq!(world.rail.all_executions(), before);
    // A second backup, restored into a fresh store: the sighting travels with it, so the
    // attempt still shows paid there and nothing pays the obligation again, by hand or
    // automatically.
    let second = Box::pin(restored.backup()).await.unwrap();
    drop(restored);
    let mut fresh = Box::pin(restored_from(&world, &second)).await;
    let facts = crate::local_state::held_json(&fresh, &format!("jf/{}", open.to_text())).await;
    assert_eq!(
        facts["d"]["paid_seen"]["obligation"],
        serde_json::json!(pubky_dispatch_core::enc::b64(&obligation)),
        "{facts}"
    );
    let by_hand = Box::pin(fresh.pay_request(&request, paykit_sdk::PayOptions::default())).await;
    assert!(by_hand.outcome.is_err(), "{by_hand:?}");
    world.clock.advance_ms(360_001);
    let automatic = Box::pin(fresh.pay_under_allowance(&request, &key)).await;
    assert!(automatic.outcome.is_err(), "{automatic:?}");
    assert_eq!(world.rail.all_executions(), before);
}

#[tokio::test]
async fn test_allowance_resume_copies_a_counted_failures_proof_into_the_ledger() {
    // A compacted failure the confirmation counted spent completes later, with a dated payer
    // proof and no installation left that wrote it: the restored executor copies it into the
    // ledger's paid totals, while its claim can't be reached, and usage counts it once
    // (Paykit spec 8.3, Outcomes in the ledger; Paykit wire 5.5, Outcomes written).
    paykit_sdk::with_early_ledger_compaction(Box::pin(async {
        let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
        world.rail.set_history_payer(payer.identity());
        Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
        world.clock.advance_ms(60_001);
        let request = Box::pin(request_from(
            &mut shop,
            payer.identity(),
            draft("5", world.clock.now_ms()),
        ))
        .await;
        Box::pin(payer.receive(None)).await.unwrap();
        world.rail.next(paykit_sdk::rail::Behaviour::Fail);
        let failure = Box::pin(payer.pay_under_allowance(&request, &key))
            .await
            .outcome
            .unwrap();
        let PayOutcome::Failed { attempt_id, .. } = failure else {
            panic!("{failure:?}");
        };
        assert!(world.rail.hold_history_outcome(&attempt_id));
        for amount in ["1", "2"] {
            world.clock.advance_ms(60_001);
            Box::pin(assert_pays_under(
                &world, &mut shop, &mut payer, &key, amount,
            ))
            .await;
        }
        let (ledger, _) = super::only_ledger(&payer).await;
        assert_eq!(ledger.failed.len(), 1, "{ledger:?}");
        let failed = ledger.failed[0].obligation;
        let backup = Box::pin(payer.backup()).await.unwrap();
        drop(payer);
        world.rail.set_history_payer(shop.identity());
        let mut restored = Box::pin(restored_from(&world, &backup)).await;
        let offer = offered(&mut restored, &key).await;
        Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap();
        assert_eq!(lifetime(&mut restored, &key).await, "15");
        // The method completes the failed payment, and the restored wallet sends its proof,
        // which the payee's listing dates.
        world.rail.complete_after_failure(&attempt_id);
        Box::pin(restored.resume_payments()).await.unwrap();
        Box::pin(crate::common::finish_listing(&mut shop)).await;
        for _ in 0..2 {
            world
                .alice
                .dispatch()
                .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                    path: format!("/claims/{}", pubky_dispatch_core::enc::b64(&failed)),
                    after: 0,
                });
            Box::pin(restored.receive(None)).await.unwrap();
        }
        let (ledger, _) = super::only_ledger(&restored).await;
        assert!(ledger.failed.is_empty(), "{ledger:?}");
        assert_eq!(lifetime(&mut restored, &key).await, "15");
    }))
    .await;
}

#[tokio::test]
async fn test_allowance_resume_copies_a_counted_attempts_outcome_into_the_ledger() {
    // An open attempt the confirmation counted spent that its method then completes: the
    // restored executor copies its `done` into the ledger entry, and usage counts it once
    // (Paykit spec 8.3, Outcomes in the ledger).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    let (open, _) = Box::pin(paid_and_open(&world, &mut payer, &mut shop, &key)).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    world.rail.set_history_payer(shop.identity());
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    let offer = offered(&mut restored, &key).await;
    Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
        .await
        .unwrap();
    world.rail.settle(&open, true);
    Box::pin(restored.resume_payments()).await.unwrap();
    Box::pin(crate::common::finish_listing(&mut shop)).await;
    Box::pin(restored.receive(None)).await.unwrap();
    let (ledger, _) = super::only_ledger(&restored).await;
    let entry = ledger.entries.iter().find(|e| e.attempt_id == open);
    assert_eq!(
        entry.and_then(|e| e.outcome),
        Some(paykit_lib::allowances::EntryOutcome::Done),
        "{ledger:?}"
    );
    assert_eq!(lifetime(&mut restored, &key).await, "12");
}

#[tokio::test]
async fn test_allowance_resume_reads_a_counted_attempts_outcome_while_its_claim_is_unreachable() {
    // An open attempt the confirmation counted spent is completed by the installation that
    // opened it, which writes its outcome into the ledger and sends a proof the payee lists.
    // The restored executor reads that single-entry outcome change while the claim can't be
    // reached and its method reports the payment pending: the unreachable claim of a counted
    // attempt is no read, so the read still answers, counting the payment once, keeps the
    // dated proof as the payment seen made, and a payment by hand is refused (Paykit spec
    // 7.1, No new attempt once paid; 8.3, Outcomes in the ledger and Resuming on
    // confirmation).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    let (open, request) = Box::pin(paid_and_open(&world, &mut payer, &mut shop, &key)).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    world.rail.set_history_payer(shop.identity());
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    let offer = offered(&mut restored, &key).await;
    Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
        .await
        .unwrap();
    let obligation = obligation_of(&restored, &open).await;
    world.rail.settle(&open, true);
    Box::pin(payer.resume_payments()).await.unwrap();
    drop(payer);
    world.rail.set_history_payer(restored.identity());
    world.rail.report_history_pending(&open);
    for _ in 0..2 {
        for _ in 0..3 {
            world
                .alice
                .dispatch()
                .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                    path: format!("/claims/{}", pubky_dispatch_core::enc::b64(&obligation)),
                    after: 0,
                });
        }
        assert_eq!(lifetime(&mut restored, &key).await, "12");
    }
    let (ledger, _) = super::only_ledger(&restored).await;
    let entry = ledger.entries.iter().find(|e| e.attempt_id == open);
    assert_eq!(
        entry.and_then(|e| e.outcome),
        Some(paykit_lib::allowances::EntryOutcome::Done),
        "{ledger:?}"
    );
    let facts = crate::local_state::held_json(&restored, &format!("jf/{}", open.to_text())).await;
    assert_eq!(
        facts["d"]["paid_seen"]["obligation"],
        serde_json::json!(pubky_dispatch_core::enc::b64(&obligation)),
        "{facts}"
    );
    let before = world.rail.all_executions();
    let by_hand = Box::pin(restored.pay_request(&request, paykit_sdk::PayOptions::default())).await;
    assert!(by_hand.outcome.is_err(), "{by_hand:?}");
    assert_eq!(world.rail.all_executions(), before);
}

#[tokio::test]
async fn test_allowance_resume_keeps_a_counted_attempts_signed_done_without_its_opening() {
    // An open attempt the confirmation counted spent is marked `done` on its claim by the
    // restored owner, as a resolution behind the journal's back would, while its method still
    // reports it pending and no payer proof exists. The claim then can't be read, so the
    // signed `done` is held without the opening it follows. It is checked evidence on its
    // own: the read keeps it as the payment seen made, copies `done` into the ledger entry,
    // and a payment by hand is refused as already paid (Paykit spec 7.1, No new attempt once
    // paid; 8.3, Outcomes in the ledger and Resuming on confirmation).
    use pubky_dispatch_core::claims::ClaimType;
    use pubky_dispatch_core::ops::{OpKind, SignedOp};

    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    let (open, request) = Box::pin(paid_and_open(&world, &mut payer, &mut shop, &key)).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    world.rail.set_history_payer(shop.identity());
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    let offer = offered(&mut restored, &key).await;
    Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
        .await
        .unwrap();
    let obligation = obligation_of(&restored, &open).await;
    let step = restored
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view
        .step;
    restored
        .app_mut()
        .write_claim(
            pubky_dispatch_client::app::ClaimOp::done(
                obligation,
                step,
                open.to_bytes(),
                pubky_dispatch_core::claims::Basis::Owner,
                None,
            )
            .unwrap(),
            Vec::new(),
            pubky_dispatch_client::app::ObligationDeadline::NotKnown,
        )
        .await
        .unwrap();
    // The signed `done` is in the shared evidence, and nothing else shows the payment: no
    // proof was sent and the method reports nothing paid.
    let signed_done = restored
        .app()
        .shared_evidence()
        .await
        .unwrap()
        .ops
        .iter()
        .any(|kept| {
            SignedOp::peek(&kept.op).is_ok_and(|op| {
                matches!(&op.body().kind, OpKind::Claim(fields) if fields.kind == ClaimType::Done)
            })
        });
    assert!(signed_done);
    let facts = crate::local_state::held_json(&restored, &format!("jf/{}", open.to_text())).await;
    assert!(facts["d"]["proof"].is_null(), "{facts}");
    assert!(facts["d"]["proof_msg_id"].is_null(), "{facts}");
    assert!(facts["d"]["paid_seen"].is_null(), "{facts}");
    let calls = world.rail.all_pay_calls();
    let executions = world.rail.all_executions();
    for _ in 0..2 {
        for _ in 0..3 {
            world
                .alice
                .dispatch()
                .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                    path: format!("/claims/{}", pubky_dispatch_core::enc::b64(&obligation)),
                    after: 0,
                });
        }
        assert_eq!(lifetime(&mut restored, &key).await, "12");
    }
    // The outcome is copied by the next resume, while the claim still can't be read.
    for _ in 0..3 {
        world
            .alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                path: format!("/claims/{}", pubky_dispatch_core::enc::b64(&obligation)),
                after: 0,
            });
    }
    Box::pin(restored.resume_payments()).await.unwrap();
    let facts = crate::local_state::held_json(&restored, &format!("jf/{}", open.to_text())).await;
    assert_eq!(
        facts["d"]["paid_seen"]["source"],
        serde_json::json!({"kind": "signed_done"}),
        "{facts}"
    );
    assert_eq!(
        facts["d"]["paid_seen"]["obligation"],
        serde_json::json!(pubky_dispatch_core::enc::b64(&obligation)),
        "{facts}"
    );
    let (ledger, _) = super::only_ledger(&restored).await;
    let entry = ledger.entries.iter().find(|e| e.attempt_id == open);
    assert_eq!(
        entry.and_then(|e| e.outcome),
        Some(paykit_lib::allowances::EntryOutcome::Done),
        "{ledger:?}"
    );
    let by_hand = Box::pin(restored.pay_request(&request, paykit_sdk::PayOptions::default())).await;
    assert_eq!(
        by_hand.outcome.as_ref().err().and_then(|e| e.refusal()),
        Some(&Refusal::AlreadyPaid),
        "{by_hand:?}"
    );
    assert_eq!(world.rail.all_pay_calls(), calls);
    assert_eq!(world.rail.all_executions(), executions);
}

#[tokio::test]
async fn test_allowance_resume_after_confirmation_refuses_a_ledger_write_not_accepted() {
    // After a confirmation, a ledger write not built under the exact grant is judged before
    // anything is answered: it isn't accepted as built on the version kept, and nothing pays
    // (Paykit spec 8.3, Last ledger version; Building on a version accepts it).
    let (world, mut payer, _shop, mut restored, key) =
        Box::pin(restored_with_offer(Some("7"))).await;
    let offer = offered(&mut restored, &key).await;
    Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
        .await
        .unwrap();
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::NotHeld
    );
    Box::pin(rewrite(
        &mut payer,
        &key,
        paykit_lib::Collection::AllowanceLedgers,
    ))
    .await;
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::LedgerNotAccepted
    );
    let read = Box::pin(restored.reconcile_allowance(&key)).await;
    assert!(!matches!(read, Ok(Some(_))), "{read:?}");
    assert_eq!(world.rail.all_executions().len(), 1);
}

/// A wallet restored from a backup at 7 after the ledger moved to 12, whose method keeps
/// lookups for a day and whose history survives the restore; `complete`: the wallet also
/// supplies the payer's complete history.
async fn restored_beside_time_limited_lookups(complete: bool) -> (World, Paykit, Paykit, [u8; 32]) {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    for amount in ["2", "3"] {
        world.clock.advance_ms(60_001);
        Box::pin(assert_pays_under(
            &world, &mut shop, &mut payer, &key, amount,
        ))
        .await;
    }
    drop(payer);
    // The restored wallet's method: lookups kept a day, a history that survives a restore.
    const DAY_MS: u64 = 24 * crate::common::HOUR_MS;
    world.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(true)
        .with_history_retention_ms(DAY_MS)
        .with_idempotent(true)
        .with_idempotency_retention_ms(10 * DAY_MS),
    );
    if complete {
        world.rail.keep_complete_history_beside_retention();
    }
    let restored = Box::pin(restored_from(&world, &backup)).await;
    (world, shop, restored, key)
}

/// Whether both views of the Allowance at `key` name a resume needed, and they agree.
async fn shown_resume_needed(app: &mut Paykit, key: &[u8; 32]) -> bool {
    let one = app.allowance(key).await.unwrap().resume_needed;
    let listed = app
        .allowances()
        .await
        .unwrap()
        .into_iter()
        .find(|view| view.record == *key)
        .unwrap()
        .resume_needed;
    assert_eq!(one, listed);
    one
}

#[tokio::test]
async fn test_allowance_resume_offered_with_a_complete_history_beside_time_limited_lookups() {
    // A method whose lookups last only a day, beside a wallet that supplies a complete
    // history surviving the restore: the restore read counts from that history, so a resume
    // is shown as needed and offered where the ledger moved past the backup, and usage is
    // known after the confirmation (Paykit spec 8.3, Resuming on confirmation; Resuming the
    // same executor).
    let (_world, _shop, mut restored, key) =
        Box::pin(restored_beside_time_limited_lookups(true)).await;
    assert!(shown_resume_needed(&mut restored, &key).await);
    let offer = offered(&mut restored, &key).await;
    assert_eq!(offer.usage.lifetime().as_str(), "12");
    assert!(shown_resume_needed(&mut restored, &key).await);
    assert_eq!(
        Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    // The read after it establishes usage from the complete history.
    assert_eq!(lifetime(&mut restored, &key).await, "12");
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::NotHeld
    );
    assert!(!shown_resume_needed(&mut restored, &key).await);
}

#[tokio::test]
async fn test_allowance_resume_not_shown_needed_once_the_wallet_gives_no_complete_history() {
    // The same day-long lookups and a history declared to survive a restore, but the wallet
    // supplies no complete history: nothing could pay after a confirmation, so none is
    // offered, and once the wallet has answered, neither view names a resume needed
    // (Paykit spec 8.3, Own lookups outside a restore; Resuming the same executor).
    let (_world, _shop, mut restored, key) =
        Box::pin(restored_beside_time_limited_lookups(false)).await;
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::NoLastingLookups
    );
    assert!(!shown_resume_needed(&mut restored, &key).await);
}

#[tokio::test]
async fn test_allowance_resume_not_offered_beside_a_complete_history_that_does_not_reconcile() {
    // A complete history listing a pending transfer of this Allowance's asset that the ledger
    // doesn't account for: usage can't be established, so a confirmation would leave it
    // unknown, and none is offered; only a ledger behind the backup offers one beside a
    // complete history (Paykit spec 8.3, Resuming the same executor).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    world.rail.report_history_funding(
        &paykit_lib::AttemptId::from_bytes([9; 16]),
        paykit_lib::PaymentAmount {
            asset: terms().asset,
            value: paykit_lib::Decimal::new("1").unwrap(),
        },
    );
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::UsageNotEstablished
    );
    assert_eq!(world.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_allowance_resume_not_offered_behind_a_complete_history_that_does_not_reconcile() {
    // The ledger moved past the backup, and the complete history also lists a pending
    // transfer of this Allowance's asset that the ledger doesn't account for. The checkpoint
    // a confirmation would keep can't be reconciled with that history, so the confirmation
    // would leave usage unknown: none is offered, whether the backup's installation or
    // another restored one moved the ledger (Paykit spec 8.3, Resuming on confirmation).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    for amount in ["1", "2"] {
        world.clock.advance_ms(60_001);
        Box::pin(assert_pays_under(
            &world, &mut shop, &mut payer, &key, amount,
        ))
        .await;
    }
    drop(payer);
    world.rail.report_history_funding(
        &paykit_lib::AttemptId::from_bytes([9; 16]),
        paykit_lib::PaymentAmount {
            asset: terms().asset,
            value: paykit_lib::Decimal::new("1").unwrap(),
        },
    );
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::UsageNotEstablished
    );
    assert_eq!(world.rail.all_executions().len(), 3);
}

#[tokio::test]
async fn test_allowance_resume_not_offered_over_an_unmatched_ledger_preparation() {
    // The backup holds a ledger write it prepared whose answer was lost, and the ledger then
    // moved on: the preparation is neither matched to the ledger shown nor refused, so usage
    // can't be established and no resume is offered, without a complete history (Paykit
    // spec 8.3, Resuming the same executor; Resuming on confirmation).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    world.clock.advance_ms(60_001);
    let lost = Box::pin(request_from(
        &mut shop,
        payer.identity(),
        draft("1", world.clock.now_ms()),
    ))
    .await;
    Box::pin(payer.receive(None)).await.unwrap();
    world
        .alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::LoseAnswer {
            path: "/ops".into(),
        });
    let kept = Box::pin(payer.pay_under_allowance(&lost, &key))
        .await
        .outcome
        .unwrap_err();
    assert!(kept.kept_batch().is_some(), "{kept:?}");
    let backup = Box::pin(payer.backup()).await.unwrap();
    Box::pin(payer.receive(None)).await.unwrap();
    let _ = Box::pin(payer.resume_payments()).await;
    for amount in ["2", "3"] {
        world.clock.advance_ms(60_001);
        Box::pin(assert_pays_under(
            &world, &mut shop, &mut payer, &key, amount,
        ))
        .await;
    }
    drop(payer);
    world.rail.set_history_payer(shop.identity());
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    let executions = world.rail.all_executions();
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::UsageNotEstablished
    );
    assert_eq!(world.rail.all_executions(), executions);
}

#[tokio::test]
async fn test_allowance_resume_reads_a_counted_compacted_payment_while_its_claim_is_unreachable() {
    // An attempt one confirmation counted spent is completed and compacted into the paid
    // totals by the installation that opened it. A later restore of the confirmed backup,
    // with a complete history, confirms again; the payment's claim then can't be reached.
    // The confirmed totals answer for it, so the read still gives the same usage (Paykit
    // spec 8.3, Resuming on confirmation; Paykit wire 5.5).
    paykit_sdk::with_early_ledger_compaction(Box::pin(async {
        let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
        let (open, _) = Box::pin(paid_and_open(&world, &mut payer, &mut shop, &key)).await;
        let backup = Box::pin(payer.backup()).await.unwrap();
        world.rail.set_history_payer(shop.identity());
        let mut first = Box::pin(restored_from(&world, &backup)).await;
        let offer = offered(&mut first, &key).await;
        Box::pin(first.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap();
        let obligation = obligation_of(&first, &open).await;
        let confirmed = Box::pin(first.backup()).await.unwrap();
        Box::pin(share_keys(&mut payer, &first)).await;
        drop(first);
        // The installation that opened the attempt completes it, and its next payments
        // compact it into the paid totals.
        world.rail.settle(&open, true);
        world.rail.set_history_payer(payer.identity());
        Box::pin(payer.resume_payments()).await.unwrap();
        for amount in ["1", "2"] {
            world.clock.advance_ms(60_001);
            Box::pin(assert_pays_under(
                &world, &mut shop, &mut payer, &key, amount,
            ))
            .await;
        }
        let (ledger, _) = super::only_ledger(&payer).await;
        assert!(
            ledger.entries.iter().all(|e| e.attempt_id != open),
            "{ledger:?}"
        );
        drop(payer);
        let mut second = Box::pin(restored_from(&world, &confirmed)).await;
        let offer = offered(&mut second, &key).await;
        Box::pin(second.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap();
        let usage = lifetime(&mut second, &key).await;
        for _ in 0..3 {
            world
                .alice
                .dispatch()
                .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                    path: format!("/claims/{}", pubky_dispatch_core::enc::b64(&obligation)),
                    after: 0,
                });
        }
        assert_eq!(lifetime(&mut second, &key).await, usage);
        assert_eq!(lifetime(&mut second, &key).await, usage);
    }))
    .await;
}

#[tokio::test]
async fn test_allowance_resume_needs_the_claim_of_an_uncounted_compacted_retry() {
    // An attempt one confirmation counted spent fails at the installation that opened it,
    // which retries the same request: the retry pays and is compacted into the paid totals.
    // A later restore of the confirmed backup confirms again; with the request's claim
    // unreachable, the retry isn't counted, so its claim must be read and the read can't
    // give usage (Paykit spec 8.3, Resuming on confirmation).
    paykit_sdk::with_early_ledger_compaction(Box::pin(async {
        let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
        let (open, request) = Box::pin(paid_and_open(&world, &mut payer, &mut shop, &key)).await;
        let backup = Box::pin(payer.backup()).await.unwrap();
        world.rail.set_history_payer(shop.identity());
        let mut first = Box::pin(restored_from(&world, &backup)).await;
        let offer = offered(&mut first, &key).await;
        Box::pin(first.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap();
        let obligation = obligation_of(&first, &open).await;
        let confirmed = Box::pin(first.backup()).await.unwrap();
        Box::pin(share_keys(&mut payer, &first)).await;
        drop(first);
        // The opening installation's attempt fails; it retries the request, which pays, and
        // its next payments compact the retry.
        world.rail.settle(&open, false);
        world.rail.set_history_payer(payer.identity());
        Box::pin(payer.resume_payments()).await.unwrap();
        world.clock.advance_ms(60_001);
        Box::pin(payer.pay_under_allowance(&request, &key))
            .await
            .outcome
            .unwrap();
        for amount in ["1", "2"] {
            world.clock.advance_ms(60_001);
            Box::pin(assert_pays_under(
                &world, &mut shop, &mut payer, &key, amount,
            ))
            .await;
        }
        let (ledger, _) = super::only_ledger(&payer).await;
        assert!(
            ledger.entries.iter().all(|e| e.obligation != obligation),
            "{ledger:?}"
        );
        drop(payer);
        let mut second = Box::pin(restored_from(&world, &confirmed)).await;
        let offer = offered(&mut second, &key).await;
        Box::pin(second.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap();
        let usage = lifetime(&mut second, &key).await;
        for _ in 0..3 {
            world
                .alice
                .dispatch()
                .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                    path: format!("/claims/{}", pubky_dispatch_core::enc::b64(&obligation)),
                    after: 0,
                });
        }
        let read = Box::pin(second.reconcile_allowance(&key)).await;
        assert!(read.is_err(), "{read:?}");
        assert_eq!(lifetime(&mut second, &key).await, usage);
    }))
    .await;
}

#[tokio::test]
async fn test_allowance_resume_confirmation_resolves_a_matched_preparation() {
    // An installation restored from a backup taken while a ledger write's answer was lost
    // holds that preparation; restored in place from a later backup whose ledger is that
    // write, while the service moved on, the preparation matches the kept version. The
    // confirmation keeps the ledger shown and resolves the preparation in the same commit,
    // so the reads after it establish usage instead of holding the Allowance for good
    // (Paykit spec 8.3, Resuming on confirmation; Resuming the same executor).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    world.clock.advance_ms(60_001);
    let lost = Box::pin(request_from(
        &mut shop,
        payer.identity(),
        draft("1", world.clock.now_ms()),
    ))
    .await;
    Box::pin(payer.receive(None)).await.unwrap();
    world
        .alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::LoseAnswer {
            path: "/ops".into(),
        });
    let kept = Box::pin(payer.pay_under_allowance(&lost, &key))
        .await
        .outcome
        .unwrap_err();
    assert!(kept.kept_batch().is_some(), "{kept:?}");
    let while_lost = Box::pin(payer.backup()).await.unwrap();
    Box::pin(payer.receive(None)).await.unwrap();
    let later = Box::pin(payer.backup()).await.unwrap();
    let _ = Box::pin(payer.resume_payments()).await;
    for amount in ["2", "3"] {
        world.clock.advance_ms(60_001);
        Box::pin(assert_pays_under(
            &world, &mut shop, &mut payer, &key, amount,
        ))
        .await;
    }
    drop(payer);
    world.rail.set_history_payer(shop.identity());
    let installed = store();
    let first = Box::pin(super::restore_funded_wallet(
        &world,
        installed.clone(),
        &while_lost,
    ))
    .await;
    drop(first);
    let mut second = Box::pin(super::restore_funded_wallet(&world, installed, &later)).await;
    Box::pin(finish_restored_reconciliation(&mut second)).await;
    let offer = offered(&mut second, &key).await;
    assert_eq!(
        Box::pin(second.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    assert_eq!(
        lifetime(&mut second, &key).await,
        offer.usage.lifetime().as_str()
    );
}

#[tokio::test]
async fn test_allowance_resume_offers_nothing_once_the_service_lost_the_ledger() {
    // The service lost the ledger the backup kept, in a history with no provider loss since:
    // the read that first finds it confirmed absent raises the rollback alarm the ledger
    // judgement names, and no resume is offered while it stands (Paykit spec 8.3, Last
    // ledger version; Paykit wire 5.5).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    let ledger_key = payer
        .app()
        .records_of("paykit.allowance_ledgers")
        .await
        .unwrap()[0]
        .key;
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    world.rail.set_history_payer(shop.identity());
    world.alice.dispatch().drop_record(&ledger_key).unwrap();
    let mut restored = Box::pin(Paykit::restore(
        world.env(&world.alice, store()),
        Default::default(),
        &backup,
        world.rail.clone(),
        world.timer(),
    ))
    .await
    .unwrap();
    for _ in 0..8 {
        if restored.ledger_alarm().is_some() {
            break;
        }
        let _ = Box::pin(restored.receive(None)).await;
    }
    let alarm = format!("{:?}", restored.ledger_alarm());
    assert!(
        alarm.contains("missing the executor's accepted permanent ledger"),
        "{alarm}"
    );
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::RollbackAlarm
    );
}

#[tokio::test]
async fn test_allowance_resume_keeps_another_installations_attempt_held_under_a_complete_history() {
    // After the confirmation the wallet supplies a complete history that answers another
    // installation's later attempt failed: it stays reserved until it is `done`, its
    // obligation isn't paid automatically, and usage stays known, as under the own lookups
    // (Paykit spec 8.3, Resuming on confirmation).
    for paying in [OtherPays::OneTime, OtherPays::Period] {
        Box::pin(other_installation_pending_stays_held(paying, false, true)).await;
    }
}

#[tokio::test]
async fn test_allowance_resume_confirmed_compaction_matches_a_rounded_transfer() {
    // As a confirmed compaction restored where the wallet supplies a complete history, with
    // one compacted payment the endpoint rounded: its transfer, not the amount requested, is
    // what the confirmed totals hold and what the history lists, so the match holds and
    // usage is known (Paykit spec 8.3, Resuming on confirmation; Paykit wire 5.5).
    paykit_sdk::with_early_ledger_compaction(Box::pin(async {
        let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
        world.rail.set_history_payer(payer.identity());
        Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
        let backup = Box::pin(payer.backup()).await.unwrap();
        world.clock.advance_ms(60_001);
        Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "1")).await;
        world.clock.advance_ms(60_001);
        let rounded = Box::pin(request_from(
            &mut shop,
            payer.identity(),
            draft("0.4999999991", world.clock.now_ms()),
        ))
        .await;
        Box::pin(payer.receive(None)).await.unwrap();
        let paid = Box::pin(payer.pay_under_allowance(&rounded, &key))
            .await
            .outcome
            .unwrap();
        let PayOutcome::Paid { attempt_id, .. } = paid else {
            panic!("{paid:?}");
        };
        assert_eq!(
            world.rail.paid_amount(&attempt_id),
            Some(crate::common::btc("0.5"))
        );
        world.clock.advance_ms(60_001);
        Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "3")).await;
        drop(payer);
        world.rail.set_history_payer(shop.identity());
        let mut first = Box::pin(restored_from(&world, &backup)).await;
        let offer = offered(&mut first, &key).await;
        Box::pin(first.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap();
        let confirmed = Box::pin(first.backup()).await.unwrap();
        drop(first);
        world.rail.set_history_payer(world.alice_id());
        let mut second = Box::pin(restored_from(&world, &confirmed)).await;
        let again = offered(&mut second, &key).await;
        assert_eq!(again.usage.lifetime().as_str(), "11.5");
        assert_eq!(
            Box::pin(second.confirm_allowance_resume(&again, UserConfirmed::new()))
                .await
                .unwrap(),
            ResumeOutcome::Resumed
        );
        assert_eq!(lifetime(&mut second, &key).await, "11.5");
        world.clock.advance_ms(360_001);
        Box::pin(assert_pays_under(&world, &mut shop, &mut second, &key, "4")).await;
        assert_eq!(lifetime(&mut second, &key).await, "15.5");
    }))
    .await;
}

#[tokio::test]
async fn test_allowance_resume_complete_history_keeps_another_installations_reservation() {
    // After the confirmation another installation reserves 4, which this one reads; the
    // method then answers the attempt failed and that installation records the failure.
    // Read under the own lookups, then under a complete history that answers it failed, with
    // the ledger unchanged: both keep it reserved until it is `done` (Paykit spec 8.3,
    // Resuming on confirmation).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    world.rail.set_history_payer(shop.identity());
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    Box::pin(share_keys(&mut payer, &restored)).await;
    let offer = offered(&mut restored, &key).await;
    Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
        .await
        .unwrap();
    world.clock.advance_ms(60_001);
    world.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let pending = Box::pin(pays_under_other(&world, &mut shop, &mut payer, &key, "4")).await;
    let PayOutcome::Pending { attempt_id, .. } = pending else {
        panic!("{pending:?}");
    };
    Box::pin(restored.receive(None)).await.unwrap();
    let held = Box::pin(restored.reconcile_allowance(&key))
        .await
        .unwrap()
        .expect("usage known");
    assert_eq!((held.lifetime().as_str(), held.reserved()), ("11", 1));
    // The method answers the attempt failed, and the other installation records it.
    world.rail.settle(&attempt_id, false);
    world.rail.set_history_payer(payer.identity());
    let _ = Box::pin(payer.resume_payments()).await;
    let (ledger, _) = super::only_ledger(&payer).await;
    assert_eq!(
        ledger
            .entries
            .iter()
            .find(|e| e.attempt_id == attempt_id)
            .and_then(|e| e.outcome),
        Some(paykit_lib::allowances::EntryOutcome::Failed)
    );
    // Under the own lookups, then under a complete history that answers it failed: still
    // reserved, with usage known.
    world.rail.set_history_payer(shop.identity());
    Box::pin(restored.receive(None)).await.unwrap();
    for complete in [false, true] {
        if complete {
            world.rail.set_history_payer(restored.identity());
        }
        let held = Box::pin(restored.reconcile_allowance(&key))
            .await
            .unwrap()
            .expect("usage known");
        assert_eq!(
            (held.lifetime().as_str(), held.reserved()),
            ("11", 1),
            "complete history: {complete}"
        );
    }
}

/// What the payer's complete history shows of another installation's later attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LaterShown {
    Omitted,
    Failed,
    Running,
}

/// After a confirmed resume another installation's later attempt stays reserved whatever the
/// complete history answers short of paid, but only an answer that shows it running leaves
/// the doubt a running payment leaves: an attempt the history omits, or lists as failed, gave
/// no such word (Paykit spec 7.2; 8.3, Resuming on confirmation, Pending holds a failure).
#[tokio::test]
async fn test_allowance_resume_complete_history_leaves_a_doubt_only_of_a_payment_it_shows_running()
{
    for shown in [LaterShown::Omitted, LaterShown::Failed, LaterShown::Running] {
        let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
        world.rail.set_history_payer(payer.identity());
        let backup = Box::pin(payer.backup()).await.unwrap();
        world.rail.set_history_payer(shop.identity());
        let mut restored = Box::pin(restored_from(&world, &backup)).await;
        Box::pin(share_keys(&mut payer, &restored)).await;
        let offer = offered(&mut restored, &key).await;
        Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap();
        world.clock.advance_ms(60_001);
        world.rail.next(paykit_sdk::rail::Behaviour::Hang);
        let request = Box::pin(request_from(
            &mut shop,
            payer.identity(),
            draft("4", world.clock.now_ms()),
        ))
        .await;
        Box::pin(payer.receive(None)).await.unwrap();
        // One still waiting before its handoff is in no history.
        let waits = shown == LaterShown::Omitted;
        let pending = Box::pin(payer.pay_under_allowance_staged(
            &request,
            &key,
            |_ctx| async { ExecutorDecision::Allow(ExecutorPayOptions::default()) },
            |_staged| async move {
                if waits {
                    CommitOutcome::Pending
                } else {
                    CommitOutcome::Proceed
                }
            },
        ))
        .await
        .outcome
        .unwrap();
        let PayOutcome::Pending { attempt_id, .. } = pending else {
            panic!("{pending:?}");
        };
        if shown == LaterShown::Failed {
            world.rail.settle(&attempt_id, false);
        }
        world.rail.set_history_payer(restored.identity());
        Box::pin(restored.receive(None)).await.unwrap();
        let held = Box::pin(restored.reconcile_allowance(&key))
            .await
            .unwrap()
            .expect("usage known");
        assert_eq!(
            (held.lifetime().as_str(), held.reserved()),
            ("4", 1),
            "{shown:?}"
        );
        let facts = format!("jf/{}", attempt_id.to_text());
        let doubt = crate::local_state::held(&restored, &facts)
            .await
            .map(|facts| serde_json::from_slice::<serde_json::Value>(&facts).unwrap())
            .is_some_and(|facts| facts["d"]["running_seen"].is_object());
        assert_eq!(doubt, shown == LaterShown::Running, "{shown:?}");
    }
}

/// Pay a new request for `value` under the Allowance at `key` from `payer`: the outcome.
async fn pays_under_other(
    world: &World,
    shop: &mut Paykit,
    payer: &mut Paykit,
    key: &[u8; 32],
    value: &str,
) -> PayOutcome {
    let request = Box::pin(request_from(
        shop,
        payer.identity(),
        draft(value, world.clock.now_ms()),
    ))
    .await;
    Box::pin(payer.receive(None)).await.unwrap();
    Box::pin(payer.pay_under_allowance(&request, key))
        .await
        .outcome
        .unwrap()
}
