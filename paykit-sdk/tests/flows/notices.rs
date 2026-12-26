//! Notices for the host (Paykit spec 7.2): "marked failed, was paid" for a receipt that
//! arrives once the claim of a payment written `failed` is gone, listed until acknowledged
//! and kept in backups.

use std::sync::Arc;

use paykit_sdk::rail::Behaviour;
use paykit_sdk::{NoticeKind, PayOptions, PayOutcome, Paykit, PaykitConfig, Rail};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_core::claims::{Basis, ClaimStatus, ClaimView, EntryKind};
use pubky_dispatch_core::http::ErrorCode;
use pubky_dispatch_core::records::DAY_MS;

use crate::common::{draft, request_from, store, FinishRestore, World};

/// Past a request's deadline, a day after it was sent, and the 30 days its claim is kept.
const PAST_THE_CLAIM_MS: u64 = 32 * DAY_MS;

/// Alice's wallet pays bob's request; the method reports a failure, `failed` is written,
/// and its history then shows the payment made, so the proof goes (Paykit spec 7.2). Bob
/// takes the proof. Returns the wallet, the shop and the attempt.
async fn paid_after_failed(w: &World) -> (Paykit, Paykit, paykit_lib::AttemptId) {
    paid_after_failed_by(w, w.wallet("wallet").await).await
}

/// [`paid_after_failed`], paid by `wallet`.
async fn paid_after_failed_by(
    w: &World,
    mut wallet: Paykit,
) -> (Paykit, Paykit, paykit_lib::AttemptId) {
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Fail);
    let PayOutcome::Failed { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("failed");
    };
    w.rail.complete_after_failure(&attempt_id);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Paid { .. }]),
        "{resumed:?}"
    );
    shop.receive(None).await.unwrap();
    (wallet, shop, attempt_id)
}

/// Bob confirms the payment he holds a proof of: his receipt goes to alice.
async fn receipt(shop: &mut Paykit) {
    let record = shop.payee_activity().await.unwrap()[0].record;
    assert!(shop.confirm_payment(&record).await.unwrap().is_some());
}

/// The hash of the receipt bob's record holds, which a `done` by evidence cites.
async fn receipt_hash(shop: &Paykit) -> [u8; 32] {
    let key = shop.payee_activity().await.unwrap()[0].record;
    let held = shop.app().shared_record(&key).await.unwrap().unwrap();
    paykit_lib::records::ActivityRecord::read(
        held.content.value().unwrap(),
        &shop.identity(),
        paykit_lib::records::ActivitySide::Payee,
    )
    .unwrap()
    .receipt
    .unwrap()
    .hash()
}

/// The claim at `obligation`, read through `app`, after checking that its one `done` names
/// `attempt` with basis `evidence` and the receipt hash `hash` (Dispatch spec 10.2 row 3).
async fn done_by_evidence(
    app: &mut Paykit,
    obligation: &[u8; 32],
    attempt: paykit_lib::AttemptId,
    hash: [u8; 32],
) -> ClaimView {
    let read = app.app_mut().read_claim(obligation).await.unwrap().unwrap();
    let done: Vec<_> = read
        .entries
        .iter()
        .filter(|entry| matches!(entry.entry.kind, EntryKind::Done { .. }))
        .collect();
    assert_eq!(done.len(), 1, "{:?}", read.entries);
    assert_eq!(done[0].entry.attempt_id, attempt.to_bytes());
    assert_eq!(
        done[0].entry.kind,
        EntryKind::Done {
            basis: Basis::Evidence,
            evidence_ref: Some(hash),
        }
    );
    assert_eq!(read.view.status, ClaimStatus::Settled);
    read.view
}

#[tokio::test]
async fn test_notices_paid_after_the_user_resolved_unknown_then_failed_raises_one() {
    // A handoff the method gives no word on: the user resolves it `unknown`, then `failed`,
    // which changes only the claim, the entry keeping `unknown`. The method's history then
    // shows the payment made: the claim tells it was written `failed`, so a late receipt
    // raises "marked failed, was paid" (Paykit spec 7.2, 7.3).
    use paykit_sdk::Resolution;
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("the payment is in flight");
    };
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    // `unknown` is for an attempt orphaned on its claim.
    let orphan_after_s = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view
        .attempt(&attempt_id.to_bytes())
        .unwrap()
        .orphan_after;
    w.clock.advance_ms((orphan_after_s + 1) * 1000);
    for resolution in [Resolution::Unknown, Resolution::Failed] {
        wallet
            .resolve_attempt(
                &obligation,
                attempt_id,
                resolution,
                pubky_dispatch_client::app::UserConfirmed::new(),
            )
            .await
            .unwrap();
    }
    w.rail.settle(&attempt_id, true);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        resumed.iter().any(
            |o| matches!(o, PayOutcome::Paid { attempt_id: paid, proof_msg_id: Some(_), .. } if *paid == attempt_id)
        ),
        "{resumed:?}"
    );
    let entry: serde_json::Value = serde_json::from_slice(
        &wallet
            .app()
            .protocol_get("paykit", format!("j/{}", attempt_id.to_text()).as_bytes())
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(entry["d"]["failed_on_claim"], true, "{entry}");
    shop.receive(None).await.unwrap();
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    receipt(&mut shop).await;
    wallet.receive(None).await.unwrap();
    let notices = wallet.notices().await.unwrap();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].kind, NoticeKind::PaidAfterFailed);
    assert_eq!(notices[0].attempt_id, Some(attempt_id));
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_notices_claim_failure_read_by_an_unwritten_outcome_outlives_the_claim() {
    // The user's `failed` after `unknown` reaches the Dispatch but its answer is lost, so
    // its batch stays kept. The method's history then shows the payment made: the outcome
    // reads `failed` on the claim, but its batch can't go while the kept one doesn't. Once
    // the claim is gone the outcome can't read it again, yet a late receipt still raises
    // "marked failed, was paid", from the attempt's facts (Paykit spec 7.2, 7.3).
    use paykit_sdk::Resolution;
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("the payment is in flight");
    };
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    // `unknown` is for an attempt orphaned on its claim.
    let orphan_after_s = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view
        .attempt(&attempt_id.to_bytes())
        .unwrap()
        .orphan_after;
    w.clock.advance_ms((orphan_after_s + 1) * 1000);
    let confirmed = pubky_dispatch_client::app::UserConfirmed::new;
    wallet
        .resolve_attempt(&obligation, attempt_id, Resolution::Unknown, confirmed())
        .await
        .unwrap();
    // `failed` applies with its answer lost, and its retry doesn't go through.
    let unreachable = || Fault::Unreachable {
        path: "/ops".into(),
        after: 0,
    };
    w.alice.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    w.alice.dispatch().fail_next(unreachable());
    let kept = wallet
        .resolve_attempt(&obligation, attempt_id, Resolution::Failed, confirmed())
        .await;
    assert!(kept.is_err(), "{kept:?}");
    w.rail.settle(&attempt_id, true);
    // The kept batch, and so the outcome's after it, doesn't go through.
    w.alice.dispatch().fail_next(unreachable());
    w.alice.dispatch().fail_next(unreachable());
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [PayOutcome::PaidOutcomeUnwritten { attempt_id: unwritten, .. }] if *unwritten == attempt_id
        ),
        "{resumed:?}"
    );
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    wallet.receive(None).await.unwrap();
    wallet.app_mut().prune_claim_evidence().await.unwrap();
    assert!(wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .is_none());
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        resumed.iter().any(
            |o| matches!(o, PayOutcome::Paid { attempt_id: paid, proof_msg_id: Some(_), .. } if *paid == attempt_id)
        ),
        "{resumed:?}"
    );
    shop.receive(None).await.unwrap();
    receipt(&mut shop).await;
    wallet.receive(None).await.unwrap();
    let notices = wallet.notices().await.unwrap();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].kind, NoticeKind::PaidAfterFailed);
    assert_eq!(notices[0].attempt_id, Some(attempt_id));
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_notices_late_receipt_of_a_payment_written_failed_raises_one() {
    let w = World::new();
    let (mut wallet, mut shop, attempt_id) = paid_after_failed(&w).await;
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    // The journal keeps the payment past its claim's window, for its receipt.
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    receipt(&mut shop).await;
    wallet.receive(None).await.unwrap();
    let notices = wallet.notices().await.unwrap();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].kind, NoticeKind::PaidAfterFailed);
    assert_eq!(notices[0].attempt_id, Some(attempt_id));
    assert_eq!(notices[0].counterparty, Some(w.bob_id()));
    // The receipt is in the activity record.
    let key = wallet.payments().await.unwrap()[0].request_hash.unwrap();
    let view = wallet
        .request(&paykit_sdk::RequestRef {
            payee: w.bob_id(),
            request_hash: key,
        })
        .await
        .unwrap();
    let held = wallet
        .app()
        .shared_record(&view.record)
        .await
        .unwrap()
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(held.content.value().unwrap()).unwrap();
    assert!(!value["receipt"].is_null());
    // A backup carries it, unacknowledged.
    let backup = wallet.backup().await.unwrap();
    let restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_eq!(restored.notices().await.unwrap(), notices);
    drop(restored);
    // Acknowledged, it is no longer listed.
    wallet.acknowledge_notice(&notices[0].id).await.unwrap();
    assert!(wallet.notices().await.unwrap().is_empty());
    assert!(wallet.acknowledge_notice("not-a-notice").await.is_err());
    // Its receipt came: the entry goes past its window, its acknowledged notice with it.
    wallet.resume_payments().await.unwrap();
    assert!(wallet.payments().await.unwrap().is_empty());
    let kept = wallet.app().protocol_scan("paykit", b"nt/").await.unwrap();
    assert!(kept.is_empty());
}

/// The next `n` batches at alice's Dispatch are refused for good, `403 permission_missing`.
fn refuse_writes(w: &World, n: usize) {
    for _ in 0..n {
        w.alice.dispatch().fail_next(Fault::Error {
            path: "/ops".into(),
            code: ErrorCode::PermissionMissing,
            current: serde_json::Value::Null,
        });
    }
}

/// Whether the wallet's journal entry of `attempt_id` waits for a late receipt.
async fn waits_for_receipt(wallet: &Paykit, attempt_id: paykit_lib::AttemptId) -> bool {
    let key = format!("j/{}", attempt_id.to_text());
    let bytes = wallet
        .app()
        .protocol_get("paykit", key.as_bytes())
        .await
        .unwrap()
        .unwrap();
    let entry: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    entry["d"]["failed_on_claim"] == serde_json::Value::Bool(true)
}

#[tokio::test]
async fn test_notices_late_receipt_written_later_raises_one_and_ends_the_wait() {
    let w = World::new();
    let (mut wallet, mut shop, attempt_id) = paid_after_failed(&w).await;
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    receipt(&mut shop).await;
    // The receipt's step is refused for good, and so is its first later write: its entry
    // is stored, and the receipt is written later, with the same effects as at its first
    // read.
    refuse_writes(&w, 2);
    wallet.receive(None).await.unwrap();
    assert!(wallet.notices().await.unwrap().is_empty());
    assert!(waits_for_receipt(&wallet, attempt_id).await);
    wallet.receive(None).await.unwrap();
    let notices = wallet.notices().await.unwrap();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].kind, NoticeKind::PaidAfterFailed);
    assert_eq!(notices[0].attempt_id, Some(attempt_id));
    assert_eq!(notices[0].counterparty, Some(w.bob_id()));
    assert!(!waits_for_receipt(&wallet, attempt_id).await);
    assert!(wallet.payments().await.unwrap()[0].receipt.is_some());
    // Raised once, and the entry goes past its window like any other.
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.notices().await.unwrap(), notices);
    wallet.resume_payments().await.unwrap();
    assert!(wallet.payments().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_notices_late_receipt_raised_by_an_owner_restored_from_before_the_failure() {
    // The wallet's backup predates the payment: restored, it has no journal entry of the
    // attempt, and holds the failure from the claim view its reconcile reads.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    w.rail.next(Behaviour::Fail);
    let PayOutcome::Failed { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("failed");
    };
    w.rail.complete_after_failure(&attempt_id);
    wallet.resume_payments().await.unwrap();
    shop.receive(None).await.unwrap();
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    restored.reconcile().await.unwrap();
    restored.finish_restore().await.unwrap();
    assert!(restored.payments().await.unwrap().is_empty());
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    receipt(&mut shop).await;
    restored.receive(None).await.unwrap();
    let notices: Vec<_> = restored
        .notices()
        .await
        .unwrap()
        .into_iter()
        .filter(|notice| notice.kind == NoticeKind::PaidAfterFailed)
        .collect();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].kind, NoticeKind::PaidAfterFailed);
    assert_eq!(notices[0].attempt_id, Some(attempt_id));
}

/// The wallet's journal entry of `attempt_id`, its value rewritten to name `other`.
async fn journal_names(wallet: &mut Paykit, attempt_id: paykit_lib::AttemptId, other: &str) {
    let key = format!("j/{}", attempt_id.to_text());
    let bytes = wallet
        .app()
        .protocol_get("paykit", key.as_bytes())
        .await
        .unwrap()
        .unwrap();
    let mut entry: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    entry["d"]["attempt_id"] = serde_json::Value::String(other.to_owned());
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: key.into_bytes(),
                value: serde_json::to_vec(&entry).unwrap(),
            }],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn test_notices_late_receipt_with_its_journal_entry_at_another_key_raises_none() {
    // The entry at the attempt's key names another attempt: a corrupt store, so the
    // receipt's step neither reads it as the payment's nor raises the notice from it.
    let w = World::new();
    let (mut wallet, mut shop, attempt_id) = paid_after_failed(&w).await;
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    wallet.receive(None).await.unwrap();
    let other = paykit_lib::AttemptId::from_bytes([9; 16]).to_text();
    journal_names(&mut wallet, attempt_id, &other).await;
    receipt(&mut shop).await;
    let _ = wallet.receive(None).await;
    assert!(wallet.notices().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_notices_acknowledged_with_its_journal_entry_at_another_key_refused() {
    let w = World::new();
    let (mut wallet, mut shop, attempt_id) = paid_after_failed(&w).await;
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    receipt(&mut shop).await;
    wallet.receive(None).await.unwrap();
    let notices = wallet.notices().await.unwrap();
    assert_eq!(notices.len(), 1);
    let other = paykit_lib::AttemptId::from_bytes([9; 16]).to_text();
    journal_names(&mut wallet, attempt_id, &other).await;
    assert!(wallet.acknowledge_notice(&notices[0].id).await.is_err());
    assert_eq!(wallet.notices().await.unwrap(), notices);
}

#[tokio::test]
async fn test_notices_late_receipt_written_later_raised_by_an_own_app_from_its_kept_view() {
    // Alice's second wallet keeps the claim's view showing the attempt failed, and holds no
    // journal entry. The service deletes the claim; bob's receipt then reaches the second
    // wallet, whose step and first later write are refused. Its later write tells the user
    // from the kept view, as its first read would have.
    let w = World::new();
    let mut other = w.wallet("second").await;
    let (_wallet, mut shop, attempt_id) = paid_after_failed(&w).await;
    other.receive(None).await.unwrap();
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    // The client's own read first takes what is due at the Dispatch past the window.
    other.app_mut().receive_and_look_up(None).await.unwrap();
    receipt(&mut shop).await;
    refuse_writes(&w, 2);
    other.receive(None).await.unwrap();
    assert!(other.notices().await.unwrap().is_empty());
    other.receive(None).await.unwrap();
    assert!(other.requests().await.unwrap()[0].receipt.is_some());
    let notices = other.notices().await.unwrap();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].kind, NoticeKind::PaidAfterFailed);
    assert_eq!(notices[0].attempt_id, Some(attempt_id));
    // Raised once: a later receive raises it no more.
    other.receive(None).await.unwrap();
    assert_eq!(other.notices().await.unwrap(), notices);
}

/// Alice's second wallet, joined after her first one paid bob, keeps no view of the payment's
/// claim, so bob's receipt makes it read the claim at the dispatch. The read is answered `code`.
/// Returns the second wallet and the payment's claim, the receipt not read yet.
async fn receipt_read_answered(w: &World, code: ErrorCode) -> (Paykit, [u8; 32]) {
    let (other, obligation, _) = receipt_read_answered_by(w, code).await;
    (other, obligation)
}

/// [`receipt_read_answered`], with bob's shop.
async fn receipt_read_answered_by(w: &World, code: ErrorCode) -> (Paykit, [u8; 32], Paykit) {
    let answer = Fault::Error {
        path: "claims".into(),
        code,
        current: serde_json::Value::Null,
    };
    receipt_read_met_with(w, answer).await
}

/// [`receipt_read_answered_by`], the claim's read meeting `fault`.
async fn receipt_read_met_with(w: &World, fault: Fault) -> (Paykit, [u8; 32], Paykit) {
    let (wallet, mut shop, _) = paid_after_failed(w).await;
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    drop(wallet);
    let mut other = w.wallet("second").await;
    other.receive(None).await.unwrap();
    receipt(&mut shop).await;
    w.alice.dispatch().fail_next(fault);
    (other, obligation, shop)
}

#[tokio::test]
async fn test_notices_receipt_claim_read_settled_keeps_its_mark() {
    // The second wallet joins once the payment settled the claim, so only bob's receipt makes
    // it read the claim, within the receive step. It keeps the mark of a claim seen SETTLED
    // then, as of any read, though the client tells no change of the claim (Paykit spec 7.2,
    // Kept proofs).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let paid = wallet.pay_request(&request, PayOptions::default()).await;
    assert!(matches!(paid.outcome, Ok(PayOutcome::Paid { .. })));
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    shop.receive(None).await.unwrap();
    let mut other = w.wallet("second").await;
    other.receive(None).await.unwrap();
    let kept = other.app().claim_evidence(&obligation).await.unwrap();
    assert_eq!(kept, None);

    receipt(&mut shop).await;
    other.receive(None).await.unwrap();
    let kept = other.app().claim_evidence(&obligation).await.unwrap();
    assert_eq!(kept.unwrap().view.status, ClaimStatus::Settled);
    let mark = format!("so/{}", pubky_dispatch_core::enc::b64(&obligation));
    assert!(crate::paid_after_failure::holds(&other, &mark).await);
}

#[tokio::test]
async fn test_notices_receipt_claim_read_to_try_again_settles_it_once_read() {
    // `409 conflict` says nothing of the claim: the receipt waits on the feed, and once the
    // claim reads, it settles it. Settled as refused instead, the claim would stay unsettled.
    let w = World::new();
    let (mut other, obligation) = receipt_read_answered(&w, ErrorCode::Conflict).await;
    other.receive(None).await.unwrap();
    // Held: the receipt isn't in the record, and the claim, read through another wallet so
    // this one keeps no view of it, isn't settled yet.
    assert!(other.requests().await.unwrap()[0].receipt.is_none());
    let mut inspector = w.wallet("inspector").await;
    let held = inspector
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(held.view.status, ClaimStatus::Settled);
    other.receive(None).await.unwrap();
    assert!(other.requests().await.unwrap()[0].receipt.is_some());
    let claim = other
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.view.status, ClaimStatus::Settled);
}

#[tokio::test]
async fn test_notices_receipt_claim_read_answered_with_an_unknown_code_settles_it_once_read() {
    // A refusal with a code the client doesn't know says nothing of the claim (Dispatch wire
    // 7.6): never taken as one for good, which would leave the claim unsettled.
    for status in [403, 404] {
        let w = World::new();
        let answer = Fault::UnknownCode {
            path: "claims".into(),
            status,
            code: "a_later_code".into(),
            retry_after: None,
        };
        let (mut other, obligation, _) = receipt_read_met_with(&w, answer).await;
        other.receive(None).await.unwrap();
        assert!(
            other.requests().await.unwrap()[0].receipt.is_none(),
            "{status}"
        );
        other.receive(None).await.unwrap();
        assert!(
            other.requests().await.unwrap()[0].receipt.is_some(),
            "{status}"
        );
        let claim = other
            .app_mut()
            .read_claim(&obligation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claim.view.status, ClaimStatus::Settled, "{status}");
    }
}

#[tokio::test]
async fn test_notices_receipt_claim_read_never_passing_given_up_at_its_window() {
    // The claim read keeps answering `409 conflict`: the receipt is held, while a request bob
    // sends after it is taken meanwhile. Past the receipt's 30 days it is given up, the host
    // told, and is in no record (Paykit spec 8.1).
    let w = World::new();
    let (mut other, _, mut shop) = receipt_read_answered_by(&w, ErrorCode::Conflict).await;
    other.receive(None).await.unwrap();
    let later = crate::common::request_from(
        &mut shop,
        w.alice_id(),
        crate::common::draft("2", w.clock.now_ms()),
    )
    .await;
    for _ in 0..4 {
        w.alice.dispatch().fail_next(Fault::Error {
            path: "claims".into(),
            code: ErrorCode::Conflict,
            current: serde_json::Value::Null,
        });
    }
    other.receive(None).await.unwrap();
    assert_eq!(
        other.request(&later).await.unwrap().status,
        paykit_sdk::RequestStatus::Open
    );
    assert!(other.notices().await.unwrap().is_empty());
    w.clock.advance_ms(paykit_sdk::KEPT_MESSAGE_MS);
    crate::common::look_up(&mut other, w.bob_id()).await;
    let mut notices = Vec::new();
    for _ in 0..3 {
        w.alice.dispatch().fail_next(Fault::Error {
            path: "claims".into(),
            code: ErrorCode::Conflict,
            current: serde_json::Value::Null,
        });
        other.receive(None).await.unwrap();
        notices = other.notices().await.unwrap();
        if !notices.is_empty() {
            break;
        }
    }
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].kind, NoticeKind::MessageGivenUp);
    assert!(other
        .requests()
        .await
        .unwrap()
        .iter()
        .all(|request| request.receipt.is_none()));
}

#[tokio::test]
async fn test_notices_receipt_claim_read_refused_for_good_settles_nothing() {
    // `403 permission_missing` refuses the read for good: the receipt is recorded and settles
    // nothing, as before.
    let w = World::new();
    let (mut other, obligation) = receipt_read_answered(&w, ErrorCode::PermissionMissing).await;
    other.receive(None).await.unwrap();
    assert!(other.requests().await.unwrap()[0].receipt.is_some());
    let claim = other
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(claim.view.status, ClaimStatus::Settled);
}

#[tokio::test]
async fn test_notices_receipt_within_the_claim_settles_it_and_raises_none() {
    let w = World::new();
    let (mut wallet, mut shop, _) = paid_after_failed(&w).await;
    receipt(&mut shop).await;
    wallet.receive(None).await.unwrap();
    assert!(wallet.notices().await.unwrap().is_empty());
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let claim = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.view.status, ClaimStatus::Settled);
    // The `done` the receipt settled it with keeps the SETTLED mark from its answer, in the
    // same receive (Paykit spec 7.2, Kept proofs).
    let mark = format!("so/{}", pubky_dispatch_core::enc::b64(&obligation));
    assert!(crate::paid_after_failure::holds(&wallet, &mark).await);
}

#[tokio::test]
async fn test_notices_late_receipt_of_a_payment_written_done_raises_none() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    shop.receive(None).await.unwrap();
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    receipt(&mut shop).await;
    wallet.receive(None).await.unwrap();
    assert!(wallet.notices().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_notices_receipt_within_the_claim_lets_the_payment_be_pruned() {
    let w = World::new();
    let (mut wallet, mut shop, _) = paid_after_failed(&w).await;
    receipt(&mut shop).await;
    wallet.receive(None).await.unwrap();
    // The receipt settled the claim: past the claim's window the entry goes, waiting for
    // no receipt.
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    assert!(wallet.payments().await.unwrap().is_empty());
    assert!(wallet.notices().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_notices_acknowledged_once_its_payment_is_pruned_goes() {
    let w = World::new();
    let (mut wallet, mut shop, _) = paid_after_failed(&w).await;
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    receipt(&mut shop).await;
    wallet.receive(None).await.unwrap();
    // The entry goes first; its notice stays until the host acknowledges it, then goes.
    wallet.resume_payments().await.unwrap();
    assert!(wallet.payments().await.unwrap().is_empty());
    let notices = wallet.notices().await.unwrap();
    assert_eq!(notices.len(), 1);
    wallet.acknowledge_notice(&notices[0].id).await.unwrap();
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"nt/")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn test_notices_late_receipt_raised_by_an_own_app_without_the_payment() {
    let w = World::new();
    // Alice's second wallet holds the payer's record, not the payment's journal entry.
    let mut other = w.wallet("second").await;
    let (_wallet, mut shop, attempt_id) = paid_after_failed(&w).await;
    other.receive(None).await.unwrap();
    assert!(other.payments().await.unwrap().is_empty());
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    receipt(&mut shop).await;
    other.receive(None).await.unwrap();
    let notices = other.notices().await.unwrap();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].kind, NoticeKind::PaidAfterFailed);
    assert_eq!(notices[0].attempt_id, Some(attempt_id));
}

#[tokio::test]
async fn test_notices_late_receipt_raised_by_an_own_app_after_a_crossing_cancellation() {
    // Alice's second wallet holds the payer's record, not the payment's journal entry.
    // Bob's cancellation, sent before he saw the proof, reaches it after the proof and is
    // placed in the record; the first receipt past the claim's window still tells the user
    // the payment marked failed was paid.
    let w = World::new();
    let mut other = w.wallet("second").await;
    let (_wallet, mut shop, attempt_id) = paid_after_failed(&w).await;
    other.receive(None).await.unwrap();
    let request = other.requests().await.unwrap().entries.remove(0).request;
    w.inject(
        &w.bob,
        "shop",
        &w.alice,
        &[other.app_id()],
        "paykit.payment_request_cancellation",
        vec![request.request_hash],
        serde_json::Map::new(),
    );
    other.receive(None).await.unwrap();
    other.resume_payments().await.unwrap();
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    receipt(&mut shop).await;
    other.receive(None).await.unwrap();
    let notices = other.notices().await.unwrap();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].kind, NoticeKind::PaidAfterFailed);
    assert_eq!(notices[0].attempt_id, Some(attempt_id));
}

/// Bob's receipt of the proof `other`'s record holds, signed anew, entered for `targets`.
async fn receipt_again(
    w: &World,
    other: &Paykit,
    attempt_id: paykit_lib::AttemptId,
    targets: &[[u8; 16]],
) {
    let view = other.requests().await.unwrap().entries.remove(0);
    let held = other
        .app()
        .shared_record(&view.record)
        .await
        .unwrap()
        .unwrap();
    let record = paykit_lib::records::ActivityRecord::read(
        held.content.value().unwrap(),
        &w.alice_id(),
        paykit_lib::records::ActivitySide::Payer,
    )
    .unwrap();
    let body = paykit_lib::bodies::PaymentReceipt {
        attempt_id,
        billing_period: None,
        metadata: None,
        payment_reference: None,
    }
    .to_body(2)
    .unwrap();
    w.inject(
        &w.bob,
        "shop",
        &w.alice,
        targets,
        "paykit.payment_receipt",
        vec![record.proof.unwrap().hash(), view.request.request_hash],
        body,
    );
}

#[tokio::test]
async fn test_notices_later_receipt_raises_none_where_the_record_holds_one() {
    // Two own apps without the journal entry hold the failure in their claim views. The
    // first receipt past the window reaches one, which tells its user and records it; a
    // later receipt of the same proof at the other finds a receipt in the record already,
    // and raises nothing.
    let w = World::new();
    let mut first = w.wallet("second").await;
    let mut later = w.wallet("third").await;
    let (_wallet, _shop, attempt_id) = paid_after_failed(&w).await;
    first.receive(None).await.unwrap();
    later.receive(None).await.unwrap();
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    receipt_again(&w, &first, attempt_id, &[first.app_id()]).await;
    first.receive(None).await.unwrap();
    assert_eq!(first.notices().await.unwrap().len(), 1);
    later.receive(None).await.unwrap();
    receipt_again(&w, &later, attempt_id, &[later.app_id()]).await;
    later.receive(None).await.unwrap();
    assert!(later.notices().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_notices_second_receipt_after_the_window_raises_none_where_one_is_held() {
    let w = World::new();
    let mut other = w.wallet("second").await;
    let (_wallet, mut shop, attempt_id) = paid_after_failed(&w).await;
    other.receive(None).await.unwrap();
    receipt(&mut shop).await;
    other.receive(None).await.unwrap();
    // Past the window, another receipt of the same proof: the record holds one already.
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    let view = other.requests().await.unwrap().entries.remove(0);
    let held = other
        .app()
        .shared_record(&view.record)
        .await
        .unwrap()
        .unwrap();
    let record = paykit_lib::records::ActivityRecord::read(
        held.content.value().unwrap(),
        &w.alice_id(),
        paykit_lib::records::ActivitySide::Payer,
    )
    .unwrap();
    let proof = record.proof.unwrap().hash();
    let body = paykit_lib::bodies::PaymentReceipt {
        attempt_id,
        billing_period: None,
        metadata: None,
        payment_reference: None,
    }
    .to_body(2)
    .unwrap();
    w.inject(
        &w.bob,
        "shop",
        &w.alice,
        &[other.app_id()],
        "paykit.payment_receipt",
        vec![proof, view.request.request_hash],
        body,
    );
    other.receive(None).await.unwrap();
    assert!(other.notices().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_notices_receipt_past_the_deadline_within_the_claim_settles_it_and_raises_none() {
    // Past the request's deadline, a day after it was sent, but within the 30 days the claim
    // is kept after it: the claim is still there, so the receipt settles it.
    let w = World::new();
    let (mut wallet, mut shop, _) = paid_after_failed(&w).await;
    w.clock.advance_ms(2 * DAY_MS);
    wallet.receive(None).await.unwrap();
    receipt(&mut shop).await;
    wallet.receive(None).await.unwrap();
    assert!(wallet.notices().await.unwrap().is_empty());
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let claim = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.view.status, ClaimStatus::Settled);
}

#[tokio::test]
async fn test_notices_late_receipt_raises_none_at_an_app_without_the_claim_or_the_payment() {
    // An own app that joins once the claim is gone holds no view of it, and the Dispatch no
    // longer holds it: nothing stable tells it the payment was marked failed, since the
    // record's `status` is informational (Paykit wire 5.3). It records the receipt and
    // raises nothing; the app that made the payment raises the notice from its journal.
    let w = World::new();
    let (mut wallet, mut shop, attempt_id) = paid_after_failed(&w).await;
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    let mut late = w.wallet("late").await;
    late.receive(None).await.unwrap();
    receipt(&mut shop).await;
    late.receive(None).await.unwrap();
    assert!(late.notices().await.unwrap().is_empty());
    let view = late.requests().await.unwrap().entries.remove(0);
    assert!(view.receipt.is_some());
    wallet.receive(None).await.unwrap();
    let notices = wallet.notices().await.unwrap();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].attempt_id, Some(attempt_id));
}

#[tokio::test]
async fn test_notices_receipt_on_a_claim_settled_already_ends_the_wait() {
    // Another own app takes the receipt first and settles the claim; the wallet that made
    // the payment then takes it on a SETTLED claim: it waits no more, and its entry is
    // pruned past the claim's window.
    let w = World::new();
    let mut other = w.wallet("second").await;
    let (mut wallet, mut shop, _) = paid_after_failed(&w).await;
    other.receive(None).await.unwrap();
    receipt(&mut shop).await;
    other.receive(None).await.unwrap();
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let claim = other
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.view.status, ClaimStatus::Settled);
    // The wallet's view, kept at the receipt's place in its feed, is behind the `done`: its
    // own `done` meets `409 conflict`, and the claim it reads again is as the other app left
    // it.
    wallet.receive(None).await.unwrap();
    let after = other
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.view, claim.view);
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    assert!(wallet.payments().await.unwrap().is_empty());
    assert!(wallet.notices().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_notices_receipt_at_exactly_the_claims_window_end_counts_it_gone() {
    // At the claim's deadline plus the 30 days it is kept after it, the Dispatch may delete it:
    // the receipt counts the claim gone, and raises the notice.
    let w = World::new();
    let (mut wallet, mut shop, _) = paid_after_failed(&w).await;
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let deadline = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view
        .deadline
        .unwrap();
    receipt(&mut shop).await;
    w.clock
        .set_ms(deadline + pubky_dispatch_core::claims::RECONCILIATION_MS);
    wallet.receive(None).await.unwrap();
    let notices = wallet.notices().await.unwrap();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].kind, NoticeKind::PaidAfterFailed);
}

#[tokio::test]
async fn test_notices_late_receipt_held_while_its_record_awaits_its_key() {
    // The wallet that made the payment holds its record unopened after an epoch rotation:
    // the phone wrote it again under a key the wallet doesn't hold, though it holds a later
    // one. The late receipt is held, raising nothing; once the key comes it is taken once,
    // with one notice, and the payment waits no more.
    let w = World::new();
    let mut phone = w.wallet("phone").await;
    let (mut wallet, mut shop, attempt_id) = paid_after_failed(&w).await;
    let request = paykit_sdk::RequestRef {
        payee: w.bob_id(),
        request_hash: wallet.payments().await.unwrap()[0].request_hash.unwrap(),
    };
    phone.receive(None).await.unwrap();
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    crate::unrequested::store_bundle(&w, phone.app_id(), &phone.app().cert().clone());
    phone.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    let value = crate::outcome_record::record_value(&mut phone, &request)
        .await
        .unwrap();
    crate::outcome_record::phone_writes(
        &mut phone,
        &request,
        Some(&serde_json::to_vec(&value).unwrap()),
    )
    .await;
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    let newest = w.alice.dispatch().identity_doc().unwrap().data_epoch();
    let cert = wallet.app().cert().clone();
    crate::unrequested::store_bundle_from(&w, wallet.app_id(), &cert, newest);
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    let key = wallet
        .app()
        .record_key(&crate::outcome_record::payer_record(&request))
        .unwrap();
    let held = wallet.app().shared_record(&key).await.unwrap().unwrap();
    assert!(
        matches!(
            held.content,
            pubky_dispatch_client::app::RecordContent::Unreadable(
                pubky_dispatch_client::app::Unopened::KeyNotHeld { .. }
            )
        ),
        "{:?}",
        held.content
    );
    receipt(&mut shop).await;
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert!(wallet.notices().await.unwrap().is_empty());
    crate::unrequested::store_bundle(&w, wallet.app_id(), &cert);
    for _ in 0..3 {
        wallet.receive(None).await.unwrap();
    }
    let notices = wallet.notices().await.unwrap();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].kind, NoticeKind::PaidAfterFailed);
    assert_eq!(notices[0].attempt_id, Some(attempt_id));
    let value = crate::outcome_record::record_value(&mut wallet, &request)
        .await
        .unwrap();
    assert!(!value["receipt"].is_null(), "{value}");
    wallet.acknowledge_notice(&notices[0].id).await.unwrap();
    wallet.resume_payments().await.unwrap();
    assert!(wallet.payments().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_notices_acknowledged_late_receipt_raises_none_again_after_a_restore() {
    // The host acknowledged "marked failed, was paid" before the backup. After the restore
    // the payee's receipt comes again: the acknowledged notice is restored with its
    // payment, so it is not raised again.
    let w = World::new();
    let (mut wallet, mut shop, attempt_id) = paid_after_failed(&w).await;
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    receipt(&mut shop).await;
    wallet.receive(None).await.unwrap();
    let notices = wallet.notices().await.unwrap();
    assert_eq!(notices.len(), 1, "{notices:?}");
    wallet.acknowledge_notice(&notices[0].id).await.unwrap();
    let mut app = crate::stored::restored(&w, wallet).await;
    receipt_again(&w, &app, attempt_id, &[app.app_id()]).await;
    app.receive(None).await.unwrap();
    app.receive(None).await.unwrap();
    assert!(app.notices().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_notices_receipt_waiting_for_its_records_key_given_up_once_the_client_drops_it() {
    // The wallet holds the payer record unopened after an epoch rotation, as above, and the
    // key doesn't come. The receipt waits in the client's store, shown as waiting for that
    // epoch's key and never as a store failing. Past 21 days from its acceptance the client
    // drops it, never processed: the host is told once, naming it. Once the key comes, bob is
    // asked to send it again, and the copy he sends is taken.
    let w = World::new();
    let mut phone = w.wallet("phone").await;
    let (mut wallet, mut shop, _) = paid_after_failed(&w).await;
    let request = paykit_sdk::RequestRef {
        payee: w.bob_id(),
        request_hash: wallet.payments().await.unwrap()[0].request_hash.unwrap(),
    };
    phone.receive(None).await.unwrap();
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    let sealed_at = w.alice.dispatch().identity_doc().unwrap().data_epoch();
    crate::unrequested::store_bundle(&w, phone.app_id(), &phone.app().cert().clone());
    phone.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    let value = crate::outcome_record::record_value(&mut phone, &request)
        .await
        .unwrap();
    crate::outcome_record::phone_writes(
        &mut phone,
        &request,
        Some(&serde_json::to_vec(&value).unwrap()),
    )
    .await;
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    let newest = w.alice.dispatch().identity_doc().unwrap().data_epoch();
    let cert = wallet.app().cert().clone();
    crate::unrequested::store_bundle_from(&w, wallet.app_id(), &cert, newest);
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    let sent = w.clock.now_ms();
    receipt(&mut shop).await;
    let mut events = Vec::new();
    for _ in 0..pubky_dispatch_client::app::RETRY_EVENT_READS + 2 {
        let summary = wallet.receive(None).await.unwrap();
        assert_eq!(summary.key_epochs_awaited, vec![sealed_at], "{summary:?}");
        assert!(summary.scope_keys_awaited);
        events.extend(summary.report.events);
    }
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, pubky_dispatch_client::app::AppEvent::StoreFailing { .. })),
        "{events:?}"
    );
    assert!(wallet.notices().await.unwrap().is_empty());
    // A day short of the 21 days it still waits.
    w.clock
        .set_ms(sent + pubky_dispatch_client::app::MAX_UNVERIFIED_AGE_MS - DAY_MS);
    let summary = wallet.receive(None).await.unwrap();
    assert_eq!(summary.key_epochs_awaited, vec![sealed_at], "{summary:?}");
    assert!(wallet.notices().await.unwrap().is_empty());
    // Past them the client drops it: the host is told, once, and bob isn't asked while the
    // key is missing.
    w.clock.advance_ms(2 * DAY_MS);
    let summary = wallet.receive(None).await.unwrap();
    assert!(summary.key_epochs_awaited.is_empty(), "{summary:?}");
    let notices = wallet.notices().await.unwrap();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].kind, NoticeKind::MessageGivenUp);
    assert_eq!(notices[0].counterparty, Some(w.bob_id()));
    assert!(notices[0].msg_id.is_some());
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.notices().await.unwrap().len(), 1);
    assert!(crate::common::asked(&wallet, &w.bob_id()).await.is_empty());
    // The key comes: bob is asked, sends the receipt again, and the wallet records it.
    crate::unrequested::store_bundle(&w, wallet.app_id(), &cert);
    wallet.receive(None).await.unwrap();
    assert_eq!(crate::common::asked(&wallet, &w.bob_id()).await.len(), 1);
    shop.receive(None).await.unwrap();
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    let value = crate::outcome_record::record_value(&mut wallet, &request)
        .await
        .unwrap();
    assert!(!value["receipt"].is_null(), "{value}");
}

#[tokio::test]
async fn test_notices_receipt_waiting_for_its_key_never_shown_as_a_store_unavailable() {
    // A receipt whose record is sealed under a key the wallet doesn't hold, over more than
    // the reads that raise `StoreFailing` and the client's bounded wait for a store: the
    // client stores the entry for its key at once, and the report shows it waiting for the
    // key, never a store cause.
    let w = World::new();
    let mut phone = w.wallet("phone").await;
    let (mut wallet, mut shop, _) = paid_after_failed(&w).await;
    let request = paykit_sdk::RequestRef {
        payee: w.bob_id(),
        request_hash: wallet.payments().await.unwrap()[0].request_hash.unwrap(),
    };
    phone.receive(None).await.unwrap();
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    crate::unrequested::store_bundle(&w, phone.app_id(), &phone.app().cert().clone());
    phone.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    let value = crate::outcome_record::record_value(&mut phone, &request)
        .await
        .unwrap();
    crate::outcome_record::phone_writes(
        &mut phone,
        &request,
        Some(&serde_json::to_vec(&value).unwrap()),
    )
    .await;
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    let newest = w.alice.dispatch().identity_doc().unwrap().data_epoch();
    let cert = wallet.app().cert().clone();
    crate::unrequested::store_bundle_from(&w, wallet.app_id(), &cert, newest);
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    receipt(&mut shop).await;
    let mut events = Vec::new();
    for _ in 0..pubky_dispatch_client::app::RETRY_EVENT_READS + 2 {
        let summary = wallet.receive(None).await.unwrap();
        events.extend(summary.report.events);
    }
    for _ in 0..5 {
        w.clock.advance_ms(DAY_MS);
        let summary = wallet.receive(None).await.unwrap();
        assert!(!summary.key_epochs_awaited.is_empty(), "{summary:?}");
        events.extend(summary.report.events);
    }
    let store_causes: Vec<_> = events
        .iter()
        .filter(|e| {
            matches!(
                e,
                pubky_dispatch_client::app::AppEvent::StoreFailing { .. }
                    | pubky_dispatch_client::app::AppEvent::Parked {
                        reason: pubky_dispatch_client::app::ParkReason::StoreUnavailable,
                        ..
                    }
            )
        })
        .collect();
    assert!(store_causes.is_empty(), "{store_causes:?}");
}

/// `backup` restored in place over the wallet's installation on `storage`, its first read
/// done.
async fn restored_in_place(
    w: &World,
    storage: Arc<dyn pubky_dispatch_client::store::StateStore>,
    backup: &paykit_sdk::PaykitBackup,
) -> Paykit {
    let mut wallet = Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut wallet).await;
    wallet
}

#[tokio::test]
async fn test_notices_raised_after_the_backup_kept_through_an_in_place_restore() {
    let w = World::new();
    let storage = store();
    let wallet = w.wallet_on("wallet", Arc::clone(&storage)).await;
    let (mut wallet, mut shop, attempt_id) = paid_after_failed_by(&w, wallet).await;
    let backup = wallet.backup().await.unwrap();
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    receipt(&mut shop).await;
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.notices().await.unwrap().len(), 1);
    drop(wallet);
    // Restored in place from the backup taken before it, the notice the installation raised
    // is still listed: a restore never loses one (Paykit spec 7.2).
    let wallet = restored_in_place(&w, storage, &backup).await;
    let notices = wallet.notices().await.unwrap();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].kind, NoticeKind::PaidAfterFailed);
    assert_eq!(notices[0].attempt_id, Some(attempt_id));
}

/// The key and value of `app`'s one notice of a payment of `kind`, as its local state keeps it.
async fn payment_notice(app: &Paykit, kind: &str) -> (Vec<u8>, serde_json::Value) {
    let held = app.app().protocol_scan("paykit", b"nt/").await.unwrap();
    let mut found = held.into_iter().filter_map(|(key, value)| {
        let value: serde_json::Value = serde_json::from_slice(&value).unwrap();
        (value["d"]["kind"] == kind && value["d"]["attempt_id"].is_string()).then_some((key, value))
    });
    let one = found.next().expect("a payment notice");
    assert!(found.next().is_none());
    one
}

/// Keep `value` at `key` of `app`'s local state, acknowledged as `acknowledged` and raised at
/// `raised_at_ms`: as the wallet would after an acknowledgement, or a raise of the notice again.
async fn put_notice(
    app: &mut Paykit,
    key: &[u8],
    mut value: serde_json::Value,
    acknowledged: bool,
    raised_at_ms: u64,
) {
    value["d"]["acknowledged"] = acknowledged.into();
    value["d"]["raised_at_ms"] = raised_at_ms.into();
    app.app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: key.to_vec(),
                value: serde_json::to_vec(&value).unwrap(),
            }],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn test_notices_held_payment_raised_again_after_the_backup_listed_after_an_in_place_restore()
{
    use crate::certificate::{list, renew};
    use paykit_sdk::AppScopes;
    let w = World::new();
    let storage = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&storage)).await;
    let me = wallet.app_id();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("in flight");
    };
    let first = wallet.app().cert().clone();
    let reduced = renew(&w, me, &AppScopes::new().contacts().build().unwrap(), 1_000);
    let _ = wallet.receive(None).await;
    list(&w, me, &first, &reduced);
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    let (key, value) = payment_notice(&wallet, "held_without_pay").await;
    // Acknowledged, then backed up; dropped by a resume under `paykit_pay` and raised again
    // later, unseen, when the app lost it again.
    let raised = value["d"]["raised_at_ms"].as_u64().unwrap();
    put_notice(&mut wallet, &key, value.clone(), true, raised).await;
    let backup = wallet.backup().await.unwrap();
    put_notice(&mut wallet, &key, value, false, raised + 60_000).await;
    drop(wallet);
    // Restored in place, the installation's notice wins: listed, never hidden by the
    // backup's acknowledgement (Paykit spec 7.2).
    let wallet = restored_in_place(&w, storage, &backup).await;
    let notices = wallet.notices().await.unwrap();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].kind, NoticeKind::HeldWithoutPay);
    assert_eq!(notices[0].attempt_id, Some(attempt_id));
}

#[tokio::test]
async fn test_notices_acknowledged_after_the_backup_stays_acknowledged_after_an_in_place_restore() {
    let w = World::new();
    let storage = store();
    let wallet = w.wallet_on("wallet", Arc::clone(&storage)).await;
    let (mut wallet, mut shop, _) = paid_after_failed_by(&w, wallet).await;
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    receipt(&mut shop).await;
    wallet.receive(None).await.unwrap();
    let (key, value) = payment_notice(&wallet, "paid_after_failed").await;
    let backup = wallet.backup().await.unwrap();
    // Acknowledged in the installation after the backup, which kept it unacknowledged.
    let raised = value["d"]["raised_at_ms"].as_u64().unwrap();
    put_notice(&mut wallet, &key, value, true, raised).await;
    drop(wallet);
    let wallet = restored_in_place(&w, storage, &backup).await;
    assert!(wallet.notices().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_notices_acknowledged_of_a_payment_the_backup_lacks_kept_with_entry_and_dropped_without_one(
) {
    let w = World::new();
    let storage = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&storage)).await;
    let backup = wallet.backup().await.unwrap();
    let (mut wallet, mut shop, attempt_id) = paid_after_failed_by(&w, wallet).await;
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    receipt(&mut shop).await;
    wallet.receive(None).await.unwrap();
    let (key, value) = payment_notice(&wallet, "paid_after_failed").await;
    let raised = value["d"]["raised_at_ms"].as_u64().unwrap();
    put_notice(&mut wallet, &key, value, true, raised).await;
    drop(wallet);
    // An in-place restore keeps the installation's journal entry that the backup lacks
    // (Paykit spec 7.2), so its acknowledged notice stays with that entry and stays hidden.
    let wallet = restored_in_place(&w, Arc::clone(&storage), &backup).await;
    assert!(wallet.notices().await.unwrap().is_empty());
    let held = wallet.app().protocol_scan("paykit", b"nt/").await.unwrap();
    assert!(held.iter().any(|(k, _)| k == &key), "{held:?}");
    let app_id = wallet.app().app_id();
    drop(wallet);

    // Once the journal entry is gone (for example already pruned), an orphan acknowledged
    // notice for it is dropped at an in-place restore and the restore still goes through.
    let ns = pubky_dispatch_client::store::client_namespace(&app_id);
    let mut batch = pubky_dispatch_client::store::WriteBatch::new();
    batch
        .delete(&ns, format!("p/paykit/j/{}", attempt_id.to_text()))
        .unwrap();
    batch
        .delete(&ns, format!("p/paykit/jf/{}", attempt_id.to_text()))
        .unwrap();
    storage.commit(batch).unwrap();
    let backup = crate::common::taken_again(&backup);
    let wallet = restored_in_place(&w, storage, &backup).await;
    let held = wallet.app().protocol_scan("paykit", b"nt/").await.unwrap();
    assert!(held.iter().all(|(k, _)| k != &key), "{held:?}");
}

#[tokio::test]
async fn test_restore_in_place_keeps_only_unacknowledged_outcomes_without_journal_entries() {
    use crate::local_state::{held, held_json, put};

    let w = World::new();
    let storage = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&storage)).await;
    let backup = wallet.backup().await.unwrap();
    let mut shop = w.shop().await;
    for amount in ["1", "2"] {
        let request = request_from(&mut shop, w.alice_id(), draft(amount, w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        let paid = wallet.pay_request(&request, PayOptions::default()).await;
        assert!(matches!(paid.outcome.unwrap(), PayOutcome::Paid { .. }));
    }
    let outcomes = wallet.payment_outcomes().await.unwrap();
    let [seen, unseen]: [PayOutcome; 2] = outcomes.try_into().unwrap();
    wallet.acknowledge_payment_outcome(&seen).await.unwrap();
    let key = format!("po/{}", seen.attempt_id().to_text());
    let acknowledged = held_json(&wallet, &key).await;

    // Pruning leaves the unseen outcome for the host (Paykit spec 7.2). Put the
    // acknowledged one back beside it to give the restore both without entries.
    wallet.resume_payments().await.unwrap();
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    assert!(wallet.payments().await.unwrap().is_empty());
    assert!(held(&wallet, &key).await.is_none());
    put(&mut wallet, &key, &acknowledged).await;
    drop(wallet);

    let wallet = restored_in_place(&w, storage, &backup).await;
    assert!(held(&wallet, &key).await.is_none());
    assert_eq!(wallet.payment_outcomes().await.unwrap(), [unseen]);
}

#[tokio::test]
async fn test_notices_receipt_settles_its_attempt_by_evidence_leaving_the_others() {
    // The claim holds a second attempt, still open, so it keeps its entries: the receipt
    // writes `done` by evidence for the attempt it names, citing its hash, and the other
    // attempt's outcome and flags stay.
    let w = World::new();
    let (mut wallet, mut shop, attempt_id) = paid_after_failed(&w).await;
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let second = [9; 16];
    w.alice
        .dispatch()
        .open_attempt(obligation, second, wallet.app_id())
        .unwrap();
    let mut inspector = w.wallet("inspector").await;
    let shown = |view: &ClaimView| {
        view.attempts
            .iter()
            .find(|attempt| attempt.attempt_id == second)
            .cloned()
            .unwrap()
    };
    let before = inspector
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view;
    receipt(&mut shop).await;
    wallet.receive(None).await.unwrap();
    let hash = receipt_hash(&shop).await;
    let view = done_by_evidence(&mut inspector, &obligation, attempt_id, hash).await;
    assert_eq!(shown(&view), shown(&before));
    assert!(wallet.notices().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_notices_late_receipt_read_refused_for_good_raises_one_from_the_kept_view() {
    // Past the window the claim is read, and the read is refused for good: no `done` can be
    // written, so the own app whose kept view shows the attempt failed tells its user, once,
    // and records the receipt.
    let w = World::new();
    let mut other = w.wallet("second").await;
    let (_wallet, mut shop, attempt_id) = paid_after_failed(&w).await;
    other.receive(None).await.unwrap();
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    receipt(&mut shop).await;
    w.alice.dispatch().fail_next(Fault::Error {
        path: "claims".into(),
        code: ErrorCode::PermissionMissing,
        current: serde_json::Value::Null,
    });
    other.receive(None).await.unwrap();
    let notices = other.notices().await.unwrap();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].kind, NoticeKind::PaidAfterFailed);
    assert_eq!(notices[0].attempt_id, Some(attempt_id));
    assert!(other.requests().await.unwrap()[0].receipt.is_some());
    other.receive(None).await.unwrap();
    assert_eq!(other.notices().await.unwrap(), notices);
}

#[tokio::test]
async fn test_notices_later_copy_of_a_held_receipt_reads_no_claim() {
    // Past the window, a second receipt of the proof the record holds a receipt of already,
    // for an attempt no entry waits on, has nothing left to decide: it reads no claim. The
    // claim read is armed to fail; it is still armed after the copy is taken.
    let w = World::new();
    let mut other = w.wallet("second").await;
    let (wallet, mut shop, attempt_id) = paid_after_failed(&w).await;
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    other.receive(None).await.unwrap();
    receipt(&mut shop).await;
    other.receive(None).await.unwrap();
    w.clock.advance_ms(PAST_THE_CLAIM_MS);
    let view = other.requests().await.unwrap().entries.remove(0);
    let held = other
        .app()
        .shared_record(&view.record)
        .await
        .unwrap()
        .unwrap();
    let record = paykit_lib::records::ActivityRecord::read(
        held.content.value().unwrap(),
        &w.alice_id(),
        paykit_lib::records::ActivitySide::Payer,
    )
    .unwrap();
    let proof = record.proof.unwrap().hash();
    let body = paykit_lib::bodies::PaymentReceipt {
        attempt_id,
        billing_period: None,
        metadata: None,
        payment_reference: None,
    }
    .to_body(2)
    .unwrap();
    w.inject(
        &w.bob,
        "shop",
        &w.alice,
        &[other.app_id()],
        "paykit.payment_receipt",
        vec![proof, view.request.request_hash],
        body,
    );
    w.alice.dispatch().fail_next(Fault::Error {
        path: "claims".into(),
        code: ErrorCode::Conflict,
        current: serde_json::Value::Null,
    });
    other.receive(None).await.unwrap();
    assert!(other.notices().await.unwrap().is_empty());
    // The armed failure answers this read: the copy made none.
    assert!(other.app_mut().read_claim(&obligation).await.is_err());
}

#[tokio::test]
async fn test_notices_stored_receipt_settles_its_attempt_by_evidence() {
    // Within the claim's window, the wallet holds its record unopened after an epoch rotation,
    // so the receipt is kept and written later, from the store: that write records `done` by
    // evidence for the attempt the receipt names, citing its hash, and leaves the claim's
    // other attempt as it was.
    let w = World::new();
    let mut phone = w.wallet("phone").await;
    let (mut wallet, mut shop, attempt_id) = paid_after_failed(&w).await;
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let request = paykit_sdk::RequestRef {
        payee: w.bob_id(),
        request_hash: wallet.payments().await.unwrap()[0].request_hash.unwrap(),
    };
    phone.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    crate::unrequested::store_bundle(&w, phone.app_id(), &phone.app().cert().clone());
    phone.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    let value = crate::outcome_record::record_value(&mut phone, &request)
        .await
        .unwrap();
    crate::outcome_record::phone_writes(
        &mut phone,
        &request,
        Some(&serde_json::to_vec(&value).unwrap()),
    )
    .await;
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    let newest = w.alice.dispatch().identity_doc().unwrap().data_epoch();
    let cert = wallet.app().cert().clone();
    crate::unrequested::store_bundle_from(&w, wallet.app_id(), &cert, newest);
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    let second = [9; 16];
    w.alice
        .dispatch()
        .open_attempt(obligation, second, phone.app_id())
        .unwrap();
    let mut inspector = w.wallet("inspector").await;
    let before = inspector
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view;
    receipt(&mut shop).await;
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    // Kept, not written: the record's key isn't held yet.
    let unwritten = inspector
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view;
    assert_ne!(unwritten.status, ClaimStatus::Settled);
    crate::unrequested::store_bundle(&w, wallet.app_id(), &cert);
    for _ in 0..3 {
        wallet.receive(None).await.unwrap();
    }
    let view = done_by_evidence(
        &mut inspector,
        &obligation,
        attempt_id,
        receipt_hash(&shop).await,
    )
    .await;
    let shown = |view: &ClaimView| {
        view.attempts
            .iter()
            .find(|attempt| attempt.attempt_id == second)
            .cloned()
            .unwrap()
    };
    assert_eq!(shown(&view), shown(&before));
    assert!(wallet.notices().await.unwrap().is_empty());
    let value = crate::outcome_record::record_value(&mut wallet, &request)
        .await
        .unwrap();
    assert!(!value["receipt"].is_null(), "{value}");
}

#[tokio::test]
async fn test_notices_receipt_placed_by_an_app_that_wrote_nothing_still_settles_at_the_next() {
    // Two own apps that keep no view of the claim get the same receipt. The first's claim read
    // is refused for good: it places the receipt and writes nothing on the claim. The second
    // finds the receipt in the record, but nothing shows the claim's `done` written: it reads
    // the claim and writes it.
    let w = World::new();
    let (wallet, mut shop, attempt_id) = paid_after_failed(&w).await;
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    drop(wallet);
    let mut first = w.wallet("second").await;
    let mut next = w.wallet("third").await;
    first.receive(None).await.unwrap();
    next.receive(None).await.unwrap();
    receipt(&mut shop).await;
    w.alice.dispatch().fail_next(Fault::Error {
        path: "claims".into(),
        code: ErrorCode::PermissionMissing,
        current: serde_json::Value::Null,
    });
    first.receive(None).await.unwrap();
    assert!(first.requests().await.unwrap()[0].receipt.is_some());
    let mut inspector = w.wallet("inspector").await;
    let unwritten = inspector
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(unwritten.view.status, ClaimStatus::Settled);
    next.receive(None).await.unwrap();
    let claim = inspector
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.view.status, ClaimStatus::Settled);
    let named = claim
        .view
        .attempts
        .iter()
        .find(|attempt| attempt.attempt_id == attempt_id.to_bytes())
        .unwrap();
    assert_eq!(named.outcome, pubky_dispatch_core::claims::Outcome::Done);
}
