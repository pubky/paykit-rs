//! The one-time payer's remaining calls for Kotlin and Swift: one request, rejection, held confirmations, payment without a request, a payee's public endpoints, receipts, record repair, block and unblock (Paykit spec 7, 8.1).

use crate::{
    fixed, Amount, NativeWallet, PaymentOptions, PaymentResult, PublicEndpointFailure, WalletError,
};
use paykit_lib::PaymentAmount;
use paykit_sdk::{UnrequestedPayment, UserConfirmed};
use std::fmt;

/// A public Payment Endpoint a payee's current app publishes in its signed record, as a
/// payer reads it (Paykit spec 4).
///
/// To pay this endpoint, pass `PaymentOptions` with `public_endpoints_confirmed`, `endpoint`
/// set to `identifier` and `list_app` set to `app_id`. Without `list_app`, another app of the
/// payee that publishes the same identifier may be paid instead.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct PayeePublicEndpoint {
    /// The payee app that published it, for `PaymentOptions.list_app`.
    pub app_id: Vec<u8>,
    /// The Payment Endpoint Identifier (Paykit wire 1.4), for `PaymentOptions.endpoint`.
    pub identifier: String,
    /// The opaque Payment Endpoint Payload (Paykit wire 1.4), which only the payment method
    /// interprets.
    pub payload: String,
}

impl fmt::Debug for PayeePublicEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PayeePublicEndpoint")
            .field("app_id", &self.app_id)
            .field("identifier", &self.identifier)
            .field("payload_bytes", &self.payload.len())
            .finish()
    }
}

/// A payee's public Payment List as the payer reads it now (Paykit spec 4): the public
/// endpoints of its current apps that may be paid, and the apps whose endpoints couldn't be
/// used.
#[derive(uniffi::Record)]
pub struct PayeePublicEndpoints {
    /// The public endpoints that may be paid now, app by app in the order of the payee's
    /// `identity.json`, then by Payment Endpoint Identifier.
    pub endpoints: Vec<PayeePublicEndpoint>,
    /// The payee's apps whose public endpoints couldn't be used in this read, in the same
    /// order. An app here offers no endpoints in `endpoints`, except an app whose records
    /// conflict: the earlier record the reader holds, if any, is still used, and when that
    /// record fails too the app is listed again (Dispatch spec 4.2).
    pub failures: Vec<PublicEndpointFailure>,
}

#[uniffi::export]
impl NativeWallet {
    /// Pay `payee` `amount` without a request (Paykit spec 8.4): to the payee's Private Payment
    /// List, or to its public endpoints when the user chose them
    /// (`PaymentOptions.public_endpoints_confirmed`). The wallet never switches between the
    /// two on its own. A payee with no usable list is refused with `waiting_for_list`, and the
    /// app asks the payee for its list; one with nothing payable left with `no_destination`.
    /// A missing or unusable list can also be refused with `waiting_for_list_clock_behind`
    /// (`NeedsUser`) or `unsupported_endpoint` (`NotSent`). To pay one public endpoint the user
    /// chose, set `list_app` and `endpoint` from its `PayeePublicEndpoint`.
    /// The result carries the outcome or refusal as `pay_request`'s does.
    ///
    /// Every call is a new payment with a fresh attempt ID, and a call runs to its end even
    /// when the caller stops waiting. The host guards against duplicate submits, and after an
    /// interrupted call reads `payments`, `payment_outcomes` or `resume_payments` before it
    /// pays a reusable endpoint again (Paykit spec 7.2).
    pub async fn pay_without_request(
        &self,
        payee: Vec<u8>,
        amount: Amount,
        options: PaymentOptions,
    ) -> Result<PaymentResult, WalletError> {
        let payee = fixed(payee, "payee identity")?;
        let amount = PaymentAmount::try_from(amount).map_err(|_| WalletError::invalid("amount"))?;
        let options = options.try_into()?;
        let payment = UnrequestedPayment::new(payee, amount).with_options(options);
        let rail = self.rail();
        self.with_wallet(move |app| {
            Box::pin(async move {
                // Before anything is journaled, on Paykit's thread like every callback.
                if !rail.has_lookup() {
                    return Err(WalletError::PaymentMethodWithoutLookup);
                }
                Ok(app.pay_without_request(payment).await.into())
            })
        })
        .await
    }

    /// Read `payee`'s public Payment List (Paykit spec 4): the public endpoints of its current
    /// apps that may be paid now, read from their records on the payee's Homeserver, and each
    /// app whose endpoints couldn't be used. Use it to offer the user a payment to public
    /// endpoints, which only the user chooses (Paykit spec 8.4), and to name the endpoint
    /// paid. Several apps may publish the same identifier with different payloads: to pay
    /// the row the user chose, pass its `app_id` as `PaymentOptions.list_app` with its
    /// `identifier` as `PaymentOptions.endpoint`. `unconfirmed_identity_confirmed` is the user's confirmation for a payee whose
    /// Dispatch couldn't confirm its apps (`identity_unconfirmed`; Dispatch spec 4.3).
    pub async fn payee_public_endpoints(
        &self,
        payee: Vec<u8>,
        unconfirmed_identity_confirmed: bool,
    ) -> Result<PayeePublicEndpoints, WalletError> {
        let payee = fixed(payee, "payee identity")?;
        let confirmed = unconfirmed_identity_confirmed.then(UserConfirmed::new);
        self.with_wallet(move |app| {
            Box::pin(async move {
                let list = app.public_endpoints(&payee, confirmed).await?;
                Ok(PayeePublicEndpoints {
                    endpoints: list
                        .endpoints
                        .into_iter()
                        .map(|e| PayeePublicEndpoint {
                            app_id: e.app_id.into(),
                            identifier: e.endpoint_id.to_string(),
                            payload: e.payload.into_inner(),
                        })
                        .collect(),
                    failures: list.failures.into_iter().map(Into::into).collect(),
                })
            })
        })
        .await
    }
}
