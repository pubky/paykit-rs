//! Showing the destination of a payment, of a request or without one, before the user approves
//! it, and paying only what was shown (Paykit spec 8.1, "Showing the destination"; 8.4, "The
//! payload reviewed").

use super::*;

/// The destination a payment would use now, as [`Paykit::request_destination_preview`] or
/// [`Paykit::contact_destination_preview`] found it (Paykit spec 8.1, "Showing the
/// destination"). The host shows it on its approval screen, and the payment the user approves
/// names it: [`PayOptions::list_app`] set to `app_id`, [`PayOptions::endpoint`] to
/// `endpoint_id`, [`PayOptions::expected_payload_hash`] to `payload_hash` and
/// [`PayOptions::expected_amount`] to `amount` (Paykit spec 8.4, "The payload reviewed").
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
    /// The amount the payment moves to this endpoint, excluding the method's fee (Paykit spec
    /// 7.2 step 1): the amount asked, or under the request's conversion terms the amount its
    /// rate computes; or, for a transfer of another amount the user confirmed
    /// ([`PayOptions::transfer_confirmed`]), the amount that transfer moves. A confirmed
    /// transfer whose amount the method can't say is never shown: the preview is refused with
    /// [`Refusal::Destination`].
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
            amount: chosen.moved_amount()?,
        })
    }
}

fn payload_hash(payload: &PaymentEndpointPayload) -> [u8; 32] {
    pubky_dispatch_core::enc::hash(payload.as_str().as_bytes())
}

/// Whether planning a payment may write while it reads: a payment's reads do,
/// such as the first read after a restore, a listing, a kept cancellation placed, a claim
/// read or a deny list acted on; a preview's write no payment state (Paykit spec 8.1,
/// "Showing the destination").
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reads {
    Writing,
    Only,
}

/// What planning a request's payment ends with.
pub(crate) enum Planned {
    /// The payment, to be made.
    Pay(Box<Plan>),
    /// The destination it would use, for a preview: no payment state was written.
    Shown(ShownDestination),
}

/// The destination a payment names: the one its user was shown (Paykit spec 8.4, "The payload
/// reviewed").
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Named {
    app_id: [u8; 16],
    endpoint_id: PaymentEndpointIdentifier,
    payload_hash: [u8; 32],
}

impl Named {
    /// Take the payload hash `options` name into [`PayOptions::named`], and return the amount
    /// they name with it, for [`Named::judge`]; `list_app` and `endpoint` stay, and select as
    /// they always do. No hash is taken when they name none, or for public endpoints, whose
    /// reviewed payload binds the read itself ([`PayOptions::expected_payload_hash`]);
    /// `own_endpoints` says the payment is of a request paid to its own endpoints, whatever
    /// the mode. A hash without the app, identifier and amount it was shown with is the
    /// caller's mistake: another app or identifier offering the same payload is never paid in
    /// its place (Paykit spec 8.4).
    pub(crate) fn take(
        options: &mut PayOptions,
        own_endpoints: bool,
    ) -> Result<Option<PaymentAmount>> {
        let Some(payload_hash) = options.expected_payload_hash else {
            if options.expected_amount.is_some() {
                return Err(Refusal::Usage(
                    "Paykit spec 8.4: an expected amount needs the payload hash it was shown with"
                        .into(),
                )
                .into());
            }
            return Ok(None);
        };
        if matches!(options.mode, PaymentMode::Public(_)) && !own_endpoints {
            return Ok(options.expected_amount.take());
        }
        let (Some(app_id), Some(endpoint_id), Some(_)) = (
            options.list_app,
            options.endpoint.clone(),
            &options.expected_amount,
        ) else {
            return Err(Refusal::Usage(
                "Paykit spec 8.4: an expected payload needs list_app, endpoint and \
                 expected_amount set to the app, identifier and amount the user was shown"
                    .into(),
            )
            .into());
        };
        options.expected_payload_hash = None;
        options.named = Some(Self {
            app_id,
            endpoint_id,
            payload_hash,
        });
        Ok(options.expected_amount.take())
    }

    /// What a payment with `options` makes of the destination it `looked` up, the one rule of
    /// every payment that can name one: the payment's own choice when it names none; the one
    /// named, or refused when it is another ([`Named::refuse_other`]) or the method would
    /// move another amount to it than the one `shown` ([`amount_changed`]); and
    /// [`NotOffered`] when the name selects nothing the payment can use now
    /// ([`Named::selecting_nothing`]). The amount journaled is then the one shown, which the
    /// check before the handoff holds the method to ([`Paykit::transfer_holds`]).
    pub(crate) fn judge(
        options: &PayOptions,
        shown: Option<&PaymentAmount>,
        looked: Result<Chosen>,
    ) -> Result<std::result::Result<Chosen, NotOffered>> {
        if shown.is_some_and(|shown| amount_changed(&looked, shown)) {
            return Err(Self::changed());
        }
        let lookup = match looked {
            Ok(chosen) => {
                if let Some(named) = &options.named {
                    named.refuse_other(&chosen)?;
                }
                return Ok(Ok(chosen));
            }
            Err(error) => error,
        };
        let Some(named) = Self::selecting_nothing(options, shown, &lookup) else {
            return Err(lookup);
        };
        Ok(Err(NotOffered {
            named,
            lookup,
            unnamed: PayOptions {
                list_app: None,
                endpoint: None,
                expected_payload_hash: None,
                named: None,
                rate_authorized: None,
                transfer_confirmed: None,
                ..options.clone()
            },
        }))
    }

    /// The name of the payment, when its `lookup` says it selects nothing the payment can use
    /// now ([`Named::offers_nothing`]). In public mode the read itself answers for a payload
    /// replaced or withdrawn ([`PayOptions::expected_payload_hash`]), so only an endpoint the
    /// payment method no longer pays counts, and only for one a preview showed, which has its
    /// amount `shown`: one the user picked without a preview keeps its own refusal.
    fn selecting_nothing(
        options: &PayOptions,
        shown: Option<&PaymentAmount>,
        lookup: &PaykitError,
    ) -> Option<Self> {
        if let Some(named) = &options.named {
            return Self::offers_nothing(lookup).then(|| named.clone());
        }
        shown?;
        if !matches!(lookup.refusal(), Some(Refusal::UnsupportedEndpoint(_))) {
            return None;
        }
        Some(Self {
            app_id: options.list_app?,
            endpoint_id: options.endpoint.clone()?,
            payload_hash: options.expected_payload_hash?,
        })
    }

    /// Whether the name is this app, identifier and payload.
    fn is(
        &self,
        app_id: &[u8; 16],
        endpoint_id: &PaymentEndpointIdentifier,
        payload_hash: &[u8; 32],
    ) -> bool {
        self.is_of(app_id) && self.endpoint_id == *endpoint_id && self.payload_hash == *payload_hash
    }

    /// Whether the name is of the payee app `app_id`.
    pub(crate) fn is_of(&self, app_id: &[u8; 16]) -> bool {
        self.app_id == *app_id
    }

    /// Refused when a destination gathered under the named app and identifier offers
    /// another payload: the payee replaced it since it was shown. Judged before the payment
    /// method is asked to select or price any of them, so a replaced payload is held as
    /// changed, never refused for a transfer or a price the user wasn't shown (Paykit spec
    /// 8.4).
    pub(crate) fn refuse_replaced(&self, gathered: &[Choice]) -> Result<()> {
        for choice in gathered {
            let destination = &choice.destination;
            if destination.app_id == self.app_id
                && destination.endpoint_id()? == self.endpoint_id
                && payload_hash(&destination.payload()?) != self.payload_hash
            {
                return Err(Self::changed());
            }
        }
        Ok(())
    }

    /// Refused when the destination chosen isn't the one named: the payee replaced the
    /// payload under that app and identifier, or the name was never one the payee offered.
    /// Judged on what selection chose, before any attempt, activity record or journal entry
    /// (Paykit spec 8.4).
    pub(crate) fn refuse_other(&self, chosen: &Chosen) -> Result<()> {
        let destination = &chosen.destination;
        let hash = payload_hash(&destination.payload()?);
        if !self.is(&destination.app_id, &destination.endpoint_id()?, &hash) {
            return Err(Self::changed());
        }
        Ok(())
    }

    /// The refusal of a named lookup that selects nothing offered now: what a payment
    /// naming nothing finds then decides ([`NotOffered::refusal`]). A named lookup never asks
    /// the payee for a list: only a payment naming nothing does, once (Paykit spec 8.4, "No
    /// usable list").
    pub(crate) fn not_offered() -> PaykitError {
        Refusal::NoDestination("Paykit spec 8.4: the destination named is not offered now".into())
            .into()
    }

    /// Whether `error` says the name selects nothing offered now: a used single-use endpoint,
    /// an expired or replaced list without it, or a name never offered.
    fn offers_nothing(error: &PaykitError) -> bool {
        matches!(
            error.refusal(),
            Some(
                Refusal::NoDestination(_)
                    | Refusal::WaitingForList { .. }
                    | Refusal::ListDeliveryUnknown(_)
                    | Refusal::UnsupportedEndpoint(_)
            )
        )
    }

    /// The refusal of a payment naming a destination it would no longer use.
    fn changed() -> PaykitError {
        Refusal::HeldForUser(crate::HeldForUserReason::DestinationChanged).into()
    }
}

/// A payment whose name selects nothing it can use now ([`Named::judge`]). What a payment naming
/// nothing would use decides its refusal: the caller looks that up with `unnamed`, and is
/// refused in every case.
pub(crate) struct NotOffered {
    named: Named,
    /// What the named lookup ended with.
    lookup: PaykitError,
    /// The payment's options naming nothing. The user's rate and transfer confirmations are
    /// for the destination named, so none counts for another (Paykit spec 7.2 step 1, 8.4).
    pub(crate) unnamed: PayOptions,
}

impl NotOffered {
    /// The refusal of the payment, where one naming nothing ends with `current`. Another
    /// destination offered holds it as changed, also one that needs a confirmation or that
    /// the method couldn't judge: the user was shown neither. With no destination to pay at
    /// all, it is refused for that; and with the one named itself offered, also where its
    /// transfer needs confirming, for what the lookup found (Paykit spec 8.4).
    pub(crate) fn refusal(self, current: Result<Chosen>) -> PaykitError {
        match current {
            Ok(chosen) if self.named.refuse_other(&chosen).is_ok() => self.lookup,
            Ok(_) | Err(PaykitError::Rail(_)) => Named::changed(),
            Err(error) => match error.refusal() {
                Some(Refusal::Transfer { quote: q, .. })
                    if self.named.is(&q.app_id, &q.endpoint_id, &q.payload_hash) =>
                {
                    self.lookup
                }
                Some(Refusal::PricedByRate { .. } | Refusal::Transfer { .. }) => Named::changed(),
                _ => error,
            },
        }
    }
}

/// Refused when a preview's `options` name a destination: it shows the payment's own choice
/// (Paykit spec 8.1, "Showing the destination").
fn refuse_named_preview(options: &PayOptions) -> Result<()> {
    if options.endpoint.is_some()
        || options.list_app.is_some()
        || options.expected_payload_hash.is_some()
        || options.expected_amount.is_some()
    {
        return Err(Refusal::Usage(
            "Paykit spec 8.1: a preview shows the payment's own choice of destination".into(),
        )
        .into());
    }
    Ok(())
}

/// Whether the payment method would move another amount than `shown` to the destination a
/// payment names, or one it can't say, whatever the user confirmed (Paykit spec 7.2 step 1,
/// 8.1): judged on the one chosen, or on the transfer that refused it. An endpoint whose rate
/// isn't authorized yet is refused for that first ([`Refusal::PricedByRate`]).
fn amount_changed(chosen: &Result<Chosen>, shown: &PaymentAmount) -> bool {
    match chosen {
        Ok(chosen) => chosen.paid.as_ref() != Some(shown),
        Err(error) => matches!(
            error.refusal(),
            Some(Refusal::Transfer { quote, .. }) if quote.transfer.amount.as_ref() != Some(shown)
        ),
    }
}

impl Paykit {
    /// The destination a payment of the one-time request would use now, chosen as that
    /// payment chooses it and under the same checks, for the host to show before the user
    /// approves the payment (Paykit spec 8.1, "Showing the destination"). The host builds the
    /// payment's options once, previews with them, then adds what was shown
    /// ([`PayOptions::with_list_app`], [`PayOptions::with_endpoint`],
    /// [`PayOptions::with_expected_payload_hash`], [`PayOptions::with_expected_amount`]) and
    /// pays: the payment is made only to it and for that amount, and refused before any write
    /// when it would use another (Paykit spec 8.4).
    ///
    /// The preview never calls the payment method to pay or to look a payment up, and writes
    /// no payment state: no journal entry, attempt, claim, activity record, paid or settled
    /// mark, or alarm. It answers from what this app keeps: paid when kept so, a payment in
    /// progress while a kept claim view or journal entry shows an open attempt; the payment
    /// itself reads the claim and asks the method. It keeps only the evidence of what it
    /// read, so that a later payment is never shown older data: the public records it saw
    /// (Paykit spec 4) and a divergence it found (Paykit spec 6). When no list is usable and a
    /// list request is due under the rule for asking again, it sends one as any list request
    /// is sent, reading the deny list first, and is refused with [`Refusal::WaitingForList`];
    /// with a request already outstanding it sends nothing and reads nothing more. A payee the
    /// deny list names as blocked is asked for no list, and the preview is refused with
    /// [`crate::HeldForUserReason::CounterpartyBlocked`] as the payment is.
    ///
    /// A request the payment would hold for a confirmation answers with the same refusal, and
    /// passes with the same confirmations in `options`. The preview reads no deny list, which
    /// a read may act on by writing: a payee the copy held names as blocked is refused with
    /// [`Refusal::Blocked`] as the payment refuses it, and the payment reads the list again.
    ///
    /// # Errors
    ///
    /// As [`Paykit::pay_request`] before its first write. [`Refusal::Usage`] when `options`
    /// set [`PayOptions::endpoint`], [`PayOptions::list_app`],
    /// [`PayOptions::expected_payload_hash`] or [`PayOptions::expected_amount`]: a preview
    /// shows the payment's own choice; and [`Refusal::NotNow`] while the first read after a restore or the listing of the
    /// records is still owed, which a payment would make first.
    pub async fn request_destination_preview(
        &mut self,
        request: &RequestRef,
        options: PayOptions,
    ) -> Result<ShownDestination> {
        refuse_named_preview(&options)?;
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

    /// The destination `payment`, one without a request, would use now, chosen as
    /// [`Paykit::pay_without_request`] chooses it and under the same checks, for the host to
    /// show before the user approves the payment (Paykit spec 8.1, "Showing the destination";
    /// 8.4). The host then pays the same payment with what was shown added to its options
    /// ([`PayOptions::with_list_app`], [`PayOptions::with_endpoint`],
    /// [`PayOptions::with_expected_payload_hash`], [`PayOptions::with_expected_amount`]): the
    /// payment is made only to it and for that amount, and refused before any write when it
    /// would use another.
    ///
    /// The destination is one of the payment's own mode ([`PayOptions::mode`]): a payee's
    /// Private Payment List, or its public endpoints in [`PaymentMode::Public`]. A private
    /// preview never answers with a public endpoint: the host asks for one with a second
    /// preview, whose mode only says which destination to show, and labels it public. The
    /// user's approval of that review is what confirms the public payment.
    ///
    /// The preview writes and sends what [`Paykit::request_destination_preview`] does: no
    /// attempt, claim, activity record or journal entry. It asks the payment method to select
    /// and for the amount it would transfer, and never calls it to pay or to look a payment
    /// up. With a destination to show, it sends nothing. When no list is usable and a list
    /// request is due, at most one a day for each app and version held, it sends that request
    /// and is refused with [`Refusal::WaitingForList`]; with one outstanding it answers so
    /// from what it keeps.
    ///
    /// # Errors
    ///
    /// As [`Paykit::pay_without_request`] before it reads the payment's claim. A payee the copy
    /// of the deny list held names as blocked is refused with [`Refusal::Blocked`] when there
    /// is a destination to confirm, and with
    /// [`crate::HeldForUserReason::CounterpartyBlocked`] when the payee would have to be asked
    /// for a list.
    /// [`Refusal::Usage`] when the options name a destination. Refused for now while a read a
    /// payment would make first is still owed: by the client until the first read after a
    /// restore ([`PaykitError::Client`]), and with [`Refusal::NotNow`] until the records are
    /// listed.
    pub async fn contact_destination_preview(
        &mut self,
        payment: &UnrequestedPayment,
    ) -> Result<ShownDestination> {
        refuse_named_preview(&payment.options)?;
        // A delivery operation for the whole call, as the list request may be sent.
        let _delivery = self.delivery_operation();
        let mut options = payment.options.clone();
        let mut public_failures = Vec::new();
        let chosen = on_heap(|| {
            self.unrequested_destination(
                &payment.payee,
                &payment.amount,
                &mut options,
                Reads::Only,
                &mut public_failures,
            )
        })
        .await?;
        crate::paykit::check_orphan_window_override(
            options.orphan_after_s,
            &self.config,
            self.rail.as_ref(),
        )?;
        ShownDestination::of(&chosen)
    }
}
