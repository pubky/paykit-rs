//! Recurring Payment Requests, subscriptions and Billing Periods (Paykit spec 8.2).

use crate::{
    fixed,
    lists::list_endpoints,
    payee::{deadlines, identifiers},
    requests::ReadCounts,
    Amount, BillingPeriod, ConversionRate, ListEndpoint, MessageDelivery, NativeWallet,
    PaymentOptions, PaymentRefusal, PaymentResult, PeriodView, Receipt, Recurrence,
    RequestConversion, RequestDestination, RequestId, ShownDestination, WalletError,
};
use paykit_lib::{bodies, periods::PeriodRef, PaymentEndpointIdentifier, Rate};
use paykit_sdk::{HistoryWork, PeriodPrice, Refusal, RequestStatus, RequestView};
use pubky_dispatch_core::time::MAX_TIME_MS;
use std::sync::Arc;

/// The recurring requests the payer holds, and how many payer records the wallet leaves out,
/// from one read (Paykit spec 6).
#[derive(uniffi::Record)]
pub struct RecurringRequestList {
    /// The recurring requests the wallet can show.
    pub entries: Vec<RecurringRequest>,
    /// How many payer records the wallet holds and can't open or bind (Paykit wire 5.3). The
    /// count doesn't tell what such a record holds, so `requests` and `recurring_requests`
    /// give the same one.
    pub left_out: u64,
    /// How many payments whose records moved to the user's Homeserver this device hasn't loaded
    /// from there yet, as after a restore (Paykit spec 6.1). `update_history` loads them, and the
    /// entries show them from then on. It is for display only: nothing waits for it, and it may
    /// never be zero again, as with a file that can't be read. `requests` and
    /// `recurring_requests` give the same count.
    pub not_loaded: u64,
    /// Whether the wallet has listed the identity's records. While `false`, as right after a
    /// restore or a provider loss, once its approval reads more than before, or after a feed item
    /// that it missed, the entries are what the device has: others may be missing, and one may be
    /// behind. Then nothing here says that something wasn't paid or doesn't exist: show no Billing
    /// Period as due or unpaid. The `receive` that finishes the listing ends it, and no event says
    /// so: read the list again after each. A paused wallet lists nothing more, so there it stays as
    /// it is.
    pub complete: bool,
}

impl RecurringRequestList {
    /// The recurring requests among `views`, with the counts of their read.
    pub(crate) fn of(
        counts: ReadCounts,
        views: impl IntoIterator<Item = RequestView>,
    ) -> Result<Self, WalletError> {
        Ok(Self {
            entries: views
                .into_iter()
                .filter_map(|request| {
                    request
                        .recurrence
                        .map(|rule| RecurringRequest::from_view(request, rule))
                })
                .collect::<Result<_, WalletError>>()?,
            left_out: counts.left_out,
            not_loaded: counts.not_loaded,
            complete: counts.complete,
        })
    }
}

/// A recurring request as of the payer's last read (Paykit spec 8.2, 8.5).
#[derive(uniffi::Record)]
pub struct RecurringRequest {
    /// The payee and authenticated request hash (Paykit wire 1.5).
    pub id: RequestId,
    /// The payer's request record key (Paykit wire 5.3).
    pub record: Vec<u8>,
    /// The amount requested for each period (Paykit wire 4.5).
    pub amount: Amount,
    /// The payee's Payment Reference (Paykit wire 4.5).
    pub payment_reference: String,
    /// The selling scope's label, when present (Paykit spec 3.4).
    pub label: Option<String>,
    /// The proposal expiry in Unix milliseconds, when present. The payee signed it, and it is
    /// enforced: the request isn't accepted after it (Paykit spec 8.2, Paykit wire 4.5).
    pub proposal_expires_at_ms: Option<u64>,
    /// The request's signed creation time, in Unix milliseconds, by the payee app's clock;
    /// informational, as `OneTimeRequest::created_at_ms` is (Dispatch spec 5.3).
    pub created_at_ms: u64,
    /// The signed creation time of this identity's acceptance, in Unix milliseconds, by the
    /// accepting app's clock; informational (Dispatch spec 5.3). It is the same in every app
    /// of the identity and after a restore. Absent while the request isn't accepted.
    pub acceptance_created_at_ms: Option<u64>,
    /// The payment deadline, in seconds after each period's start, when present. The payee
    /// signed it, and it is enforced for each period: no attempt starts after it, and the
    /// payee credits no payment dated after it (Paykit spec 7.1, 8.2, Paykit wire 4.4).
    pub period_deadline_s: Option<u64>,
    /// The only Payment Endpoint Identifiers the payer may use, when the request limits them
    /// (Paykit wire 4.5).
    pub accepted_endpoint_identifiers: Option<Vec<String>>,
    /// The payee's signed terms for endpoints in other assets, when present (Paykit wire 4.4).
    /// With `PerPeriod`, a period's rates are in its `PeriodView::details`.
    pub conversion: Option<RequestConversion>,
    /// The payee's metadata encoded as a JSON object, when present (Paykit wire 4.5). The
    /// payee wrote it: treat it as untrusted text. A number the wallet can't hold exactly
    /// reads with other digits than the payee signed.
    pub metadata_json: Option<Vec<u8>>,
    /// The current state of the request (Paykit spec 8.2, 8.5).
    pub status: RecurringRequestStatus,
    /// The reason the payee gave when it cancelled the request, absent when it gave none or
    /// didn't stop it (Paykit wire 4.8). Free text from the payee: show it as such, and never
    /// take it as proof of a payment.
    pub stop_reason: Option<String>,
    /// Who stopped the request or subscription, when it is `Rejected`, always by the payer,
    /// or `Cancelled` (Paykit spec 8.1, 8.2), never which of that side's apps. Absent
    /// otherwise, and while this app's own cancellation isn't recorded yet.
    pub stopped_by: Option<crate::StoppedBy>,
    /// The exact hold to show before the user confirms acceptance or payment (Paykit spec 7.2).
    pub held: Option<Arc<PaymentRefusal>>,
    /// Whether the request can only be accepted by hand: it may be an old one sent again after
    /// a restore or a `missed` item (Paykit spec 7.2). It isn't `held`, and needs no
    /// confirmation of a possible cancellation. Accepting it by hand clears this, and its later
    /// Billing Periods can then be paid automatically. An accepted request marked manual only
    /// in its record stays so: its Billing Periods are paid by hand (Paykit spec 8.3). It is
    /// also set while the user's rejection isn't recorded (Paykit spec 8.1): the user accepts
    /// the request or rejects it again, or, when this app had accepted it under an Allowance,
    /// pays its Billing Periods by hand or cancels it.
    pub manual_only: bool,
    /// Whether the request record shows divergence or was paused for it (Paykit spec 6).
    pub divergent: bool,
    /// Any receipt held on the request record (Paykit wire 4.11, 5.3).
    pub receipt: Option<Receipt>,
    /// The recurrence defining this request's periods (Paykit wire 4.4).
    pub recurrence: Recurrence,
    /// Where the request is paid (Paykit wire 4.5). Unless `per_period_endpoints` is set, it
    /// serves every period (Paykit spec 8.2): before the user accepts, the host checks that
    /// its payment method can pay one of these endpoints more than once, since otherwise only
    /// one period could be credited.
    pub destination: RequestDestination,
    /// Whether the request's endpoints serve only its first period, each later one being paid
    /// to the endpoints of its period details (Paykit spec 8.2). False when the request
    /// doesn't say.
    pub per_period_endpoints: bool,
    /// The period records the payer holds, in period order. Each period is paid at the
    /// request's amount (Paykit spec 8.2, Paykit wire 5.3). A period with no record the
    /// app can read is listed only while it is or may be paid (`paid`, `may_be_paid`);
    /// otherwise get it from [`billing_period_at`] with this request's `recurrence`.
    pub periods: Vec<PeriodView>,
}

/// What the payer sees for the recurring request as a whole (Paykit spec 8.2, 8.5).
#[derive(uniffi::Enum)]
pub enum RecurringRequestStatus {
    /// The proposal is open (Paykit spec 8.2).
    Open,
    /// This wallet has an open attempt (Paykit spec 8.5).
    BeingPaidHere,
    /// Another own wallet has an open attempt (Paykit spec 8.5).
    BeingHandledByOtherWallet,
    /// The payment history leaves doubt about an attempt (Paykit spec 7.1, 8.5).
    MayBePaid,
    /// The SDK shows payment on this record (Paykit spec 8.5).
    Paid,
    /// The subscription is accepted and running (Paykit spec 8.2).
    Subscribed,
    /// The accepted subscription's last period has ended (Paykit spec 8.2).
    Ended,
    /// The payer rejected the proposal (Paykit spec 8.2).
    Rejected,
    /// Either party cancelled the request (Paykit spec 8.2).
    Cancelled,
    /// The proposal expired before acceptance (Paykit spec 8.2).
    Expired,
    /// A restore or missed item requires confirmation (Paykit spec 7.2).
    Held,
    /// The received request still awaits its record (Paykit spec 8.1).
    Unrecorded,
    /// The payee is on the payer's deny list (Paykit spec 8.1).
    Blocked,
    /// The request record is paused after divergence (Paykit spec 6).
    Divergent,
    /// Another SDK status for this request (Paykit spec 8.5).
    Other,
}

impl From<RequestStatus> for RecurringRequestStatus {
    fn from(status: RequestStatus) -> Self {
        match status {
            RequestStatus::Open => Self::Open,
            RequestStatus::BeingPaidHere => Self::BeingPaidHere,
            RequestStatus::BeingHandledByOtherWallet => Self::BeingHandledByOtherWallet,
            RequestStatus::MayBePaid => Self::MayBePaid,
            RequestStatus::Paid => Self::Paid,
            RequestStatus::Subscribed => Self::Subscribed,
            RequestStatus::Ended => Self::Ended,
            RequestStatus::Rejected => Self::Rejected,
            RequestStatus::Cancelled => Self::Cancelled,
            RequestStatus::Expired => Self::Expired,
            RequestStatus::Held => Self::Held,
            RequestStatus::Unrecorded => Self::Unrecorded,
            RequestStatus::Blocked => Self::Blocked,
            RequestStatus::Divergent => Self::Divergent,
            _ => Self::Other,
        }
    }
}

impl TryFrom<BillingPeriod> for PeriodRef {
    type Error = WalletError;

    fn try_from(period: BillingPeriod) -> Result<Self, Self::Error> {
        if period.ends_at <= period.starts_at || period.ends_at > MAX_TIME_MS {
            return Err(WalletError::invalid("billing period"));
        }
        Ok(Self {
            starts_at: period.starts_at,
            ends_at: period.ends_at,
        })
    }
}

/// The destination, Conversion Rates or both that the payee supplies for a period (Paykit wire 4.9).
#[derive(uniffi::Record)]
pub struct PeriodDetails {
    /// One of the request's Billing Periods (Paykit wire 4.4).
    pub billing_period: BillingPeriod,
    /// The payee's Payment Endpoint identifiers and payloads (Paykit wire 4.9).
    pub payment_endpoints: Option<Vec<ListEndpoint>>,
    /// The period's cross-asset Conversion Rates (Paykit wire 4.9).
    pub rates: Option<Vec<ConversionRate>>,
    /// Inclusive expiry in Unix milliseconds (Paykit wire 4.9).
    pub expires_at_ms: u64,
}

impl TryFrom<PeriodDetails> for bodies::PeriodDetails {
    type Error = WalletError;

    fn try_from(details: PeriodDetails) -> Result<Self, Self::Error> {
        if details.expires_at_ms > MAX_TIME_MS {
            return Err(WalletError::invalid("expires_at_ms"));
        }
        Ok(Self {
            billing_period: details.billing_period.try_into()?,
            payment_endpoints: details.payment_endpoints.map(list_endpoints).transpose()?,
            rates: details
                .rates
                .map(|rates| {
                    rates
                        .into_iter()
                        .map(Rate::try_from)
                        .collect::<Result<_, _>>()
                })
                .transpose()?,
            expires_at: details.expires_at_ms,
        })
    }
}

/// The exact refusals shown to the user before accepting a subscription (Paykit spec 7.2, 8.1).
#[derive(Default, uniffi::Record)]
pub struct AcceptOptions {
    /// The restored or missed-item hold the user confirmed (Paykit spec 7.2).
    pub possibly_cancelled_confirmed: Option<Arc<PaymentRefusal>>,
    /// The blocked payee's subscription the user confirmed (Paykit spec 8.1).
    pub blocked_confirmed: Option<Arc<PaymentRefusal>>,
}

impl TryFrom<AcceptOptions> for paykit_sdk::AcceptOptions {
    type Error = WalletError;

    fn try_from(options: AcceptOptions) -> Result<Self, Self::Error> {
        let mut confirmed = Self::default();
        if let Some(refusal) = options.possibly_cancelled_confirmed {
            let Refusal::HeldAfterRestore { held } = &refusal.0 else {
                return Err(WalletError::invalid("possibly_cancelled_confirmed"));
            };
            confirmed.possibly_cancelled_confirmed = Some((**held).clone());
        }
        if let Some(refusal) = options.blocked_confirmed {
            let Refusal::Blocked { payment } = &refusal.0 else {
                return Err(WalletError::invalid("blocked_confirmed"));
            };
            confirmed.blocked_confirmed = Some((**payment).clone());
        }
        Ok(confirmed)
    }
}

/// The price authorized by the wallet's own recurring-payment policy (Paykit spec 7.2, 8.2).
#[derive(Clone, uniffi::Enum)]
pub enum PeriodPriceChoice {
    /// Pay in the requested asset at the requested amount (Paykit spec 8.2).
    RequestedAmount,
    /// Request the signed rate quote for one endpoint without paying (Paykit spec 7.2).
    QuoteFor {
        /// The Payment Endpoint Identifier (Paykit wire 1.4).
        endpoint: String,
    },
    /// Pay only the exact rate quote the user or their bounded policy approved (Paykit spec 7.2).
    AtRate {
        /// The original priced-by-rate refusal (Paykit spec 7.2).
        quote: Arc<PaymentRefusal>,
    },
}

impl PeriodPriceChoice {
    fn price(&self) -> Result<PeriodPrice<'_>, WalletError> {
        Ok(match self {
            Self::RequestedAmount => PeriodPrice::RequestedAmount,
            Self::QuoteFor { endpoint } => PeriodPrice::QuoteFor(
                PaymentEndpointIdentifier::new(endpoint)
                    .map_err(|_| WalletError::invalid("endpoint identifier"))?,
            ),
            Self::AtRate { quote } => {
                let Refusal::PricedByRate { payment } = &quote.0 else {
                    return Err(WalletError::invalid("quote"));
                };
                PeriodPrice::AtRate(payment)
            }
        })
    }
}

impl RecurringRequest {
    fn from_view(
        request: paykit_sdk::RequestView,
        recurrence: paykit_lib::periods::Recurrence,
    ) -> Result<Self, WalletError> {
        let (_, period_deadline_s) = deadlines(request.payment_deadline);
        Ok(Self {
            id: request.request.into(),
            record: request.record.into(),
            amount: (&request.amount).into(),
            payment_reference: request.payment_reference,
            label: request.label,
            proposal_expires_at_ms: request.proposal_expires_at_ms,
            created_at_ms: request.created_at_ms,
            acceptance_created_at_ms: request.acceptance_created_at_ms,
            period_deadline_s,
            accepted_endpoint_identifiers: request.accepted_endpoint_identifiers.map(identifiers),
            conversion: request.conversion.map(Into::into),
            metadata_json: request.metadata.map(crate::opaque::text),
            status: request.status.into(),
            stop_reason: request.stop_reason,
            stopped_by: request.stopped_by.map(Into::into),
            held: request.held.map(|held| {
                Arc::new(PaymentRefusal(Refusal::HeldAfterRestore {
                    held: Box::new(held),
                }))
            }),
            manual_only: request.manual_only,
            divergent: request.divergent,
            receipt: request.receipt.map(TryInto::try_into).transpose()?,
            recurrence: recurrence.into(),
            destination: request.destination.into(),
            per_period_endpoints: request.per_period_endpoints,
            periods: request
                .periods
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
        })
    }
}

/// The request's Billing Period containing `at_ms`, in Unix milliseconds, or none when that
/// time is before the first period or after the last (Paykit spec 8.2, Paykit wire 4.4). It
/// reads no wallet and no clock.
///
/// A host moves between periods with it: the first period is the one at the recurrence's
/// `starts_at`, and the next is the one at a period's `ends_at`. Every period but the first
/// has a previous one, at its `starts_at` minus one. The first has none, and may start at 0,
/// so a host stops there rather than subtract below it. The last period is whole, so it may
/// end after the recurrence's `ends_at` (Paykit wire 4.4).
///
/// A payee may send a recurrence the wire format accepts whose first or last period has a
/// time outside the wire's range, so that no message can name any of its periods. The
/// wallet lists such a request, and this returns none for it at every time (Paykit wire
/// 4.4).
///
/// The wallet still checks the named period, its start and the automatic payment window
/// against verified service time when paying, so a host whose clock is wrong gets a refusal,
/// never a wrong payment (Paykit spec 8.2).
///
/// # Errors
///
/// [`WalletError::InvalidInput`] with field `recurrence` for a recurrence the wire format
/// refuses, such as `every` 0, a time past the latest time the wire format carries or an
/// `ends_at` not after `starts_at`, and with field `at_ms` for a time past that latest
/// time, or whose period would end past it (Paykit wire 4.4).
#[uniffi::export]
pub fn billing_period_at(
    recurrence: Recurrence,
    at_ms: u64,
) -> Result<Option<BillingPeriod>, WalletError> {
    if at_ms > MAX_TIME_MS {
        return Err(WalletError::invalid("at_ms"));
    }
    // The checks a recurrence read from a request passes (Paykit wire 4.4). Failing one is
    // the host's own input error: the wallet lists no recurrence that fails them.
    let times = [
        Some(recurrence.anchor),
        Some(recurrence.starts_at),
        recurrence.ends_at,
    ];
    if recurrence.every == 0
        || times.into_iter().flatten().any(|time| time > MAX_TIME_MS)
        || recurrence
            .ends_at
            .is_some_and(|ends_at| ends_at <= recurrence.starts_at)
    {
        return Err(WalletError::invalid("recurrence"));
    }
    // A recurrence that passes them but whose first or last period has a time outside the
    // wire's range may come from a payee's request, and has no period a message can name
    // (Paykit wire 4.4).
    let Ok(recurrence) = paykit_lib::periods::Recurrence::try_from(recurrence) else {
        return Ok(None);
    };
    // A time before the first period or after the last has no period. Answer before the
    // lookup, whose grid around such a time may start before the Unix epoch or end past the
    // latest time, which no wire time carries (Paykit wire 4.4). The first and last periods
    // were checked when the recurrence was built.
    let (first, last) = recurrence
        .first()
        .and_then(|first| Ok((first, recurrence.last()?)))
        .map_err(|_| WalletError::invalid("recurrence"))?;
    if at_ms < first.starts_at || last.is_some_and(|last| at_ms >= last.ends_at) {
        return Ok(None);
    }
    let period = recurrence
        .lookup(at_ms)
        .map_err(|_| WalletError::invalid("at_ms"))?;
    Ok(period.map(|period| PeriodRef::from(period).into()))
}

/// A signed message, queued for delivery. A kept batch goes at the wallet's next write or
/// read, so calling again would send a second message (Dispatch spec 11).
#[derive(uniffi::Record)]
pub struct SentMessage {
    /// The signed message's ID (Dispatch wire 5.1).
    pub msg_id: String,
    /// `Queued`, or `Kept` while its batch waits to be accepted. What becomes of the message,
    /// [`NativeWallet::message_delivery_after_try`] tells (Dispatch spec 11).
    pub delivery: MessageDelivery,
}

impl From<paykit_sdk::SentMessage> for SentMessage {
    fn from(sent: paykit_sdk::SentMessage) -> Self {
        Self {
            msg_id: sent.msg_id,
            delivery: sent.delivery.into(),
        }
    }
}

#[uniffi::export]
impl NativeWallet {
    /// List recurring requests and their period records as of the last read. Receive brings
    /// the local view up to date (Paykit spec 8.1, 8.2, 8.5). A record the wallet can't open
    /// or bind isn't in the entries; `left_out` counts those, from the same read.
    pub async fn recurring_requests(&self) -> Result<RecurringRequestList, WalletError> {
        self.read_wallet(|app| {
            Box::pin(async move {
                let requests = app.requests().await?;
                RecurringRequestList::of(ReadCounts::of(&requests), requests)
            })
        })
        .await
    }

    /// One recurring request with its period records, as `recurring_requests` shows it. It
    /// reads the payer's records to find the periods, so it costs about what the list does.
    ///
    /// # Errors
    ///
    /// `not_found` for a request the wallet doesn't hold or can't open or bind, and for a
    /// one-time one, which `request` reads.
    pub async fn recurring_request(&self, id: RequestId) -> Result<RecurringRequest, WalletError> {
        let id = id.try_into()?;
        self.read_wallet(move |app| {
            Box::pin(async move {
                let request = app.request(&id).await?;
                let Some(rule) = request.recurrence else {
                    return Err(paykit_sdk::PaykitError::from(Refusal::NotFound).into());
                };
                RecurringRequest::from_view(request, rule)
            })
        })
        .await
    }

    /// Record and queue the payee's details for an eligible unpaid period of an accepted
    /// subscription. Each message stays valid until its own expiry. Return the message once it
    /// is queued, or kept when its batch waits for the next write or read (Paykit spec 8.2,
    /// Paykit wire 4.9).
    pub async fn send_period_details(
        &self,
        record: Vec<u8>,
        details: PeriodDetails,
    ) -> Result<SentMessage, WalletError> {
        let record = fixed(record, "request record")?;
        let details = details.try_into()?;
        self.with_wallet(move |app| {
            Box::pin(async move { Ok(app.send_period_details(&record, details).await?.into()) })
        })
        .await
    }

    /// Record and queue acceptance within the proposal's expiry, and return the message without
    /// waiting for its delivery. Held and blocked requests require the user's exact
    /// confirmation. Each period is paid separately (Paykit spec 7.2, 8.1, 8.2).
    pub async fn accept_subscription(
        &self,
        id: RequestId,
        options: Option<AcceptOptions>,
    ) -> Result<SentMessage, WalletError> {
        let request = id.try_into()?;
        let options = options.map(TryInto::try_into).transpose()?;
        self.with_wallet(move |app| {
            Box::pin(async move {
                let sent = match options {
                    Some(options) => app.accept_subscription_with(&request, options).await?,
                    None => app.accept_subscription(&request).await?,
                };
                Ok(sent.into())
            })
        })
        .await
    }

    /// Record the acceptance and its approved Allowance together, queue it and return the
    /// message without waiting for its delivery. Each period still requires eligibility and
    /// available budget (Paykit spec 8.2, 8.3).
    pub async fn accept_subscription_under_allowance(
        &self,
        id: RequestId,
        allowance: Vec<u8>,
    ) -> Result<SentMessage, WalletError> {
        let request = id.try_into()?;
        let allowance = fixed(allowance, "allowance")?;
        self.with_wallet(move |app| {
            Box::pin(async move {
                Ok(app
                    .accept_subscription_under_allowance(&request, &allowance)
                    .await?
                    .into())
            })
        })
        .await
    }

    /// The destinations a payment of the period can be made to now, in the payment method's
    /// order, for the approval screen (Paykit spec 8.1, "Showing the destination"; 8.2): the
    /// request's, or for a later period of a request with `per_period_endpoints` those of its
    /// latest signed details with one the method can pay. Preview with the payment's `options`,
    /// then pay the period with `pay_period`, naming the one the user chose with its
    /// `confirmations`, as for a one-time request (`request_destination_preview`): only that
    /// destination is paid, and only that amount. Under per-period conversion terms the
    /// `priced_by_rate` of a destination names the signed details its rate comes from.
    ///
    /// It writes and sends what `request_destination_preview` does, and judges the period's
    /// start and deadline by the service time the wallet keeps: call `receive` first. Refusals
    /// and invalid input are as there and for `pay_period`; that a subscription has too many
    /// periods under way is only known to the payment.
    ///
    /// It answers for a subscription not accepted yet too, so that one approval of the user
    /// accepts it and pays the period: call `accept_subscription`, then `pay_period` naming what
    /// was shown. It is then also refused where accepting would be, such as `deadline_passed` for
    /// an expired proposal and `blocked` for a blocked payee, and `not_subscribed` when the
    /// period's destination, or the rate of every one it could show, comes from period details,
    /// sent only after the acceptance.
    pub async fn period_destination_preview(
        &self,
        id: RequestId,
        period: BillingPeriod,
        options: PaymentOptions,
    ) -> Result<Vec<ShownDestination>, WalletError> {
        let options = options.for_preview()?;
        let request = id.try_into()?;
        let period = period.try_into()?;
        let rail = self.rail();
        self.once_looked_up(HistoryWork::before(request, Some(period)), move |app| {
            Box::pin(async move {
                // Refused as the payment would be, on Paykit's thread like every callback.
                if !rail.has_lookup() {
                    return Err(WalletError::PaymentMethodWithoutLookup);
                }
                let shown = app
                    .period_destination_preview(&request, &period, options)
                    .await?;
                Ok(shown.into_iter().map(Into::into).collect())
            })
        })
        .await
    }

    /// Pay one period by hand with the user's confirmations. A signed rate requires approval
    /// of its exact quote. The attempt marks the period manual-only and the proof names the
    /// period and any signed details used (Paykit spec 7.2, 8.2, 8.3).
    pub async fn pay_period(
        &self,
        id: RequestId,
        period: BillingPeriod,
        options: PaymentOptions,
    ) -> Result<PaymentResult, WalletError> {
        let request = id.try_into()?;
        let period = period.try_into()?;
        let options = options.try_into()?;
        let rail = self.rail();
        self.pay_by_hand(HistoryWork::before(request, Some(period)), move |app| {
            Box::pin(async move {
                if !rail.has_lookup() {
                    return Err(WalletError::PaymentMethodWithoutLookup);
                }
                Ok(app.pay_period(&request, &period, options).await.into())
            })
        })
        .await
    }

    /// Pay an eligible, unfunded period under the host's policy, or request its signed rate
    /// quote. A rate-priced payment requires approval of the exact quote (Paykit spec 7.2, 8.2).
    pub async fn pay_period_automatically(
        &self,
        id: RequestId,
        period: BillingPeriod,
        price: PeriodPriceChoice,
    ) -> Result<PaymentResult, WalletError> {
        let request = id.try_into()?;
        let period = period.try_into()?;
        // The host's choice is checked before anything else (Paykit spec 7.2).
        price.price()?;
        let rail = self.rail();
        self.pay_with_wallet(move |app| {
            Box::pin(async move {
                if !rail.has_lookup() {
                    return Err(WalletError::PaymentMethodWithoutLookup);
                }
                Ok(app
                    .pay_period_automatically(&request, &period, price.price()?)
                    .await
                    .into())
            })
        })
        .await
    }

    /// Pay the period under its subscription's selected Allowance, reserving budget and opening
    /// the claim together. An endpoint restricts the choice to that identifier.
    /// Currency conversion is ineligible (Paykit spec 8.2, 8.3).
    pub async fn pay_period_under_allowance(
        &self,
        id: RequestId,
        period: BillingPeriod,
        endpoint: Option<String>,
    ) -> Result<PaymentResult, WalletError> {
        let request = id.try_into()?;
        let period = period.try_into()?;
        let route = crate::executor::allowance_route(endpoint.as_deref())?;
        let rail = self.rail();
        self.pay_with_wallet(move |app| {
            Box::pin(async move {
                if !rail.has_lookup() {
                    return Err(WalletError::PaymentMethodWithoutLookup);
                }
                let result = match route {
                    Some(choice) => {
                        app.pay_period_under_allowance_with(&request, &period, |_| {
                            std::future::ready(choice)
                        })
                        .await
                    }
                    None => app.pay_period_under_allowance(&request, &period).await,
                };
                Ok(result.into())
            })
        })
        .await
    }
}
