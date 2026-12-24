//! What an app keeps of a claim it saw SETTLED outlasts the client's evidence of it, which no
//! restore brings back. It says which service showed the claim, so whether one that shows it
//! free, or shows nothing, went back on it (Paykit spec 7.2, Kept proofs; Pubky Dispatch spec
//! 10.1, 12.6).

use std::sync::Arc;

use paykit_sdk::{PayOptions, Paykit, PaykitBackup, PaykitConfig, PaykitError, Rail, Refusal};
use pubky_dispatch_client::app::{Alarm, AppError, ClaimOp};
use pubky_dispatch_client::error::TransportError;
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_client::testing::{Router, ScriptedDispatch, DISPATCH_ORIGIN};
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport};
use pubky_dispatch_core::claims::{ClaimStatus, RECONCILIATION_MS};

use super::alarm_end::{claim, claim_shown, keeps_a_proof, refused_as_paid, requested, Requested};
use super::{
    declare_loss, declare_second_loss, executions, follow_loss, LATER_SECRET, NEXT_SECRET,
};
use crate::common::{sign_again, store, World};

const PAID: [u8; 16] = [31; 16];
const FAILED: [u8; 16] = [32; 16];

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
    let storage = store();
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

/// A transport to alice's first service gone back to before every claim: it shows none.
struct NoClaims {
    router: Arc<Router>,
    service_secret: [u8; 32],
}

impl Transport for NoClaims {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            let mut response = self.router.send(request.clone()).await?;
            if request.path_and_query.contains("/claims/") && response.status == 200 {
                response.status = 404;
                response.body = br#"{"code":"not_found","message":"none"}"#.to_vec();
                sign_again(self.service_secret, &request, &mut response);
            }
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
