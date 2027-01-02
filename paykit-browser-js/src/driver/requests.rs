//! Payment Requests: listing them, answering them and paying them.

use std::future::Future;

use paykit_sdk::{
    ActivityList, HeldRequest, PayOptions, Paykit, PaykitError, Refusal, RequestRef, RequestView,
    ShownDestination, UserConfirmed,
};

use super::Driver;
use crate::error::WalletError;
use crate::payment::PaymentResult;

impl Driver<Paykit> {
    /// The one-time requests the user received, with the counts of the whole read
    /// ([`Paykit::requests`]).
    ///
    /// # Errors
    ///
    /// As [`Self::read`].
    pub fn requests(
        &self,
    ) -> impl Future<Output = Result<ActivityList<RequestView>, WalletError>> + Send {
        self.read(|wallet| {
            Box::pin(async move {
                let mut requests = wallet.requests().await?;
                requests.entries.retain(|request| !request.recurring);
                Ok(requests)
            })
        })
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
        self.read(move |wallet| Box::pin(async move { one_time(wallet.request(&request).await?) }))
    }

    /// Reject `request` for the user, with the `reason` the payee is told
    /// ([`Paykit::reject_request`]). Returns the ID of the message to the payee.
    ///
    /// # Errors
    ///
    /// As [`Self::call`], and `not_found` for a recurring request, for which nothing was sent. While
    /// the records aren't listed they are listed first ([`Paykit::request_to_answer`]), and
    /// `records_not_listed` says that they couldn't be.
    pub fn reject_request(
        &self,
        request: RequestRef,
        reason: Option<String>,
    ) -> impl Future<Output = Result<String, WalletError>> + Send {
        self.call(move |wallet| {
            Box::pin(async move {
                one_time(wallet.request_to_answer(&request).await?)?;
                Ok(wallet.reject_request(&request, reason).await?)
            })
        })
    }

    /// Cancel `request` for the user, with the `reason` the payee is told
    /// ([`Paykit::cancel_request`]). Returns the ID of the message to the payee.
    ///
    /// # Errors
    ///
    /// As [`Self::call`], and `not_found` for a recurring request, for which nothing was sent. While
    /// the records aren't listed they are listed first ([`Paykit::request_to_answer`]), and
    /// `records_not_listed` says that they couldn't be.
    pub fn cancel_request(
        &self,
        request: RequestRef,
        reason: Option<String>,
    ) -> impl Future<Output = Result<String, WalletError>> + Send {
        self.call(move |wallet| {
            Box::pin(async move {
                one_time(wallet.request_to_answer(&request).await?)?;
                Ok(wallet.cancel_request(&request, reason).await?)
            })
        })
    }

    /// Let a payment of `request` that was started before go on, though the payee may have cancelled
    /// the request ([`Paykit::confirm_possibly_cancelled`]). The user was shown `held`. A
    /// [`Self::resume_payments`] then goes on with the payment.
    ///
    /// # Errors
    ///
    /// As [`Self::call`], and `held_after_restore` with the hold to show now, when it isn't `held`
    /// any more. Nothing is confirmed then. `not_found` for a recurring request, whose hold stays.
    /// While the records aren't listed they are listed first ([`Paykit::request_to_answer`]), and
    /// `records_not_listed` says that they couldn't be.
    pub fn confirm_possibly_cancelled(
        &self,
        request: RequestRef,
        held: HeldRequest,
    ) -> impl Future<Output = Result<(), WalletError>> + Send {
        self.call(move |wallet| {
            Box::pin(async move {
                one_time(wallet.request_to_answer(&request).await?)?;
                let confirmed = UserConfirmed::new();
                let confirmed = wallet.confirm_possibly_cancelled(&request, &held, confirmed);
                Ok(confirmed.await?)
            })
        })
    }

    /// Where a payment of `request` can be made to now ([`Paykit::request_destination_preview`]).
    ///
    /// # Errors
    ///
    /// As [`Self::preview`].
    pub fn request_destination_preview(
        &self,
        request: RequestRef,
        options: PayOptions,
    ) -> impl Future<Output = Result<Vec<ShownDestination>, WalletError>> + Send {
        self.preview(move |wallet| {
            Box::pin(async move {
                let shown = wallet.request_destination_preview(&request, options);
                Ok(shown.await?)
            })
        })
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

/// `request`, if it is a one-time one ([`refuse_recurring`]).
fn one_time(request: RequestView) -> Result<RequestView, WalletError> {
    refuse_recurring(request.recurring)?;
    Ok(request)
}

/// Refuse a `recurring` request as `not_found`: the package has none to show, so nothing that ends
/// one may come from here either. Its cancellation would end the whole subscription.
pub(super) fn refuse_recurring(recurring: bool) -> Result<(), WalletError> {
    if recurring {
        return Err(PaykitError::from(Refusal::NotFound).into());
    }
    Ok(())
}
