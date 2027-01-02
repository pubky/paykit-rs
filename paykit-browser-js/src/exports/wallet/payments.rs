//! The calls of a [`JsWallet`] about Payment Requests and payments.

use std::sync::Arc;

use js_sys::Promise;
use paykit_sdk::{ActivityList, PayOptions, PayOutcome, ReceiptsOf, ReceivedReceipt, RequestRef};
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen::JsValue;

use super::super::{answer, argument, json, nothing, plain, with};
use super::{reason_of, JsWallet};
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
    ///
    /// A request whose `held` isn't `null` may have been cancelled by the payee. Show the user that.
    /// If they want it paid anyway, a new payment takes the `ref` in `held` in its `confirmed`, and
    /// so does its preview. A payment started before, as the `status` `BeingPaidHere` says, needs
    /// `confirmPossiblyCancelled` with it. Each `ref` here counts until the next call of this.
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
            js_value(&OneTimeRequestView::new(request, |held| {
                refusals.keep(held)
            }))
        })
    }

    /// Dismiss the request `id`, which the user doesn't want to pay. Resolves with the ID of the
    /// message that tells the payee, and `reason` with it, a string or left out.
    ///
    /// A request accepted already rejects with `already_accepted`: `cancelRequest` ends it. Other
    /// codes say how the request stands, such as `already_paid`, or `payment_in_progress` while a
    /// payment of it is being made.
    ///
    /// A recurring request is `not_found`, as for `request`, and nothing is sent. The user ends it in
    /// an app that shows it.
    ///
    /// # When it rejects
    ///
    /// - If the error names a batch in `keptBatch`, as when the Dispatch gives no answer, the wallet
    ///   kept the answer and sends it by itself: don't make the call again;
    /// - with the `serviceCode` `quota_exceeded`, the Dispatch has no room for it. The wallet records
    ///   and sends it with a later `receive` or `resumePayments`, once there is room. Show it as not
    ///   recorded yet;
    /// - with the `kind` `Storage`, it may have been recorded. Look at the `status` of the request
    ///   after a `receive`;
    /// - after any other error this call recorded nothing.
    #[wasm_bindgen(js_name = rejectRequest)]
    pub fn reject_request(&self, id: &JsValue, reason: &JsValue) -> Promise {
        let call = answer_of(id, reason)
            .map(|(request, reason)| self.driver.reject_request(request, reason));
        self.promise(call, plain(|message: String| message))
    }

    /// Cancel the request `id`, also one that is accepted already. Resolves as `rejectRequest` does, and
    /// what an error leaves is the same: the docs of `rejectRequest` say when not to call again.
    /// It takes back no payment: while one is being made or may have been, it rejects with
    /// `payment_in_progress` or `may_be_paid_reconcile`.
    ///
    /// A recurring request is `not_found` here too, and its subscription goes on. The user ends it in an
    /// app that shows it.
    #[wasm_bindgen(js_name = cancelRequest)]
    pub fn cancel_request(&self, id: &JsValue, reason: &JsValue) -> Promise {
        let call = answer_of(id, reason)
            .map(|(request, reason)| self.driver.cancel_request(request, reason));
        self.promise(call, plain(|message: String| message))
    }

    /// Let a payment of the request `id` that was started before go on, though the payee may have
    /// cancelled the request. `ref` is that of a `held_after_restore` refusal: of the request's
    /// `held`, or of the error a call rejected with. Any other is `InvalidInput` for `ref`. Resolves
    /// with `undefined`. Then call `resumePayments`, which goes on with the payment.
    ///
    /// First ask the user. The wallet came back from a backup or missed messages, and the payee may
    /// have cancelled the request meanwhile. Do they want it paid anyway? Never answer for them. A
    /// payment that wasn't started yet doesn't need this call: it takes the `ref` in `confirmed`.
    ///
    /// It rejects with `held_after_restore` and another `ref` when more was missed since: nothing is
    /// confirmed then, and the user is asked again. It takes back no cancellation the wallet knows
    /// of.
    ///
    /// A recurring request is `not_found`, as for `request`, and stays held.
    #[wasm_bindgen(js_name = confirmPossiblyCancelled)]
    pub fn confirm_possibly_cancelled(&self, id: &JsValue, r#ref: &JsValue) -> Promise {
        let read = || {
            let request = request_of(id)?;
            let reference = argument(r#ref, "ref")?;
            let held = with(&self.refusals, |refusals| {
                input::held_request(&reference, refusals)
            });
            Ok((request, held?))
        };
        let call =
            read().map(|(request, held)| self.driver.confirm_possibly_cancelled(request, held));
        self.promise(call, nothing)
    }

    /// Where the request `id` can be paid to now, for the user to approve. Resolves with an array
    /// that is never empty, in the payment method's order, of `{ appId, identifier, payload,
    /// payloadHash, amount, publicEndpoints, confirmations }`. It pays nothing.
    ///
    /// Show the user the destination, its `amount` and each of its `confirmations`, which is a
    /// refusal to confirm. Then pass the destination to `payRequest`, unchanged.
    ///
    /// `options` is an object, `{}` at first. Its members, each of which may be left out:
    ///
    /// - `publicEndpoints`: `true` if the user chose to pay one of the payee's public endpoints;
    /// - `unconfirmedIdentity`: `true` if the user saw that the payee's Dispatch couldn't confirm the
    ///   payee's apps (`identity_unconfirmed`), and goes on anyway. This option is the only way to
    ///   confirm that refusal: its `ref` is always `null`;
    /// - `confirmed`: an array with the `ref` of each refusal this call rejected with and the user
    ///   confirmed. Only what holds the request wherever it is paid to comes so, `held_after_restore`
    ///   and `may_be_paid`. Any other is `InvalidInput`.
    ///
    /// A payment made long ago by another of the user's apps may be in a record at the user's
    /// Homeserver, which this package can't read. Then this call and `payRequest` reject with
    /// `may_be_paid`, and the `doubt` of the refusal has `mayBeMoved`. The user may know of that
    /// payment: ask, and never confirm it for them.
    ///
    /// # When it rejects
    ///
    /// Show the error. With these, the page or the user can also do something, and then the page
    /// previews again:
    ///
    /// - a refusal whose `ref` isn't `null`, and `identity_unconfirmed`, can be confirmed, as above;
    /// - `payment_in_progress`, `being_handled_by_other_wallet` and `may_be_paid_reconcile` say that
    ///   an earlier attempt is paying the request or may have paid it. Call `resumePayments`;
    /// - `waiting_for_list` and `no_private_lists` say that the payee gave the wallet no endpoint in
    ///   private that it can pay now. After the first, a later `receive` may bring one. The user may
    ///   choose a public endpoint instead: preview with `publicEndpoints: true`. Never choose that
    ///   for them;
    /// - `waiting_for_list_clock_behind` says that the device's clock is behind. Ask the user to
    ///   correct it;
    /// - `divergent` says that the user first has to confirm a record the payment depends on. This package
    ///   has no call for that yet, so previewing again doesn't help. The user can pay the request in
    ///   another of their apps that can confirm the record;
    /// - `counterparty_blocked` says that the user blocks the payee. Call `unblock` if they want that;
    /// - `scope_missing` and `app_removed` need the user's signer: to approve the scope that the
    ///   `evidence` names, or to connect the app again;
    /// - with the `kind` `RetryLater` and any other `code`, such as `records_not_listed`, the wallet
    ///   waits for something. Wait for `retryAfterMs` if it isn't `null`, and call `receive` until a
    ///   read has no `more`.
    ///
    /// The table "Wallet errors" of the host guide has every `code`. If its step is a call this
    /// package doesn't have, the page only shows the error.
    #[wasm_bindgen(js_name = requestDestinationPreview)]
    pub fn request_destination_preview(&self, id: &JsValue, options: &JsValue) -> Promise {
        let call =
            self.choices_of(id, options, input::preview_options)
                .map(|(request, options)| {
                    let mode = options.mode;
                    let shown = self.driver.request_destination_preview(request, options);
                    async move { Ok((shown.await?, mode)) }
                });
        self.promise(call, |(shown, mode), refusals| {
            let shown = shown.into_iter();
            let shown = shown.map(|shown| ShownDestinationView::new(shown, mode, refusals));
            js_value(&shown.collect::<Vec<_>>())
        })
    }

    /// Pay the request `id` to the destination the user approved. Call it once for each approval.
    ///
    /// `options` is an object. All of it is what the user saw:
    ///
    /// - `destination`: the one the user approved, exactly as `requestDestinationPreview` gave it,
    ///   with every member. Only it is paid, and only its `amount`. A `payload` that isn't the one of
    ///   the `payloadHash` is refused. Its `confirmations` are what the user was asked, and confirm
    ///   nothing here;
    /// - `confirmed`: an array with the `ref` of each refusal the user confirmed, such as those in
    ///   the destination's `confirmations`, and those the preview was made with. Each lifts that one
    ///   refusal. A `ref` the wallet doesn't know any more is `InvalidInput` with the field
    ///   `confirmed`: preview again;
    /// - `unconfirmedIdentity`: `true` if the user saw `identity_unconfirmed` and goes on anyway, as
    ///   in the preview. Its `ref` is always `null`, so it is never in `confirmed`.
    ///
    /// # When it resolves
    ///
    /// It resolves with `{ outcome, publicFailures }`, **also when nothing was paid**. **The page
    /// offers to pay again only when the `paid` of `outcome` is `"No"`, with a new preview that the
    /// user approves.** `paid` is `"Yes"`, `"Maybe"` or `"No"`, and the `kind` of `outcome` says what
    /// to show:
    ///
    /// - `Paid`: it is paid;
    /// - `PaidUnreported`, `PaidOutcomeUnwritten`, `RecordHeld`, `RecordDivergent`: it is paid too,
    ///   and only the wallet's record of it is late. Show it as paid. After `RecordDivergent` the payee
    ///   gets no proof from this wallet until the user confirmed the record, for which this package has
    ///   no call yet;
    /// - `Pending`: it isn't known yet, and may still be paid. Show it as under way.
    ///   `resumePayments` brings it up to date;
    /// - `Uncertain`, `Resolved`, `Other`, and every kind the page doesn't know: it may be paid. Say
    ///   so, and show how the request and its receipts stand;
    /// - `Failed`: nothing was paid.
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
    /// - with the `kind` `OutcomeUnknown`, `Storage` or `Recovery`, an attempt may be recorded and still
    ///   open. Call `resumePayments`, and look at the request's `status`, before the user decides again;
    /// - `destination_changed`, and for a public endpoint also `public_endpoint_changed` and
    ///   `no_destination`, say that the user approved something that isn't so any more. Preview again;
    /// - `attempt_failed` says that the payment ended just before the payment method was given it. The
    ///   `code` in its `refusal` says why: do what this list says for that one;
    /// - a refusal whose `ref` isn't `null` can be confirmed: show it, and pay with its `ref` if the
    ///   user says so. Of those without one, only `identity_unconfirmed` can be, by
    ///   `unconfirmedIdentity`. Never confirm one the user didn't see;
    /// - with any other `code`, show the error. Some ask for a step of their own first, which the docs
    ///   of `requestDestinationPreview` tell. Then preview again, before the user decides again.
    ///
    /// # When the page goes away
    ///
    /// What the payment method was given may go on without the page or its worker. Once the wallet is
    /// opened again, `resumePayments` has what became of it. A page that got no answer doesn't know
    /// whether the request is paid, so it never calls this again by itself. That is also so where the npm
    /// package rejects with the code `worker_ended`, as the worker ended before it answered.
    #[wasm_bindgen(js_name = payRequest)]
    pub fn pay_request(&self, id: &JsValue, options: &JsValue) -> Promise {
        let call = self
            .choices_of(id, options, input::payment_options)
            .map(|(request, options)| self.driver.pay_request(request, options));
        answer(call, Arc::clone(&self.refusals), paid)
    }

    /// The payments in the wallet's journal. `paidByMethod` is `true` once the payment method
    /// reported a payment paid. `false` never says that it isn't: while the `stage` is `Paying` it
    /// says nothing, as the payment may be paid and the journal has no proof yet. So don't take it as
    /// leave to pay again: only the `paid` of an outcome is.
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

    /// Acknowledge `outcome` once the host has stored it. It doesn't come again. A later outcome of
    /// the same attempt does, such as `Paid` after `Pending`.
    ///
    /// Pass back only what the wallet gave, with every member as it was, and never build one. The
    /// wallet refuses what it never writes, such as an outcome without its `proofMessageId`, or whose
    /// `paid` doesn't fit its `kind`, as `InvalidInput` for `outcome`. But it can't tell every outcome
    /// it didn't give, and this resolves then too. If a made-up one says more than what the wallet has
    /// of that payment, such as `PaidUnreported` of a pending one, the wallet keeps it as
    /// acknowledged. It can then hide how the payment really ended: a later `Failed` never comes.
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
    let reason = reason_of(reason)?;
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
