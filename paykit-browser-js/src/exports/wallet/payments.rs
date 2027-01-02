//! The calls of a [`JsWallet`] about Payment Requests and payments.

use std::sync::Arc;

use js_sys::Promise;
use paykit_sdk::{ActivityList, PayOptions, PayOutcome, ReceiptsOf, ReceivedReceipt, RequestRef};
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen::JsValue;

use super::super::{answer, argument, json, nothing, plain, with};
use super::JsWallet;
use crate::error::WalletError;
use crate::input;
use crate::payment::PaymentResult;
use crate::refusals::Refusals;
use crate::views::js::js_value;
use crate::views::payment::{
    payment_answer, PaymentEntryView, PaymentOutcomeView, ShownDestinationView,
};
use crate::views::receipt::ReceiptView;
use crate::views::request::OneTimeRequestView;
use crate::views::ActivityListView;

#[wasm_bindgen(js_class = Wallet)]
impl JsWallet {
    /// The one-time Payment Requests the user received, as `{ entries, leftOut, notLoaded,
    /// complete }`. While `complete` is `false`, don't show a request as unpaid: read the feed first.
    /// `notLoaded` counts payments whose records are at the user's Homeserver, which this package
    /// can't read.
    pub fn requests(&self) -> Promise {
        self.promise(Ok(self.driver.requests()), |requests, refusals| {
            js_value(&ActivityListView::one_time(requests, refusals))
        })
    }

    /// One one-time request, as `requests` lists it. `id` is the `id` of a listed one:
    /// `{ payee, requestHash }`. Rejects with the code `not_found` for a request the wallet doesn't
    /// hold, and for a recurring one.
    pub fn request(&self, id: &JsValue) -> Promise {
        let call = request_of(id).map(|request| self.driver.request(request));
        self.promise(call, |request, refusals| {
            js_value(&OneTimeRequestView::new(request, refusals))
        })
    }

    /// Dismiss the request `id`, which the user doesn't want to pay. Resolves with the ID of the
    /// message that tells the payee, and `reason` with it, a string or left out.
    ///
    /// A request accepted already rejects with `already_accepted`: `cancelRequest` ends it. Other
    /// codes say how the request stands, such as `already_paid`, or `payment_in_progress` while a
    /// payment of it is being made.
    ///
    /// When the Dispatch gives no answer, the error names the batch in `keptBatch`. The wallet sends it
    /// again by itself, so don't make the call again.
    #[wasm_bindgen(js_name = rejectRequest)]
    pub fn reject_request(&self, id: &JsValue, reason: &JsValue) -> Promise {
        let call = answer_of(id, reason)
            .map(|(request, reason)| self.driver.reject_request(request, reason));
        self.promise(call, plain(|message: String| message))
    }

    /// Cancel the request `id`, also one that is accepted already. Resolves as `rejectRequest` does.
    /// It takes back no payment: while one is being made or may have been, it rejects with
    /// `payment_in_progress` or `may_be_paid_reconcile`.
    #[wasm_bindgen(js_name = cancelRequest)]
    pub fn cancel_request(&self, id: &JsValue, reason: &JsValue) -> Promise {
        let call = answer_of(id, reason)
            .map(|(request, reason)| self.driver.cancel_request(request, reason));
        self.promise(call, plain(|message: String| message))
    }

    /// Where the request `id` can be paid to now, for the user to approve. Resolves with an array
    /// that is never empty, in the payment method's order, of `{ appId, identifier, payload,
    /// payloadHash, amount, confirmations }`. It pays nothing.
    ///
    /// Show the user the destination, its `amount` and each of its `confirmations`, which is a
    /// refusal to confirm. Then pass what was shown to `payRequest`.
    ///
    /// `options` is an object, `{}` at first. Its members, each of which may be left out:
    ///
    /// - `publicEndpoints`: `true` if the user chose to pay one of the payee's public endpoints;
    /// - `unconfirmedIdentity`: `true` if the user saw that the payee's Dispatch couldn't confirm the
    ///   payee's apps (`identity_unconfirmed`), and goes on anyway;
    /// - `confirmed`: an array with the `ref` of each refusal this call rejected with and the user
    ///   confirmed. Only what holds the request wherever it is paid to comes so, `held_after_restore`
    ///   and `may_be_paid`. Any other is `InvalidInput`.
    ///
    /// A payment made long ago by another of the user's apps may be in a record at the user's
    /// Homeserver, which this package can't read. Then this call and `payRequest` reject with
    /// `may_be_paid`, and the `doubt` of the refusal has `mayBeMoved`. The user may know of that
    /// payment: ask, and never confirm it for them.
    #[wasm_bindgen(js_name = requestDestinationPreview)]
    pub fn request_destination_preview(&self, id: &JsValue, options: &JsValue) -> Promise {
        let call = self
            .choices_of(id, options, input::preview_options)
            .map(|(request, options)| self.driver.request_destination_preview(request, options));
        self.promise(call, |shown, refusals| {
            let shown = shown.into_iter();
            let shown = shown.map(|destination| ShownDestinationView::new(destination, refusals));
            js_value(&shown.collect::<Vec<_>>())
        })
    }

    /// Pay the request `id` to the destination the user approved. Call it once for each approval.
    ///
    /// `options` is an object. All of it is what the user saw:
    ///
    /// - `listApp`, `endpoint`, `expectedPayloadHash` and `expectedAmount`: the `appId`,
    ///   `identifier`, `payloadHash` and `amount` of the destination from
    ///   `requestDestinationPreview`. Only it is paid, and only that amount;
    /// - `confirmed`: an array with the `ref` of each refusal the user confirmed, such as those in
    ///   the destination's `confirmations`, and those the preview was made with. Each lifts that one
    ///   refusal. A `ref` the wallet doesn't know any more is `InvalidInput` with the field
    ///   `confirmed`: preview again;
    /// - `publicEndpoints` and `unconfirmedIdentity`: as the preview was made with them.
    ///
    /// # When it resolves
    ///
    /// It resolves with `{ outcome, publicFailures }`, **also when nothing was paid**. The `kind` of
    /// `outcome` says what to show, and whether the page may offer to pay again:
    ///
    /// - `Paid`: it is paid. Never pay it again;
    /// - `PaidUnreported`, `PaidOutcomeUnwritten`, `RecordHeld`, `RecordDivergent`: it is paid too,
    ///   and only the wallet's record of it is late. Show it as paid. Never pay it again;
    /// - `Pending`: it isn't known yet, and may still be paid. Show it as under way. **Don't pay it
    ///   again.** `resumePayments` brings it up to date;
    /// - `Uncertain`, `Resolved`, `Other`, and every kind the page doesn't know: it may be paid. Say
    ///   so, and show how the request and its receipts stand. **Don't pay it again**;
    /// - `Failed`: nothing was paid. Only now the page may offer to pay again, with a new preview that
    ///   the user approves.
    ///
    /// # When it rejects
    ///
    /// It rejects with an error, and `publicFailures` in it, when the wallet refused or stopped
    /// before it gave the payment method anything. So this call paid nothing. But don't show the
    /// request as unpaid for that:
    ///
    /// - `already_paid` says that it is paid, and `payment_in_progress`,
    ///   `being_handled_by_other_wallet`, `may_be_paid` and `may_be_paid_reconcile` that an earlier
    ///   attempt is paying it or may have paid it;
    /// - with the `kind` `OutcomeUnknown` or `Storage`, an attempt may be recorded and still open. Call
    ///   `resumePayments`, and look at the request's `status`, before the user decides again;
    /// - `destination_changed` says that the user approved something that isn't so any more. Preview
    ///   again;
    /// - a refusal whose `ref` isn't `null` can be confirmed: show it, and pay with its `ref` if the
    ///   user says so. Never confirm one the user didn't see.
    ///
    /// # When the page goes away
    ///
    /// What the payment method was given may go on without the page. Once the wallet is opened again,
    /// `resumePayments` has what became of it. A page that got no answer doesn't know whether the
    /// request is paid, so it never calls this again by itself.
    #[wasm_bindgen(js_name = payRequest)]
    pub fn pay_request(&self, id: &JsValue, options: &JsValue) -> Promise {
        let call = self
            .choices_of(id, options, input::payment_options)
            .map(|(request, options)| self.driver.pay_request(request, options));
        answer(call, Arc::clone(&self.refusals), paid)
    }

    /// The payments in the wallet's journal. One whose `stage` is `Paying` may be paid, and
    /// `paidByMethod` says whether it is.
    pub fn payments(&self) -> Promise {
        let views = |payments: Vec<_>| {
            let views = payments.into_iter().map(PaymentEntryView::from);
            views.collect::<Vec<_>>()
        };
        self.promise(Ok(self.driver.payments()), plain(views))
    }

    /// The payment of the attempt `attemptId`, as `payments` lists it, or `null` when the journal
    /// doesn't hold it. That says nothing of whether it was paid.
    pub fn payment(&self, attempt_id: &JsValue) -> Promise {
        let attempt = argument(attempt_id, "attemptId").and_then(|id| input::attempt_id(&id));
        let call = attempt.map(|attempt| self.driver.payment(attempt));
        self.promise(
            call,
            plain(|payment: Option<_>| payment.map(PaymentEntryView::from)),
        )
    }

    /// Bring every open payment up to date with the payment method, and resolve with the outcomes as
    /// `paymentOutcomes` does. It starts no new payment. An open one whose method's history has nothing
    /// of it, it may give the method again, under the same attempt ID.
    ///
    /// Call it each time the wallet was opened, once a read of the feed has no `more`, after a
    /// `payRequest` with no definite outcome, and when the payment method learns how a payment ended.
    #[wasm_bindgen(js_name = resumePayments)]
    pub fn resume_payments(&self) -> Promise {
        self.promise(Ok(self.driver.resume_payments()), plain(outcomes))
    }

    /// What became of the payments, as far as the host hasn't acknowledged it: an array of outcomes as
    /// in `payRequest`, also of a call that the page didn't see end. It asks no service.
    #[wasm_bindgen(js_name = paymentOutcomes)]
    pub fn payment_outcomes(&self) -> Promise {
        self.promise(Ok(self.driver.payment_outcomes()), plain(outcomes))
    }

    /// Acknowledge `outcome`, exactly as the wallet gave it, once the host has stored it. It doesn't
    /// come again. A later outcome of the same attempt does, such as `Paid` after `Pending`.
    #[wasm_bindgen(js_name = acknowledgePaymentOutcome)]
    pub fn acknowledge_payment_outcome(&self, outcome: &JsValue) -> Promise {
        let call = input::payment_outcome(&json(outcome))
            .map(|outcome| self.driver.acknowledge_payment_outcome(outcome));
        self.promise(call, nothing)
    }

    /// The payees' receipts for the user's payments, as `{ entries, leftOut, notLoaded, complete }`.
    /// A payment without a receipt is no less paid.
    pub fn receipts(&self) -> Promise {
        let receipts = self.driver.receipts(ReceiptsOf::All);
        self.promise(Ok(receipts), plain(receipt_list))
    }

    /// The receipts for the request `id`, as `receipts` lists them.
    #[wasm_bindgen(js_name = requestReceipts)]
    pub fn request_receipts(&self, id: &JsValue) -> Promise {
        let call = request_of(id).map(|request| self.driver.receipts(ReceiptsOf::Request(request)));
        self.promise(call, plain(receipt_list))
    }
}

impl JsWallet {
    /// The request `id`, and the choices in `options` as `read` takes them.
    fn choices_of(
        &self,
        id: &JsValue,
        options: &JsValue,
        read: fn(&str, &Refusals) -> Result<PayOptions, WalletError>,
    ) -> Result<(RequestRef, PayOptions), WalletError> {
        let options = json(options);
        let options = with(&self.refusals, |refusals| read(&options, refusals));
        Ok((request_of(id)?, options?))
    }
}

fn request_of(id: &JsValue) -> Result<RequestRef, WalletError> {
    input::request_id(&json(id))
}

/// The request an answer is for, and the user's reason if there is one.
fn answer_of(id: &JsValue, reason: &JsValue) -> Result<(RequestRef, Option<String>), WalletError> {
    let none = reason.is_undefined() || reason.is_null();
    let reason = (!none).then(|| argument(reason, "reason")).transpose()?;
    Ok((request_of(id)?, reason))
}

/// The answer of a payment: an outcome resolves, whatever it says, and an error rejects
/// ([`payment_answer`] says why).
fn paid(
    told: Result<PaymentResult, WalletError>,
    refusals: &mut Refusals,
) -> Result<JsValue, JsValue> {
    match payment_answer(told, refusals) {
        Ok(result) => js_value(&result),
        Err(error) => Err(js_value(&error)?),
    }
}

fn outcomes(outcomes: Vec<PayOutcome>) -> Vec<PaymentOutcomeView> {
    outcomes.into_iter().map(Into::into).collect()
}

fn receipt_list(receipts: ActivityList<ReceivedReceipt>) -> ActivityListView<ReceiptView> {
    receipts.into()
}

#[cfg(test)]
mod tests;
