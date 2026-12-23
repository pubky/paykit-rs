//! What the payment method's silence about an attempt means to an executor that reads its
//! own method's lookups in place of a complete history (Paykit spec 8.3, Own lookups outside
//! a restore): it releases only an attempt this installation made.

use paykit_lib::allowances::EntryOutcome;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    CommitOutcome, ExecutorDecision, ExecutorPayOptions, NotNowReason, PayOptions, PayOutcome,
    Paykit, Refusal, RequestRef, Resolution, UserConfirmed,
};
use serde_json::Value;

use super::{
    finish_restored_reconciliation, first_grant, only_ledger, pays_under, restored_on_a_new_device,
};
use crate::common::{draft, finish_listing, request_from, share_keys, World, HOUR_MS};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_core::claims::Outcome;

/// The lifetime amount the Allowance at `key` counts used, and how many entries released.
async fn used(payer: &mut Paykit, key: &[u8; 32]) -> (String, u64) {
    let usage = Box::pin(payer.reconcile_allowance(key))
        .await
        .unwrap()
        .expect("the usage is known");
    (usage.lifetime().as_str().to_owned(), usage.released())
}

/// Another installation of `payer`'s app takes up the Allowance at `key` and hands off a
/// payment of 7 that stays unanswered. From then on the wallet supplies no complete history,
/// and `payer`, never restored, takes its own lookups, whose method lists that payment only
/// if `listed`. Returns the attempt, its request and its obligation.
async fn another_installations_attempt(
    world: &World,
    payer: &mut Paykit,
    shop: &mut Paykit,
    key: &[u8; 32],
    listed: bool,
) -> (paykit_lib::AttemptId, RequestRef, [u8; 32]) {
    world.rail.set_history_payer(payer.identity());
    let backup = Box::pin(payer.backup()).await.unwrap();
    let mut other = Box::pin(restored_on_a_new_device(world, &backup)).await;
    Box::pin(other.resume_allowance_executor(key))
        .await
        .unwrap();
    let hold = other.allowance(key).await.unwrap().hold;
    Box::pin(other.confirm_allowance_executor(&hold, UserConfirmed::new()))
        .await
        .unwrap();
    let request = Box::pin(request_from(
        shop,
        payer.identity(),
        draft("7", world.clock.now_ms()),
    ))
    .await;
    Box::pin(other.receive(None)).await.unwrap();
    world.rail.next(Behaviour::Hang);
    let theirs = Box::pin(other.pay_under_allowance(&request, key))
        .await
        .outcome
        .unwrap()
        .attempt_id();
    let obligation = only_ledger(&other).await.0.entries[0].obligation;
    world.rail.set_history_payer(shop.identity());
    if !listed {
        world.rail.forget_history(&theirs);
    }
    Box::pin(share_keys(payer, &other)).await;
    Box::pin(finish_listing(payer)).await;
    if let Some(held) = payer.request(&request).await.unwrap().held {
        Box::pin(payer.confirm_possibly_cancelled(&request, &held, UserConfirmed::new()))
            .await
            .unwrap();
    }
    // The messages it missed meanwhile hold its consent too.
    let hold = payer.allowance(key).await.unwrap().hold;
    Box::pin(payer.confirm_allowance_executor(&hold, UserConfirmed::new()))
        .await
        .unwrap();
    (theirs, request, obligation)
}

/// Confirm `attempt` on `obligation` failed, as the user of `payer`.
async fn confirm_failed(payer: &mut Paykit, obligation: &[u8; 32], attempt: paykit_lib::AttemptId) {
    Box::pin(payer.resolve_attempt(
        obligation,
        attempt,
        Resolution::Failed,
        UserConfirmed::new(),
    ))
    .await
    .unwrap();
}

/// The method shows another installation's payment running, which keeps that doubt with no
/// journal entry. The user confirms it failed and pays the request by hand, so the claim
/// settles and the doubt is retired, while the ledger still lists the attempt as `failed`.
/// The method then no longer knows it: its room isn't given back, so the Allowance can't be
/// overspent by a payment that may still be made (Paykit spec 8.3, Own lookups outside a
/// restore; 7.2).
#[tokio::test]
async fn test_allowance_own_lookups_keep_an_attempt_reserved_once_its_doubt_is_retired() {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
    let (theirs, request, obligation) = Box::pin(another_installations_attempt(
        &world, &mut payer, &mut shop, &key, true,
    ))
    .await;
    let facts = format!("jf/{}", theirs.to_text());
    let doubt = |held: Option<Vec<u8>>| {
        held.map(|held| {
            serde_json::from_slice::<Value>(&held).unwrap()["d"]["running_seen"].clone()
        })
        .filter(|doubt| !doubt.is_null())
    };
    assert_eq!(used(&mut payer, &key).await, ("7".into(), 0));
    assert!(doubt(crate::local_state::held(&payer, &facts).await).is_some());

    Box::pin(confirm_failed(&mut payer, &obligation, theirs)).await;
    let shown = Box::pin(payer.pay_request(&request, PayOptions::default()))
        .await
        .outcome
        .unwrap_err();
    let Some(Refusal::MayBePaid {
        doubt: Some(shown), ..
    }) = shown.refusal()
    else {
        panic!("{shown:?}");
    };
    let confirmed = PayOptions::default().with_may_be_paid_confirmed((**shown).clone());
    let paid = Box::pin(payer.pay_request(&request, confirmed))
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    Box::pin(finish_restored_reconciliation(&mut payer)).await;
    assert_eq!(
        doubt(crate::local_state::held(&payer, &facts).await),
        None,
        "the settled claim retires the doubt"
    );

    world.rail.forget_history(&theirs);
    assert_eq!(used(&mut payer, &key).await, ("7".into(), 0));
    // The limit of 100 leaves 93.
    world.clock.advance_ms(60_001);
    let before = world.rail.all_executions();
    let over = Box::pin(pays_under(&world, &mut shop, &mut payer, &key, "94")).await;
    assert_eq!(
        over.outcome.as_ref().unwrap_err().refusal(),
        Some(&Refusal::NotNow(NotNowReason::AllowanceLimit {
            limit: "lifetime".into()
        })),
        "{over:?}"
    );
    assert_eq!(world.rail.all_executions(), before);
    let within = Box::pin(pays_under(&world, &mut shop, &mut payer, &key, "93")).await;
    assert!(
        matches!(within.outcome, Ok(PayOutcome::Paid { .. })),
        "{within:?}"
    );
}

/// An attempt another installation made and the method here doesn't know stays reserved, with
/// usage known, and its request isn't paid automatically. The failure the wallet decided is
/// recorded in the ledger, so the method's own word that it failed releases it also once the
/// claim is gone (Paykit spec 8.3, Own lookups outside a restore, Outcomes in the ledger).
#[tokio::test]
async fn test_allowance_own_lookups_release_another_installations_attempt_only_on_a_failed_answer()
{
    let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
    let (theirs, request, obligation) = Box::pin(another_installations_attempt(
        &world, &mut payer, &mut shop, &key, false,
    ))
    .await;
    Box::pin(confirm_failed(&mut payer, &obligation, theirs)).await;
    assert_eq!(used(&mut payer, &key).await, ("7".into(), 0));

    let before = world.rail.all_executions();
    let refused = Box::pin(payer.pay_under_allowance(&request, &key)).await;
    assert!(
        matches!(
            refused.outcome.as_ref().map_err(|error| error.refusal()),
            Err(Some(Refusal::NotAutomatic(_)))
        ),
        "{refused:?}"
    );
    assert_eq!(world.rail.all_executions(), before);
    let other = Box::pin(pays_under(&world, &mut shop, &mut payer, &key, "2")).await;
    assert!(
        matches!(other.outcome, Ok(PayOutcome::Paid { .. })),
        "{other:?}"
    );
    assert_eq!(used(&mut payer, &key).await, ("9".into(), 0));

    // The ledger holds the failure, which outlives the claim.
    world.clock.advance_ms(32 * 24 * HOUR_MS);
    Box::pin(payer.receive(None)).await.unwrap();
    assert_eq!(
        claimed_and_recorded(&mut payer, &obligation).await,
        FAILED_ALONE
    );
    assert_eq!(used(&mut payer, &key).await, ("9".into(), 0));

    world.rail.settle(&theirs, false);
    world.rail.remember_history(&theirs);
    assert_eq!(used(&mut payer, &key).await, ("2".into(), 1));
}

/// The ledger entry holds `failed`, its claim gone.
pub(super) const FAILED_ALONE: (bool, Option<EntryOutcome>) = (false, Some(EntryOutcome::Failed));

/// Whether the Dispatch still holds the claim at `obligation`, and the outcome the ledger
/// records for it.
pub(super) async fn claimed_and_recorded(
    payer: &mut Paykit,
    obligation: &[u8; 32],
) -> (bool, Option<EntryOutcome>) {
    let claim = payer.app_mut().read_claim(obligation).await.unwrap();
    let ledger = only_ledger(payer).await.0;
    let entry = ledger.entries.iter().find(|e| e.obligation == *obligation);
    (claim.is_some(), entry.unwrap().outcome)
}

/// A payment the method refused before it submitted anything stays in the ledger as `failed`
/// for good, and so does its journal entry, past the time other entries are pruned: the
/// method's silence about it still releases it (Paykit spec 8.3, Own lookups outside a
/// restore).
#[tokio::test]
async fn test_allowance_own_lookups_release_an_own_attempt_past_its_claim() {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
    world.rail.set_history_payer(shop.identity());
    world.rail.next(Behaviour::Refuse);
    let failed = Box::pin(pays_under(&world, &mut shop, &mut payer, &key, "5"))
        .await
        .outcome
        .unwrap();
    let PayOutcome::Failed { attempt_id, .. } = failed else {
        panic!("{failed:?}");
    };
    assert_eq!(used(&mut payer, &key).await, ("0".into(), 1));

    world.clock.advance_ms(32 * 24 * HOUR_MS);
    Box::pin(payer.receive(None)).await.unwrap();
    Box::pin(payer.resume_payments()).await.unwrap();
    let entry = crate::local_state::journal(&attempt_id);
    assert!(crate::local_state::held(&payer, &entry).await.is_some());
    assert_eq!(used(&mut payer, &key).await, ("0".into(), 1));
}

/// The journal entry a backup brings back of a payment that ended unpaid under an Allowance
/// releases nothing, whatever the method answers, so it goes with the other entries past
/// their claim (Paykit spec 8.3, Own lookups outside a restore).
#[tokio::test]
async fn test_allowance_own_lookups_prune_a_restored_attempt_past_its_claim() {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
    world.rail.set_history_payer(payer.identity());
    world.rail.next(Behaviour::Refuse);
    let failed = Box::pin(pays_under(&world, &mut shop, &mut payer, &key, "5"))
        .await
        .outcome
        .unwrap();
    let PayOutcome::Failed { attempt_id, .. } = failed else {
        panic!("{failed:?}");
    };
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    let mut restored = Box::pin(restored_on_a_new_device(&world, &backup)).await;
    let entry = crate::local_state::journal(&attempt_id);
    assert!(crate::local_state::held(&restored, &entry).await.is_some());

    world.clock.advance_ms(32 * 24 * HOUR_MS);
    Box::pin(restored.receive(None)).await.unwrap();
    Box::pin(restored.resume_payments()).await.unwrap();
    assert!(crate::local_state::held(&restored, &entry).await.is_none());
    // The complete history, not the entry, releases it.
    assert_eq!(used(&mut restored, &key).await, ("0".into(), 1));
}

/// A payment still waiting before its handoff when its claim was gone was never handed off,
/// while the ledger still lists it: its journal entry stays past the time other entries are
/// pruned, so the method's silence about it releases it (Paykit spec 8.3, Own lookups outside
/// a restore; 7.2, Waiting before the handoff).
#[tokio::test]
async fn test_allowance_own_lookups_release_an_attempt_abandoned_past_its_claim() {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
    world.rail.set_history_payer(shop.identity());
    let request = Box::pin(request_from(
        &mut shop,
        payer.identity(),
        draft("5", world.clock.now_ms()),
    ))
    .await;
    Box::pin(payer.receive(None)).await.unwrap();
    let waiting = Box::pin(payer.pay_under_allowance_staged(
        &request,
        &key,
        |_ctx| async { ExecutorDecision::Allow(ExecutorPayOptions::default()) },
        |_staged| async { CommitOutcome::Pending },
    ))
    .await
    .outcome
    .unwrap();
    let PayOutcome::Pending { attempt_id, .. } = waiting else {
        panic!("{waiting:?}");
    };

    // Another installation writes it failed on the claim, since the method doesn't know it, so
    // the claim goes 30 days after its deadline.
    let obligation = only_ledger(&payer).await.0.entries[0].obligation;
    let backup = Box::pin(payer.backup()).await.unwrap();
    let mut other = Box::pin(restored_on_a_new_device(&world, &backup)).await;
    let claim = other.app_mut().read_claim(&obligation).await;
    let claim = claim.unwrap().unwrap().view;
    let written = claim.attempt(&attempt_id.to_bytes()).unwrap();
    assert_eq!(written.outcome, Outcome::Failed);
    Box::pin(share_keys(&mut payer, &other)).await;
    drop(other);
    Box::pin(finish_listing(&mut payer)).await;

    world.clock.advance_ms(32 * 24 * HOUR_MS);
    Box::pin(finish_listing(&mut payer)).await;
    let ended = Box::pin(payer.fail_staged_attempt(attempt_id, "not funded".into()))
        .await
        .unwrap();
    assert!(matches!(ended, PayOutcome::Failed { .. }), "{ended:?}");
    Box::pin(payer.receive(None)).await.unwrap();
    Box::pin(payer.resume_payments()).await.unwrap();
    let listed = only_ledger(&payer).await.0;
    assert_eq!(listed.entries[0].attempt_id, attempt_id);
    assert!(world.rail.all_executions().is_empty());
    assert_eq!(used(&mut payer, &key).await, ("0".into(), 1));
    let entry = crate::local_state::held(&payer, &crate::local_state::journal(&attempt_id)).await;
    let entry: Value = serde_json::from_slice(&entry.unwrap()).unwrap();
    assert_eq!(entry["d"]["stage"], "abandoned");
}
