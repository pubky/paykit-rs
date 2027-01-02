//! Payment Requests: listing them, answering them and paying them.

use std::future::Future;

use paykit_sdk::{
    ActivityList, PayOptions, Paykit, PaykitError, Refusal, RequestRef, RequestView,
    ShownDestination,
};

use super::Driver;
use crate::error::WalletError;
use crate::payment::PaymentResult;

impl Driver<Paykit> {
    /// The requests the user received, recurring ones included ([`Paykit::requests`]).
    ///
    /// # Errors
    ///
    /// As [`Self::read`].
    pub fn requests(
        &self,
    ) -> impl Future<Output = Result<ActivityList<RequestView>, WalletError>> + Send {
        self.read(|wallet| Box::pin(async move { Ok(wallet.requests().await?) }))
    }

    /// One one-time request ([`Paykit::request`]).
    ///
    /// # Errors
    ///
    /// As [`Self::read`], and `not_found` for a request the wallet doesn't hold and for a recurring
    /// one.
    pub fn request(
        &self,
        request: RequestRef,
    ) -> impl Future<Output = Result<RequestView, WalletError>> + Send {
        self.read(move |wallet| {
            Box::pin(async move {
                let request = wallet.request(&request).await?;
                if request.recurring {
                    return Err(PaykitError::from(Refusal::NotFound).into());
                }
                Ok(request)
            })
        })
    }

    /// Reject `request` for the user, with the `reason` the payee is told
    /// ([`Paykit::reject_request`]). Returns the ID of the message to the payee.
    ///
    /// # Errors
    ///
    /// As [`Self::call`].
    pub fn reject_request(
        &self,
        request: RequestRef,
        reason: Option<String>,
    ) -> impl Future<Output = Result<String, WalletError>> + Send {
        self.call(move |wallet| {
            Box::pin(async move { Ok(wallet.reject_request(&request, reason).await?) })
        })
    }

    /// Cancel `request` for the user, with the `reason` the payee is told
    /// ([`Paykit::cancel_request`]). Returns the ID of the message to the payee.
    ///
    /// # Errors
    ///
    /// As [`Self::call`].
    pub fn cancel_request(
        &self,
        request: RequestRef,
        reason: Option<String>,
    ) -> impl Future<Output = Result<String, WalletError>> + Send {
        self.call(move |wallet| {
            Box::pin(async move { Ok(wallet.cancel_request(&request, reason).await?) })
        })
    }

    /// Where a payment of `request` can be made to now ([`Paykit::request_destination_preview`]).
    ///
    /// # Errors
    ///
    /// As [`Self::with_payee`], and [`WalletError::PaymentMethodWithoutLookup`] as [`Self::pay`],
    /// so that the user approves no payment that is refused then.
    pub fn request_destination_preview(
        &self,
        request: RequestRef,
        options: PayOptions,
    ) -> impl Future<Output = Result<Vec<ShownDestination>, WalletError>> + Send {
        let shown = self.refuse_without_history().map(|()| {
            self.with_payee(move |wallet| {
                Box::pin(async move {
                    let shown = wallet.request_destination_preview(&request, options);
                    Ok(shown.await?)
                })
            })
        });
        async move { shown?.await }
    }

    /// Pay `request` by hand ([`Paykit::pay_request`]).
    ///
    /// # Errors
    ///
    /// As [`Self::pay`].
    pub fn pay_request(
        &self,
        request: RequestRef,
        options: PayOptions,
    ) -> impl Future<Output = Result<PaymentResult, WalletError>> + Send {
        self.pay(move |wallet| {
            Box::pin(async move { Ok(wallet.pay_request(&request, options).await.into()) })
        })
    }
}
