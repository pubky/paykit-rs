//! The calls about requests and payments, which the driver makes on the SDK's own wallet.

use paykit_sdk::{
    HeldRequest, PayOptions, ReceiptDetails, ReceiptsOf, RequestRef, RequestStatus, RequestView,
};
use pubky_dispatch_client::testing::Fault;
use std::slice::from_ref;

use super::payments::Payer;
use super::removed_app::code;
use super::*;
use crate::test_world::{invite, kinds, received, recurring_draft, send, REJECTION};

const CANCELLATION: &str = "paykit.payment_request_cancellation";

/// Pay the request of `p`, whose method answers at once.
async fn pay(p: &Payer) -> PayOutcome {
    let paying = p.pay().await;
    p.host.answer(Ok(paid())).await;
    told(paying).await
}

fn no_choices() -> PayOptions {
    PayOptions::default()
}

/// Have the wallet of `p` miss a message, and give the hold on its request.
async fn miss_a_message(p: &Payer) -> HeldRequest {
    p.world.miss_a_message();
    p.driver.receive().await.unwrap();
    let request = p.driver.request(p.world.request).await.unwrap();
    request.held.unwrap()
}

/// The next listing of the shared records gets no answer from the wallet's Dispatch, once `after`
/// pages of one went through.
fn lose_a_listing(p: &Payer, after: usize) {
    p.world.own_dispatch().fail_next(Fault::Unreachable {
        path: "records?collection".into(),
        after,
    });
}

/// Have the wallet of `p` miss a message, and get no answer to the listing after it.
async fn leave_the_records_unlisted(p: &Payer) {
    p.world.miss_a_message();
    // The client lists the wallet's collections as it reads the item, and Paykit does after it.
    lose_a_listing(p, 4);
    let read = p.driver.receive().await.unwrap();
    assert!(read.records_unlisted.is_some());
    let request = p.driver.request(p.world.request).await;
    assert_eq!(code(request), "records_not_listed");
}

/// Reject `request`, or cancel it, as the driver does.
async fn answer(p: &Payer, rejects: bool, request: RequestRef) -> Result<String, WalletError> {
    if rejects {
        p.driver.reject_request(request, None).await
    } else {
        p.driver.cancel_request(request, None).await
    }
}

/// Reject `request`, or cancel it, as the SDK does by itself.
async fn sdk_answer(p: &Payer, rejects: bool, request: RequestRef) -> Result<String, WalletError> {
    let answered = p.driver.call(move |wallet| {
        Box::pin(async move {
            Ok(if rejects {
                wallet.reject_request(&request, None).await?
            } else {
                wallet.cancel_request(&request, None).await?
            })
        })
    });
    answered.await
}

#[tokio::test]
async fn test_driver_removed_app_still_reads_its_requests_and_payments() {
    let p = Payer::new().await;
    let request = p.world.request;
    let outcome = pay(&p).await;
    p.world.remove(p.app);
    assert_eq!(code(invite(&p.driver).await), "app_removed");

    let (d, attempt) = (&p.driver, outcome.attempt_id());
    assert_eq!(d.requests().await.unwrap().entries.len(), 1);
    assert_eq!(
        d.request(request).await.unwrap().status,
        RequestStatus::Paid
    );
    assert_eq!(d.payments().await.unwrap().len(), 1);
    assert!(d.payment(attempt).await.unwrap().is_some());
    assert!(d
        .receipts(ReceiptsOf::All)
        .await
        .unwrap()
        .entries
        .is_empty());
    assert_eq!(d.payment_outcomes().await.unwrap(), from_ref(&outcome));
    d.acknowledge_payment_outcome(outcome).await.unwrap();
    assert_eq!(d.payment_outcomes().await.unwrap(), []);
}

#[tokio::test]
async fn test_driver_removed_app_answers_and_pays_no_request() {
    let p = Payer::new().await;
    let request = p.world.request;
    let held = miss_a_message(&p).await;
    p.world.remove(p.app);
    assert_eq!(code(invite(&p.driver).await), "app_removed");

    let d = &p.driver;
    let confirmed = d.confirm_possibly_cancelled(request, held);
    assert_eq!(code(confirmed.await), "app_removed");
    assert_eq!(code(d.reject_request(request, None).await), "app_removed");
    assert_eq!(code(d.cancel_request(request, None).await), "app_removed");
    let shown = d.request_destination_preview(request, no_choices());
    assert_eq!(code(shown.await), "app_removed");
    let paid = d.pay_request(request, no_choices()).await.unwrap();
    assert_eq!(code(paid.outcome), "app_removed");
    assert_eq!(code(d.resume_payments().await), "app_removed");
}

#[tokio::test]
async fn test_driver_method_without_a_history_is_refused_before_the_payee_is_asked() {
    let host = TestHost {
        no_history: true,
        ..TestHost::default()
    };
    let p = Payer::at(host, false).await;
    let (d, request) = (&p.driver, p.world.request);
    let case = "PaymentMethodWithoutLookup";
    let shown = d.request_destination_preview(request, no_choices());
    assert_eq!(refused(shown.await), case);
    let paid = d.pay_request(request, no_choices());
    assert_eq!(refused(paid.await), case);
    assert_eq!(p.host.method.paid_for(), []);
    assert_eq!(p.status().await, RequestStatus::Open);
}

#[tokio::test]
async fn test_driver_pays_only_the_destination_that_was_shown() {
    let p = Payer::new().await;
    let (d, request) = (&p.driver, p.world.request);
    let shown = d.request_destination_preview(request, no_choices());
    let shown = shown.await.unwrap().remove(0);
    let named = |hash| {
        no_choices()
            .with_list_app(shown.app_id)
            .with_endpoint(shown.endpoint_id.clone())
            .with_expected_payload_hash(hash)
            .with_expected_amount(shown.amount.clone())
    };
    let changed = d.pay_request(request, named([9; 32])).await.unwrap();
    assert_eq!(code(changed.outcome), "destination_changed");
    assert_eq!(p.host.method.paid_for(), []);

    let paying = tokio::spawn(d.pay_request(request, named(shown.payload_hash)));
    p.host.runtime.settled().await;
    p.host.answer(Ok(paid())).await;
    let outcome = told(paying).await;
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

/// Have the payee of `p` ask for 0.001 btc a month, and the wallet receive that.
async fn receive_a_recurring_request(p: &mut Payer) -> RequestRef {
    let payer = p.world.payer.identity().public();
    let recurring = send(&mut p.world.shop, payer, recurring_draft()).await;
    p.driver.receive().await.unwrap();
    recurring
}

/// `request` as the SDK shows it, also a recurring one, which the driver doesn't show.
async fn sdk_view(p: &Payer, request: RequestRef) -> RequestView {
    let shown = p
        .driver
        .read(move |wallet| Box::pin(async move { Ok(wallet.request(&request).await?) }));
    shown.await.unwrap()
}

#[tokio::test]
async fn test_driver_recurring_request_is_left_out_and_is_no_one_time_request() {
    let mut p = Payer::new().await;
    let recurring = receive_a_recurring_request(&mut p).await;

    let listed = p.driver.requests().await.unwrap().entries;
    let listed: Vec<RequestRef> = listed.iter().map(|view| view.request).collect();
    assert_eq!(listed, [p.world.request]);
    assert_eq!(code(p.driver.request(recurring).await), "not_found");
    let unknown = RequestRef {
        request_hash: [0; 32],
        ..recurring
    };
    assert_eq!(code(p.driver.request(unknown).await), "not_found");
    let one_time = p.driver.request(p.world.request).await.unwrap();
    assert_eq!(one_time.request, p.world.request);
}

#[tokio::test]
async fn test_driver_recurring_request_is_neither_answered_nor_paid() {
    let mut p = Payer::new().await;
    let recurring = receive_a_recurring_request(&mut p).await;
    let d = &p.driver;
    // As the SDK shows it, which the driver doesn't.
    let shown =
        || d.read(move |wallet| Box::pin(async move { Ok(wallet.request(&recurring).await?) }));
    let before = shown().await.unwrap();
    assert!(before.recurring);
    assert_eq!(before.status, RequestStatus::Open);

    assert_eq!(code(d.reject_request(recurring, None).await), "not_found");
    assert_eq!(code(d.cancel_request(recurring, None).await), "not_found");
    let preview = d.request_destination_preview(recurring, no_choices());
    assert_eq!(code(preview.await), "recurring");
    let paid = d.pay_request(recurring, no_choices()).await.unwrap();
    assert_eq!(code(paid.outcome), "recurring");

    assert!(shown().await.unwrap() == before);
    assert!(d.payments().await.unwrap().is_empty());
    assert_eq!(p.host.method.paid_for(), []);
    d.flush().await.unwrap();
    assert_eq!(received(&mut p.world.shop).await, [""; 0]);
}

#[tokio::test]
async fn test_driver_answers_a_request_with_the_users_reason() {
    for (rejects, status, kind) in [
        (true, RequestStatus::Rejected, REJECTION),
        (false, RequestStatus::Cancelled, CANCELLATION),
    ] {
        let mut p = Payer::new().await;
        let (request, reason) = (p.world.request, Some("sold out".to_owned()));
        let message = if rejects {
            p.driver.reject_request(request, reason).await
        } else {
            p.driver.cancel_request(request, reason).await
        };
        let message = message.unwrap();
        let answered = p.driver.request(request).await.unwrap();
        assert_eq!(answered.status, status);
        let told = p.driver.message_delivery_after_try(message).await.unwrap();
        assert!(told.is_some(), "{kind}");
        assert_eq!(received(&mut p.world.shop).await, [kind]);
        let asked = p.world.shop.payee_activity().await.unwrap();
        assert_eq!(asked[0].stop_reason.as_deref(), Some("sold out"));
    }
}

/// An answer to a request whose records aren't listed lists them, and is sent.
async fn answers_once_the_records_are_listed(rejects: bool, status: RequestStatus, kind: &str) {
    let mut p = Payer::new().await;
    let request = p.world.request;
    leave_the_records_unlisted(&p).await;
    answer(&p, rejects, request).await.unwrap();
    assert_eq!(p.status().await, status);
    p.driver.flush().await.unwrap();
    assert_eq!(received(&mut p.world.shop).await, [kind]);
}

#[tokio::test]
async fn test_driver_rejection_lists_the_records_first() {
    answers_once_the_records_are_listed(true, RequestStatus::Rejected, REJECTION).await;
}

#[tokio::test]
async fn test_driver_cancellation_lists_the_records_first() {
    answers_once_the_records_are_listed(false, RequestStatus::Cancelled, CANCELLATION).await;
}

#[tokio::test]
async fn test_driver_recurring_request_is_not_answered_once_the_records_are_listed() {
    for rejects in [true, false] {
        let mut p = Payer::new().await;
        let recurring = receive_a_recurring_request(&mut p).await;
        leave_the_records_unlisted(&p).await;
        assert_eq!(code(answer(&p, rejects, recurring).await), "not_found");
        let shown = p
            .driver
            .read(move |wallet| Box::pin(async move { Ok(wallet.request(&recurring).await?) }));
        let shown = shown.await.unwrap();
        assert!(shown.recurring && shown.stopped_by.is_none());
        p.driver.flush().await.unwrap();
        assert_eq!(received(&mut p.world.shop).await, [""; 0]);
    }
}

#[tokio::test]
async fn test_driver_answer_fails_as_the_sdks_while_the_records_cannot_be_listed() {
    for rejects in [true, false] {
        let mut p = Payer::new().await;
        let recurring = receive_a_recurring_request(&mut p).await;
        leave_the_records_unlisted(&p).await;
        for request in [p.world.request, recurring] {
            lose_a_listing(&p, 0);
            let sdk = code(sdk_answer(&p, rejects, request).await);
            lose_a_listing(&p, 0);
            let told = code(answer(&p, rejects, request).await);
            assert_eq!([&*sdk, &*told], ["records_not_listed"; 2]);
        }
        p.driver.flush().await.unwrap();
        assert_eq!(received(&mut p.world.shop).await, [""; 0]);
        // Nothing of it was kept, so the user may answer again.
        answer(&p, rejects, p.world.request).await.unwrap();
    }
}

#[tokio::test]
async fn test_driver_held_payment_goes_on_once_the_hold_shown_now_is_confirmed() {
    // The history forgets at once, so a resume hands the attempt off again.
    let host = TestHost {
        history_retention_ms: Some(0),
        ..TestHost::default()
    };
    let p = Payer::at(host, false).await;
    let (d, request) = (&p.driver, p.world.request);
    let attempt = p.left_paying().await;
    let earlier = miss_a_message(&p).await;
    let held = miss_a_message(&p).await;
    let lost = RailError::Unavailable("the answer was lost".into());
    p.host.answer(Err(lost)).await;
    d.resume_payments().await.unwrap();
    assert_eq!(p.host.method.paid_for(), [attempt]);
    assert_eq!(p.status().await, RequestStatus::BeingPaidHere);

    let refused = d.confirm_possibly_cancelled(request, earlier).await;
    assert_eq!(code(refused), "held_after_restore");
    d.resume_payments().await.unwrap();
    assert_eq!(p.host.method.paid_for(), [attempt]);

    d.confirm_possibly_cancelled(request, held).await.unwrap();
    assert_eq!(d.request(request).await.unwrap().held, None);
    let resume = tokio::spawn(d.resume_payments());
    p.host.runtime.settled().await;
    assert_eq!(p.host.method.paid_for(), [attempt, attempt]);
    p.host.answer(Ok(paid())).await;
    let outcomes = resume.await.unwrap().unwrap();
    assert!(
        matches!(&outcomes[..], [PayOutcome::Paid { attempt_id, .. }] if *attempt_id == attempt),
        "{outcomes:?}"
    );
}

#[tokio::test]
async fn test_driver_recurring_request_is_never_confirmed_and_stays_held() {
    let mut p = Payer::new().await;
    let recurring = receive_a_recurring_request(&mut p).await;
    let other = miss_a_message(&p).await;
    let before = sdk_view(&p, recurring).await;
    assert!(before.recurring);
    let own = before.held.clone().unwrap();
    assert!(own != other);
    for held in [own, other] {
        let confirmed = p.driver.confirm_possibly_cancelled(recurring, held);
        assert_eq!(code(confirmed.await), "not_found");
        assert!(sdk_view(&p, recurring).await == before);
    }
}

#[tokio::test]
async fn test_driver_recurring_request_that_is_not_held_is_not_confirmed() {
    let mut p = Payer::new().await;
    let recurring = receive_a_recurring_request(&mut p).await;
    // No message was missed here, so the hold is one of another wallet.
    let held = miss_a_message(&Payer::new().await).await;
    assert_eq!(sdk_view(&p, recurring).await.held, None);
    let confirmed = p.driver.confirm_possibly_cancelled(recurring, held);
    assert_eq!(code(confirmed.await), "not_found");
}

#[tokio::test]
async fn test_driver_confirmation_lists_the_records_first() {
    let p = Payer::new().await;
    let (d, request) = (&p.driver, p.world.request);
    leave_the_records_unlisted(&p).await;
    // The list shows what the wallet has, also while the records aren't listed.
    let held = d.requests().await.unwrap().entries.remove(0).held.unwrap();
    lose_a_listing(&p, 0);
    let unlisted = d.confirm_possibly_cancelled(request, held.clone()).await;
    assert_eq!(code(unlisted), "records_not_listed");

    d.confirm_possibly_cancelled(request, held).await.unwrap();
    assert_eq!(d.request(request).await.unwrap().held, None);
}

#[tokio::test]
async fn test_driver_resume_tells_the_outcomes_until_each_is_acknowledged() {
    let p = Payer::new().await;
    let attempt = p.left_paying().await;
    let d = &p.driver;
    let pending = PayOutcome::pending(attempt);
    assert_eq!(d.resume_payments().await.unwrap(), from_ref(&pending));
    assert_eq!(d.payment_outcomes().await.unwrap(), from_ref(&pending));
    d.acknowledge_payment_outcome(pending).await.unwrap();
    assert_eq!(d.resume_payments().await.unwrap(), []);
    assert_eq!(d.payment_outcomes().await.unwrap(), []);
    // The acknowledgement was of that outcome, and not of what comes after it.
    p.host.answer(Ok(paid())).await;
    let outcomes = d.payment_outcomes().await.unwrap();
    assert!(
        matches!(&outcomes[..], [PayOutcome::Paid { attempt_id, .. }] if *attempt_id == attempt),
        "{outcomes:?}"
    );
}

#[tokio::test]
async fn test_driver_receipt_comes_for_its_request_alone() {
    let mut p = Payer::new().await;
    let attempt = pay(&p).await.attempt_id();
    let payment = p.driver.payment(attempt).await.unwrap().unwrap();
    let proof = payment.proof.unwrap().into_members();
    let details = ReceiptDetails::new();
    p.world.confirm_payment(&attempt, proof, details).await;
    let report = p.driver.receive().await.unwrap().report;
    assert_eq!(kinds(report.events), ["paykit.payment_receipt"]);

    let other = RequestRef {
        request_hash: [0; 32],
        ..p.world.request
    };
    for (of, listed) in [
        (ReceiptsOf::All, 1),
        (ReceiptsOf::Request(p.world.request), 1),
        (ReceiptsOf::Request(other), 0),
    ] {
        let receipts = p.driver.receipts(of).await.unwrap().entries;
        assert_eq!(receipts.len(), listed);
        assert!(receipts.iter().all(|receipt| receipt.attempt_id == attempt));
    }
    let unknown = AttemptId::from_bytes(ATTEMPT);
    assert!(p.driver.payment(unknown).await.unwrap().is_none());
}
