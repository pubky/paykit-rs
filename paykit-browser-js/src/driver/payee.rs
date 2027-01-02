//! Asking for payments: sending a request, crediting what was paid, and sharing Private Payment
//! Lists.

use std::collections::BTreeMap;
use std::future::Future;

use paykit_lib::bodies::ListEndpoint;
use paykit_sdk::{
    ActivityList, ListCall, PayeeActivity, Paykit, PaykitError, PaymentEndpointIdentifier,
    ReceiptDetails, Refusal, RequestDraft, RetainedPayeeReceipt, SentRequest,
};

use super::Driver;
use crate::error::WalletError;

impl Driver<Paykit> {
    /// Ask `to` for a payment ([`Paykit::send_request`]). The request is recorded and queued when
    /// this answers, and goes with no further call.
    ///
    /// # Errors
    ///
    /// As [`Self::call`]. After any error but `maybe_sent` there is no request, and none goes later.
    /// [`WalletError::Closed`] says so too: the call never had its turn.
    pub fn send_request(
        &self,
        to: [u8; 32],
        draft: RequestDraft,
    ) -> impl Future<Output = Result<SentRequest, WalletError>> + Send {
        self.call(move |wallet| Box::pin(async move { Ok(wallet.send_request(to, draft).await?) }))
    }

    /// Cancel the one-time request the user sent in `record`, with the `reason` the payer is told
    /// ([`Paykit::cancel_sent_request`]). Returns the ID of the message to the payer.
    ///
    /// # Errors
    ///
    /// As [`Self::call`], and `not_found` for a recurring request, for which nothing was sent: the
    /// package has none to show, and a cancellation would end the whole subscription. While the
    /// records aren't listed they are listed first ([`Paykit::sent_request_is_recurring`]), and
    /// `records_not_listed` says that they couldn't be.
    pub fn cancel_sent_request(
        &self,
        record: [u8; 32],
        reason: Option<String>,
    ) -> impl Future<Output = Result<String, WalletError>> + Send {
        self.call(move |wallet| {
            Box::pin(async move {
                if wallet.sent_request_is_recurring(&record).await? {
                    return Err(PaykitError::from(Refusal::NotFound).into());
                }
                Ok(wallet.cancel_sent_request(&record, reason).await?)
            })
        })
    }

    /// The requests the user sent and the payments they received without one, with the counts of the
    /// whole read ([`Paykit::payee_activity`]). Recurring requests are among them:
    /// [`PayeeActivityView`](crate::views::payee::PayeeActivityView) leaves them out and counts them.
    ///
    /// # Errors
    ///
    /// As [`Self::read`].
    pub fn payee_activity(
        &self,
    ) -> impl Future<Output = Result<ActivityList<PayeeActivity>, WalletError>> + Send {
        self.read(|wallet| Box::pin(async move { Ok(wallet.payee_activity().await?) }))
    }

    /// When the payment whose proof is in `record` was made, `None` when nothing would be credited
    /// ([`Paykit::verify_payment`]). It credits nothing and promises no credit.
    ///
    /// # Errors
    ///
    /// As [`Self::call`].
    pub fn verify_payment(
        &self,
        record: [u8; 32],
    ) -> impl Future<Output = Result<Option<u64>, WalletError>> + Send {
        self.call(move |wallet| Box::pin(async move { Ok(wallet.verify_payment(&record).await?) }))
    }

    /// Credit the payment whose proof is in `record`, and send the payer its receipt
    /// ([`Paykit::confirm_payment_with`]). Returns the ID of the receipt, also of the one a payment
    /// credited before has, and `None` when nothing is credited.
    ///
    /// No record at the user's Homeserver is read for this. A payment that one of those may have
    /// credited is refused as `maybe_credited`, until `details` say that the user confirmed that.
    ///
    /// # Errors
    ///
    /// As [`Self::with_payee`].
    pub fn confirm_payment(
        &self,
        record: [u8; 32],
        details: ReceiptDetails,
    ) -> impl Future<Output = Result<Option<String>, WalletError>> + Send {
        self.with_payee(move |wallet| {
            Box::pin(async move { Ok(wallet.confirm_payment_with(&record, details).await?) })
        })
    }

    /// The receipts the user issued ([`Paykit::retained_payee_receipts`]).
    ///
    /// # Errors
    ///
    /// As [`Self::read`].
    pub fn retained_payee_receipts(
        &self,
    ) -> impl Future<Output = Result<Vec<RetainedPayeeReceipt>, WalletError>> + Send {
        self.read(|wallet| Box::pin(async move { Ok(wallet.retained_payee_receipts().await?) }))
    }

    /// Share the Private Payment List `endpoints` with `recipient`, in place of an earlier one
    /// ([`Paykit::publish_list_to`]). It is queued, and the next [`Self::flush`] sends it.
    ///
    /// # Errors
    ///
    /// As [`Self::call`].
    pub fn publish_list_to(
        &self,
        recipient: [u8; 32],
        endpoints: BTreeMap<PaymentEndpointIdentifier, ListEndpoint>,
    ) -> impl Future<Output = Result<(), WalletError>> + Send {
        self.queue_list(ListCall::Publish {
            recipient,
            endpoints,
        })
    }

    /// Share no Private Payment List with `recipient` any more ([`Paykit::withdraw_list_from`]). It
    /// is queued, and the next [`Self::flush`] sends it.
    ///
    /// # Errors
    ///
    /// As [`Self::call`].
    pub fn withdraw_list_from(
        &self,
        recipient: [u8; 32],
    ) -> impl Future<Output = Result<(), WalletError>> + Send {
        self.queue_list(ListCall::Withdraw { recipient })
    }

    fn queue_list(&self, call: ListCall) -> impl Future<Output = Result<(), WalletError>> + Send {
        self.call(move |wallet| Box::pin(async move { Ok(wallet.queue_list(call).await?) }))
    }
}
