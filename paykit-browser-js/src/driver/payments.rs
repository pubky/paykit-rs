//! The user's payments: the journal, their outcomes and their receipts.

use std::future::Future;

use paykit_sdk::{
    ActivityList, AttemptId, PayOutcome, Paykit, PaymentView, ReceiptsOf, ReceivedReceipt,
};

use super::Driver;
use crate::error::WalletError;

impl Driver<Paykit> {
    /// The payments the wallet's journal holds ([`Paykit::payments`]).
    ///
    /// # Errors
    ///
    /// As [`Self::read`].
    pub fn payments(&self) -> impl Future<Output = Result<Vec<PaymentView>, WalletError>> + Send {
        self.read(|wallet| Box::pin(async move { Ok(wallet.payments().await?) }))
    }

    /// The payment of `attempt`, `None` when the journal doesn't hold it ([`Paykit::payment`]).
    ///
    /// # Errors
    ///
    /// As [`Self::read`].
    pub fn payment(
        &self,
        attempt: AttemptId,
    ) -> impl Future<Output = Result<Option<PaymentView>, WalletError>> + Send {
        self.read(move |wallet| Box::pin(async move { Ok(wallet.payment(&attempt).await?) }))
    }

    /// Bring every open payment up to date with the payment method
    /// ([`Paykit::resume_payments`]). Returns the outcomes that wait for an acknowledgement.
    ///
    /// # Errors
    ///
    /// As [`Self::call`].
    pub fn resume_payments(
        &self,
    ) -> impl Future<Output = Result<Vec<PayOutcome>, WalletError>> + Send {
        self.call(|wallet| Box::pin(async move { Ok(wallet.resume_payments().await?) }))
    }

    /// The outcomes that wait for an acknowledgement ([`Paykit::payment_outcomes`]).
    ///
    /// # Errors
    ///
    /// As [`Self::read`].
    pub fn payment_outcomes(
        &self,
    ) -> impl Future<Output = Result<Vec<PayOutcome>, WalletError>> + Send {
        self.read(|wallet| Box::pin(async move { Ok(wallet.payment_outcomes().await?) }))
    }

    /// Acknowledge exactly `outcome` ([`Paykit::acknowledge_payment_outcome`]). A later outcome of
    /// the same attempt still waits.
    ///
    /// # Errors
    ///
    /// As [`Self::tidy`].
    pub fn acknowledge_payment_outcome(
        &self,
        outcome: PayOutcome,
    ) -> impl Future<Output = Result<(), WalletError>> + Send {
        self.tidy(move |wallet| {
            Box::pin(async move { Ok(wallet.acknowledge_payment_outcome(&outcome).await?) })
        })
    }

    /// The payees' receipts that `of` asks for ([`Paykit::receipts`]).
    ///
    /// # Errors
    ///
    /// As [`Self::read`].
    pub fn receipts(
        &self,
        of: ReceiptsOf,
    ) -> impl Future<Output = Result<ActivityList<ReceivedReceipt>, WalletError>> + Send {
        self.read(move |wallet| Box::pin(async move { Ok(wallet.receipts(of).await?) }))
    }
}
