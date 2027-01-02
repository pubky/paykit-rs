//! The calls of a [`JsWallet`] that ask for payments, credit them, and share Private Payment Lists.

use js_sys::Promise;
use paykit_sdk::RetainedPayeeReceipt;
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen::JsValue;

use super::super::{argument, json, nothing, plain, pubky_id_of};
use super::{reason_of, JsWallet};
use crate::error::WalletError;
use crate::input;
use crate::views::payee::{PayeeActivityView, RetainedReceiptView, SentRequestView};

#[wasm_bindgen(js_class = Wallet)]
impl JsWallet {
    /// Ask `to`, a Pubky ID, for one payment. `draft` is what
    /// [`request_draft`](crate::input::request_draft) reads, such as `{ amount: { asset: "btc", value:
    /// "0.001" }, destination: { kind: "Endpoints", endpoints: [{ identifier, payload }] },
    /// paymentReference }`. Resolves with `{ messageId, delivery, request }`. Keep the `requestHash`
    /// of `request` with the order.
    ///
    /// Before the call, save the order with a `paymentReference` of its own, which no other order
    /// has: it is how the page finds the request again. Give the request endpoints of its own too. If
    /// two payers can pay one address, one of them can claim the other's payment.
    ///
    /// **Once it resolved, the request is made. Never send a second one for it, whatever `delivery`
    /// says**: the payer could pay both. The wallet delivers it with no further call while it is
    /// open, and `flush` tries it once more. One whose `delivery` is `Kept` waits for the Dispatch, and
    /// goes by itself once a `receive` succeeds. What an earlier page left goes with a `flush`, as "When
    /// to call `flush`" in the README says. A payer whom the user blocks gets nothing.
    ///
    /// # When it rejects
    ///
    /// No request was made, and none goes out later: the page can make the call again once the cause
    /// is gone. There is one exception, the code `maybe_sent`: the request may be made, and may still
    /// go out. After a page or worker that ended during the call nobody knows either, and the npm package
    /// rejects with the code `worker_ended` for such a worker. Then:
    ///
    /// 1. open the wallet again if it isn't open, and call `receive` until a report has neither `more`
    ///    nor `stopped` and no event `KeptBatchesWaiting`;
    /// 2. look for the `paymentReference` in the `entries` of `payeeActivity`. If one has it, the
    ///    request was made: store its `requestHash`, and send no other;
    /// 3. if none has it, show the order as not sent only when `leftOut` is 0 and `complete` is
    ///    `true`. Otherwise it isn't known yet: go on with the first step later;
    /// 4. let a person decide whether to ask again, with a new `paymentReference` that is saved first.
    ///
    /// **The package never sends a request again by itself, and the page must not either.**
    #[wasm_bindgen(js_name = sendRequest)]
    pub fn send_request(&self, to: &JsValue, draft: &JsValue) -> Promise {
        let read = || Ok((pubky_id_of(to, "to")?, input::request_draft(&json(draft))?));
        let call = read().map(|(to, draft)| self.driver.send_request(to, draft));
        self.promise(call, plain(SentRequestView::from))
    }

    /// Cancel the one-time request in `record`, the `record` of an entry of `payeeActivity`. Resolves
    /// with the ID of the message that tells the payer, and `reason` with it, a string or left out.
    ///
    /// It doesn't stop a payment the payer has already started: its proof can still come, and then it
    /// counts. So go on looking at the entry, and keep its `requestHash`. Before asking for the same
    /// order again, wait, and use a new `paymentReference`: the payer could pay both. A request that
    /// never reached the payer doesn't go any more.
    ///
    /// It rejects with `cancelled` for a request cancelled already, by either side. A recurring
    /// request is `not_found`, and nothing is sent: cancelling it would end the whole subscription,
    /// which this package can't show. The user ends it in the app that shows it.
    ///
    /// If an error names a batch in `keptBatch`, the wallet kept the cancellation and sends it by
    /// itself: don't make the call again. After one of the `kind` `Storage` it may have been made, and
    /// calling again tells. After any other error this call cancelled nothing.
    #[wasm_bindgen(js_name = cancelSentRequest)]
    pub fn cancel_sent_request(&self, record: &JsValue, reason: &JsValue) -> Promise {
        let read = || Ok((record_of(record)?, reason_of(reason)?));
        let call = read().map(|(record, reason)| self.driver.cancel_sent_request(record, reason));
        self.promise(call, plain(|message: String| message))
    }

    /// The one-time requests the user sent and the payments they received without a request, as
    /// `{ entries, leftOut, notLoaded, complete, recurringLeftOut }`. It asks no service, so call
    /// `receive` first.
    ///
    /// An entry with the `status` `ProofReceived` is only the payer's word that they paid. Look at it
    /// with `verifyPayment` or `confirmPayment`. Only `Receipted` says that it is credited.
    ///
    /// Conclude nothing from an entry that isn't there while `complete` is `false` or `leftOut` isn't
    /// 0. `recurringLeftOut` counts the recurring requests, which another app of the user shows.
    ///
    /// The payer chose the text in an entry, such as its `stopReason`. Show it as text, never as
    /// markup, and keep it out of logs.
    #[wasm_bindgen(js_name = payeeActivity)]
    pub fn payee_activity(&self) -> Promise {
        self.promise(
            Ok(self.driver.payee_activity()),
            plain(PayeeActivityView::from),
        )
    }

    /// Check the payment that the proof in `record` is of, and credit nothing. Resolves with when it
    /// was made, in Unix milliseconds by the payment method, or with `null`.
    ///
    /// A time doesn't promise that `confirmPayment` credits the payment. The call can add a notice,
    /// `CreditNeedsUser` or `SettlementBucketFull`, for a payment that isn't credited by itself. The
    /// docs of `confirmPayment` say which `record` this takes, what `null` means, and when it rejects.
    #[wasm_bindgen(js_name = verifyPayment)]
    pub fn verify_payment(&self, record: &JsValue) -> Promise {
        let call = record_of(record).map(|record| self.driver.verify_payment(record));
        self.promise(
            call,
            plain(|paid_at: Option<u64>| paid_at.map(input::WholeNumber::from)),
        )
    }

    /// Credit the payment that the proof in `record` is of, and send the payer a receipt. Resolves
    /// with the message ID of the receipt, or with `null`. Call it when a `receive` brought a proof,
    /// and again when the payment method has news of that payment.
    ///
    /// A payment is credited once. To call this again is safe, also after a call that got no answer:
    /// it resolves with the ID of the receipt there is, also if another app of the user issued it.
    ///
    /// `record` is that of an entry of `payeeActivity`, or one that a notice names. That can be the
    /// record of a Billing Period of a recurring request, and its payment is credited too: only the
    /// calls that would end a recurring request refuse it.
    ///
    /// `options` is an object, `{}` at first: what
    /// [`receipt_options`](crate::input::receipt_options) reads.
    ///
    /// # When it resolves with `null`
    ///
    /// Nothing was credited by this call. **It doesn't say that nothing was paid**, so never show the
    /// user that. It can mean that:
    ///
    /// - the payment method doesn't confirm the payment yet. Call again when it has news;
    /// - the proof isn't what the request asks for, such as one of an endpoint it excludes;
    /// - a receipt the wallet kept credits this payment already: look in `retainedPayeeReceipts`;
    /// - the payment is credited to another request or payment already. Only this case has a notice,
    ///   `SettlementCreditedElsewhere`, whose `settlement` names the `record`. Show that, and don't
    ///   call again;
    /// - it is a payment without a request that can't be credited now, such as one of a payer with a
    ///   divergent record, as `divergent` below.
    ///
    /// # When it rejects
    ///
    /// Nothing was credited, except where the `kind` is `OutcomeUnknown`, `Storage` or `Recovery`:
    /// then it may have been, or the wallet may still credit it by itself. Calling again tells, so don't
    /// settle it with the payer in another way before that. With these codes the page does more than
    /// show the error:
    ///
    /// - `maybe_credited`: the wallet can't tell whether this payment is credited already. It may be
    ///   in a record at the user's Homeserver, which this package can't read, or the payment method
    ///   names no settlement for the proof. To credit it can be to credit one payment twice;
    /// - `settlement_bucket_full`: the credit can't be marked, so the same payment could be credited
    ///   again later;
    /// - `divergent`: a record of this payer may hold a credit that the wallet can't see, until the user
    ///   confirms the record. This package has no call for that yet, so calling again doesn't help. Show
    ///   the payment as received and not confirmed. The user can confirm it in another of their apps
    ///   that can confirm the record;
    /// - `payment_time_outside`: the payment was made when the request didn't allow it. It isn't
    ///   credited. The user settles that with the payer;
    /// - with the `kind` `RetryLater`, such as `dispatch_unavailable`, call again later. It says
    ///   nothing of whether the payment is credited.
    ///
    /// After the first two, show the payment as received and not confirmed, and don't call again by
    /// yourself, except when the wallet is opened again or the entry changes. The one who runs the
    /// shop may credit it by hand. Show them the risk of that one code. If they take it, call again for
    /// the same `record` with `maybeCreditedConfirmed: true` after `maybe_credited`, or with
    /// `unmarkedCreditConfirmed: true` after `settlement_bucket_full`. Each lifts only its own refusal.
    /// If the other comes then, show that one too, and pass both once both were confirmed. **Never
    /// pass one the user wasn't asked about, for this record.** A payment without a request is never
    /// credited by hand, and these change nothing for it.
    #[wasm_bindgen(js_name = confirmPayment)]
    pub fn confirm_payment(&self, record: &JsValue, options: &JsValue) -> Promise {
        let read = || Ok((record_of(record)?, input::receipt_options(&json(options))?));
        let call = read().map(|(record, details)| self.driver.confirm_payment(record, details));
        self.promise(call, plain(|receipt: Option<String>| receipt))
    }

    /// The receipts the user issued, as far as this wallet keeps them, as an array of
    /// `{ record, receipt }`. `receipt` has all it takes to check its signature, and what the payer and
    /// the user wrote is in it: keep it out of logs. It asks no service.
    #[wasm_bindgen(js_name = retainedPayeeReceipts)]
    pub fn retained_payee_receipts(&self) -> Promise {
        let views = |receipts: Vec<RetainedPayeeReceipt>| {
            let views = receipts.into_iter().map(RetainedReceiptView::from);
            views.collect::<Vec<_>>()
        };
        self.promise(Ok(self.driver.retained_payee_receipts()), plain(views))
    }

    /// Share a Private Payment List with `recipient`, a Pubky ID, in place of an earlier one.
    /// `endpoints` is the whole list, an array of `{ identifier, payload, singleUse }` with at least
    /// one. Resolves with `undefined` once it is queued, and it is sent right after that. If the
    /// contact can't be reached then, `flush` tries it once more. The same list again sends nothing
    /// once the contact has it.
    ///
    /// `singleUse` is `true` for a payload made for one payment of this contact, such as an address or
    /// an invoice, and `false` for one that can be paid again. Each list that changes needs a new
    /// payload for every endpoint of single use. Never give one out twice, also not to another contact:
    /// it may be paid already, and nobody could tell who paid. `endpoint_reused` refuses one that is in
    /// a list shared now, and the `evidence` of the error's `refusal` has its `identifier`. The wallet
    /// can't know the payloads of earlier lists.
    ///
    /// # When it rejects
    ///
    /// With the `kind` `InvalidInput` or the code `endpoint_reused`, the wallet kept nothing of the
    /// call. **After any other error it can have kept the list. Then a later `receive` queues it, and
    /// the next `flush` sends it, with no further call of this.** So never tell the user that nothing
    /// will be shared, and treat the endpoints as given out: use none of them for anyone else. Then call
    /// again with the list the user wants last, which is safe and is needed if nothing was kept, or call
    /// `withdrawListFrom` if they don't want to share any more.
    #[wasm_bindgen(js_name = publishListTo)]
    pub fn publish_list_to(&self, recipient: &JsValue, endpoints: &JsValue) -> Promise {
        let read = || {
            Ok((
                pubky_id_of(recipient, "recipient")?,
                input::private_list(&json(endpoints))?,
            ))
        };
        let call =
            read().map(|(recipient, endpoints)| self.driver.publish_list_to(recipient, endpoints));
        self.promise(call, nothing)
    }

    /// Share no Private Payment List with `recipient` any more. Resolves with `undefined` once that is
    /// queued, and it is sent as a list is. Nothing is sent if the wallet can tell that no list ever
    /// left it for them.
    ///
    /// After any error but one of the `kind` `InvalidInput`, the wallet can have kept the withdrawal.
    /// Then a later `receive` queues it, and the next `flush` sends it. It can also have kept nothing,
    /// and the contact still has the list. So don't show the sharing as ended, and call again, which is
    /// safe.
    ///
    /// The contact can have seen the list before, and can pay it until they read this. So go on
    /// watching its endpoints, and use none of them for anyone else.
    #[wasm_bindgen(js_name = withdrawListFrom)]
    pub fn withdraw_list_from(&self, recipient: &JsValue) -> Promise {
        let call = pubky_id_of(recipient, "recipient")
            .map(|recipient| self.driver.withdraw_list_from(recipient));
        self.promise(call, nothing)
    }
}

/// The key of an activity record.
fn record_of(record: &JsValue) -> Result<[u8; 32], WalletError> {
    input::fixed_bytes(&argument(record, "record")?, "record")
}

#[cfg(test)]
mod tests;
