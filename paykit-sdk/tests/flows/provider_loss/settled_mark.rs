//! What an app keeps of a claim it saw SETTLED outlasts the client's evidence of it, which no
//! restore brings back. It says which service showed the claim, so whether one that shows it
//! free, or shows nothing, went back on it (Paykit spec 7.2, Kept proofs; Pubky Dispatch spec
//! 10.1, 12.6).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use paykit_lib::AttemptId;
use paykit_sdk::{
    CommitOutcome, PayOptions, PayOutcome, Paykit, PaykitBackup, PaykitConfig, PaykitError, Rail,
    Refusal,
};
use pubky_dispatch_client::app::{Alarm, AppError, ClaimOp, LocalWrite};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::error::{StoreError, TransportError};
use pubky_dispatch_client::store::{
    AcquireOutcome, CommitOutcome as CommitResult, KeyValue, MemoryStore, StateStore, StoreOwner,
    WriteBatch,
};
use pubky_dispatch_client::testing::{Router, ScriptedDispatch, DISPATCH_ORIGIN};
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport};
use pubky_dispatch_core::claims::{Basis, ClaimStatus, RECONCILIATION_MS};
use pubky_dispatch_core::enc::b64;
use serde_json::json;

use super::alarm_end::{
    claim, claim_shown, keeps_a_proof, refused_as_paid, requested, requested_by, Requested,
};
use super::{
    declare_loss, declare_second_loss, executions, follow_generation, follow_loss, LATER_SECRET,
    NEXT_SECRET,
};
use crate::common::{sign_again, store, FailingRecordReads, World, HOUR_MS};
use crate::receipts::deliver_proved_receipt;

const PAID: [u8; 16] = [31; 16];
const FAILED: [u8; 16] = [32; 16];
const PAID_SINCE: [u8; 16] = [33; 16];

/// A phone on `storage` that saw the claim the wallet settled at alice's first service, with no
/// proof of it, and its backup of then. The tablet holds the request, and never saw its claim.
struct Seen {
    storage: Arc<dyn StateStore>,
    tablet: Paykit,
    phone: Paykit,
    wallet: Paykit,
    asked: Requested,
    before: PaykitBackup,
}

async fn seen_settled(w: &World) -> Seen {
    seen_settled_on(w, store()).await
}

/// [`seen_settled`], the phone on `storage`.
async fn seen_settled_on(w: &World, storage: Arc<dyn StateStore>) -> Seen {
    let mut tablet = w.wallet("tablet").await;
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet_on("phone", Arc::clone(&storage)).await;
    let asked = requested(w, [&mut wallet, &mut phone]).await;
    tablet.receive(None).await.unwrap();
    claim(&mut wallet, asked.attempt(0, PAID)).await;
    claim(&mut wallet, asked.done(1, PAID)).await;
    refused_as_paid(w, &mut phone, &asked.request).await;
    assert!(!keeps_a_proof(&phone, &asked).await);
    let before = phone.backup().await.unwrap();
    Seen {
        storage,
        tablet,
        phone,
        wallet,
        asked,
        before,
    }
}

/// The phone restored from `before` onto `storage`, over `transport`.
async fn restored(
    w: &World,
    before: &PaykitBackup,
    storage: Arc<dyn StateStore>,
    transport: Arc<dyn Transport>,
) -> Paykit {
    let mut env = w.env(&w.alice, storage);
    env.transport = transport;
    let rail = Arc::clone(&w.rail) as Arc<dyn Rail>;
    let restored = Paykit::restore(env, PaykitConfig::default(), before, rail, w.timer());
    Box::pin(restored).await.unwrap()
}

/// A transport to alice's first service gone back to before every claim: it shows none, by
/// itself or in the list.
struct NoClaims {
    router: Arc<Router>,
    service_secret: [u8; 32],
}

impl Transport for NoClaims {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.router.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            let mut response = self.router.send(request.clone()).await?;
            if !request.path_and_query.contains("/claims") || response.status != 200 {
                return Ok(response);
            }
            if request.path_and_query.contains("/claims/") {
                response.status = 404;
                response.body = br#"{"code":"not_found","message":"none"}"#.to_vec();
            } else {
                let mut page: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
                page["claims"] = json!([]);
                response.body = serde_json::to_vec(&page).unwrap();
            }
            sign_again(self.service_secret, &request, &mut response);
            Ok(response)
        })
    }
}

/// Why the app doesn't pay the request of `asked`, past the hold a restore left on it, if any.
/// Nothing is handed to the method.
async fn not_paid(w: &World, app: &mut Paykit, asked: &Requested) -> PaykitError {
    let payment = app.pay_request(&asked.request, PayOptions::default());
    let mut refused = payment.await.outcome.unwrap_err();
    if let Some(Refusal::HeldAfterRestore { held }) = refused.refusal() {
        let confirmed = PayOptions::default().with_possibly_cancelled_confirmed((**held).clone());
        let payment = app.pay_request(&asked.request, confirmed);
        refused = payment.await.outcome.unwrap_err();
    }
    assert_eq!(executions(w), 0);
    refused
}

/// The app refuses the request of `asked` as already paid, with no alarm.
async fn paid_with_no_alarm(w: &World, app: &mut Paykit, asked: &Requested, case: &str) {
    let refused = not_paid(w, app, asked).await;
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::AlreadyPaid),
        "{case}: {refused:?}"
    );
    assert_eq!(app.app().alarm(), None, "{case}");
}

/// The app takes what the service shows of the claim of `asked` for a rollback.
async fn alarmed(w: &World, app: &mut Paykit, asked: &Requested, case: &str) {
    let stopped = not_paid(w, app, asked).await;
    assert!(
        matches!(
            stopped,
            PaykitError::Client(AppError::Alarm(Alarm::ProtocolRollback { .. }))
        ),
        "{case}: {stopped:?}"
    );
}

/// `losses` provider losses of alice's one after the other, 1 or 2, each followed by `apps`.
async fn lose(w: &World, losses: usize, mut apps: Vec<&mut Paykit>) {
    for loss in 0..losses {
        w.clock.advance_ms(60_000);
        match loss {
            0 => declare_loss(w),
            _ => declare_second_loss(w),
        };
        for app in &mut apps {
            follow_loss(app).await;
        }
    }
}

/// `tablet` makes a claim on `asked` that fails, where the service shows none.
async fn failed_attempt(tablet: &mut Paykit, asked: &Requested) {
    claim(tablet, asked.attempt(0, FAILED)).await;
    claim(tablet, ClaimOp::failed(asked.obligation, 1, FAILED)).await;
    assert_eq!(claim_shown(tablet, asked).await.0, ClaimStatus::Free);
}

/// The service after `losses` losses goes back to what it was when it took the account.
fn roll_back(w: &World, losses: usize) {
    let secret = [NEXT_SECRET, LATER_SECRET][losses - 1];
    let lost = losses as u64;
    let key = w.alice.identity().key();
    let clock = Arc::clone(&w.clock);
    let again = ScriptedDispatch::recovering(key, secret, clock, lost + 1, lost).unwrap();
    let doc = w.homeserver.identity_doc(&w.alice_id()).unwrap();
    again.deliver_identity(&doc).unwrap();
    w.router.remove(DISPATCH_ORIGIN);
    w.router.add_dispatch(DISPATCH_ORIGIN, &again);
}

#[tokio::test]
async fn test_settled_mark_from_before_a_loss_raises_no_alarm_after_a_restore() {
    // The wallet is gone with the service, so the next one never held the settled claim, and
    // another app fails an attempt there. The phone goes back to its backup from before the
    // loss, on a fresh store or over the installation that followed the loss: what it kept
    // says the claim was settled at a service lost since, so the free claim is no rollback.
    for losses in [1, 2] {
        for in_place in [false, true] {
            for free in [true, false] {
                let case = format!("{losses} losses, in place: {in_place}, free: {free}");
                let w = World::new();
                let Seen {
                    storage,
                    mut tablet,
                    mut phone,
                    asked,
                    before,
                    ..
                } = seen_settled(&w).await;
                lose(&w, losses, vec![&mut tablet]).await;
                if free {
                    failed_attempt(&mut tablet, &asked).await;
                }
                if in_place {
                    follow_loss(&mut phone).await;
                    paid_with_no_alarm(&w, &mut phone, &asked, &case).await;
                }
                drop(phone);
                let storage = if in_place { storage } else { store() };
                let router = Arc::clone(&w.router);
                let mut phone = restored(&w, &before, storage, router).await;
                follow_loss(&mut phone).await;
                for _ in 0..2 {
                    paid_with_no_alarm(&w, &mut phone, &asked, &case).await;
                }
            }
        }
    }
}

#[tokio::test]
async fn test_settled_mark_of_the_service_followed_raises_the_alarm_after_a_restore_in_place() {
    // The wallet follows the loss last and uploads the settled claim, which the phone's next
    // read of its feed shows it, just as the lost service had. The phone goes back to its
    // backup from before the loss, and the service to before the upload: it shows the claim
    // free where another app then failed an attempt, else none.
    for losses in [1, 2] {
        for free in [true, false] {
            let case = format!("{losses} losses, free: {free}");
            let w = World::new();
            let Seen {
                storage,
                mut tablet,
                mut phone,
                mut wallet,
                asked,
                before,
            } = seen_settled(&w).await;
            lose(&w, losses, vec![&mut phone]).await;
            paid_with_no_alarm(&w, &mut phone, &asked, &case).await;
            follow_loss(&mut wallet).await;
            phone.receive(None).await.unwrap();
            let kept = phone.app().claim_evidence(&asked.obligation).await.unwrap();
            let kept = kept.unwrap();
            assert_eq!(kept.view.status, ClaimStatus::Settled);
            assert!(!kept.view_lost && kept.settled_proof.is_none());
            drop(phone);

            roll_back(&w, losses);
            follow_loss(&mut tablet).await;
            if free {
                failed_attempt(&mut tablet, &asked).await;
            }
            let router = Arc::clone(&w.router);
            let mut phone = restored(&w, &before, storage, router).await;
            follow_loss(&mut phone).await;
            alarmed(&w, &mut phone, &asked, &case).await;
        }
    }
}

#[tokio::test]
async fn test_settled_mark_of_a_receipt_parked_before_a_loss_names_the_service_that_showed_it() {
    // The phone stores bob's receipt while its journal doesn't read, and the service is lost.
    // The wallet uploads its settled claim to the next one, where the phone first reads the
    // claim, as it takes the receipt. The phone goes back to its backup from before the loss,
    // over the same installation, and that service to before the upload: it shows the claim
    // free where another app then failed an attempt, else none.
    for free in [true, false] {
        let case = format!("free: {free}");
        let w = World::new();
        let failing = Arc::new(FailingRecordReads::default());
        let storage = Arc::clone(&failing) as Arc<dyn StateStore>;
        let mut tablet = w.wallet("tablet").await;
        let mut wallet = w.wallet("wallet").await;
        let mut phone = w.wallet_on("phone", Arc::clone(&storage)).await;
        let mut shop = w.shop().await;
        let asked = requested_by(&w, &mut shop, [&mut wallet, &mut phone]).await;
        tablet.receive(None).await.unwrap();
        claim(&mut wallet, asked.attempt(0, PAID)).await;
        claim(&mut wallet, asked.done(1, PAID)).await;
        let before = phone.backup().await.unwrap();
        failing.corrupt_journal(true);
        let paid = AttemptId::from_bytes(PAID);
        deliver_proved_receipt(&w, &mut phone, &shop, &asked.request, paid).await;
        phone.receive(None).await.unwrap();
        assert_eq!(phone.app_mut().parked_entries().await.unwrap().len(), 1);

        w.clock.advance_ms(60_000);
        declare_loss(&w);
        follow_generation(&mut phone).await;
        follow_loss(&mut wallet).await;
        let claim_of = phone.app().claim_evidence(&asked.obligation).await.unwrap();
        assert!(claim_of.is_none(), "{case}: {claim_of:?}");
        failing.corrupt_journal(false);
        phone.receive(None).await.unwrap();
        assert!(phone.app_mut().parked_entries().await.unwrap().is_empty());
        let kept = phone.app().claim_evidence(&asked.obligation).await.unwrap();
        assert_eq!(kept.unwrap().view.status, ClaimStatus::Settled, "{case}");
        drop(phone);

        roll_back(&w, 1);
        follow_loss(&mut tablet).await;
        if free {
            failed_attempt(&mut tablet, &asked).await;
        }
        let router = Arc::clone(&w.router);
        let mut phone = restored(&w, &before, storage, router).await;
        follow_loss(&mut phone).await;
        alarmed(&w, &mut phone, &asked, &case).await;
    }
}

#[tokio::test]
async fn test_settled_mark_claim_missing_at_its_own_service_raises_the_alarm_until_deletable() {
    // No service was lost. The phone restored onto a fresh store keeps no evidence of the
    // claim but what its backup says, and the service shows none: a rollback, until its
    // deadline and the reconciliation window have passed, when it may have deleted the claim
    // (Pubky Dispatch spec 6.3).
    for deletable in [false, true] {
        let w = World::new();
        let Seen {
            phone,
            asked,
            before,
            ..
        } = seen_settled(&w).await;
        drop(phone);
        if deletable {
            w.clock.set_ms(asked.deadline + RECONCILIATION_MS);
        }
        let transport = Arc::new(NoClaims {
            router: Arc::clone(&w.router),
            service_secret: w.alice.identity().service_secret(),
        });
        let mut phone = restored(&w, &before, store(), transport).await;
        phone.receive(None).await.unwrap();
        phone.reconcile().await.unwrap();
        crate::common::FinishRestore::finish_restore(&mut phone)
            .await
            .unwrap();
        if deletable {
            paid_with_no_alarm(&w, &mut phone, &asked, "deletable").await;
        } else {
            alarmed(&w, &mut phone, &asked, "within its retention").await;
        }
    }
}

/// How the phone goes on from a claim the service since the loss showed it settled.
#[derive(Clone, Copy, Debug, PartialEq)]
enum GoesOn {
    AsItIs,
    /// Restored over its installation from its backup of before the loss.
    RestoredInPlace,
    /// Restored onto a fresh store from its backup of then.
    RestoredAfresh,
}

#[tokio::test]
async fn test_settled_mark_deleted_in_its_time_by_the_service_since_a_loss_raises_no_alarm() {
    // The service since the loss showed the phone a settled claim of its own, pinned to an
    // earlier deadline than the lost one's, and deletes it in its time. The lost one's later
    // time doesn't judge it (Pubky Dispatch spec 12.6 step 5): the request stays paid, with
    // no alarm, whether the claim is missing or free after another app's failed attempt.
    for goes_on in [
        GoesOn::AsItIs,
        GoesOn::RestoredInPlace,
        GoesOn::RestoredAfresh,
    ] {
        for free in [false, true] {
            let case = format!("{goes_on:?}, free: {free}");
            let w = World::new();
            let Seen {
                storage,
                mut tablet,
                mut phone,
                asked,
                before,
                ..
            } = seen_settled(&w).await;
            lose(&w, 1, vec![&mut tablet]).await;
            let pinned = w.clock.now_ms() + HOUR_MS;
            let open = ClaimOp::attempt(asked.obligation, 0, PAID_SINCE, 300, Some(pinned));
            claim(&mut tablet, open).await;
            claim(&mut tablet, asked.done(1, PAID_SINCE)).await;
            follow_loss(&mut phone).await;
            paid_with_no_alarm(&w, &mut phone, &asked, &case).await;

            let since = phone.backup().await.unwrap();
            let router = Arc::clone(&w.router);
            let mut phone = match goes_on {
                GoesOn::AsItIs => phone,
                GoesOn::RestoredInPlace => {
                    drop(phone);
                    restored(&w, &before, storage, router).await
                }
                GoesOn::RestoredAfresh => {
                    drop(phone);
                    restored(&w, &since, store(), router).await
                }
            };
            // Past the time of the service followed, and long before the lost one's.
            w.clock.set_ms(pinned + RECONCILIATION_MS + 1_000);
            assert!(w.clock.now_ms() < asked.deadline);
            let read = tablet.app_mut().read_claim(&asked.obligation).await;
            assert_eq!(read.unwrap(), None, "{case}");
            if free {
                failed_attempt(&mut tablet, &asked).await;
            }
            follow_loss(&mut phone).await;
            for _ in 0..2 {
                paid_with_no_alarm(&w, &mut phone, &asked, &case).await;
            }
        }
    }
}

#[tokio::test]
async fn test_settled_mark_first_seen_going_on_with_an_attempt_raises_no_alarm_after_a_loss() {
    // The phone says the wallet's waiting attempt is paid. The wallet first sees that as it
    // resumes the attempt, or as its host ends the wait, and never by its feed. Then the
    // service is lost, and the next shows the claim free after another app's failed attempt,
    // or none: what the wallet kept of the claim names the lost service, so that is no
    // rollback, and nothing is paid again, by the wallet or by its backup of before the loss.
    for fund in [false, true] {
        for restores in [false, true] {
            for free in [false, true] {
                let case = format!("fund: {fund}, restores: {restores}, free: {free}");
                first_seen_going_on(fund, restores, free, &case).await;
            }
        }
    }
}

async fn first_seen_going_on(fund: bool, restores: bool, free: bool, case: &str) {
    let w = World::new();
    let mut tablet = w.wallet("tablet").await;
    let mut phone = w.wallet("phone").await;
    let mut wallet = w.wallet("wallet").await;
    let mut asked = requested(&w, [&mut phone, &mut wallet]).await;
    tablet.receive(None).await.unwrap();
    let waits = wallet
        .pay_request_staged(&asked.request, PayOptions::default(), |_staged| async {
            CommitOutcome::Pending
        })
        .await;
    let attempt = waits.outcome.unwrap().attempt_id();
    // Past the attempt's `orphan_after`.
    w.clock.advance_ms(24 * HOUR_MS);
    let read = phone.app_mut().read_claim(&asked.obligation).await;
    let view = read.unwrap().expect("the claim").view;
    // Every app pins the deadline the wallet did.
    asked.deadline = view.deadline.expect("its deadline");
    let id = attempt.to_bytes();
    let paid = ClaimOp::done(asked.obligation, view.step, id, Basis::Reconcile, None);
    claim(&mut phone, paid.unwrap()).await;
    if fund {
        let ended = wallet.fund_staged_attempt(attempt).await.unwrap();
        assert!(matches!(ended, PayOutcome::Resolved { .. }), "{ended:?}");
    } else {
        wallet.resume_payments().await.unwrap();
    }
    assert!(!keeps_a_proof(&wallet, &asked).await);
    let before = wallet.backup().await.unwrap();
    // The tablet takes the record as the wallet left it to the next service, and has nothing
    // of the claim.
    let record = crate::outcome_record::payer_record(&asked.request);
    tablet.app_mut().read_record(&record).await.unwrap();

    lose(&w, 1, vec![&mut tablet]).await;
    if free {
        failed_attempt(&mut tablet, &asked).await;
    }
    if restores {
        drop(wallet);
        wallet = restored(&w, &before, store(), Arc::clone(&w.router) as _).await;
    }
    follow_loss(&mut wallet).await;
    for _ in 0..2 {
        paid_with_no_alarm(&w, &mut wallet, &asked, case).await;
    }
}

/// A store that counts the reads of Paykit's settled marks.
#[derive(Default)]
struct MarkReads {
    inner: MemoryStore,
    reads: AtomicUsize,
}

impl MarkReads {
    fn count(&self, key: &[u8]) {
        if key.starts_with(b"p/paykit/so/") {
            self.reads.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// The reads since the last call.
    fn taken(&self) -> usize {
        self.reads.swap(0, Ordering::SeqCst)
    }
}

impl StateStore for MarkReads {
    fn get(&self, ns: &str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.count(key);
        self.inner.get(ns, key)
    }

    fn scan(
        &self,
        ns: &str,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: u32,
    ) -> Result<Vec<KeyValue>, StoreError> {
        self.count(prefix);
        self.inner.scan(ns, prefix, after, limit)
    }

    fn commit(&self, batch: WriteBatch) -> Result<(), StoreError> {
        self.inner.commit(batch)
    }

    fn acquire(&self, ns: &str, owner: StoreOwner) -> Result<AcquireOutcome, StoreError> {
        self.inner.acquire(ns, owner)
    }

    fn commit_if(
        &self,
        ns: &str,
        owner: StoreOwner,
        batch: WriteBatch,
    ) -> Result<CommitResult, StoreError> {
        self.inner.commit_if(ns, owner, batch)
    }
}

/// The app keeps marks of `count` more obligations settled at alice's first service.
async fn more_marks(app: &mut Paykit, count: u8) {
    let mark = json!({ "v": 11, "d": { "deletable_from_ms": { "1": u64::MAX } } });
    let mark = serde_json::to_vec(&mark).unwrap();
    let writes: Vec<_> = (0..count)
        .map(|n| LocalWrite::Put {
            key: format!("so/{}", b64(&[n; 32])).into_bytes(),
            value: mark.clone(),
        })
        .collect();
    app.app_mut()
        .protocol_commit("paykit", &writes)
        .await
        .unwrap();
}

#[tokio::test]
async fn test_settled_mark_reads_after_a_loss_end_once_no_mark_waits_for_a_sight_of_its_claim() {
    // After a loss each read of the feed looks at the marks for what a service since showed,
    // while the client keeps the lost one's view of a settled claim. Once the wallet uploaded
    // that claim, no read looks at them again, however many there are, until a newer loss.
    let w = World::new();
    let storage = Arc::new(MarkReads::default());
    let shared = Arc::clone(&storage) as Arc<dyn StateStore>;
    let Seen {
        mut phone,
        mut wallet,
        asked,
        ..
    } = seen_settled_on(&w, shared).await;
    more_marks(&mut phone, 200).await;
    storage.taken();
    phone.receive(None).await.unwrap();
    assert_eq!(storage.taken(), 0, "with no loss");

    lose(&w, 1, vec![&mut phone]).await;
    storage.taken();
    phone.receive(None).await.unwrap();
    assert!(storage.taken() > 0, "a mark waits");
    follow_loss(&mut wallet).await;
    phone.receive(None).await.unwrap();
    assert!(storage.taken() > 0, "the claim is uploaded");
    for _ in 0..3 {
        phone.receive(None).await.unwrap();
        assert_eq!(storage.taken(), 0, "no mark waits");
    }

    w.clock.advance_ms(60_000);
    declare_second_loss(&w);
    follow_loss(&mut phone).await;
    storage.taken();
    phone.receive(None).await.unwrap();
    assert!(storage.taken() > 0, "a mark waits after the second loss");
    paid_with_no_alarm(&w, &mut phone, &asked, "after the second loss").await;
}
