//! A failed attempt known paid makes its obligation paid: no new attempt is made for it,
//! automatically or by hand, whatever the user confirms, and the payment's proof is sent
//! (Paykit spec 7.2, "a payment reported failed may still complete", No second execution).

use paykit_lib::bodies::PaymentReceipt;
use paykit_lib::{AttemptId, Body};
use paykit_sdk::rail::Behaviour;
use std::sync::Arc;

use paykit_sdk::{
    AppScopes, NoticeKind, PayOptions, PayOutcome, Paykit, PaykitConfig, PaymentDoubt,
    RailDeclaration, Refusal, RequestRef, Resolution,
};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::Fault;

use pubky_dispatch_core::enc::b64;
use pubky_dispatch_core::records::DAY_MS;

use serde_json::{json, Value};

use crate::common::{draft, request_from, World, BOB_ORIGIN};
use crate::period_payments::{
    by_user, february, january, paid_over_a_pending_payment, period_record, subscribed,
};

/// A request `wallet` pays by hand, its method leaving the payment pending.
async fn handed_off(w: &World, wallet: &mut Paykit) -> (RequestRef, AttemptId) {
    let mut shop = w.shop().await;
    handed_off_with(w, wallet, &mut shop, draft("3", w.clock.now_ms())).await
}

/// [`handed_off`], for the request `sent` from `shop`.
pub(crate) async fn handed_off_with(
    w: &World,
    wallet: &mut Paykit,
    shop: &mut Paykit,
    sent: paykit_sdk::RequestDraft,
) -> (RequestRef, AttemptId) {
    request_from(shop, w.alice_id(), sent).await;
    wallet.receive(None).await.unwrap();
    let request = wallet.requests().await.unwrap()[0].request;
    w.rail.next(Behaviour::Hang);
    let first = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(first, PayOutcome::Pending { .. }), "{first:?}");
    (request, first.attempt_id())
}

/// The user confirms `attempt` failed while its method still has it.
pub(crate) async fn user_resolved_failed(wallet: &mut Paykit, attempt: AttemptId) {
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    wallet
        .resolve_attempt(
            &obligation,
            attempt,
            Resolution::Failed,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
}

/// The claim of `wallet`'s first payment, its step and attempts, which a refusal leaves as
/// it is: no attempt is opened on it.
pub(crate) async fn claim_of(wallet: &mut Paykit) -> (u64, Vec<[u8; 16]>) {
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let view = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view;
    (
        view.step,
        view.attempts.iter().map(|a| a.attempt_id).collect(),
    )
}

/// A request of `shop` that `wallet` paid again once its user had confirmed the first payment
/// failed. The second's proof is in the wallet's record, and waits for the payee's service,
/// which is out of reach.
async fn paid_again(
    w: &World,
    wallet: &mut Paykit,
    shop: &mut Paykit,
) -> (RequestRef, AttemptId, AttemptId) {
    let sent = draft("3", w.clock.now_ms());
    let (request, first) = handed_off_with(w, wallet, shop, sent).await;
    user_resolved_failed(wallet, first).await;
    let doubt = doubt_shown(wallet, &request).await;
    // The payee's service is out of reach when the second payment's proof is sent.
    w.router.remove(BOB_ORIGIN);
    let again = PayOptions::default().with_may_be_paid_confirmed(doubt);
    let second = wallet.pay_request(&request, again).await.outcome.unwrap();
    assert!(matches!(second, PayOutcome::Paid { .. }), "{second:?}");
    (request, first, second.attempt_id())
}

/// [`paid_again`], and the first payment then went through: its proof reaches the payee before
/// the second's.
async fn paid_twice(
    w: &World,
    wallet: &mut Paykit,
    shop: &mut Paykit,
) -> (RequestRef, AttemptId, AttemptId) {
    let paid = paid_again(w, wallet, shop).await;
    first_goes_through(w, wallet, paid.1).await;
    paid
}

/// The payee's service can be reached again, and `wallet`'s payment `first`, marked failed,
/// goes through: its proof is sent before the one still waiting.
async fn first_goes_through(w: &World, wallet: &mut Paykit, first: AttemptId) {
    w.router.add_dispatch(BOB_ORIGIN, w.bob.dispatch());
    w.rail.settle(&first, true);
    wallet.resume_payments().await.unwrap();
    w.clock.advance_ms(11 * 60_000);
    wallet.app_mut().flush_outbox().await.unwrap();
}

/// [`paid_twice`], for January of a subscription.
async fn january_paid_twice(
    w: &World,
    wallet: &mut Paykit,
    shop: &mut Paykit,
) -> (RequestRef, AttemptId) {
    let (request, _) = subscribed(w, shop, wallet).await;
    w.router.remove(BOB_ORIGIN);
    let (first, second) = paid_over_a_pending_payment(w, wallet, None, &request).await;
    first_goes_through(w, wallet, first).await;
    let held = period_record(w, wallet, &request, january()).await.unwrap();
    let held = held.proof.unwrap();
    assert!(matches!(held.body(), Body::PaymentProof(proof) if proof.attempt_id == second));
    (request, first)
}

/// The attempts `wallet` told its user were paid after they were marked failed, and how many
/// messages it told as given up.
async fn told(wallet: &Paykit) -> (Vec<AttemptId>, usize) {
    let notices = wallet.notices().await.unwrap();
    let of = |kind| notices.iter().filter(move |n| n.kind == kind);
    (
        of(NoticeKind::PaidAfterFailed)
            .filter_map(|n| n.attempt_id)
            .collect(),
        of(NoticeKind::MessageGivenUp).count(),
    )
}

#[tokio::test]
async fn test_paid_after_failure_receipt_of_the_payment_its_record_doesnt_hold() {
    // The payee credits the first of two payments of one request, and the payer's record holds
    // the second's proof. The wallet that made both checks the receipt against the proof it
    // sent, and tells its user that the payment marked failed was paid. The record reflects
    // the receipt, so the user's other wallet is done with it too, and neither gives it up
    // (Paykit spec 7.2, 7.3).
    let w = World::new();
    let mut phone = w.wallet("phone").await;
    let mut tablet = w.wallet("tablet").await;
    let mut shop = w.shop().await;
    let (request, first, second) = paid_twice(&w, &mut phone, &mut shop).await;
    shop.receive(None).await.unwrap();
    let sale = shop.payee_activity().await.unwrap()[0].clone();
    assert_eq!(sale.attempt_id, Some(first), "the second is {second:?}");
    assert_eq!(told(&phone).await, (vec![], 0));
    let receipt = shop.confirm_payment(&sale.record).await.unwrap().unwrap();
    // The tablet reads it first, and can't check it.
    tablet.receive(None).await.unwrap();
    assert_eq!(crate::stored::kept(&tablet, "pr/").await.len(), 1);
    phone.receive(None).await.unwrap();
    assert_eq!(told(&phone).await, (vec![first], 0));
    let key = phone.request(&request).await.unwrap().record;
    let held = phone.app().shared_record(&key).await.unwrap().unwrap();
    let value: Value = serde_json::from_slice(held.content.value().unwrap()).unwrap();
    assert!(value["receipt"].is_null(), "{value}");
    assert!(value["msg_ids"]
        .as_array()
        .unwrap()
        .contains(&json!(receipt)));
    for wallet in [&mut phone, &mut tablet] {
        wallet.receive(None).await.unwrap();
        assert!(crate::stored::kept(wallet, "pr/").await.is_empty());
    }
    w.clock.advance_ms(paykit_sdk::KEPT_MESSAGE_MS);
    for wallet in [&mut phone, &mut tablet] {
        wallet.receive(None).await.unwrap();
        assert_eq!(told(wallet).await.1, 0);
    }
}

#[tokio::test]
async fn test_paid_after_failure_receipt_of_a_proof_never_sent_waits() {
    // The receipts name a proof the wallet never sent: one for the first payment's attempt, and
    // one for the attempt of another request's payment. They confirm nothing here, and wait,
    // and the wallet receives as before (Paykit spec 7.3).
    let w = World::new();
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let (request, first, _) = paid_twice(&w, &mut phone, &mut shop).await;
    let other = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    phone.receive(None).await.unwrap();
    let paid = phone.pay_request(&other, PayOptions::default()).await;
    let phones = [phone.app_id()];
    for attempt in [first, paid.outcome.unwrap().attempt_id()] {
        let proof = crate::receipts::requested_proof(&w, &phone, &shop, &request, attempt);
        let receipt = crate::receipts::signed_receipt(&w, &shop, &request, &proof);
        w.deliver(&w.bob, "shop", &w.alice, &phones, receipt.plaintext());
    }
    for _ in 0..2 {
        phone.receive(None).await.unwrap();
        assert_eq!(crate::stored::kept(&phone, "pr/").await.len(), 2);
        assert_eq!(told(&phone).await, (vec![], 0));
    }
}

#[tokio::test]
async fn test_paid_after_failure_receipt_of_a_proof_whose_answer_was_lost() {
    // The payee's service takes the first payment's proof, and its answer is lost, so the
    // proof still waits in the wallet to be sent. The payee credits it: the receipt confirms
    // the payment all the same, before the proof went again (Paykit spec 7.3).
    let w = World::new();
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let (_, first, _) = paid_again(&w, &mut phone, &mut shop).await;
    w.router.add_dispatch(BOB_ORIGIN, w.bob.dispatch());
    // The answers to the acceptance still waiting and to the first payment's proof are lost.
    for _ in 0..2 {
        let path = "/inbox".into();
        w.bob.dispatch().fail_next(Fault::LoseAnswer { path });
    }
    w.rail.settle(&first, true);
    phone.resume_payments().await.unwrap();
    shop.receive(None).await.unwrap();
    let sale = shop.payee_activity().await.unwrap()[0].clone();
    assert_eq!(sale.attempt_id, Some(first));
    shop.confirm_payment(&sale.record).await.unwrap().unwrap();
    w.router.remove(BOB_ORIGIN);
    assert_eq!(told(&phone).await, (vec![], 0));
    phone.receive(None).await.unwrap();
    // Neither proof has an answer yet.
    let proof = "paykit.payment_proof";
    let queued = phone.app().queued_messages("paykit").await.unwrap();
    assert_eq!(queued.iter().filter(|q| q.kind == proof).count(), 2);
    let sent = phone.app().sent_to(&w.bob_id(), 0, u64::MAX).await.unwrap();
    assert!(sent.iter().all(|sent| sent.kind != proof), "{sent:?}");
    assert_eq!(told(&phone).await, (vec![first], 0));
    assert!(crate::stored::kept(&phone, "pr/").await.is_empty());
}

#[tokio::test]
async fn test_paid_after_failure_receipt_under_another_messages_id_waits() {
    // The payee gives its receipt the `msg_id` of the payer's rejection, which the payer's
    // record holds with no proof. No own app has checked the receipt, so it isn't taken as one
    // the record reflects: it waits for the proof it names (Paykit spec 7.3).
    let w = World::new();
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("3", w.clock.now_ms())).await;
    phone.receive(None).await.unwrap();
    let rejection = phone.reject_request(&request, None).await.unwrap();
    let attempt = AttemptId::from_bytes([9; 16]);
    let proof = crate::receipts::requested_proof(&w, &phone, &shop, &request, attempt);
    let receipt = crate::receipts::signed_receipt(&w, &shop, &request, &proof);
    let mut message = receipt.message().clone();
    message.msg_id = rejection;
    let receipt = message.sign(&w.bob.identity().app_keys("shop")).unwrap();
    w.deliver(&w.bob, "shop", &w.alice, &[phone.app_id()], &receipt);
    for _ in 0..2 {
        phone.receive(None).await.unwrap();
        assert_eq!(crate::stored::kept(&phone, "pr/").await.len(), 1);
    }
}

#[tokio::test]
async fn test_paid_after_failure_receipt_of_a_periods_second_payment() {
    // The same for a Billing Period: the payee credits January by the payment whose proof the
    // payer's period record doesn't hold. The wallet that sent that proof takes the receipt,
    // the period record reflects it, and no own wallet gives it up (Paykit spec 6, "One
    // message per role"; 7.3).
    let w = World::new();
    let mut phone = w.wallet("phone").await;
    let mut tablet = w.wallet("tablet").await;
    let mut shop = w.shop().await;
    let (request, first) = january_paid_twice(&w, &mut phone, &mut shop).await;
    shop.receive(None).await.unwrap();
    let sold = shop.payee_activity().await.unwrap()[0].periods[0].record;
    assert_eq!(told(&phone).await, (vec![], 0));
    let receipt = shop.confirm_payment(&sold).await.unwrap().unwrap();
    // The tablet reads it first, and can't check it.
    tablet.receive(None).await.unwrap();
    assert_eq!(crate::stored::kept(&tablet, "pr/").await.len(), 1);
    phone.receive(None).await.unwrap();
    assert_eq!(told(&phone).await, (vec![first], 0));
    let held = period_record(&w, &phone, &request, january()).await;
    let held = held.unwrap();
    assert!(held.receipt.is_none());
    assert!(held.msg_ids.contains(&receipt), "{:?}", held.msg_ids);
    for wallet in [&mut phone, &mut tablet] {
        wallet.receive(None).await.unwrap();
        assert!(crate::stored::kept(wallet, "pr/").await.is_empty());
    }
    w.clock.advance_ms(paykit_sdk::KEPT_MESSAGE_MS);
    for wallet in [&mut phone, &mut tablet] {
        wallet.receive(None).await.unwrap();
        assert_eq!(told(wallet).await.1, 0);
    }
}

#[tokio::test]
async fn test_paid_after_failure_receipt_of_another_periods_proof_waits() {
    // Both receipts name a proof their period's record doesn't hold. February's names the one
    // this wallet sent of its second payment of January, and January's names one it never
    // sent. Neither confirms anything here, and both wait (Paykit spec 7.3).
    let w = World::new();
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let (request, first) = january_paid_twice(&w, &mut phone, &mut shop).await;
    w.clock.set_ms(february().starts_at);
    let paid = by_user(&mut phone, &request, february(), PayOptions::default()).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    let sent = phone.app().sent_to(&w.bob_id(), 0, u64::MAX).await.unwrap();
    let of_first = json!(first.to_text());
    let mut proofs = sent.iter().filter(|sent| {
        let message: Value = serde_json::from_slice(sent.plaintext.json()).unwrap();
        message["body"]["attempt_id"] == of_first
    });
    let sent = proofs.next().unwrap().plaintext.hash();
    for (period, proof) in [(february(), sent), (january(), [7; 32])] {
        let body = PaymentReceipt {
            attempt_id: first,
            billing_period: Some(period),
            metadata: None,
            payment_reference: None,
        };
        let refs = vec![proof, request.request_hash];
        let body = body.to_body(2).unwrap();
        let receipt = w.sign_as(
            &w.bob,
            "shop",
            &w.alice,
            "paykit.payment_receipt",
            refs,
            body,
        );
        w.deliver(&w.bob, "shop", &w.alice, &[phone.app_id()], &receipt);
    }
    for _ in 0..2 {
        phone.receive(None).await.unwrap();
        assert_eq!(crate::stored::kept(&phone, "pr/").await.len(), 2);
        assert_eq!(told(&phone).await, (vec![], 0));
    }
}

fn already_paid(outcome: paykit_sdk::Result<PayOutcome>) {
    let error = outcome.unwrap_err();
    assert_eq!(error.refusal(), Some(&Refusal::AlreadyPaid), "{error:?}");
}

#[tokio::test]
async fn test_paid_after_failure_method_corrects_its_failure_no_second_payment() {
    // The method reports the payment failed, and its failure is written; it then answers
    // that the payment was made after all. Asked before a resume has learned that, the
    // wallet makes no new attempt, automatically or by hand, and keeps the answer: the next
    // resume reports the payment paid, once, and sends its proof.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let (request, attempt) = handed_off(&w, &mut wallet).await;
    w.rail.settle(&attempt, false);
    let failed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(failed.as_slice(), [PayOutcome::Failed { attempt_id, .. }] if *attempt_id == attempt),
        "{failed:?}"
    );
    w.rail.complete_after_failure(&attempt);
    let claim = claim_of(&mut wallet).await;
    already_paid(
        wallet
            .pay_request_automatically(&request, PayOptions::default())
            .await
            .outcome,
    );
    assert_eq!(claim_of(&mut wallet).await, claim);
    // The answer is kept: the next call doesn't pay either.
    assert!(wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .is_err());
    assert_eq!(
        w.rail.all_pay_calls().len(),
        1,
        "one payment reaches the method"
    );
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [PayOutcome::Paid { attempt_id, proof_msg_id: Some(_), .. }] if *attempt_id == attempt
        ),
        "{resumed:?}"
    );
    already_paid(
        wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
    );
    assert_eq!(w.rail.pay_calls(&attempt), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_paid_after_failure_user_resolved_failure_the_method_answers_paid() {
    // The user confirms a failure the method later answers paid: the payment by hand is
    // refused as already paid, which no confirmation of a doubt passes, and the answer is
    // kept so the next resume sends the proof.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let (request, attempt) = handed_off(&w, &mut wallet).await;
    user_resolved_failed(&mut wallet, attempt).await;
    w.rail.settle(&attempt, true);
    let claim = claim_of(&mut wallet).await;
    already_paid(
        wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
    );
    assert_eq!(claim_of(&mut wallet).await, claim);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
    // The obligation is named paid with the proof, so it stays paid once no claim lists
    // the attempt.
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    assert!(holds(&wallet, &format!("ps/{}", b64(&obligation))).await);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [PayOutcome::Paid { attempt_id, proof_msg_id: Some(_), .. }] if *attempt_id == attempt
        ),
        "{resumed:?}"
    );
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_paid_after_failure_second_wallet_keeps_the_sighting_without_history() {
    // A second wallet of the user, which didn't make the attempt, finds it paid in the
    // method's history and keeps that sighting: once the method keeps no history, the kept
    // sighting still refuses a new attempt.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let (_, attempt) = handed_off(&w, &mut wallet).await;
    user_resolved_failed(&mut wallet, attempt).await;
    w.rail.settle(&attempt, true);
    let claim = claim_of(&mut wallet).await;
    let mut second = w.wallet("second").await;
    second.receive(None).await.unwrap();
    let request = second.requests().await.unwrap()[0].request;
    already_paid(
        second
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
    );
    w.rail.set_declaration(RailDeclaration::new(
        paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
        paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
    ));
    already_paid(
        second
            .pay_request_automatically(&request, PayOptions::default())
            .await
            .outcome,
    );
    already_paid(
        second
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
    );
    assert_eq!(claim_of(&mut wallet).await, claim);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_paid_after_failure_a_doubt_confirmed_before_the_payment_completed_passes_nothing() {
    // The user is shown a failed attempt still pending at the method and confirms that
    // doubt; the method then answers that the payment was made. The confirmation given
    // earlier pays nothing: the obligation is paid.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let (request, attempt) = handed_off(&w, &mut wallet).await;
    user_resolved_failed(&mut wallet, attempt).await;
    let shown = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let Some(Refusal::MayBePaid {
        doubt: Some(doubt), ..
    }) = shown.refusal()
    else {
        panic!("{shown:?}");
    };
    assert_eq!(doubt.pending_at_method, vec![attempt]);
    let confirmed = PayOptions::default().with_may_be_paid_confirmed((**doubt).clone());
    w.rail.settle(&attempt, true);
    let claim = claim_of(&mut wallet).await;
    already_paid(wallet.pay_request(&request, confirmed).await.outcome);
    assert_eq!(claim_of(&mut wallet).await, claim);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_paid_after_failure_resolved_unknown_then_failed_sends_the_proof() {
    // The user resolves the orphaned attempt as unknown, then as failed; the method then
    // answers that it was paid. The claim shows the attempt failed, which the kept answer
    // follows, so the next resume reports the payment paid and sends its proof.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let (request, attempt) = handed_off(&w, &mut wallet).await;
    w.clock.set_ms(w.clock.now_ms() + 3 * 24 * 3_600_000);
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    for resolution in [Resolution::Unknown, Resolution::Failed] {
        wallet
            .resolve_attempt(&obligation, attempt, resolution, UserConfirmed::new())
            .await
            .unwrap();
    }
    w.rail.settle(&attempt, true);
    let claim = claim_of(&mut wallet).await;
    already_paid(
        wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
    );
    assert_eq!(claim_of(&mut wallet).await, claim);
    // The kept answer follows the claim, which shows the attempt failed: a receipt that
    // comes once the claim is gone tells the user a payment marked failed was paid.
    let entry =
        crate::local_state::held_json(&wallet, &crate::local_state::journal(&attempt)).await;
    assert_eq!(
        entry["d"]["failed_on_claim"],
        serde_json::json!(true),
        "{entry}"
    );
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [PayOutcome::Paid { attempt_id, proof_msg_id: Some(_), .. }] if *attempt_id == attempt
        ),
        "{resumed:?}"
    );
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_paid_after_failure_named_paid_once_its_claim_is_gone() {
    // A second wallet of the user finds the failed attempt paid in the method's history. The
    // claim, with no deadline, is later deleted, so no claim lists the attempt any more: the
    // obligation is still paid, by hand or automatically (Paykit spec 7.1, No new attempt
    // once paid).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, attempt) = handed_off_with(&w, &mut wallet, &mut shop, undated()).await;
    user_resolved_failed(&mut wallet, attempt).await;
    w.rail.settle(&attempt, true);
    let mut second = w.wallet("second").await;
    second.receive(None).await.unwrap();
    let request = second.requests().await.unwrap()[0].request;
    already_paid(
        second
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
    );
    // The apps' certificates are renewed halfway, the payee's too, so all stay current past
    // the 400 days after which the Dispatch deletes a claim pinned to no deadline: nothing
    // but the rule stops a second payment.
    let start = w.clock.now_ms();
    w.clock.set_ms(start + 200 * DAY_MS);
    renew_all(
        &w,
        &mut [("wallet", &mut wallet), ("second", &mut second)],
        &mut shop,
    )
    .await;
    w.clock
        .set_ms(start + pubky_dispatch_core::claims::MAX_CLAIM_AGE_MS + DAY_MS);
    second.receive(None).await.unwrap();
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    assert!(second
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .is_none());
    // A resume keeps what it found: with no deadline, the obligation stays paid for good.
    second.resume_payments().await.unwrap();
    for automatic in [false, true] {
        let outcome = if automatic {
            second
                .pay_request_automatically(&request, PayOptions::default())
                .await
        } else {
            second.pay_request(&request, PayOptions::default()).await
        };
        already_paid(outcome.outcome);
    }
    // A backup carries the record and the sighting it names, and a restore into an empty
    // store writes both.
    let backup = second.backup().await.unwrap();
    let restored = Paykit::restore(
        w.env(&w.alice, crate::common::store()),
        paykit_sdk::PaykitConfig::default(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert!(holds(&restored, &format!("ps/{}", b64(&obligation))).await);
    assert!(holds(&restored, &format!("jf/{}", attempt.to_text())).await);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// A request with no deadline: no payment deadline and no proposal expiry.
pub(crate) fn undated() -> paykit_sdk::RequestDraft {
    let mut endpoints = std::collections::BTreeMap::new();
    endpoints.insert(
        crate::common::endpoint("btc-lightning-bolt11"),
        paykit_lib::PaymentEndpointPayload::new("lnbc1invoice").unwrap(),
    );
    paykit_sdk::RequestDraft::new(
        crate::common::btc("3"),
        paykit_lib::PaymentReference::new("order-1").unwrap(),
        paykit_lib::bodies::RequestDestination::Endpoints(endpoints),
    )
}

/// Renew the certificates of alice's `wallets` and of bob's `shop`, so all stay current
/// across a long clock jump.
pub(crate) async fn renew_all(w: &World, wallets: &mut [(&str, &mut Paykit)], shop: &mut Paykit) {
    let pay = paykit_sdk::AppScopes::new().pay().build().unwrap();
    let request_scopes = paykit_sdk::AppScopes::new().request().build().unwrap();
    let mut apps: Vec<_> = wallets
        .iter_mut()
        .map(|(name, app)| (&w.alice, *name, &mut **app, &pay))
        .collect();
    apps.push((&w.bob, "shop", shop, &request_scopes));
    for (signer, name, app, scopes) in apps {
        let old = app.app().cert().clone();
        let renewed = crate::certificate::renew_for(w, signer, name, app.app_id(), scopes, 1_000);
        app.receive(None).await.unwrap();
        crate::certificate::list_for(signer, app.app_id(), &old, &renewed);
        app.receive(None).await.unwrap();
    }
}

/// Whether Paykit keeps anything at `key` of `wallet`'s state.
pub(crate) async fn holds(wallet: &Paykit, key: &str) -> bool {
    wallet
        .app()
        .protocol_get("paykit", key.as_bytes())
        .await
        .unwrap()
        .is_some()
}

#[tokio::test]
async fn test_paid_after_failure_named_paid_goes_once_its_obligation_cannot_be_paid() {
    // The obligation found paid after a failure has a deadline: the record of it stays until
    // the 30 days the Dispatch keeps the claim after it are over, and then goes; the
    // sighting it named stays, as any other strong sighting does.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    // Due before the proposal's expiry, so the payment deadline is the obligation's.
    let deadline = w.clock.now_ms() + 12 * crate::common::HOUR_MS;
    let mut shop = w.shop().await;
    let (_, attempt) = handed_off_with(
        &w,
        &mut wallet,
        &mut shop,
        draft("3", w.clock.now_ms()).with_payment_deadline_ms(deadline),
    )
    .await;
    user_resolved_failed(&mut wallet, attempt).await;
    w.rail.settle(&attempt, true);
    let mut second = w.wallet("second").await;
    second.receive(None).await.unwrap();
    let request = second.requests().await.unwrap()[0].request;
    already_paid(
        second
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
    );
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let record = format!("ps/{}", b64(&obligation));
    let facts = format!("jf/{}", attempt.to_text());
    assert!(holds(&second, &record).await && holds(&second, &facts).await);

    let bound = deadline + 30 * DAY_MS;
    w.clock.set_ms(bound - DAY_MS);
    second.receive(None).await.unwrap();
    second.resume_payments().await.unwrap();
    assert!(holds(&second, &record).await && holds(&second, &facts).await);

    w.clock.set_ms(bound + 60_000);
    second.receive(None).await.unwrap();
    second.resume_payments().await.unwrap();
    assert!(!holds(&second, &record).await);
    assert!(holds(&second, &facts).await);
}

#[tokio::test]
async fn test_paid_after_failure_named_paid_without_its_sighting_is_a_corrupt_store() {
    // The record and the sighting it names are written and pruned together, so a record
    // naming an attempt whose facts are gone is a corrupt store, and nothing is paid.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let (_, attempt) = handed_off(&w, &mut wallet).await;
    user_resolved_failed(&mut wallet, attempt).await;
    w.rail.settle(&attempt, true);
    let installed = crate::common::store();
    let mut second = w
        .wallet_on("second", std::sync::Arc::clone(&installed))
        .await;
    second.receive(None).await.unwrap();
    let request = second.requests().await.unwrap()[0].request;
    let before = second.backup().await.unwrap();
    already_paid(
        second
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
    );
    second
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Delete {
                key: format!("jf/{}", attempt.to_text()).into_bytes(),
            }],
        )
        .await
        .unwrap();
    let error = second
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(crate::common::is_corrupt(&error), "{error:?}");
    assert_eq!(w.rail.all_pay_calls().len(), 1);

    // A backup or restore refuses it, saying which side lacks the sighting and naming no
    // attempt: a backup that names the obligation without it, which no store makes whole;
    // or the installation's record, under a backup from before the sighting, which an empty
    // store drops.
    let refused = |error: String, said: &str| {
        assert!(error.contains(said), "{error}");
        assert!(!error.contains(&attempt.to_text()), "{error}");
    };
    refused(
        second.backup().await.err().unwrap().to_string(),
        "the backup names an obligation paid without its sighting (restore from another backup)",
    );
    drop(second);
    refused(
        Paykit::restore(
            w.env(&w.alice, installed),
            paykit_sdk::PaykitConfig::default(),
            &before,
            std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
            w.timer(),
        )
        .await
        .err()
        .unwrap()
        .to_string(),
        "the installation names an obligation paid without its sighting (restore into an empty \
         store, or from another backup)",
    );
}

/// This wallet's own attempt, failed on its claim, found paid: the proof is learned and the
/// obligation named paid by the request's deadline, and the next resume sends the proof.
/// Where `receipt`, the payee's receipt then settles the claim. The clock then passes the
/// deadline and the 30 days after it, and a resume prunes. Returns whether the record, the
/// entry and its facts are then held, and the facts before and after.
async fn own_entry_past_its_record(
    receipt: bool,
    dated: bool,
) -> ([bool; 3], Value, Option<Value>) {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let start = w.clock.now_ms();
    let deadline = start + 12 * crate::common::HOUR_MS;
    let sent = if dated {
        draft("3", start).with_payment_deadline_ms(deadline)
    } else {
        undated()
    };
    let request = request_from(&mut shop, w.alice_id(), sent).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let attempt = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
        .attempt_id();
    user_resolved_failed(&mut wallet, attempt).await;
    w.rail.settle(&attempt, true);
    already_paid(
        wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
    );
    wallet.resume_payments().await.unwrap();
    if receipt {
        shop.receive(None).await.unwrap();
        let record = shop.payee_activity().await.unwrap()[0].record;
        assert!(shop.confirm_payment(&record).await.unwrap().is_some());
        wallet.receive(None).await.unwrap();
    }
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let record = format!("ps/{}", b64(&obligation));
    let facts_key = format!("jf/{}", attempt.to_text());
    let entry_key = crate::local_state::journal(&attempt);
    assert!(holds(&wallet, &record).await);
    let facts = crate::local_state::held_json(&wallet, &facts_key).await;
    assert!(facts["d"]["proof"].is_object(), "{facts}");

    if dated {
        w.clock.set_ms(deadline + 30 * DAY_MS + 60_000);
    } else {
        // Past the 400 days after which an entry with no deadline is pruned.
        w.clock.set_ms(start + 200 * DAY_MS);
        renew_all(&w, &mut [("wallet", &mut wallet)], &mut shop).await;
        w.clock
            .set_ms(start + pubky_dispatch_core::claims::MAX_CLAIM_AGE_MS + DAY_MS);
    }
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    if !dated {
        // Whatever the store holds, the obligation stays paid.
        already_paid(
            wallet
                .pay_request(&request, PayOptions::default())
                .await
                .outcome,
        );
    }
    let after = crate::local_state::held(&wallet, &facts_key)
        .await
        .map(|bytes| serde_json::from_slice(&bytes).unwrap());
    (
        [
            holds(&wallet, &record).await,
            holds(&wallet, &entry_key).await,
            after.is_some(),
        ],
        facts,
        after,
    )
}

#[tokio::test]
async fn test_paid_after_failure_own_entry_outlives_its_record_with_its_facts() {
    // No receipt comes, so the entry waits for it: once the record goes, the entry and its
    // facts, with the proof and the claim's failure, stay as they were.
    let (held, facts, after) = own_entry_past_its_record(false, true).await;
    assert_eq!(held, [false, true, true]);
    assert_eq!(facts["d"]["failed_on_claim"], json!(true));
    assert_eq!(after, Some(facts));
}

#[tokio::test]
async fn test_paid_after_failure_own_entry_settled_goes_with_its_record() {
    // The receipt settles the claim: once the deadline and the 30 days after it are past,
    // the record, the entry and its facts all go; the proof's own sighting keeps nothing.
    let (held, _, _) = own_entry_past_its_record(true, true).await;
    assert_eq!(held, [false, false, false]);
}

/// A store that keeps, for each batch committed, the keys it puts and deletes, and the keys
/// read one by one.
#[derive(Default)]
pub(crate) struct RecordingStore {
    inner: pubky_dispatch_client::store::MemoryStore,
    puts: std::sync::Mutex<Vec<Recorded>>,
    reads: std::sync::Mutex<Keys>,
}

/// Store keys, in the order a batch writes them.
type Keys = Vec<Vec<u8>>;

/// The keys one batch puts, each with its value, and the keys it deletes.
#[derive(Default)]
struct Recorded {
    puts: Vec<(Vec<u8>, Vec<u8>)>,
    deletes: Keys,
    /// How many keys were read before it.
    reads: usize,
}

impl RecordingStore {
    /// The keys read one by one between the first batches that put Paykit's keys `keys`.
    pub(crate) fn read_between(&self, keys: [&str; 2]) -> Keys {
        let batches = self.puts.lock().unwrap();
        let mut at = keys.map(|key| {
            let key = format!("p/paykit/{key}").into_bytes();
            let mut puts = batches.iter();
            let first = puts.find(|batch| batch.puts.iter().any(|(put, _)| *put == key));
            first.unwrap().reads
        });
        at.sort_unstable();
        self.reads.lock().unwrap()[at[0]..at[1]].to_vec()
    }

    fn record(&self, batch: &pubky_dispatch_client::store::WriteBatch) {
        use pubky_dispatch_client::store::Write;
        let mut recorded = Recorded {
            reads: self.reads.lock().unwrap().len(),
            ..Recorded::default()
        };
        for write in batch.writes() {
            match write {
                Write::Put { key, value, .. } => recorded.puts.push((key.clone(), value.clone())),
                Write::Delete { key, .. } => recorded.deletes.push(key.clone()),
                _ => {}
            }
        }
        self.puts.lock().unwrap().push(recorded);
    }

    /// The batches that put a key under Paykit's `prefix`, each as the keys it puts.
    pub(crate) fn batches_putting(&self, prefix: &str) -> Vec<Vec<Vec<u8>>> {
        let prefix = format!("p/paykit/{prefix}").into_bytes();
        self.puts
            .lock()
            .unwrap()
            .iter()
            .filter(|batch| batch.puts.iter().any(|(key, _)| key.starts_with(&prefix)))
            .map(|batch| batch.puts.iter().map(|(key, _)| key.clone()).collect())
            .collect()
    }

    /// The keys put by the first batch that puts Paykit's `key` with a value `holds` accepts.
    pub(crate) fn first_putting(
        &self,
        key: &str,
        holds: impl Fn(&Value) -> bool,
    ) -> Option<Vec<Vec<u8>>> {
        self.first_writing(key, holds).map(|(puts, _)| puts)
    }

    /// The keys put and the keys deleted by the first batch that puts Paykit's `key` with a
    /// value `holds` accepts.
    pub(crate) fn first_writing(
        &self,
        key: &str,
        holds: impl Fn(&Value) -> bool,
    ) -> Option<(Keys, Keys)> {
        let key = format!("p/paykit/{key}").into_bytes();
        self.puts
            .lock()
            .unwrap()
            .iter()
            .find(|batch| {
                batch.puts.iter().any(|(put, value)| {
                    *put == key
                        && serde_json::from_slice::<Value>(value).is_ok_and(|value| holds(&value))
                })
            })
            .map(|batch| {
                (
                    batch.puts.iter().map(|(key, _)| key.clone()).collect(),
                    batch.deletes.clone(),
                )
            })
    }
}

impl pubky_dispatch_client::store::StateStore for RecordingStore {
    fn get(
        &self,
        ns: &str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, pubky_dispatch_client::error::StoreError> {
        self.reads.lock().unwrap().push(key.to_vec());
        self.inner.get(ns, key)
    }
    fn scan(
        &self,
        ns: &str,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: u32,
    ) -> Result<Vec<pubky_dispatch_client::store::KeyValue>, pubky_dispatch_client::error::StoreError>
    {
        self.inner.scan(ns, prefix, after, limit)
    }
    fn commit(
        &self,
        batch: pubky_dispatch_client::store::WriteBatch,
    ) -> Result<(), pubky_dispatch_client::error::StoreError> {
        self.record(&batch);
        self.inner.commit(batch)
    }
    fn acquire(
        &self,
        ns: &str,
        owner: pubky_dispatch_client::store::StoreOwner,
    ) -> Result<
        pubky_dispatch_client::store::AcquireOutcome,
        pubky_dispatch_client::error::StoreError,
    > {
        self.inner.acquire(ns, owner)
    }
    fn commit_if(
        &self,
        ns: &str,
        owner: pubky_dispatch_client::store::StoreOwner,
        batch: pubky_dispatch_client::store::WriteBatch,
    ) -> Result<pubky_dispatch_client::store::CommitOutcome, pubky_dispatch_client::error::StoreError>
    {
        self.record(&batch);
        self.inner.commit_if(ns, owner, batch)
    }
}

#[tokio::test]
async fn test_paid_after_failure_named_in_the_commit_that_first_holds_a_proof_on_a_failed_claim() {
    // The commit that first gives an attempt's facts a proof learned while its claim showed
    // it `failed` names the obligation paid in the same batch as the facts and the entry, so
    // a crash can't leave one without the other. A later commit of the same facts, and a
    // proof learned with no failure on its claim, name nothing.
    let w = World::new();
    let storage = std::sync::Arc::new(RecordingStore::default());
    let mut wallet = w
        .wallet_on(
            "wallet",
            std::sync::Arc::clone(&storage)
                as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
        )
        .await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("3", w.clock.now_ms())).await;
    let other = request_from(&mut shop, w.alice_id(), draft("4", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let attempt = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
        .attempt_id();
    user_resolved_failed(&mut wallet, attempt).await;
    w.rail.settle(&attempt, true);
    assert!(storage.batches_putting("ps/").is_empty());
    already_paid(
        wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
    );
    let named = storage.batches_putting("ps/");
    assert_eq!(named.len(), 1, "{named:?}");
    // The first commit whose facts hold the proof is the one that names it: no earlier one
    // put proof-bearing facts without the record.
    let first = storage
        .first_putting(&format!("jf/{}", attempt.to_text()), |facts| {
            !facts["d"]["proof"].is_null()
        })
        .expect("a commit puts the proof in the facts");
    assert_eq!(first, named[0]);
    for key in [
        format!("p/paykit/jf/{}", attempt.to_text()),
        format!("p/paykit/{}", crate::local_state::journal(&attempt)),
    ] {
        assert!(named[0].contains(&key.into_bytes()), "{named:?}");
    }

    // The resume learns the `msg_id` the proof was sent under, through the same facts.
    wallet.resume_payments().await.unwrap();
    // A payment of another request, paid at once: its proof comes with no failure.
    let paid = wallet
        .pay_request(&other, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    wallet.resume_payments().await.unwrap();
    assert_eq!(storage.batches_putting("ps/"), named);
}

#[tokio::test]
async fn test_paid_after_failure_undated_own_entry_pruned_keeps_the_named_facts() {
    // With no deadline the record is kept for good. The settled entry is pruned after 400
    // days, but the facts the record names stay, so it still reads, and the obligation stays
    // paid.
    let (held, _, _) = own_entry_past_its_record(true, false).await;
    assert_eq!(held, [true, false, true]);
}

#[tokio::test]
async fn test_settled_mark_kept_from_the_answer_to_the_users_done() {
    // The user's `done` on the claim applies: the obligation's SETTLED mark is kept from its
    // answer at once, not at a later read of the feed (Paykit spec 7.2, Kept proofs).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, attempt) = handed_off_with(&w, &mut wallet, &mut shop, undated()).await;
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let mark = format!("so/{}", b64(&obligation));
    assert!(!holds(&wallet, &mark).await);
    wallet
        .resolve_attempt(&obligation, attempt, Resolution::Done, UserConfirmed::new())
        .await
        .unwrap();
    assert!(holds(&wallet, &mark).await);
}

#[tokio::test]
async fn test_settled_mark_kept_when_the_lists_check_after_the_read_fails() {
    // The read that brings a claim's SETTLED view tells it once (`ClaimChanged`): the claim
    // view it keeps is settled from then on. Whichever read of the owed listing fails, the
    // client's in the read or this app's right after it, the mark is kept by the time a
    // receive succeeds, never lost with the read's report (Paykit spec 7.2, Kept proofs).
    // After a load, the first receive also checks whether it read to the feed's end for the
    // own record, from the owed listing too.
    for reload in [false, true] {
        let mut failed = 0;
        for skip in 0..12 {
            let w = World::new();
            let failing = Arc::new(crate::common::FailingRecordReads::default());
            let mut wallet = w
                .join_with(
                    &w.alice,
                    "wallet",
                    AppScopes::new().pay().contacts().build().unwrap(),
                    PaykitConfig::default(),
                    Arc::clone(&failing) as Arc<dyn pubky_dispatch_client::store::StateStore>,
                )
                .await;
            wallet.app_mut().invite(&w.bob_id()).await.unwrap();
            let mut shop = w.shop().await;
            let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
            wallet.receive(None).await.unwrap();
            if reload {
                let app_id = wallet.app_id();
                drop(wallet);
                wallet = Paykit::load(
                    w.env(
                        &w.alice,
                        Arc::clone(&failing) as Arc<dyn pubky_dispatch_client::store::StateStore>,
                    ),
                    PaykitConfig::default(),
                    app_id,
                    Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
                    w.timer(),
                )
                .await
                .unwrap();
            }
            let outcome = wallet
                .pay_request(&request, PayOptions::default())
                .await
                .outcome
                .unwrap();
            assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
            let obligation = wallet.payments().await.unwrap()[0].obligation;
            let mark = format!("so/{}", b64(&obligation));
            failing.fail_get_after(b"list_due", skip);
            if wallet.receive(None).await.is_err() {
                failed += 1;
                wallet.receive(None).await.unwrap();
            }
            assert!(holds(&wallet, &mark).await, "reload {reload}, skip {skip}");
        }
        assert!(failed > 0);
    }
}

#[tokio::test]
async fn test_settled_mark_never_kept_from_a_users_done_not_applied() {
    // A `done` the Dispatch refuses, or answers with a conflict, applied nothing: no mark is
    // kept, so none refuses a payment that was never made. One whose answer is lost is kept
    // unanswered and marks nothing until the answer to its retry comes (Paykit spec 7.2,
    // Kept proofs).
    use pubky_dispatch_client::testing::Fault;
    use pubky_dispatch_core::http::ErrorCode;
    for code in [ErrorCode::Conflict, ErrorCode::PermissionMissing] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (_, attempt) = handed_off_with(&w, &mut wallet, &mut shop, undated()).await;
        let obligation = wallet.payments().await.unwrap()[0].obligation;
        let mark = format!("so/{}", b64(&obligation));
        w.alice.dispatch().fail_next(Fault::Error {
            path: "/ops".into(),
            code,
            current: serde_json::Value::Null,
        });
        let refused = wallet
            .resolve_attempt(&obligation, attempt, Resolution::Done, UserConfirmed::new())
            .await;
        assert!(refused.is_err(), "{code:?}: {refused:?}");
        assert!(!holds(&wallet, &mark).await, "{code:?}");
    }
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, attempt) = handed_off_with(&w, &mut wallet, &mut shop, undated()).await;
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let mark = format!("so/{}", b64(&obligation));
    w.alice.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    let unanswered = wallet
        .resolve_attempt(&obligation, attempt, Resolution::Done, UserConfirmed::new())
        .await;
    assert!(unanswered.is_err(), "{unanswered:?}");
    assert!(!holds(&wallet, &mark).await);
    // The retry is answered: the mark comes with it.
    wallet.receive(None).await.unwrap();
    assert!(holds(&wallet, &mark).await);
}

#[tokio::test]
async fn test_settled_mark_failing_to_store_keeps_the_users_done_with_it() {
    // The mark goes in the commit that applies the user's `done`: the store fails as that
    // commit is made, so the call reports its batch kept, and nothing of it is applied
    // locally; the next read of the feed applies the batch, the mark and the finished entry
    // with it (Paykit spec 7.2, Kept proofs).
    use pubky_dispatch_client::store::{Fault as StoreFault, FaultStore, StateStore};
    let w = World::new();
    let storage = std::sync::Arc::new(FaultStore::new(crate::common::store(), StoreFault::None));
    let mut wallet = w
        .wallet_on(
            "wallet",
            std::sync::Arc::clone(&storage) as std::sync::Arc<dyn StateStore>,
        )
        .await;
    let mut shop = w.shop().await;
    let (_, attempt) = handed_off_with(&w, &mut wallet, &mut shop, undated()).await;
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let mark = format!("so/{}", b64(&obligation));
    storage.fail_put_once(b"p/paykit/so/");
    let kept = wallet
        .resolve_attempt(&obligation, attempt, Resolution::Done, UserConfirmed::new())
        .await;
    assert!(kept.is_err(), "{kept:?}");
    assert!(!holds(&wallet, &mark).await);
    wallet.receive(None).await.unwrap();
    assert!(holds(&wallet, &mark).await);
    // The entry the batch carries is finished.
    let payments = wallet.payments().await.unwrap();
    assert!(payments
        .iter()
        .all(|p| p.attempt_id != attempt || p.stage == paykit_sdk::Stage::Finished));
}

#[tokio::test]
async fn test_settled_mark_goes_with_a_done_on_another_apps_attempt() {
    // The user resolves `done` an attempt another own app made, which this app's journal
    // doesn't hold: the mark still goes in the commit that applies the `done`, bound by the
    // deadline the claim is pinned to, as this app read it. The store fails as that commit
    // is made, so the call reports its batch kept (Paykit spec 7.2, Kept proofs).
    use pubky_dispatch_client::store::{Fault as StoreFault, FaultStore, StateStore};
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let (_, attempt) = handed_off(&w, &mut wallet).await;
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    orphan(&w, &mut wallet, &obligation, attempt).await;
    let storage = Arc::new(FaultStore::new(crate::common::store(), StoreFault::None));
    let mut other = w
        .wallet_on("second", Arc::clone(&storage) as Arc<dyn StateStore>)
        .await;
    other.receive(None).await.unwrap();
    assert!(!holds(&other, &crate::local_state::journal(&attempt)).await);
    let pinned = pinned_deadline(&mut other, &obligation).await;
    let mark = format!("so/{}", b64(&obligation));
    storage.fail_put_once(b"p/paykit/so/");
    let kept = other
        .resolve_attempt(&obligation, attempt, Resolution::Done, UserConfirmed::new())
        .await;
    assert!(kept.is_err(), "{kept:?}");
    assert!(!holds(&other, &mark).await);
    other.receive(None).await.unwrap();
    assert_eq!(
        crate::local_state::held_json(&other, &mark).await["d"]["deletable_from_ms"]["1"],
        json!(pinned + pubky_dispatch_core::claims::RECONCILIATION_MS)
    );
}

/// The deadline the claim of `obligation` is pinned to.
pub(crate) async fn pinned_deadline(wallet: &mut Paykit, obligation: &[u8; 32]) -> u64 {
    wallet
        .app_mut()
        .read_claim(obligation)
        .await
        .unwrap()
        .unwrap()
        .view
        .deadline
        .unwrap()
}

#[tokio::test]
async fn test_paid_after_failure_named_paid_refused_before_a_divergent_request_warns() {
    // The method answers paid after the payment's failure was written, and the answer is kept
    // for the obligation. The request record is then shown divergent, a warning the user
    // could confirm: the payment by hand is refused as paid at once, without it (Paykit spec
    // 7.1, No new attempt once paid).
    let w = World::new();
    let base = crate::common::store();
    let mut wallet = w.wallet_on("wallet", std::sync::Arc::clone(&base)).await;
    let (request, attempt) = handed_off(&w, &mut wallet).await;
    w.rail.settle(&attempt, false);
    wallet.resume_payments().await.unwrap();
    w.rail.complete_after_failure(&attempt);
    already_paid(
        wallet
            .pay_request_automatically(&request, PayOptions::default())
            .await
            .outcome,
    );
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    assert!(holds(&wallet, &format!("ps/{}", b64(&obligation))).await);
    let record = wallet.request(&request).await.unwrap().record;
    crate::divergent::set_divergent(&base, &wallet, &record, true);
    already_paid(
        wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
    );
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// The user pays the request of `wallet` again over the doubt of its first attempt, still
/// pending at the method, and that second call gets no answer. Returns the request, the
/// first attempt and the second.
async fn paid_over_the_doubt(w: &World, wallet: &mut Paykit) -> (RequestRef, AttemptId, AttemptId) {
    let (request, first) = handed_off(w, wallet).await;
    user_resolved_failed(wallet, first).await;
    let doubt = doubt_shown(wallet, &request).await;
    assert_eq!(doubt.pending_at_method, vec![first]);
    let second = pending_over(w, wallet, &request, doubt).await;
    (request, first, second)
}

/// The doubt the user is shown before `request` is paid again.
async fn doubt_shown(wallet: &mut Paykit, request: &RequestRef) -> PaymentDoubt {
    let shown = wallet
        .pay_request(request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let Some(Refusal::MayBePaid {
        doubt: Some(doubt), ..
    }) = shown.refusal()
    else {
        panic!("{shown:?}");
    };
    (**doubt).clone()
}

/// The user pays `request` over `doubt`, and the call gets no answer. Returns the attempt.
async fn pending_over(
    w: &World,
    wallet: &mut Paykit,
    request: &RequestRef,
    doubt: PaymentDoubt,
) -> AttemptId {
    w.rail.next(Behaviour::Hang);
    let outcome = wallet
        .pay_request(
            request,
            PayOptions::default().with_may_be_paid_confirmed(doubt),
        )
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Pending { .. }), "{outcome:?}");
    outcome.attempt_id()
}

/// Move the clock past the time `attempt` is open on its claim without being orphaned, so
/// any app may resolve it.
pub(crate) async fn orphan(
    w: &World,
    wallet: &mut Paykit,
    obligation: &[u8; 32],
    attempt: AttemptId,
) {
    let orphan_after_s = wallet
        .app_mut()
        .read_claim(obligation)
        .await
        .unwrap()
        .unwrap()
        .view
        .attempt(&attempt.to_bytes())
        .unwrap()
        .orphan_after;
    w.clock.advance_ms((orphan_after_s + 1) * 1000);
}

/// The method keeps no history from now on and is idempotent: a resume may repeat a call
/// it gave no word about.
fn without_history(w: &World) {
    w.rail.set_declaration(
        RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true),
    );
}

#[tokio::test]
async fn test_paid_after_failure_repeat_asks_about_the_earlier_attempt_first() {
    // The first attempt's payment completes while the second waits for its repeat. The
    // repeat asks the method about the first attempt before it pays: the method answers
    // paid, so the second is not paid again; it stays "may be paid", and the same resume
    // reports the first paid with its proof, whichever of the two the journal lists first
    // (Paykit spec 7.1, No new attempt once paid; 7.2, No second execution).
    use paykit_sdk::Rail;
    let mut orders = std::collections::BTreeSet::new();
    // Attempt IDs are random, and the journal lists its entries in their order.
    for _ in 0..64 {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let (request, first, second) = paid_over_the_doubt(&w, &mut wallet).await;
        w.rail.settle(&first, true);
        let paid = w.rail.payment(first).await.unwrap().unwrap();
        w.rail.keep_handoff_answer(&first, paid);
        without_history(&w);
        let resumed = wallet.resume_payments().await.unwrap();
        assert_eq!(w.rail.pay_calls(&second), 1, "{resumed:?}");
        assert!(
            resumed.iter().any(
                |o| matches!(o, PayOutcome::Uncertain { attempt_id, .. } if *attempt_id == second)
            ),
            "{resumed:?}"
        );
        let first_listed_first = first.to_text() < second.to_text();
        assert_eq!(
            resumed
                .iter()
                .filter(|o| matches!(
                    o,
                    PayOutcome::Paid { attempt_id, proof_msg_id: Some(_), .. }
                        if *attempt_id == first
                ))
                .count(),
            1,
            "first listed first: {first_listed_first}, {resumed:?}"
        );
        assert!(wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .is_err());
        assert_eq!(w.rail.pay_calls(&second), 1);
        assert_eq!(w.rail.all_pay_calls().len(), 2);
        orders.insert(first_listed_first);
        if orders.len() == 2 {
            return;
        }
    }
    panic!("the attempts were always listed in one order");
}

#[tokio::test]
async fn test_paid_after_failure_repeat_over_the_doubt_settled_elsewhere_finishes() {
    // The second attempt, paid over the doubt the user confirmed, waits for its repeat while
    // the user resolves it `done` in another app. Its entry owes the acceptance, which the
    // resume sends as it finishes the entry; the finished entry reads back, and every resume
    // after it goes on (Paykit spec 7.2 step 2).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let (_, _, second) = paid_over_the_doubt(&w, &mut wallet).await;
    let journal = crate::local_state::journal(&second);
    let entry = crate::local_state::held_json(&wallet, &journal).await;
    assert_eq!(entry["d"]["acceptance_owed"], json!(true), "{entry}");
    without_history(&w);
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    orphan(&w, &mut wallet, &obligation, second).await;
    let mut other = w.wallet("second").await;
    other.receive(None).await.unwrap();
    other
        .resolve_attempt(&obligation, second, Resolution::Done, UserConfirmed::new())
        .await
        .unwrap();
    for _ in 0..3 {
        wallet.resume_payments().await.unwrap();
    }
    let payments = wallet.payments().await.unwrap();
    let finished = payments.iter().find(|p| p.attempt_id == second).unwrap();
    assert_eq!(finished.stage, paykit_sdk::Stage::Finished);
    let entry = crate::local_state::held_json(&wallet, &journal).await;
    assert_eq!(entry["d"]["acceptance_released"], json!(true), "{entry}");
    assert_eq!(w.rail.pay_calls(&second), 1);
}

/// The options of a payment still carry the doubt the user confirmed for another: this one's
/// claim is in no doubt, so its attempt keeps none, started by the user or `automatic`. It is
/// journaled, resumed and finished as any other (Paykit spec 7.1, No automatic payment of
/// doubtful claims).
async fn confirmation_of_another_payment_is_not_kept(automatic: bool) {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let sent = draft("3", w.clock.now_ms());
    let (request, first) = handed_off_with(&w, &mut wallet, &mut shop, sent).await;
    user_resolved_failed(&mut wallet, first).await;
    let doubt = doubt_shown(&mut wallet, &request).await;
    let next = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let options = PayOptions::default().with_may_be_paid_confirmed(doubt);
    let outcome = if automatic {
        wallet.pay_request_automatically(&next, options).await
    } else {
        wallet.pay_request(&next, options).await
    }
    .outcome
    .unwrap();
    assert!(matches!(outcome, PayOutcome::Pending { .. }), "{outcome:?}");
    let attempt = outcome.attempt_id();
    let entry =
        crate::local_state::held_json(&wallet, &crate::local_state::journal(&attempt)).await;
    assert!(
        entry["d"]["staged_doubt_confirmed"]
            .as_array()
            .is_none_or(Vec::is_empty),
        "{entry}"
    );
    w.rail.settle(&attempt, true);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        resumed
            .iter()
            .any(|o| matches!(o, PayOutcome::Paid { attempt_id, .. } if *attempt_id == attempt)),
        "{resumed:?}"
    );
}

#[tokio::test]
async fn test_paid_after_failure_automatic_payment_keeps_no_confirmation_of_another() {
    confirmation_of_another_payment_is_not_kept(true).await;
}

#[tokio::test]
async fn test_paid_after_failure_users_payment_keeps_no_confirmation_of_another() {
    confirmation_of_another_payment_is_not_kept(false).await;
}

#[tokio::test]
async fn test_paid_after_failure_repeat_judged_by_an_unknown_earlier_attempt() {
    // The first attempt was resolved `unknown`, and the user paid again over that doubt: the
    // second's repeat goes once. An entry that names no confirmed doubt is held by it: it is
    // not paid again and stays "may be paid" (Paykit spec 7.1, No automatic payment of
    // doubtful claims; 7.2, No second execution).
    for confirmed in [true, false] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (request, first) = handed_off_with(&w, &mut wallet, &mut shop, undated()).await;
        let obligation = wallet.payments().await.unwrap()[0].obligation;
        orphan(&w, &mut wallet, &obligation, first).await;
        wallet
            .resolve_attempt(
                &obligation,
                first,
                Resolution::Unknown,
                UserConfirmed::new(),
            )
            .await
            .unwrap();
        let doubt = doubt_shown(&mut wallet, &request).await;
        assert_eq!(doubt.unknown, vec![first]);
        let second = pending_over(&w, &mut wallet, &request, doubt).await;
        let journal = crate::local_state::journal(&second);
        let mut entry = crate::local_state::held_json(&wallet, &journal).await;
        assert_eq!(
            entry["d"]["staged_doubt_confirmed"],
            json!([first.to_text()]),
            "{entry}"
        );
        if !confirmed {
            entry["d"]["staged_doubt_confirmed"] = json!([]);
            crate::local_state::put(&mut wallet, &journal, &entry).await;
        }
        without_history(&w);
        let resumed = wallet.resume_payments().await.unwrap();
        let calls = if confirmed { 2 } else { 1 };
        assert_eq!(w.rail.pay_calls(&second), calls, "{resumed:?}");
        assert_eq!(w.rail.executions(&second), 1);
        assert!(
            confirmed
                || resumed.iter().any(|o| matches!(
                    o,
                    PayOutcome::Uncertain { attempt_id, .. } if *attempt_id == second
                )),
            "{resumed:?}"
        );
    }
}

#[tokio::test]
async fn test_paid_after_failure_repeat_over_the_doubt_the_user_confirmed_goes_once() {
    // The first attempt is still in doubt at the method when the second waits for its
    // repeat. The user paid over that doubt: the repeat finishes that same payment, under
    // the same key, and goes once (Paykit spec 7.1, 7.2).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let (_, first, second) = paid_over_the_doubt(&w, &mut wallet).await;
    w.rail
        .keep_handoff_answer(&first, paykit_sdk::rail::RailOutcome::Pending);
    without_history(&w);
    let resumed = wallet.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&second), 2, "{resumed:?}");
    assert_eq!(w.rail.executions(&second), 1);
}

#[tokio::test]
async fn test_paid_after_failure_repeat_held_by_a_doubt_found_since() {
    // The first attempt's method said it failed, so the second was opened with no doubt for
    // the user to confirm. At the resume the method shows the first running again: the
    // second, given no word, is not repeated over a doubt the user was never shown (Paykit
    // spec 7.1, No automatic payment of doubtful claims).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let (request, first) = handed_off(&w, &mut wallet).await;
    w.rail.settle(&first, false);
    wallet.resume_payments().await.unwrap();
    w.rail.next(Behaviour::Hang);
    let second = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(second, PayOutcome::Pending { .. }), "{second:?}");
    let second = second.attempt_id();
    w.rail
        .keep_handoff_answer(&first, paykit_sdk::rail::RailOutcome::Pending);
    without_history(&w);
    let resumed = wallet.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&second), 1, "{resumed:?}");
    assert!(
        resumed.iter().any(
            |o| matches!(o, PayOutcome::Uncertain { attempt_id, .. } if *attempt_id == second)
        ),
        "{resumed:?}"
    );
}

#[tokio::test]
async fn test_paid_after_failure_history_shown_paid_commits_nothing_before_its_proof() {
    // The user marked the attempt failed while the method still had it, and its history
    // now lists it paid. The check before a new payment keeps the proof, and no commit keeps
    // that listing before it, so no crash leaves the payment shown made and kept nowhere
    // (Paykit spec 7.1, No new attempt once paid; 7.2, Kept proofs).
    let w = World::new();
    let storage = Arc::new(RecordingStore::default());
    let mut wallet = w
        .wallet_on(
            "wallet",
            Arc::clone(&storage) as Arc<dyn pubky_dispatch_client::store::StateStore>,
        )
        .await;
    let (request, first) = handed_off(&w, &mut wallet).await;
    user_resolved_failed(&mut wallet, first).await;
    w.rail.settle(&first, true);
    already_paid(
        wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
    );
    let facts = format!("jf/{}", first.to_text());
    assert!(storage
        .first_putting(&facts, |f| !f["d"]["proof"].is_null())
        .is_some());
    assert_eq!(
        storage.first_putting(&facts, |f| {
            f["d"]["history_listed"] == json!(true) && f["d"]["proof"].is_null()
        }),
        None
    );
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_paid_after_failure_new_payment_asks_about_an_attempt_its_gone_claim_held() {
    // The user marked the first attempt of an undated request failed while the method still
    // had it. Past the claim's age the Dispatch keeps no claim, but the journal still asks
    // the method about that attempt: a new payment asks about it too, and the method showing
    // it running is the doubt the user is shown (Paykit spec 7.1, No new attempt once paid).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (request, first) = handed_off_with(&w, &mut wallet, &mut shop, undated()).await;
    user_resolved_failed(&mut wallet, first).await;
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    w.clock
        .advance_ms(pubky_dispatch_core::claims::MAX_CLAIM_AGE_MS + DAY_MS);
    assert!(wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .is_none());
    w.rail
        .keep_handoff_answer(&first, paykit_sdk::rail::RailOutcome::Pending);
    let shown = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let Some(Refusal::MayBePaid {
        doubt: Some(doubt), ..
    }) = shown.refusal()
    else {
        panic!("{shown:?}");
    };
    assert_eq!(doubt.pending_at_method, vec![first]);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_paid_after_failure_payment_shown_running_before_is_asked_about_past_its_claim() {
    // The method showed the first attempt running before it failed, its history is past its
    // retention, so the recheck asks no more, and the claim is gone. The doubt kept still has
    // a new payment ask about it: running again, it is what the user is shown, and nobody
    // pays without that (Paykit spec 7.1, No automatic payment of doubtful claims).
    for automatic in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (request, first) = handed_off_with(&w, &mut wallet, &mut shop, undated()).await;
        wallet.resume_payments().await.unwrap();
        w.rail.settle(&first, false);
        wallet.resume_payments().await.unwrap();
        let mut declaration = paykit_sdk::Rail::declaration(&*w.rail);
        declaration.history_retention_ms = Some(DAY_MS);
        w.rail.set_declaration(declaration);
        w.clock.advance_ms(2 * DAY_MS);
        wallet.resume_payments().await.unwrap();
        let facts = format!("jf/{}", first.to_text());
        let facts = crate::local_state::held_json(&wallet, &facts).await;
        assert_eq!(facts["d"]["ask_again"], false, "{facts}");
        assert!(!facts["d"]["running_seen"].is_null(), "{facts}");
        let obligation = wallet.payments().await.unwrap()[0].obligation;
        // The certificates are renewed halfway, so nothing but the rule stops the payment.
        let start = w.clock.now_ms();
        w.clock.set_ms(start + 200 * DAY_MS);
        renew_all(&w, &mut [("wallet", &mut wallet)], &mut shop).await;
        w.clock
            .set_ms(start + pubky_dispatch_core::claims::MAX_CLAIM_AGE_MS + DAY_MS);
        wallet.receive(None).await.unwrap();
        let gone = wallet.app_mut().read_claim(&obligation).await.unwrap();
        assert!(gone.is_none());

        w.rail.report_lookup_pending(&first);
        let options = PayOptions::default();
        let shown = if automatic {
            wallet.pay_request_automatically(&request, options).await
        } else {
            wallet.pay_request(&request, options).await
        };
        let shown = shown.outcome.unwrap_err();
        let Some(Refusal::MayBePaid {
            doubt: Some(doubt), ..
        }) = shown.refusal()
        else {
            panic!("{shown:?}");
        };
        assert_eq!(doubt.pending_at_method, vec![first]);
        assert_eq!(w.rail.all_pay_calls().len(), 1);
    }
}

#[tokio::test]
async fn test_paid_after_failure_attempt_its_gone_claim_held_found_paid_names_the_obligation() {
    // As above, but the method shows that attempt paid: the new payment is refused as paid,
    // and the attempt, failed on its claim, names the obligation paid, so the payee's receipt
    // can still tell the user it was paid after it was reported failed (Paykit spec 7.2).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (request, first) = handed_off_with(&w, &mut wallet, &mut shop, undated()).await;
    user_resolved_failed(&mut wallet, first).await;
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    w.clock
        .advance_ms(pubky_dispatch_core::claims::MAX_CLAIM_AGE_MS + DAY_MS);
    w.rail.settle(&first, true);
    already_paid(
        wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
    );
    assert!(holds(&wallet, &format!("ps/{}", b64(&obligation))).await);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_paid_after_failure_staged_handoff_ended_by_a_doubt_found_since() {
    // The first attempt's method said it failed, so the staged second was opened with no
    // doubt to confirm. When the agreement comes the method shows the first running again:
    // the second ends unfunded, so the user's next payment shows that doubt (Paykit spec
    // 7.1; 7.2, "Waiting before the handoff").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let (request, first) = handed_off(&w, &mut wallet).await;
    w.rail.settle(&first, false);
    wallet.resume_payments().await.unwrap();
    let staged = wallet
        .pay_request_staged(&request, PayOptions::default(), |_staged| async {
            paykit_sdk::CommitOutcome::Pending
        })
        .await
        .outcome
        .unwrap();
    assert!(matches!(staged, PayOutcome::Pending { .. }), "{staged:?}");
    w.rail
        .keep_handoff_answer(&first, paykit_sdk::rail::RailOutcome::Pending);
    let funded = wallet.fund_staged_attempt(staged.attempt_id()).await;
    assert!(funded.is_err(), "{funded:?}");
    assert_eq!(w.rail.pay_calls(&staged.attempt_id()), 0);
}

#[tokio::test]
async fn test_settled_mark_kept_with_the_payments_done() {
    // The payment's `done` applies: the obligation's SETTLED mark is held once the payment
    // returns, before any read of the feed, and after the app is loaded again, when no read
    // brings the claim's change (Paykit spec 7.2, Kept proofs).
    let w = World::new();
    let base = crate::common::store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let app_id = wallet.app_id();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), undated()).await;
    wallet.receive(None).await.unwrap();
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let mark = format!("so/{}", b64(&obligation));
    assert!(holds(&wallet, &mark).await);
    drop(wallet);
    let mut wallet = w
        .load_on_clock(&w.alice, Arc::clone(&base), app_id, Arc::clone(&w.clock))
        .await;
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert!(holds(&wallet, &mark).await);
    already_paid(
        wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
    );
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}
