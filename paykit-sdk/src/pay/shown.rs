//! Showing a request's destination before the user approves its payment, and paying only
//! what was shown (Paykit spec 8.1, "Showing the destination"; 8.4, "The payload reviewed").

use super::*;

/// The destination a payment of a request would use now, as
/// [`Paykit::request_destination_preview`] found it (Paykit spec 8.1, "Showing the
/// destination"). The host shows it on its approval screen, and the payment the user approves
/// names it: [`PayOptions::list_app`] set to `app_id`, [`PayOptions::endpoint`] to
/// `endpoint_id` and [`PayOptions::expected_payload_hash`] to `payload_hash` (Paykit spec 8.4,
/// "The payload reviewed").
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ShownDestination {
    /// The payee app whose endpoint it is: the request's sender for the request's own
    /// endpoints, else the app whose Private Payment List or public endpoints offer it.
    pub app_id: [u8; 16],
    /// The Payment Endpoint Identifier (Paykit wire 1.4).
    pub endpoint_id: PaymentEndpointIdentifier,
    /// The Payment Endpoint Payload, which only the payment method interprets.
    pub payload: PaymentEndpointPayload,
    /// The hash of `payload`, which names it without showing it, as
    /// [`crate::app_records::PublicEndpoint::payload_hash`] computes it.
    pub payload_hash: [u8; 32],
    /// The amount the payment hands the payment method for this endpoint (Paykit spec 7.2
    /// step 1): the amount asked, or under the request's conversion terms the amount its rate
    /// computes.
    pub amount: PaymentAmount,
}

impl std::fmt::Debug for ShownDestination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShownDestination")
            .field("app_id", &self.app_id)
            .field("endpoint_id", &self.endpoint_id)
            .field("payload_bytes", &self.payload.as_str().len())
            .field("amount", &self.amount)
            .finish()
    }
}

impl ShownDestination {
    pub(crate) fn of(chosen: &Chosen) -> Result<Self> {
        let destination = &chosen.destination;
        let payload = destination.payload()?;
        Ok(Self {
            app_id: destination.app_id,
            endpoint_id: destination.endpoint_id()?,
            payload_hash: payload_hash(&payload),
            payload,
            amount: chosen.payment_amount.clone(),
        })
    }
}

fn payload_hash(payload: &PaymentEndpointPayload) -> [u8; 32] {
    pubky_dispatch_core::enc::hash(payload.as_str().as_bytes())
}

/// Whether planning a request's payment may write while it reads: a payment's reads do,
/// such as the first read after a restore, a listing, a kept cancellation placed or a deny
/// list acted on; a preview's never do (Paykit spec 8.1, "Showing the destination").
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reads {
    Writing,
    Only,
}

/// What planning a request's payment ends with.
pub(crate) enum Planned {
    /// The payment, to be made.
    Pay(Box<Plan>),
    /// The destination it would use, for a preview: nothing was written.
    Shown(ShownDestination),
}

/// The destination a request's payment names: the one its user was shown (Paykit spec 8.4,
/// "The payload reviewed").
pub(crate) struct Named {
    app_id: [u8; 16],
    endpoint_id: PaymentEndpointIdentifier,
    payload_hash: [u8; 32],
}

impl Named {
    /// The destination `options` name, taken out of them, so the payment selects as one
    /// naming nothing, and so as the preview did; `None` when they name none. A hash without
    /// the app and identifier it was shown under is the caller's mistake: another app or
    /// identifier offering the same payload is never paid in its place (Paykit spec 8.4).
    pub(crate) fn take(options: &mut PayOptions) -> Result<Option<Self>> {
        let Some(payload_hash) = options.expected_payload_hash else {
            return Ok(None);
        };
        let (Some(app_id), Some(endpoint_id)) = (options.list_app, options.endpoint.clone()) else {
            return Err(Refusal::Usage(
                "Paykit spec 8.4: an expected payload needs list_app and endpoint set to the \
                 app and identifier the user was shown"
                    .into(),
            )
            .into());
        };
        options.expected_payload_hash = None;
        options.list_app = None;
        options.endpoint = None;
        Ok(Some(Self {
            app_id,
            endpoint_id,
            payload_hash,
        }))
    }

    /// The options to judge the request's destination by, as `selected_app` does: a named
    /// app other than the one the request requires is refused, never paid to either.
    pub(crate) fn as_app_choice(&self) -> PayOptions {
        PayOptions {
            list_app: Some(self.app_id),
            ..PayOptions::default()
        }
    }

    /// Refused when the payment would use another destination than the one named: the payee
    /// replaced its list, a single-use endpoint was used, a list expired, or the name was
    /// never one the payee offered. Judged on what selection chose, before any attempt,
    /// activity record or journal entry (Paykit spec 8.4).
    pub(crate) fn refuse_other(&self, chosen: &Chosen) -> Result<()> {
        let destination = &chosen.destination;
        let same = destination.app_id == self.app_id
            && destination.endpoint_id()? == self.endpoint_id
            && payload_hash(&destination.payload()?) == self.payload_hash;
        if same {
            return Ok(());
        }
        Err(Refusal::HeldForUser(crate::HeldForUserReason::DestinationChanged).into())
    }
}

impl Paykit {
    /// The destination a payment of the one-time request would use now, chosen as that
    /// payment chooses it and under the same checks, for the host to show before the user
    /// approves the payment (Paykit spec 8.1, "Showing the destination"). It writes nothing:
    /// no attempt, no activity record, no journal entry. The host builds the payment's
    /// options once, previews with them, then adds what was shown
    /// ([`PayOptions::with_list_app`], [`PayOptions::with_endpoint`],
    /// [`PayOptions::with_expected_payload_hash`]) and pays: the payment is made only to it,
    /// and refused with [`crate::HeldForUserReason::DestinationChanged`] before any write
    /// when it would use another (Paykit spec 8.4).
    ///
    /// The preview reads as the payment does up to its first write, so a request the payment
    /// would hold for a confirmation answers with the same refusal, and passes with the same
    /// confirmations in `options`. When no list is usable it asks the payee for one under
    /// the rule for asking again, as the payment does, and is refused with
    /// [`Refusal::WaitingForList`]. It doesn't read the deny list, which a read may act on
    /// by writing: a blocked payee's destination is shown, and the payment refuses it with
    /// [`Refusal::Blocked`] for the user to confirm.
    ///
    /// # Errors
    ///
    /// As [`Paykit::pay_request`] before its first write. [`Refusal::Usage`] when `options`
    /// set [`PayOptions::endpoint`], [`PayOptions::list_app`] or
    /// [`PayOptions::expected_payload_hash`]: a preview shows the payment's own choice; and
    /// [`Refusal::NotNow`] while the first read after a restore or the listing of the
    /// records is still owed, which a payment would make first.
    pub async fn request_destination_preview(
        &mut self,
        request: &RequestRef,
        options: PayOptions,
    ) -> Result<ShownDestination> {
        if options.endpoint.is_some()
            || options.list_app.is_some()
            || options.expected_payload_hash.is_some()
        {
            return Err(Refusal::Usage(
                "Paykit spec 8.1: a preview shows the payment's own choice of destination".into(),
            )
            .into());
        }
        // A delivery operation for the whole call, as the list request may be sent.
        let _delivery = self.delivery_operation();
        let mut public_failures = Vec::new();
        let planned = on_heap(|| {
            self.plan_request(
                request,
                options,
                Initiator::User,
                None,
                None,
                Reads::Only,
                &mut public_failures,
            )
        })
        .await?;
        match planned {
            Planned::Shown(shown) => Ok(shown),
            Planned::Pay(_) => Err(PaykitError::corrupt()),
        }
    }
}
