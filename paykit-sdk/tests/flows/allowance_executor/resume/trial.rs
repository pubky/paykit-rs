//! The read of the checkpoint a resume confirmation would keep, beside a complete history
//! (Paykit spec 8.3, Resuming on confirmation): it judges by the rule every later read
//! judges by, keeps no judgement, and is read at the same head and service time as the offer.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use paykit_sdk::{AllowanceResume, Paykit, ResumeOutcome, ResumeUnavailable};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::transport::Transport;

use super::{
    assert_held_for_resume, assert_pays_under, finish_restored_reconciliation, first_grant_in,
    lifetime, not_offered, obligation_of, offered, paid_and_open, restore_funded_wallet,
    restored_from, restored_with_offer, shown_resume_needed, terms, terms_with,
};
use crate::common::{share_keys, store, World};

/// A transport that, once armed, holds the next `GET` whose path holds a part it was given
/// until it is released; every request goes through the world's router.
struct HoldRead {
    inner: Arc<dyn Transport>,
    armed: Mutex<Option<String>>,
    waiting: AtomicBool,
    released: AtomicBool,
    wakers: Mutex<Vec<std::task::Waker>>,
}

impl HoldRead {
    fn new(world: &World) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::clone(&world.router) as Arc<dyn Transport>,
            armed: Mutex::new(None),
            waiting: AtomicBool::new(false),
            released: AtomicBool::new(false),
            wakers: Mutex::new(Vec::new()),
        })
    }

    /// Hold the next `GET` whose path holds `part`.
    fn arm(&self, part: &str) {
        *self.armed.lock().unwrap() = Some(part.to_owned());
    }

    /// Whether a held read is waiting.
    fn waiting(&self) -> bool {
        self.waiting.load(Ordering::SeqCst)
    }

    /// Let the held read go on.
    fn release(&self) {
        self.released.store(true, Ordering::SeqCst);
        for waker in self.wakers.lock().unwrap().drain(..) {
            waker.wake();
        }
    }
}

impl Transport for HoldRead {
    fn sleep(&self, ms: u64) -> pubky_dispatch_client::transport::BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(
        &self,
        request: pubky_dispatch_client::transport::Request,
    ) -> pubky_dispatch_client::transport::BoxFuture<
        '_,
        Result<
            pubky_dispatch_client::transport::Response,
            pubky_dispatch_client::error::TransportError,
        >,
    > {
        let held = {
            let mut armed = self.armed.lock().unwrap();
            let due = request.method == "GET"
                && armed
                    .as_ref()
                    .is_some_and(|part| request.path_and_query.contains(part.as_str()));
            if due {
                armed.take();
            }
            due
        };
        Box::pin(async move {
            if held {
                self.waiting.store(true, Ordering::SeqCst);
                std::future::poll_fn(|cx| {
                    if self.released.load(Ordering::SeqCst) {
                        std::task::Poll::Ready(())
                    } else {
                        self.wakers.lock().unwrap().push(cx.waker().clone());
                        std::task::Poll::Pending
                    }
                })
                .await;
            }
            self.inner.send(request).await
        })
    }
}

/// A wallet restored from `backup` into a new store whose requests go through `transport`,
/// its reconciliation after the restore finished.
async fn restored_through(
    world: &World,
    backup: &paykit_sdk::PaykitBackup,
    transport: Arc<dyn Transport>,
) -> Paykit {
    Box::pin(restored_through_on(world, backup, transport, store())).await
}

/// [`restored_through`], into `into`.
async fn restored_through_on(
    world: &World,
    backup: &paykit_sdk::PaykitBackup,
    transport: Arc<dyn Transport>,
    into: Arc<dyn pubky_dispatch_client::store::StateStore>,
) -> Paykit {
    let mut env = world.env(&world.alice, into);
    env.transport = transport;
    let mut wallet = Box::pin(Paykit::restore(
        env,
        paykit_sdk::PaykitConfig::default(),
        backup,
        Arc::clone(&world.rail) as Arc<dyn paykit_sdk::Rail>,
        world.timer(),
    ))
    .await
    .unwrap();
    Box::pin(crate::common::finish_listing(&mut wallet)).await;
    Box::pin(finish_restored_reconciliation(&mut wallet)).await;
    wallet
}

/// Everything Paykit keeps in `app`'s local state, by key.
async fn kept_state(app: &Paykit) -> std::collections::BTreeMap<String, Vec<u8>> {
    app.app()
        .protocol_scan("paykit", b"")
        .await
        .unwrap()
        .into_iter()
        .map(|(key, value)| (String::from_utf8_lossy(&key).into_owned(), value))
        .collect()
}

/// The keys whose value differs between two of [`kept_state`]'s answers.
fn changed(
    before: &std::collections::BTreeMap<String, Vec<u8>>,
    after: &std::collections::BTreeMap<String, Vec<u8>>,
) -> Vec<String> {
    before
        .keys()
        .chain(after.keys())
        .filter(|key| before.get(*key) != after.get(*key))
        .cloned()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The original installation pays `2` and `3` under the Allowance at `key`: two ledger writes
/// past what a copy restored earlier can follow.
async fn two_payments(world: &World, payer: &mut Paykit, shop: &mut Paykit, key: &[u8; 32]) {
    for amount in ["2", "3"] {
        world.clock.advance_ms(60_001);
        Box::pin(assert_pays_under(world, shop, payer, key, amount)).await;
    }
}

#[tokio::test]
async fn test_allowance_resume_trial_keeps_no_judgement_and_waits_for_the_payer_proofs() {
    // A restore with a complete history resumes as the same executor; the original
    // installation then pays twice, past what this copy can follow, and this copy hasn't
    // received those payments' proofs yet. The read of the checkpoint a confirmation would
    // keep judges as every later read does: a settled payment the payer record doesn't
    // corroborate yet leaves usage unknown, so nothing is offered, and the read keeps only
    // the marks of the two claims it read SETTLED, as any read of a claim does (Paykit spec
    // 7.2, Kept proofs). Once the proofs are received, the offer is made, keeping nothing more,
    // and the read after the confirmation establishes usage (Paykit spec 8.3, Resuming the same
    // executor: "It reconciles each handoff with the ledger and claims using its obligation,
    // attempt, Allowance, asset and transfer amount"; Resuming on confirmation).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    Box::pin(share_keys(&mut payer, &restored)).await;
    assert_eq!(lifetime(&mut restored, &key).await, "7");
    Box::pin(two_payments(&world, &mut payer, &mut shop, &key)).await;
    assert_held_for_resume(&mut restored, &key).await;

    let before = kept_state(&restored).await;
    let first = Box::pin(restored.allowance_resume(&key)).await.unwrap();
    let kept = changed(&before, &kept_state(&restored).await);
    let marks = kept.iter().filter(|key| key.starts_with("so/")).count();
    assert_eq!((kept.len(), marks), (2, 2), "{kept:?}, {first:?}");
    assert_eq!(
        first,
        AllowanceResume::NotOffered(ResumeUnavailable::UsageNotEstablished)
    );

    Box::pin(crate::common::finish_listing(&mut restored)).await;
    let before = kept_state(&restored).await;
    let offer = offered(&mut restored, &key).await;
    assert_eq!(offer.usage.lifetime().as_str(), "12");
    assert_eq!(
        changed(&before, &kept_state(&restored).await),
        Vec::<String>::new()
    );
    assert_eq!(
        Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    assert_eq!(lifetime(&mut restored, &key).await, "12");
    assert!(!shown_resume_needed(&mut restored, &key).await);
}

#[tokio::test]
async fn test_allowance_resume_trial_offers_only_what_the_read_after_the_confirmation_establishes()
{
    // As above: no resume is offered that the read after its confirmation can't establish
    // usage under, so a confirmation never keeps a resume that leaves usage unknown, nor one
    // that the Allowance's own confirmation, which reads that usage, then refuses on a
    // restore that isn't clean. Once the proofs are received, the confirmation resumes and
    // the read after it establishes usage (Paykit spec 8.3, Resuming on confirmation; Ends
    // reach the executor).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    Box::pin(share_keys(&mut payer, &restored)).await;
    assert_eq!(lifetime(&mut restored, &key).await, "7");
    Box::pin(two_payments(&world, &mut payer, &mut shop, &key)).await;
    assert_held_for_resume(&mut restored, &key).await;

    let first = Box::pin(restored.allowance_resume(&key)).await.unwrap();
    if let AllowanceResume::Offered(offer) = &first {
        let outcome =
            Box::pin(restored.confirm_allowance_resume(offer, UserConfirmed::new())).await;
        let usage = Box::pin(restored.reconcile_allowance(&key)).await;
        panic!("offered before the proofs: confirmed {outcome:?}, usage then {usage:?}");
    }
    assert_eq!(
        first,
        AllowanceResume::NotOffered(ResumeUnavailable::UsageNotEstablished)
    );
    Box::pin(crate::common::finish_listing(&mut restored)).await;
    let offer = offered(&mut restored, &key).await;
    assert_eq!(
        Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    assert_eq!(lifetime(&mut restored, &key).await, "12");
}

/// Backups of an executor beside a complete history: one taken while a ledger write it
/// prepared had its answer lost, and a later one whose kept ledger is that write; the
/// installation then paid twice more, and stopped.
async fn backups_around_a_lost_answer() -> (
    World,
    paykit_sdk::PaykitBackup,
    paykit_sdk::PaykitBackup,
    [u8; 32],
) {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    world.clock.advance_ms(60_001);
    let lost = Box::pin(crate::common::request_from(
        &mut shop,
        payer.identity(),
        crate::common::draft("1", world.clock.now_ms()),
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
    Box::pin(two_payments(&world, &mut payer, &mut shop, &key)).await;
    (world, while_lost, later, key)
}

#[tokio::test]
async fn test_allowance_resume_trial_takes_the_preparation_the_confirmation_resolves() {
    // An installation restored from the backup taken while the answer was lost holds that
    // preparation; restored in place from the later backup, the preparation matches the
    // kept version, and the confirmation deletes it in the commit that keeps the ledger
    // shown. Beside a complete history, the read of the checkpoint that commit keeps takes it
    // as resolved, so the resume is offered, and the read after the confirmation establishes
    // usage (Paykit spec 8.3, Resuming on confirmation; Resuming the same executor).
    let (world, while_lost, later, key) = Box::pin(backups_around_a_lost_answer()).await;
    let installed = store();
    let first = Box::pin(super::super::restore_funded_wallet(
        &world,
        installed.clone(),
        &while_lost,
    ))
    .await;
    drop(first);
    let mut restored = Box::pin(super::super::restore_funded_wallet(
        &world, installed, &later,
    ))
    .await;
    Box::pin(finish_restored_reconciliation(&mut restored)).await;
    Box::pin(crate::common::finish_listing(&mut restored)).await;
    let offer = offered(&mut restored, &key).await;
    assert_eq!(
        Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    assert_eq!(
        lifetime(&mut restored, &key).await,
        offer.usage.lifetime().as_str()
    );
}

#[tokio::test]
async fn test_allowance_resume_trial_still_refuses_an_unmatched_preparation() {
    // Restored into a fresh store from the backup taken while the answer was lost, the
    // preparation matches no version the read sees and the confirmation doesn't resolve it:
    // usage stays unknown beside a complete history, and nothing is offered (Paykit spec 8.3,
    // Resuming the same executor).
    let (world, while_lost, _, key) = Box::pin(backups_around_a_lost_answer()).await;
    let mut restored = Box::pin(restored_from(&world, &while_lost)).await;
    Box::pin(crate::common::finish_listing(&mut restored)).await;
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::UsageNotEstablished
    );
}

/// A restored executor, behind two ledger writes beside a complete history, whose requests
/// go through `hold`, with its resume offered, under `terms`.
async fn offered_through(
    terms: paykit_lib::allowances::AllowanceTerms,
) -> (
    World,
    Paykit,
    Paykit,
    Arc<HoldRead>,
    [u8; 32],
    paykit_sdk::AllowanceResumeOffer,
) {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms)).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    Box::pin(two_payments(&world, &mut payer, &mut shop, &key)).await;
    let hold = HoldRead::new(&world);
    let mut restored = Box::pin(restored_through(
        &world,
        &backup,
        Arc::clone(&hold) as Arc<dyn Transport>,
    ))
    .await;
    Box::pin(crate::common::finish_listing(&mut restored)).await;
    let offer = offered(&mut restored, &key).await;
    assert_eq!(offer.usage.lifetime().as_str(), "12");
    (world, payer, restored, hold, key, offer)
}

/// Confirm `offer` on `restored` with its first claim read held while `land` runs.
async fn confirm_with_a_change_during_the_trial<L: std::future::Future<Output = ()>>(
    restored: &mut Paykit,
    hold: &HoldRead,
    offer: &paykit_sdk::AllowanceResumeOffer,
    land: impl FnOnce() -> L,
) -> paykit_sdk::Result<ResumeOutcome> {
    hold.arm("/claims/");
    let confirm = Box::pin(restored.confirm_allowance_resume(offer, UserConfirmed::new()));
    let during = async {
        while !hold.waiting() {
            tokio::task::yield_now().await;
        }
        land().await;
        hold.release();
    };
    let (outcome, ()) = tokio::join!(confirm, during);
    outcome
}

#[tokio::test]
async fn test_allowance_resume_refuses_terms_that_expire_while_its_trial_reads() {
    // `expires_at` passes while the read of the checkpoint the confirmation would keep reads
    // claims: the window is judged at the service time after the last read, so the
    // confirmation is refused (Paykit spec 8.3, Resuming on confirmation: "only while the
    // Allowance is active").
    let ends = World::new().clock.now_ms() + 2 * 3_600_000;
    let (world, _payer, mut restored, hold, key, offer) =
        Box::pin(offered_through(terms_with(serde_json::json!({
            "expires_at": paykit_lib::allowances::TermsTime::new(ends).as_str()
        }))))
        .await;
    let outcome = confirm_with_a_change_during_the_trial(&mut restored, &hold, &offer, || async {
        world.clock.set_ms(ends + 1);
    })
    .await;
    assert_eq!(
        outcome.unwrap(),
        ResumeOutcome::Changed(AllowanceResume::NotOffered(ResumeUnavailable::Inactive))
    );
    assert!(restored.allowance(&key).await.unwrap().resume_needed);
}

#[tokio::test]
async fn test_allowance_resume_refuses_figures_that_change_while_its_trial_reads() {
    // A day passes while the read of the checkpoint the confirmation would keep reads claims:
    // the rolling window the user saw figures for has moved, so the figures are taken at the
    // service time after the last read, and the confirmation is refused with the new offer,
    // nothing kept (Paykit spec 8.3, Resuming on confirmation: "it refuses and shows the new
    // figures").
    let daily = terms_with(serde_json::json!({
        "period_limits": [{
            "amount_limit": "50",
            "payment_count_limit": null,
            "period": {"kind": "rolling", "every": 1, "unit": "day"},
        }],
    }));
    let (world, _payer, mut restored, hold, key, offer) = Box::pin(offered_through(daily)).await;
    assert_eq!(offer.usage.periods()[0].amount().as_str(), "12");
    let outcome = confirm_with_a_change_during_the_trial(&mut restored, &hold, &offer, || async {
        world.clock.advance_ms(24 * 60 * 60_000 + 120_000);
    })
    .await;
    let Ok(ResumeOutcome::Changed(AllowanceResume::Offered(now))) = &outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(now.usage.periods()[0].amount().as_str(), "0");
    assert!(restored.allowance(&key).await.unwrap().resume_needed);
}

#[tokio::test]
async fn test_allowance_resume_confirms_when_nothing_changes_during_its_trial() {
    // The same confirmation with nothing landing while its trial reads: it resumes, and the
    // read after it establishes the usage confirmed (Paykit spec 8.3, Resuming on
    // confirmation).
    let (_world, _payer, mut restored, hold, key, offer) = Box::pin(offered_through(terms())).await;
    let outcome =
        confirm_with_a_change_during_the_trial(&mut restored, &hold, &offer, || async {}).await;
    assert_eq!(outcome.unwrap(), ResumeOutcome::Resumed);
    assert_eq!(lifetime(&mut restored, &key).await, "12");
}

#[tokio::test]
async fn test_allowance_resume_refuses_an_end_that_lands_while_its_trial_reads() {
    // The original installation ends the Allowance while the read of the checkpoint the
    // confirmation would keep reads claims: the Allowance record changed during the read, so
    // it is read again at one head, and the end refuses the confirmation (Paykit spec 8.3,
    // Resuming on confirmation: "if either write changed ... it refuses").
    let (_world, mut payer, mut restored, hold, key, offer) =
        Box::pin(offered_through(terms())).await;
    let outcome = confirm_with_a_change_during_the_trial(&mut restored, &hold, &offer, || async {
        Box::pin(payer.end_allowance(&key)).await.unwrap();
    })
    .await;
    assert!(
        matches!(
            outcome,
            Ok(ResumeOutcome::Changed(AllowanceResume::NotOffered(
                ResumeUnavailable::GrantChanged | ResumeUnavailable::Inactive
            )))
        ),
        "{outcome:?}"
    );
}

/// An open attempt a confirmed resume counted spent, failed by the installation that opened
/// it, which writes that failure into the ledger as a direct successor; the restored
/// executor then reads with the claim unreachable for `reads` reads. Every read counts 12,
/// and the obligation is never paid automatically.
async fn counted_failure_read_without_its_claim(reads: usize) {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    let (open, request) = Box::pin(paid_and_open(&world, &mut payer, &mut shop, &key)).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    world.rail.set_history_payer(shop.identity());
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    let offer = offered(&mut restored, &key).await;
    assert_eq!(
        Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    let obligation = obligation_of(&restored, &open).await;
    world.rail.settle(&open, false);
    Box::pin(payer.resume_payments()).await.unwrap();
    drop(payer);
    let mut counted = Vec::new();
    for read in 0..2 {
        if read < reads {
            for _ in 0..3 {
                world.alice.dispatch().fail_next(
                    pubky_dispatch_client::testing::Fault::Unreachable {
                        path: format!("/claims/{}", pubky_dispatch_core::enc::b64(&obligation)),
                        after: 0,
                    },
                );
            }
        }
        counted.push(
            Box::pin(restored.reconcile_allowance(&key))
                .await
                .unwrap()
                .map(|usage| usage.lifetime().as_str().to_string()),
        );
    }
    // Counted spent, never released: 7 paid and the counted 5.
    assert_eq!(
        counted,
        vec![Some("12".to_string()), Some("12".to_string())]
    );
    let (ledger, _) = super::super::only_ledger(&restored).await;
    let entry = ledger.entries.iter().find(|e| e.attempt_id == open);
    assert_eq!(
        entry.and_then(|e| e.outcome),
        Some(paykit_lib::allowances::EntryOutcome::Failed),
        "{ledger:?}"
    );
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::NotHeld
    );
    // Further reads take any unreachable answer left, and count the same.
    for _ in 0..6 {
        assert_eq!(
            Box::pin(restored.reconcile_allowance(&key))
                .await
                .unwrap()
                .map(|usage| usage.lifetime().as_str().to_string()),
            counted[0]
        );
    }
    Box::pin(super::assert_paid_only_by_hand(
        &world,
        &mut restored,
        &request,
        &key,
    ))
    .await;
}

#[tokio::test]
async fn test_allowance_resume_counted_failure_read_while_its_claim_is_unreachable() {
    // The failure is written for an attempt the confirmation counted spent for good, whose
    // claim can't be reached: the attempt stays counted spent whatever becomes of its claim,
    // so the direct successor is accepted, and usage still counts it, never released (Paykit
    // spec 8.3, Resuming on confirmation: "counted spent for good ... whether or not its claim
    // is still there").
    Box::pin(counted_failure_read_without_its_claim(2)).await;
}

#[tokio::test]
async fn test_allowance_resume_counted_failure_read_with_its_claim() {
    // The same failure read while its claim is reached: counted spent all the same (Paykit
    // spec 8.3, Resuming on confirmation).
    Box::pin(counted_failure_read_without_its_claim(0)).await;
}

#[tokio::test]
async fn test_allowance_resume_needed_shown_once_an_offer_read_finds_the_confirmation_behind() {
    // A resume is confirmed; the other installation then moves the ledger more than one write
    // past it, and the host asks for the resume directly, before any other read: the offer
    // read finds the confirmation no longer continues, so both views name a resume needed
    // (Paykit spec 8.3, Resuming on confirmation).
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
    Box::pin(two_payments(&world, &mut payer, &mut shop, &key)).await;
    world.rail.set_history_payer(shop.identity());
    assert_eq!(
        offered(&mut restored, &key).await.usage.lifetime().as_str(),
        "12"
    );
    assert!(shown_resume_needed(&mut restored, &key).await);
}

#[tokio::test]
async fn test_allowance_resume_needed_not_shown_while_the_confirmation_continues() {
    // The confirmation followed by one own write it can follow: the offer read answers
    // `NotHeld`, and neither view names a resume needed (Paykit spec 8.3, Resuming on
    // confirmation).
    let (world, _payer, mut shop, mut restored, key) =
        Box::pin(restored_with_offer(Some("7"))).await;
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
        "2",
    ))
    .await;
    assert_eq!(
        not_offered(&mut restored, &key).await,
        ResumeUnavailable::NotHeld
    );
    assert!(!shown_resume_needed(&mut restored, &key).await);
}

#[tokio::test]
async fn test_allowance_resume_counted_failure_read_once_its_claim_is_deleted() {
    // An open attempt of an undated request, counted spent by a confirmed resume, failed by
    // the installation that opened it, which writes that failure into the ledger as a direct
    // successor. The claim, pinned to no deadline, is then deleted by the service. The
    // attempt stays counted spent whether or not its claim is still there: the read accepts
    // the successor and counts it, nothing reaches the method, and the obligation is never
    // paid automatically (Paykit spec 8.3, Resuming on confirmation).
    use crate::common::HOUR_MS;
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    world.clock.advance_ms(60_001);
    let mut endpoints = std::collections::BTreeMap::new();
    endpoints.insert(
        crate::common::endpoint("btc-lightning-bolt11"),
        paykit_lib::PaymentEndpointPayload::new("lnbc1invoice").unwrap(),
    );
    let undated = paykit_sdk::RequestDraft::new(
        crate::common::btc("5"),
        paykit_lib::PaymentReference::new("order-undated").unwrap(),
        paykit_lib::bodies::RequestDestination::Endpoints(endpoints),
    );
    let request = Box::pin(crate::common::request_from(
        &mut shop,
        payer.identity(),
        undated,
    ))
    .await;
    Box::pin(payer.receive(None)).await.unwrap();
    world.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let pending = Box::pin(payer.pay_under_allowance(&request, &key))
        .await
        .outcome
        .unwrap();
    let paykit_sdk::PayOutcome::Pending {
        attempt_id: open, ..
    } = pending
    else {
        panic!("{pending:?}");
    };
    let backup = Box::pin(payer.backup()).await.unwrap();
    world.rail.set_history_payer(shop.identity());
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    let offer = offered(&mut restored, &key).await;
    assert_eq!(offer.usage.lifetime().as_str(), "12");
    assert_eq!(
        Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    let obligation = obligation_of(&restored, &open).await;
    let confirmed = kept_state(&restored).await;
    world.rail.settle(&open, false);
    Box::pin(payer.resume_payments()).await.unwrap();
    let (ledger, _) = super::super::only_ledger(&payer).await;
    assert_eq!(
        ledger
            .entries
            .iter()
            .find(|e| e.attempt_id == open)
            .and_then(|e| e.outcome),
        Some(paykit_lib::allowances::EntryOutcome::Failed),
        "{ledger:?}"
    );
    drop(payer);
    // The restored copy's Dispatch client sees the claim finished, and so may see it go.
    let finished = restored.app_mut().read_claim(&obligation).await.unwrap();
    assert!(finished.is_some());

    // The certificates are renewed halfway, so the apps and the Allowance stay current past
    // the 400 days after which the service deletes a claim pinned to no deadline. The
    // restored copy only reads its own `identity.json` for that, never the Allowance, so
    // its next read of the ledger comes once the claim is gone.
    let start = world.clock.now_ms();
    world.clock.set_ms(start + 200 * 24 * HOUR_MS);
    let scopes = paykit_sdk::AppScopes::new()
        .allowance_execute()
        .build()
        .unwrap();
    let old = restored.app().cert().clone();
    let renewed = crate::certificate::renew_for(
        &world,
        &world.alice,
        "wallet",
        restored.app_id(),
        &scopes,
        1_000,
    );
    crate::certificate::list_for(&world.alice, restored.app_id(), &old, &renewed);
    restored.app_mut().refresh_identity().await.unwrap();
    let scopes = paykit_sdk::AppScopes::new()
        .allowance()
        .request()
        .build()
        .unwrap();
    let old = shop.app().cert().clone();
    let renewed =
        crate::certificate::renew_for(&world, &world.bob, "shop", shop.app_id(), &scopes, 1_000);
    Box::pin(shop.receive(None)).await.unwrap();
    crate::certificate::list_for(&world.bob, shop.app_id(), &old, &renewed);
    Box::pin(shop.receive(None)).await.unwrap();
    world
        .clock
        .set_ms(start + pubky_dispatch_core::claims::MAX_CLAIM_AGE_MS + 24 * HOUR_MS);
    // Gone at the payer's service: an own app that never read it finds none.
    let mut probe = world.wallet("probe").await;
    assert!(probe
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .is_none());
    drop(probe);
    // The restored copy's executor state is still the confirmation's: the ledger write with
    // the failure is first read below, after the claim is gone.
    assert!(!changed(&confirmed, &kept_state(&restored).await)
        .iter()
        .any(|key| key.starts_with("lv/")),);
    let calls = world.rail.all_pay_calls();
    let executions = world.rail.all_executions();
    assert_eq!(lifetime(&mut restored, &key).await, "12");
    assert_eq!(world.rail.all_pay_calls(), calls);
    assert_eq!(world.rail.all_executions(), executions);
    Box::pin(restored.resume_payments()).await.unwrap();
    if let Some(held) = restored.request(&request).await.unwrap().held {
        Box::pin(restored.confirm_possibly_cancelled(&request, &held, UserConfirmed::new()))
            .await
            .unwrap();
    }
    // The request was attempted, and no proof shows it paid: with its claim deleted by age it
    // may already be paid (Paykit spec 7.2, "A claim deleted by age").
    let again = Box::pin(restored.pay_under_allowance(&request, &key)).await;
    assert!(
        matches!(
            again.outcome.as_ref().map_err(|e| e.refusal()),
            Err(Some(paykit_sdk::Refusal::MayBePaid { doubt: Some(doubt), .. }))
                if doubt.claim_deleted_by_age
        ),
        "{again:?}"
    );
    assert_eq!(lifetime(&mut restored, &key).await, "12");
    // Nothing reached the method under any attempt, through the last usage read.
    assert_eq!(world.rail.all_pay_calls(), calls);
    assert_eq!(world.rail.all_executions(), executions);
}

#[tokio::test]
async fn test_allowance_resume_offered_again_once_counted_failures_move_the_ledger_on() {
    // Two attempts a confirmation counted spent fail at the installation that opened them,
    // which writes each failure with its claim, one write each: the confirmation no longer
    // continues, so the next read refuses for a resume, the view shows one needed, and one is
    // offered again with both still counted spent, read while a claim can't be reached
    // (Paykit spec 8.3, Resuming on confirmation).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    let (first, request) = Box::pin(paid_and_open(&world, &mut payer, &mut shop, &key)).await;
    world.clock.advance_ms(60_001);
    let (second, _) = Box::pin(super::open_attempt(
        &world, &mut payer, &mut shop, &key, "3",
    ))
    .await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    world.rail.set_history_payer(shop.identity());
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    let offer = offered(&mut restored, &key).await;
    assert_eq!(offer.usage.lifetime().as_str(), "15");
    assert_eq!(
        Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    let obligation = obligation_of(&restored, &first).await;
    world.rail.settle(&first, false);
    world.rail.settle(&second, false);
    Box::pin(payer.resume_payments()).await.unwrap();
    let (after, _) = super::super::only_ledger(&payer).await;
    for attempt in [first, second] {
        assert_eq!(
            after
                .entries
                .iter()
                .find(|e| e.attempt_id == attempt)
                .and_then(|e| e.outcome),
            Some(paykit_lib::allowances::EntryOutcome::Failed),
            "{after:?}"
        );
    }
    drop(payer);
    for _ in 0..3 {
        world
            .alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                path: format!("/claims/{}", pubky_dispatch_core::enc::b64(&obligation)),
                after: 0,
            });
    }
    assert_held_for_resume(&mut restored, &key).await;
    assert!(restored.allowance(&key).await.unwrap().resume_needed);
    let again = offered(&mut restored, &key).await;
    assert_eq!(again.usage.lifetime().as_str(), "15");
    assert_eq!(
        Box::pin(restored.confirm_allowance_resume(&again, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    assert_eq!(lifetime(&mut restored, &key).await, "15");
    // The counted obligation is never paid automatically, and nothing reaches the method.
    let calls = world.rail.all_pay_calls();
    let executions = world.rail.all_executions();
    let again = Box::pin(restored.pay_under_allowance(&request, &key)).await;
    assert!(again.outcome.is_err(), "{again:?}");
    assert_eq!(world.rail.all_pay_calls(), calls);
    assert_eq!(world.rail.all_executions(), executions);
    assert_eq!(world.rail.pay_calls(&first), 1);
}

/// An executor restored, without a clean restore, from a backup older than a resume another
/// restore of it confirmed and paid under since: its offer also confirms the Allowance. The
/// copy has not run its first reconcile yet, so the payer pass the restore owes is still
/// owed. Returns the world, the copy and the Allowance's key.
async fn restored_unclean_with_the_payer_pass_owed() -> (World, Paykit, [u8; 32]) {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    let (open, _) = Box::pin(paid_and_open(&world, &mut payer, &mut shop, &key)).await;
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
    drop(first);
    let mut restored = Box::pin(super::super::restore_funded_wallet(&world, store(), &older)).await;
    Box::pin(crate::common::finish_listing(&mut restored)).await;
    (world, restored, key)
}

fn payer_pass_owed(result: &paykit_sdk::Result<impl std::fmt::Debug>) -> bool {
    matches!(
        result,
        Err(paykit_sdk::PaykitError::Refused(
            paykit_sdk::Refusal::RecoveryNeeded(paykit_sdk::RecoveryReason::PayerPassOwed)
        ))
    )
}

#[tokio::test]
async fn test_allowance_resume_confirming_the_allowance_waits_for_the_payer_pass() {
    // The offer would also confirm the Allowance, which the payer pass a restore owes
    // refuses from local state: no offer is shown and nothing is kept until the first
    // reconcile has run; then it is offered, and the one confirmation keeps the resume and
    // lifts the Allowance's hold (Paykit spec 8.3, Resuming on confirmation).
    let (_world, mut restored, key) = Box::pin(restored_unclean_with_the_payer_pass_owed()).await;
    let before = kept_state(&restored).await;
    let read = Box::pin(restored.allowance_resume(&key)).await;
    assert!(payer_pass_owed(&read), "{read:?}");
    assert_eq!(
        changed(&before, &kept_state(&restored).await),
        Vec::<String>::new()
    );
    Box::pin(finish_restored_reconciliation(&mut restored)).await;
    let offer = offered(&mut restored, &key).await;
    assert!(offer.confirms_allowance);
    assert_eq!(offer.usage.lifetime().as_str(), "15");
    assert_eq!(
        Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    let shown = restored.allowance(&key).await.unwrap();
    assert!(
        !shown.resume_needed && !shown.confirmation_needed,
        "{shown:?}"
    );
    assert_eq!(lifetime(&mut restored, &key).await, "15");
}

#[tokio::test]
async fn test_allowance_resume_confirmation_refused_before_keeping_while_the_payer_pass_is_owed() {
    // An offer taken once the pass ran, confirmed on a copy whose pass is owed again (a later
    // restore of the same backup): refused before the resume is kept (Paykit spec 8.3).
    let (world, mut restored, key) = Box::pin(restored_unclean_with_the_payer_pass_owed()).await;
    let backup = Box::pin(restored.backup()).await.unwrap();
    Box::pin(finish_restored_reconciliation(&mut restored)).await;
    let offer = offered(&mut restored, &key).await;
    drop(restored);
    let mut again = Box::pin(super::super::restore_funded_wallet(
        &world,
        store(),
        &backup,
    ))
    .await;
    Box::pin(crate::common::finish_listing(&mut again)).await;
    let before = kept_state(&again).await;
    let confirmed = Box::pin(again.confirm_allowance_resume(&offer, UserConfirmed::new())).await;
    assert!(payer_pass_owed(&confirmed), "{confirmed:?}");
    assert_eq!(
        changed(&before, &kept_state(&again).await),
        Vec::<String>::new()
    );
    let shown = again.allowance(&key).await.unwrap();
    assert!(shown.resume_needed, "{shown:?}");
}

#[tokio::test]
async fn test_allowance_resume_kept_when_the_allowance_confirmation_fails_after_it() {
    // A read the Allowance's own confirmation makes fails after the resume is kept, which no
    // check before can rule out: each record read in turn is made to fail. Before the resume
    // is kept a failure keeps nothing; after it the resume stays kept, the view shows the
    // Allowance's confirmation still needed and no resume needed, a resume is no longer
    // offered, and the executor's confirmation lifts the hold, with the same figures (Paykit
    // spec 8.3, Resuming on confirmation).
    let mut after_keeping = 0;
    for reads in 0.. {
        assert!(
            reads < 40,
            "no record read failed after the resume was kept"
        );
        let (world, mut restored, key) =
            Box::pin(restored_unclean_with_the_payer_pass_owed()).await;
        Box::pin(finish_restored_reconciliation(&mut restored)).await;
        let offer = offered(&mut restored, &key).await;
        let before = kept_state(&restored).await;
        world
            .alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                path: "/records/".into(),
                after: reads,
            });
        let confirmed =
            Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new())).await;
        let kept = changed(&before, &kept_state(&restored).await)
            .iter()
            .any(|key| key.starts_with("lv/"));
        match confirmed {
            Ok(ResumeOutcome::Resumed) => {
                // Every read went through: the fault is left unused.
                assert!(after_keeping > 0, "no read after the resume was kept");
                break;
            }
            Ok(other) => panic!("{other:?}"),
            Err(error) if !kept => {
                assert!(
                    after_keeping == 0,
                    "{error:?} before keeping, after a later read"
                );
            }
            Err(_) => {
                after_keeping += 1;
                let shown = restored.allowance(&key).await.unwrap();
                assert!(
                    !shown.resume_needed && shown.confirmation_needed,
                    "{shown:?}"
                );
                assert_eq!(
                    not_offered(&mut restored, &key).await,
                    ResumeUnavailable::NotHeld
                );
                Box::pin(restored.confirm_allowance_executor(&shown.hold, UserConfirmed::new()))
                    .await
                    .unwrap();
                let shown = restored.allowance(&key).await.unwrap();
                assert!(
                    !shown.resume_needed && !shown.confirmation_needed,
                    "{shown:?}"
                );
                assert_eq!(lifetime(&mut restored, &key).await, "15");
            }
        }
    }
}

#[tokio::test]
async fn test_allowance_resume_returns_a_store_failure_of_its_trial_while_the_heads_move() {
    // The store fails a commit the read of the checkpoint the confirmation would keep makes,
    // while an end of the Allowance lands: the failure is the store's, which no later remote
    // state changes, so it is returned as itself rather than read again as a read that
    // moved, and nothing is kept (Paykit spec 8.3, Resuming on confirmation).
    use pubky_dispatch_client::store::{Fault, FaultStore};
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    Box::pin(two_payments(&world, &mut payer, &mut shop, &key)).await;
    let hold = HoldRead::new(&world);
    let fault = Arc::new(FaultStore::new(store(), Fault::None));
    let mut restored = Box::pin(restored_through_on(
        &world,
        &backup,
        Arc::clone(&hold) as Arc<dyn Transport>,
        Arc::clone(&fault) as Arc<dyn pubky_dispatch_client::store::StateStore>,
    ))
    .await;
    Box::pin(crate::common::finish_listing(&mut restored)).await;
    let offer = offered(&mut restored, &key).await;
    let before = kept_state(&restored).await;
    let outcome = confirm_with_a_change_during_the_trial(&mut restored, &hold, &offer, || async {
        Box::pin(payer.end_allowance(&key)).await.unwrap();
        fault.fail_put_once(b"");
    })
    .await;
    assert!(
        matches!(
            outcome,
            Err(paykit_sdk::PaykitError::Client(
                pubky_dispatch_client::app::AppError::Store(_)
            ))
        ),
        "{outcome:?}"
    );
    assert!(!changed(&before, &kept_state(&restored).await)
        .iter()
        .any(|key| key.starts_with("lv/")));
}

#[tokio::test]
async fn test_allowance_resume_confirmation_keeps_the_payment_its_trial_saw_made() {
    // A backup holding a confirmed resume and an attempt it counted spent, restored once
    // the method reported that attempt failed and then paid after all: the read of the
    // checkpoint the confirmation keeps sees it paid in the complete history, and the
    // confirmation keeps that sighting, with the obligation named paid, in the commit that
    // keeps the resume. A payment by hand is refused straight after, once the method no
    // longer knows the attempt (Paykit spec 7.1, No new attempt once paid; 8.3, Resuming on
    // confirmation).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    let (open, request) = Box::pin(paid_and_open(&world, &mut payer, &mut shop, &key)).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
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
    let obligation = obligation_of(&first, &open).await;
    let confirmed = Box::pin(first.backup()).await.unwrap();
    world.rail.set_history_payer(first.identity());
    drop(first);
    world.rail.settle(&open, false);
    world.rail.complete_after_failure(&open);
    let mut restored = Box::pin(restored_from(&world, &confirmed)).await;
    let named = format!("ps/{}", pubky_dispatch_core::enc::b64(&obligation));
    let offer = offered(&mut restored, &key).await;
    assert!(!offer.confirms_allowance);
    assert_eq!(offer.usage.lifetime().as_str(), "12");
    // The offer keeps nothing, and neither does a confirmation of figures that differ from
    // those its own read gives, though that read saw the payment too.
    assert!(!kept_state(&restored).await.contains_key(&named));
    let mut stale = offer.clone();
    stale.confirms_allowance = true;
    let before = kept_state(&restored).await;
    assert!(matches!(
        Box::pin(restored.confirm_allowance_resume(&stale, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Changed(_)
    ));
    assert_eq!(
        changed(&before, &kept_state(&restored).await),
        Vec::<String>::new()
    );
    assert_eq!(
        Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    assert!(kept_state(&restored).await.contains_key(&named));
    world.rail.forget_history(&open);
    let calls = world.rail.all_pay_calls();
    let executions = world.rail.all_executions();
    let by_hand = Box::pin(restored.pay_request(&request, paykit_sdk::PayOptions::default())).await;
    assert!(by_hand.outcome.is_err(), "{by_hand:?}");
    assert_eq!(world.rail.all_pay_calls(), calls);
    assert_eq!(world.rail.all_executions(), executions);
}

#[tokio::test]
async fn test_allowance_resume_needed_shown_when_the_first_reads_span_two_heads() {
    // As above, with an unrelated write landing between the offer read's first two reads,
    // so they span two heads: the final reads agree at one head, and the confirmation found
    // behind ends there, so the first offer already leaves both views naming a resume needed
    // (Paykit spec 8.3, Resuming on confirmation).
    use std::sync::atomic::{AtomicU8, Ordering};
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
    // The history now answers complete for this copy, so the offer read below reads the
    // kept checkpoint too, once the proofs of the payments are received.
    world.rail.set_history_payer(payer.identity());
    Box::pin(two_payments(&world, &mut payer, &mut shop, &key)).await;
    Box::pin(crate::common::finish_listing(&mut restored)).await;
    let step = Arc::new(AtomicU8::new(0));
    let read = paykit_sdk::with_pause_before_last_resume_read(
        step.clone(),
        Box::pin(restored.allowance_resume(&key)),
    );
    let during = async {
        while step.load(Ordering::SeqCst) != 1 {
            tokio::task::yield_now().await;
        }
        let _ = Box::pin(crate::common::request_from(
            &mut shop,
            payer.identity(),
            crate::common::draft("1", world.clock.now_ms()),
        ))
        .await;
        Box::pin(payer.receive(None)).await.unwrap();
        step.store(2, Ordering::SeqCst);
    };
    let (answer, ()) = tokio::join!(read, during);
    let Ok(AllowanceResume::Offered(first)) = answer else {
        panic!("{answer:?}");
    };
    assert_eq!(first.usage.lifetime().as_str(), "12");
    assert!(shown_resume_needed(&mut restored, &key).await);
}

#[tokio::test]
async fn test_allowance_resume_confirmation_keeps_the_doubt_of_an_attempt_past_the_backup() {
    // The original installation leaves an attempt running after this copy was restored, so
    // this copy's journal doesn't hold it. The confirmation keeps the doubt the complete
    // history shows, in the commit that keeps the resume, and keeps no listing, which guards
    // only an entry's repeat (Paykit spec 7.2, "What a restore loses"; 8.3, Pending holds a
    // failure).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    let storage = Arc::new(crate::paid_after_failure::RecordingStore::default());
    let mut restored = Box::pin(restore_funded_wallet(
        &world,
        Arc::clone(&storage) as Arc<dyn pubky_dispatch_client::store::StateStore>,
        &backup,
    ))
    .await;
    Box::pin(finish_restored_reconciliation(&mut restored)).await;
    Box::pin(share_keys(&mut payer, &restored)).await;
    Box::pin(two_payments(&world, &mut payer, &mut shop, &key)).await;
    world.clock.advance_ms(60_001);
    let (open, _) = Box::pin(super::open_attempt(
        &world, &mut payer, &mut shop, &key, "4",
    ))
    .await;
    Box::pin(crate::common::finish_listing(&mut restored)).await;
    let offer = offered(&mut restored, &key).await;
    let facts = format!("jf/{}", open.to_text());
    let before = kept_state(&restored).await.remove(&facts);
    assert_eq!(
        before.map(|f| String::from_utf8_lossy(&f).into_owned()),
        None
    );
    Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
        .await
        .unwrap();
    let kept_with_the_resume = storage
        .batches_putting(&facts)
        .into_iter()
        .next()
        .is_some_and(|keys| keys.iter().any(|key| key.starts_with(b"p/paykit/lv/")));
    assert!(kept_with_the_resume);
    let facts = crate::local_state::held_json(&restored, &facts).await;
    assert!(facts["d"]["running_seen"].is_object(), "{facts}");
    assert_ne!(
        facts["d"]["history_listed"],
        serde_json::json!(true),
        "{facts}"
    );
}

/// A copy under a confirmed resume that hands off an attempt of its own, which the method
/// carries out, once the other installation moved the ledger past that confirmation and the
/// history answers complete for this copy: the attempt and a resume offered again.
async fn listed_own_attempt() -> (
    World,
    Paykit,
    [u8; 32],
    paykit_lib::AttemptId,
    paykit_sdk::AllowanceResumeOffer,
) {
    let (world, mut payer, mut shop, mut restored, key) =
        Box::pin(restored_with_offer(Some("7"))).await;
    let offer = offered(&mut restored, &key).await;
    assert_eq!(
        Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    world.clock.advance_ms(60_001);
    let (own, _) = Box::pin(super::open_attempt(
        &world,
        &mut restored,
        &mut shop,
        &key,
        "4",
    ))
    .await;
    assert_eq!(world.rail.pay_calls(&own), 1);
    world.rail.set_history_payer(payer.identity());
    Box::pin(crate::common::finish_listing(&mut payer)).await;
    let shown = payer.allowance(&key).await.unwrap();
    Box::pin(payer.confirm_allowance_executor(&shown.hold, UserConfirmed::new()))
        .await
        .unwrap();
    Box::pin(two_payments(&world, &mut payer, &mut shop, &key)).await;
    Box::pin(crate::common::finish_listing(&mut restored)).await;
    let again = offered(&mut restored, &key).await;
    assert!(again.confirms_allowance);
    (world, restored, key, own, again)
}

#[tokio::test]
async fn test_allowance_resume_confirmation_keeps_what_its_trial_saw_listed() {
    // The history lists this copy's own attempt: the offer keeps nothing of that, and the
    // confirmation keeps it in the commit that keeps the resume, so when the Allowance's own
    // confirmation then fails, before any later read, and the method gives no word of the
    // attempt, it is never asked of the method again (Paykit spec 7.2, No second execution;
    // 8.3, Resuming on confirmation).
    for reads in 0.. {
        assert!(
            reads < 40,
            "no record read failed after the resume was kept"
        );
        let (world, mut restored, _key, own, again) = Box::pin(listed_own_attempt()).await;
        let facts = format!("jf/{}", own.to_text());
        let listed = |state: &std::collections::BTreeMap<String, Vec<u8>>| {
            state.get(&facts).is_some_and(|value| {
                serde_json::from_slice::<serde_json::Value>(value)
                    .is_ok_and(|facts| facts["d"]["history_listed"] == serde_json::json!(true))
            })
        };
        let before = kept_state(&restored).await;
        assert!(!listed(&before));
        world
            .alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                path: "/records/".into(),
                after: reads,
            });
        let confirmed =
            Box::pin(restored.confirm_allowance_resume(&again, UserConfirmed::new())).await;
        let after = kept_state(&restored).await;
        let kept = changed(&before, &after)
            .iter()
            .any(|key| key.starts_with("lv/"));
        // Before the resume is kept a failure keeps nothing; a read whose failure the
        // confirmation's own reads absorb leaves it confirmed in full.
        if !kept {
            assert!(
                !matches!(confirmed, Ok(ResumeOutcome::Resumed)),
                "{confirmed:?}"
            );
            assert!(!listed(&after));
            continue;
        }
        if confirmed.is_ok() {
            assert!(listed(&after));
            continue;
        }
        assert!(listed(&after));
        world.rail.next_lookups_answer(vec![None, None, None]);
        let calls = world.rail.all_pay_calls();
        let executions = world.rail.all_executions();
        let _ = Box::pin(restored.resume_payments()).await;
        assert_eq!(world.rail.all_pay_calls(), calls);
        assert_eq!(world.rail.all_executions(), executions);
        break;
    }
}

#[tokio::test]
async fn test_allowance_resume_confirmation_names_every_attempt_of_one_obligation_paid() {
    // Two attempts of one request, each reported failed and then paid after all: the restore
    // names the first paid, and the second, which a confirmed resume counted spent, is seen
    // paid only by the read of the checkpoint the next confirmation keeps. That confirmation
    // adds it to the obligation's paid record beside the first (Paykit spec 7.1, No new
    // attempt once paid; 8.3, Resuming on confirmation).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    world.rail.set_history_payer(payer.identity());
    let (one, request) = Box::pin(super::open_attempt(
        &world, &mut payer, &mut shop, &key, "5",
    ))
    .await;
    world.rail.settle(&one, false);
    let _ = Box::pin(payer.resume_payments()).await;
    world.clock.advance_ms(60_001);
    world.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let again = Box::pin(payer.pay_under_allowance(&request, &key)).await;
    let Ok(paykit_sdk::PayOutcome::Pending {
        attempt_id: two, ..
    }) = again.outcome
    else {
        panic!("{again:?}");
    };
    let obligation = obligation_of(&payer, &one).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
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
    world.rail.set_history_payer(first.identity());
    drop(first);
    world.rail.settle(&two, false);
    world.rail.complete_after_failure(&one);
    world.rail.complete_after_failure(&two);
    let mut restored = Box::pin(restored_from(&world, &confirmed)).await;
    let named = format!("ps/{}", pubky_dispatch_core::enc::b64(&obligation));
    assert!(
        !String::from_utf8_lossy(&kept_state(&restored).await[&named]).contains(&two.to_text())
    );
    let offer = offered(&mut restored, &key).await;
    assert_eq!(
        Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap(),
        ResumeOutcome::Resumed
    );
    let state = kept_state(&restored).await;
    let value = String::from_utf8_lossy(state.get(&named).expect("named paid")).to_string();
    assert!(value.contains(&one.to_text()), "{value}");
    assert!(value.contains(&two.to_text()), "{value}");
}
