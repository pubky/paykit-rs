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
/// set to `identifier`, `list_app` set to `app_id` and `expected_payload_hash` set to
/// `payload_hash`. `list_app` and `endpoint` select the app and identifier in the payee's
/// record as read when paying, not this payload: without `list_app`, another app of the
/// payee that publishes the same identifier may be paid, and without
/// `expected_payload_hash`, whatever payload the app publishes under that identifier then is
/// paid. Only `expected_payload_hash` pins the payload the user saw.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct PayeePublicEndpoint {
    /// The payee app that published it, for `PaymentOptions.list_app`.
    pub app_id: Vec<u8>,
    /// The Payment Endpoint Identifier (Paykit wire 1.4), for `PaymentOptions.endpoint`.
    pub identifier: String,
    /// The opaque Payment Endpoint Payload (Paykit wire 1.4), which only the payment method
    /// interprets.
    pub payload: String,
    /// The 32-byte hash of `payload`, which names it without showing it, for
    /// `PaymentOptions.expected_payload_hash`.
    pub payload_hash: Vec<u8>,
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
    /// chose, set `list_app`, `endpoint` and `expected_payload_hash` from its
    /// `PayeePublicEndpoint`. `list_app` and `endpoint` select the app and identifier on the
    /// read made when paying; only `expected_payload_hash` pins the payload the user saw: if
    /// the payee replaced it since, the payment is refused as `NeedsUser` with
    /// `public_endpoint_changed` before anything is written or paid. On that refusal, and on
    /// `no_destination`, which follows when the app withdrew the endpoint, perhaps to publish
    /// another under a new identifier, the host reads `payee_public_endpoints` again and asks
    /// the user again.
    /// The result carries the outcome or refusal as `pay_request`'s does.
    ///
    /// Every call is a new payment with a fresh attempt ID, and a call runs to its end even
    /// when the caller stops waiting. The host guards against duplicate submits. After an
    /// interrupted call it resolves any open attempt through `payments` and
    /// `resume_payments` before it pays a reusable endpoint again: the attempt is journaled
    /// before the payment method is called, so an empty `payment_outcomes` doesn't show that
    /// nothing was handed off (Paykit spec 7.2).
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
    /// paid. Several apps may publish the same identifier with different payloads, and an
    /// app may replace its payload after this read. Pass a row's `app_id` as
    /// `PaymentOptions.list_app` and its `identifier` as `PaymentOptions.endpoint` to select
    /// that app and identifier on the read made when paying, and its `payload_hash` as
    /// `PaymentOptions.expected_payload_hash` to pay only the payload the user saw. When
    /// such a payment is refused with `public_endpoint_changed` or `no_destination`, read
    /// the endpoints again and ask the user again: the app may have replaced the payload, or
    /// withdrawn the endpoint and published another under a new identifier.
    /// `unconfirmed_identity_confirmed` is the user's confirmation for a payee whose Dispatch
    /// couldn't confirm its apps (`identity_unconfirmed`; Dispatch spec 4.3).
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
                            payload_hash: e.payload_hash().into(),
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
