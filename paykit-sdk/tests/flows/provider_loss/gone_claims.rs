//! A claim that is gone, found deleted in its time or lost with its service: the list, the
//! preview and the payment judge it alike, by the doubt its attempts leave (Paykit spec 7.1,
//! 7.3, 8.1; Dispatch spec 6.3, 12.6).

use std::sync::Arc;

use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    NoticeKind, PayOptions, PayOutcome, Paykit, PaykitError, PaymentDoubt, Refusal, RequestStatus,
};
use pubky_dispatch_client::app::ClaimOp;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::ScriptedDispatch;
use pubky_dispatch_core::claims::{Basis, ClaimStatus, Outcome, RECONCILIATION_MS};
use pubky_dispatch_core::records::RemovedApp;

use super::alarm_end::{claim, claim_shown, requested, Requested};
use super::{declare_loss, executions, follow_loss, kept_over};
use crate::common::{draft, request_from, World, HOUR_MS};

/// The other wallet's attempt.
const ATTEMPT: [u8; 16] = [31; 16];

async fn status(app: &Paykit, asked: &Requested) -> RequestStatus {
    app.request(&asked.request).await.unwrap().status
}

/// Whether the claim the app keeps of `asked` is known to be gone.
async fn gone(app: &Paykit, asked: &Requested) -> bool {
    let kept = app.app().claim_evidence(&asked.obligation).await.unwrap();
    kept.expect("the kept claim").gone
}

/// What the preview of `asked` refuses with.
async fn refused_preview(app: &mut Paykit, asked: &Requested) -> PaykitError {
    let shown = app
        .request_destination_preview(&asked.request, PayOptions::default())
        .await;
    shown.expect_err("a refused preview")
}

/// The doubt `refused` asks the user about.
fn doubt_in(refused: &PaykitError) -> PaymentDoubt {
    match refused.refusal() {
        Some(Refusal::MayBePaid {
            doubt: Some(doubt), ..
        }) => (**doubt).clone(),
        _ => panic!("no doubt to confirm: {refused:?}"),
    }
}

/// The list says the request may be paid. The preview asks about the attempt, with no claim to
/// attempt at, and once the user confirmed that doubt, it and then the payment go through.
async fn paid_on_the_doubt_of_the_preview(w: &World, app: &mut Paykit, asked: &Requested) {
    assert!(gone(app, asked).await);
    assert_eq!(status(app, asked).await, RequestStatus::MayBePaid);
    let doubt = doubt_in(&refused_preview(app, asked).await);
    assert_eq!(doubt.step, None);
    let orphaned: Vec<_> = doubt.orphaned.iter().map(|id| id.to_bytes()).collect();
    assert_eq!(orphaned, [ATTEMPT]);
    assert_eq!(executions(w), 0);
    let confirmed = PayOptions::default().with_may_be_paid_confirmed(doubt);
    let shown = app
        .request_destination_preview(&asked.request, confirmed.clone())
        .await;
    assert!(!shown.unwrap().is_empty());
    let paid = app.pay_request(&asked.request, confirmed).await.outcome;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    assert_eq!(executions(w), 1);
    assert_eq!(app.app().alarm(), None);
}

#[tokio::test]
async fn test_gone_claims_deleted_with_an_attempt_open_is_paid_once_confirmed() {
    // The phone pinned an early deadline and was done, which the wallet, closed meanwhile,
    // never saw. Its next read finds the claim deleted, with the attempt it keeps still open.
    let w = World::new();
    let mut phone = w.wallet("phone").await;
    let mut wallet = w.wallet("wallet").await;
    let asked = requested(&w, [&mut phone, &mut wallet]).await;
    let pinned = w.clock.now_ms() + HOUR_MS;
    let open = ClaimOp::attempt(asked.obligation, 0, ATTEMPT, 300, Some(pinned));
    claim(&mut phone, open).await;
    claim_shown(&mut wallet, &asked).await;
    let refused = refused_preview(&mut wallet, &asked).await;
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::BeingHandledByOtherWallet),
        "{refused:?}"
    );
    let done = ClaimOp::done(asked.obligation, 1, ATTEMPT, Basis::Owner, Some([7; 32])).unwrap();
    claim(&mut phone, done).await;
    w.clock.set_ms(pinned + RECONCILIATION_MS + 1_000);
    let read = wallet.app_mut().read_claim(&asked.obligation).await;
    assert_eq!(read.unwrap(), None);
    paid_on_the_doubt_of_the_preview(&w, &mut wallet, &asked).await;
}

#[tokio::test]
async fn test_gone_claims_lost_with_an_attempt_open_is_paid_once_confirmed() {
    // The phone is removed with the loss, distrusted from before its attempt, so the next
    // service takes nothing of it and shows no claim.
    let w = World::new();
    let mut phone = w.wallet("phone").await;
    let mut wallet = w.wallet("wallet").await;
    let asked = requested(&w, [&mut phone, &mut wallet]).await;
    let removed = RemovedApp {
        app_id: phone.app_id(),
        distrust_from: w.clock.now_ms(),
    };
    w.clock.advance_ms(60_000);
    let week = 7 * 24 * 3_600;
    let open = ClaimOp::attempt(asked.obligation, 0, ATTEMPT, week, Some(asked.deadline));
    claim(&mut phone, open).await;
    assert_eq!(
        claim_shown(&mut wallet, &asked).await.0,
        ClaimStatus::Attempting
    );
    lose_phone(&w, removed);
    follow_loss(&mut wallet).await;
    paid_on_the_doubt_of_the_preview(&w, &mut wallet, &asked).await;
}

fn lose_phone(w: &World, removed: RemovedApp) -> Arc<ScriptedDispatch> {
    w.clock.advance_ms(60_000);
    let next = declare_loss(w);
    let doc = w
        .alice
        .sign_next(|body| {
            body.apps.retain(|app| app.app_id != removed.app_id);
            body.removed.push(removed);
        })
        .unwrap();
    next.deliver_identity(&doc).unwrap();
    next
}

/// A receipt that comes to the wallet after the loss of the claim it settles.
#[derive(Clone, Copy)]
struct LateReceipt {
    /// Whether the wallet last saw the attempt failed, not open.
    failed: bool,
    /// Whether the receipt comes before the record holds its proof, so that it is stored
    /// first and placed by a later read (Paykit spec 7.2, 7.3).
    waits_for_proof: bool,
    /// Whether the request has a payment deadline, by which the claim's window ends.
    deadline: bool,
}

/// The phone learns that its attempt was paid after all and sends its proof. The phone is
/// removed with the loss, so the next service shows no claim and the wallet keeps the view
/// it last saw. The receipt is on the record at the read that can place it, once.
async fn receipt_after_loss(late: LateReceipt) {
    use paykit_lib::records::{ActivityRecord, ActivitySide};

    let w = World::new();
    let mut phone = w.wallet("phone").await;
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let asked = if late.deadline {
        draft("1", w.clock.now_ms())
    } else {
        crate::paid_after_failure::undated()
    };
    let request = request_from(&mut shop, w.alice_id(), asked).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    let key = wallet.request(&request).await.unwrap().record;
    let removed = RemovedApp {
        app_id: phone.app_id(),
        distrust_from: w.clock.now_ms(),
    };
    w.clock.advance_ms(60_000);
    w.rail.next(if late.failed {
        Behaviour::Fail
    } else {
        Behaviour::Hang
    });
    let outcome = phone
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let attempt = match outcome {
        PayOutcome::Failed { attempt_id, .. } if late.failed => attempt_id,
        PayOutcome::Pending { attempt_id, .. } if !late.failed => attempt_id,
        other => panic!("unexpected payment outcome: {other:?}"),
    };
    let obligation = phone.payments().await.unwrap()[0].obligation;
    wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    if late.failed {
        w.rail.complete_after_failure(&attempt);
    } else {
        // Only the phone sees the failure before the loss.
        crate::paid_after_failure::user_resolved_failed(&mut phone, attempt).await;
        w.rail.settle(&attempt, true);
    }
    let resumed = phone.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Paid { .. }]),
        "{resumed:?}"
    );
    let held = phone.app().shared_record(&key).await.unwrap().unwrap();
    let proof = ActivityRecord::read(
        held.content.value().unwrap(),
        &w.alice_id(),
        ActivitySide::Payer,
    )
    .unwrap()
    .proof
    .unwrap();
    shop.receive(None).await.unwrap();
    let sale = shop.payee_activity().await.unwrap()[0].record;

    let next = lose_phone(&w, removed);
    follow_loss(&mut wallet).await;
    assert!(wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .is_none());
    w.clock.advance_ms(11 * 60_000);
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    if !late.waits_for_proof {
        crate::receipts::publish_requested_proof(&mut wallet, &request, proof.clone()).await;
    }
    let receipt = shop.confirm_payment(&sale).await.unwrap().unwrap();
    shop.app_mut().flush_message(&receipt).await.unwrap();
    if late.waits_for_proof {
        wallet.receive(None).await.unwrap();
        let waiting = kept_over(&wallet, &key).await;
        assert_eq!(waiting.len(), 1);
        assert!(waiting[0].0.ends_with(receipt.as_str()));
        assert!(wallet.request(&request).await.unwrap().receipt.is_none());
        assert!(wallet.payments().await.unwrap().is_empty());
        assert!(told_paid_after_failed(&wallet).await.is_empty());
        crate::receipts::publish_requested_proof(&mut wallet, &request, proof).await;
    }
    let kept = wallet
        .app()
        .claim_evidence(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert!(kept.gone);
    assert_ne!(kept.view.status, ClaimStatus::Settled);
    assert_eq!(kept.view.deadline.is_some(), late.deadline);
    if let Some(deadline) = kept.view.deadline {
        assert!(w.clock.now_ms() < deadline + RECONCILIATION_MS);
    }
    let shown = kept.view.attempt(&attempt.to_bytes()).unwrap();
    assert_eq!(
        shown.outcome,
        if late.failed {
            Outcome::Failed
        } else {
            Outcome::Open
        }
    );

    // What the shop sends next arrives in the same read.
    let next_request = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    assert!(kept_over(&wallet, &key).await.is_empty());
    let placed = wallet.request(&request).await.unwrap().receipt.unwrap();
    assert_eq!(placed.msg_id, receipt);
    wallet.request(&next_request).await.unwrap();
    let told = told_paid_after_failed(&wallet).await;
    if late.failed {
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0].attempt_id, Some(attempt));
        wallet.acknowledge_notice(&told[0].id).await.unwrap();
    } else {
        assert!(told.is_empty(), "{told:?}");
    }

    // The same receipt again changes nothing.
    let revision = next.record(&key).unwrap().revision;
    shop.app_mut().resend(&receipt).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(next.record(&key).unwrap().revision, revision);
    assert!(kept_over(&wallet, &key).await.is_empty());
    assert!(told_paid_after_failed(&wallet).await.is_empty());
}

async fn told_paid_after_failed(app: &Paykit) -> Vec<paykit_sdk::Notice> {
    let mut notices = app.notices().await.unwrap();
    notices.retain(|notice| notice.kind == NoticeKind::PaidAfterFailed);
    notices
}

#[tokio::test]
async fn test_gone_claims_stored_receipt_of_an_open_attempt_is_placed_once() {
    Box::pin(receipt_after_loss(LateReceipt {
        failed: false,
        waits_for_proof: true,
        deadline: true,
    }))
    .await;
}

#[tokio::test]
async fn test_gone_claims_stored_receipt_of_a_failed_attempt_is_told_once() {
    Box::pin(receipt_after_loss(LateReceipt {
        failed: true,
        waits_for_proof: true,
        deadline: true,
    }))
    .await;
}

#[tokio::test]
async fn test_gone_claims_new_receipt_of_an_open_attempt_is_placed_at_once() {
    Box::pin(receipt_after_loss(LateReceipt {
        failed: false,
        waits_for_proof: false,
        deadline: true,
    }))
    .await;
}

#[tokio::test]
async fn test_gone_claims_new_receipt_of_a_failed_attempt_is_told_once() {
    Box::pin(receipt_after_loss(LateReceipt {
        failed: true,
        waits_for_proof: false,
        deadline: true,
    }))
    .await;
}

#[tokio::test]
async fn test_gone_claims_new_receipt_without_a_deadline_is_placed_at_once() {
    Box::pin(receipt_after_loss(LateReceipt {
        failed: false,
        waits_for_proof: false,
        deadline: false,
    }))
    .await;
}

#[tokio::test]
async fn test_gone_claims_own_payment_under_way_is_still_being_paid_here() {
    // The wallet's own payment hangs when its service is lost. Until the wallet reads the claim
    // at the next one, the claim it keeps is gone, and the payment is still under way, not in
    // doubt (Paykit spec 7.1).
    let w = World::new();
    let mut phone = w.wallet("phone").await;
    let mut wallet = w.wallet("wallet").await;
    let asked = requested(&w, [&mut phone, &mut wallet]).await;
    w.rail.next(Behaviour::Hang);
    let hung = wallet
        .pay_request(&asked.request, PayOptions::default())
        .await
        .outcome;
    assert!(matches!(hung, Ok(PayOutcome::Pending { .. })), "{hung:?}");
    assert_eq!(status(&wallet, &asked).await, RequestStatus::BeingPaidHere);
    declare_loss(&w);
    wallet.app_mut().refresh_identity().await.unwrap();
    wallet.app_mut().follow_provider().await.unwrap();
    assert!(gone(&wallet, &asked).await);
    assert_eq!(status(&wallet, &asked).await, RequestStatus::BeingPaidHere);
}

#[tokio::test]
async fn test_gone_claims_aged_attempt_still_there_is_reconciled_first() {
    // The phone's attempt is only past its orphan age, and its claim may still be there: no
    // doubt is asked about, by the preview as by the payment, since no confirmation passes an
    // attempt still open (Paykit spec 7.3).
    let w = World::new();
    let mut phone = w.wallet("phone").await;
    let mut wallet = w.wallet("wallet").await;
    let asked = requested(&w, [&mut phone, &mut wallet]).await;
    claim(&mut phone, asked.attempt(0, ATTEMPT)).await;
    claim_shown(&mut wallet, &asked).await;
    w.clock.advance_ms(301_000);
    wallet.app_mut().read_claim(&[99; 32]).await.unwrap();
    assert!(!gone(&wallet, &asked).await);
    assert_eq!(status(&wallet, &asked).await, RequestStatus::MayBePaid);
    let preview = refused_preview(&mut wallet, &asked).await;
    let payment = wallet
        .pay_request(&asked.request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    for refused in [preview, payment] {
        assert!(
            matches!(
                refused.refusal(),
                Some(Refusal::MayBePaid { doubt: None, .. })
            ),
            "{refused:?}"
        );
    }
    assert_eq!(executions(&w), 0);
}
