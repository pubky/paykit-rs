//! The payee's requests, payment checks, receipts and resend requests (Paykit spec 6, 8.1, 9).

use crate::{
    fixed, lists::list_endpoints, Amount, BillingPeriod, ListEndpoint, MessageDelivery,
    NativeWallet, Receipt, RequestId, WalletError,
};
use paykit_lib::{
    bodies::{Conversion, PaymentDeadline},
    periods::{self, AnchoredRule, Unit},
    Asset, Decimal, PaymentEndpointIdentifier, PaymentReference, Rate,
};
use paykit_sdk::{self as sdk, UserConfirmed};
use serde_json::{Map, Value};

/// Where a request may be paid (Paykit wire 4.5).
#[derive(uniffi::Enum)]
pub enum RequestDestination {
    /// Endpoints supplied by the sending app (Paykit wire 4.5).
    Endpoints {
        /// The request's identifiers and payloads (Paykit wire 1.4).
        /// Paykit doesn't check a payload's form: see [`ListEndpoint::payload`].
        endpoints: Vec<ListEndpoint>,
    },
    /// Endpoints from a particular current app of the payee (Paykit spec 8.1).
    RequiredApp {
        /// The required App ID (Paykit wire 4.5).
        app_id: Vec<u8>,
    },
    /// Endpoints from any current app of the payee (Paykit spec 8.1).
    Any,
}

impl TryFrom<RequestDestination> for sdk::RequestDestination {
    type Error = WalletError;

    fn try_from(destination: RequestDestination) -> Result<Self, Self::Error> {
        Ok(match destination {
            RequestDestination::Endpoints { endpoints } => {
                Self::Endpoints(list_endpoints(endpoints)?)
            }
            RequestDestination::RequiredApp { app_id } => {
                Self::RequiredApp(fixed(app_id, "app_id")?)
            }
            RequestDestination::Any => Self::Any,
        })
    }
}

impl From<sdk::RequestDestination> for RequestDestination {
    fn from(destination: sdk::RequestDestination) -> Self {
        match destination {
            sdk::RequestDestination::Endpoints(endpoints) => Self::Endpoints {
                endpoints: endpoints
                    .into_iter()
                    .map(|(identifier, payload)| ListEndpoint {
                        identifier: identifier.as_str().into(),
                        payload: payload.as_str().into(),
                    })
                    .collect(),
            },
            sdk::RequestDestination::RequiredApp(app_id) => Self::RequiredApp {
                app_id: app_id.into(),
            },
            sdk::RequestDestination::Any => Self::Any,
        }
    }
}

/// A fixed Conversion Rate for an asset or an asset and rail (Paykit wire 4.4).
#[derive(uniffi::Record)]
pub struct ConversionRate {
    /// The asset selector (Paykit wire 4.4).
    pub asset: String,
    /// The exact positive decimal rate (Paykit wire 1.2, 4.4).
    pub value: String,
}

impl TryFrom<ConversionRate> for Rate {
    type Error = WalletError;

    fn try_from(rate: ConversionRate) -> Result<Self, Self::Error> {
        let asset = Asset::new(&rate.asset).map_err(|_| WalletError::invalid("conversion"))?;
        let value = Decimal::new(&rate.value).map_err(|_| WalletError::invalid("conversion"))?;
        Self::new(asset, value).map_err(|_| WalletError::invalid("conversion"))
    }
}

impl From<Rate> for ConversionRate {
    fn from(rate: Rate) -> Self {
        Self {
            asset: rate.asset().as_str().into(),
            value: rate.value().as_str().into(),
        }
    }
}

/// How a request prices endpoints in other assets (Paykit wire 4.4).
#[derive(uniffi::Enum)]
pub enum RequestConversion {
    /// Fixed Conversion Rates for the whole request (Paykit wire 4.4).
    Fixed {
        /// The rates, one per asset or asset and rail (Paykit wire 4.4).
        rates: Vec<ConversionRate>,
    },
    /// A recurring request's rates come with each period's details (Paykit spec 8.2,
    /// Paykit wire 4.4, 4.9).
    PerPeriod,
}

impl From<Conversion> for RequestConversion {
    fn from(conversion: Conversion) -> Self {
        match conversion {
            Conversion::Fixed(rates) => Self::Fixed {
                rates: rates.into_iter().map(Into::into).collect(),
            },
            Conversion::PerPeriod => Self::PerPeriod,
        }
    }
}

/// A one-time request's payment deadline in Unix milliseconds, and a recurring request's in
/// seconds after each period's start: a request has at most one (Paykit wire 4.4).
pub(crate) fn deadlines(deadline: Option<PaymentDeadline>) -> (Option<u64>, Option<u64>) {
    match deadline {
        Some(PaymentDeadline::At(ms)) => (Some(ms), None),
        Some(PaymentDeadline::PeriodStart { seconds }) => (None, Some(seconds)),
        None => (None, None),
    }
}

/// The identifiers a request accepts, as text (Paykit wire 1.4).
pub(crate) fn identifiers(ids: Vec<PaymentEndpointIdentifier>) -> Vec<String> {
    ids.into_iter().map(|id| id.as_str().into()).collect()
}

/// The rule defining a recurring request's Billing Periods (Paykit wire 4.4).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct Recurrence {
    /// The number of units between boundaries (Paykit wire 4.4).
    pub every: u64,
    /// The recurrence unit, from minute through year (Paykit wire 4.4).
    pub unit: RecurrenceUnit,
    /// The anchor of the boundaries, in Unix milliseconds (Paykit wire 4.4).
    pub anchor: u64,
    /// An instant in the first period, in Unix milliseconds (Paykit wire 4.4).
    pub starts_at: u64,
    /// The end of the recurrence, in Unix milliseconds, if given. The last Billing Period is
    /// the one containing the instant just before it, whole, so it may end after this time
    /// (Paykit wire 4.4).
    pub ends_at: Option<u64>,
}

/// A fixed or calendar unit of a recurrence (Paykit wire 4.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum RecurrenceUnit {
    /// Sixty seconds (Paykit wire 4.4).
    Minute,
    /// Sixty minutes (Paykit wire 4.4).
    Hour,
    /// Twenty-four hours (Paykit wire 4.4).
    Day,
    /// Seven days (Paykit wire 4.4).
    Week,
    /// A calendar month (Paykit wire 4.4).
    Month,
    /// A calendar year (Paykit wire 4.4).
    Year,
}

impl From<periods::Recurrence> for Recurrence {
    fn from(value: periods::Recurrence) -> Self {
        let rule = value.rule();
        Self {
            every: rule.every(),
            unit: match rule.unit() {
                Unit::Minute => RecurrenceUnit::Minute,
                Unit::Hour => RecurrenceUnit::Hour,
                Unit::Day => RecurrenceUnit::Day,
                Unit::Week => RecurrenceUnit::Week,
                Unit::Month => RecurrenceUnit::Month,
                Unit::Year => RecurrenceUnit::Year,
            },
            anchor: rule.anchor(),
            starts_at: value.starts_at(),
            ends_at: value.ends_at(),
        }
    }
}

impl TryFrom<Recurrence> for periods::Recurrence {
    type Error = WalletError;

    fn try_from(value: Recurrence) -> Result<Self, Self::Error> {
        let unit = match value.unit {
            RecurrenceUnit::Minute => Unit::Minute,
            RecurrenceUnit::Hour => Unit::Hour,
            RecurrenceUnit::Day => Unit::Day,
            RecurrenceUnit::Week => Unit::Week,
            RecurrenceUnit::Month => Unit::Month,
            RecurrenceUnit::Year => Unit::Year,
        };
        AnchoredRule::new(value.anchor, value.every, unit)
            .and_then(|rule| Self::new(rule, value.starts_at, value.ends_at))
            .map_err(|_| WalletError::invalid("recurrence"))
    }
}

/// A Payment Request, one-time or recurring. The wallet's selling label applies (Paykit spec
/// 3.1, 8.1, 8.2, Paykit wire 4.5).
#[derive(uniffi::Record)]
pub struct RequestDraft {
    /// The requested amount and asset (Paykit wire 1.2).
    pub amount: Amount,
    /// Where the payer may pay (Paykit wire 4.5).
    pub destination: RequestDestination,
    /// Reference to copy into the payment where the method allows it (Paykit wire 4.5).
    pub payment_reference: String,
    /// Last time the payer may act on the proposal, in Unix milliseconds (Paykit wire 4.5).
    #[uniffi(default = None)]
    pub proposal_expires_at_ms: Option<u64>,
    /// Deadline for the payment itself, in Unix milliseconds (Paykit wire 4.4).
    #[uniffi(default = None)]
    pub payment_deadline_ms: Option<u64>,
    /// Restrict the payer to these Payment Endpoint Identifiers (Paykit wire 4.5).
    #[uniffi(default = None)]
    pub accepted_endpoint_identifiers: Option<Vec<String>>,
    /// How endpoints in other assets are priced (Paykit wire 4.4).
    #[uniffi(default = None)]
    pub conversion: Option<RequestConversion>,
    /// The Billing Periods of a recurring request; none for a one-time request (Paykit spec 8.2,
    /// Paykit wire 4.4).
    #[uniffi(default = None)]
    pub recurrence: Option<Recurrence>,
    /// A recurring request's payment deadline, in seconds after each period's start (Paykit wire 4.4).
    #[uniffi(default = None)]
    pub period_deadline_s: Option<u64>,
    /// A recurring request whose endpoints serve only its first period; each later period is
    /// paid to the endpoints of its period details (Paykit spec 8.2, Paykit wire 4.4).
    #[uniffi(default = false)]
    pub per_period_endpoints: bool,
    /// Opaque metadata encoded as a JSON object (Paykit wire 1.1, 4.5).
    #[uniffi(default = None)]
    pub metadata_json: Option<Vec<u8>>,
    /// Invite code for delivery to the payer's Dispatch (Dispatch spec 7).
    #[uniffi(default = None)]
    pub invite_code: Option<String>,
}

fn payment_reference(value: &str) -> Result<PaymentReference, WalletError> {
    PaymentReference::new(value).map_err(|_| WalletError::invalid("payment_reference"))
}

fn timestamp(ms: u64, field: &str) -> Result<u64, WalletError> {
    if ms > pubky_dispatch_core::time::MAX_TIME_MS {
        return Err(WalletError::invalid(field));
    }
    Ok(ms)
}

fn metadata(bytes: &[u8]) -> Result<Map<String, Value>, WalletError> {
    crate::opaque::object(bytes, crate::opaque::Place::Metadata)
        .ok_or_else(|| WalletError::invalid("metadata_json"))
}

impl TryFrom<RequestDraft> for sdk::RequestDraft {
    type Error = WalletError;

    fn try_from(input: RequestDraft) -> Result<Self, Self::Error> {
        let mut draft = Self::new(
            input
                .amount
                .try_into()
                .map_err(|_| WalletError::invalid("amount"))?,
            payment_reference(&input.payment_reference)?,
            input.destination.try_into()?,
        );
        if let Some(at) = input.proposal_expires_at_ms {
            draft = draft.with_proposal_expires_at_ms(timestamp(at, "proposal_expires_at_ms")?);
        }
        if let Some(at) = input.payment_deadline_ms {
            draft = draft.with_payment_deadline_ms(timestamp(at, "payment_deadline_ms")?);
        }
        if let Some(ids) = input.accepted_endpoint_identifiers {
            let ids = ids
                .into_iter()
                .map(|id| PaymentEndpointIdentifier::new(&id))
                .collect::<Result<_, _>>()
                .map_err(|_| WalletError::invalid("accepted_endpoint_identifiers"))?;
            draft = draft.with_accepted_endpoint_identifiers(ids);
        }
        if let Some(conversion) = input.conversion {
            draft = draft.with_conversion(match conversion {
                RequestConversion::Fixed { rates } => Conversion::Fixed(
                    rates
                        .into_iter()
                        .map(Rate::try_from)
                        .collect::<Result<_, _>>()?,
                ),
                RequestConversion::PerPeriod => Conversion::PerPeriod,
            });
        }
        if let Some(recurrence) = input.recurrence {
            draft = draft.with_recurrence(recurrence.try_into()?);
        }
        if let Some(seconds) = input.period_deadline_s {
            draft = draft.with_period_deadline_s(seconds);
        }
        if input.per_period_endpoints {
            draft = draft.with_per_period_endpoints();
        }
        if let Some(bytes) = input.metadata_json {
            draft = draft.with_metadata(metadata(&bytes)?);
        }
        if let Some(code) = input.invite_code {
            draft = draft.with_invite_code(code);
        }
        Ok(draft)
    }
}

/// The signed request, queued for delivery (Paykit spec 8.1, Dispatch spec 11).
#[derive(uniffi::Record)]
pub struct SentRequest {
    /// The signed request's message ID (Dispatch wire 5.1).
    pub msg_id: String,
    /// `Queued`, or `Kept` while its batch waits to be accepted. What becomes of the message,
    /// [`NativeWallet::message_delivery_after_try`] tells (Dispatch spec 11).
    pub delivery: MessageDelivery,
    /// The request whose record is written in the batch that queues it (Paykit spec 8.1).
    pub request: Option<RequestId>,
}

impl From<sdk::SentRequest> for SentRequest {
    fn from(sent: sdk::SentRequest) -> Self {
        Self {
            msg_id: sent.msg_id,
            delivery: sent.delivery.into(),
            request: sent.request.map(Into::into),
        }
    }
}

/// The status established by the messages in the payee's activity record (Paykit wire 5.3).
#[derive(Debug, PartialEq, Eq, uniffi::Enum)]
pub enum PayeeStatus {
    /// The payee sent the request (Paykit spec 8.1).
    Requested,
    /// The payer accepted the request or subscribed (Paykit spec 8.1, 8.2).
    Accepted,
    /// The payer rejected the request (Paykit spec 8.1).
    Rejected,
    /// Either party cancelled the request (Paykit spec 8.1).
    Cancelled,
    /// The payee holds the proof and has yet to credit it (Paykit spec 8.1, 8.4).
    ProofReceived,
    /// The payee credited the payment (Paykit spec 8.1).
    Receipted,
    /// A status introduced by a later SDK (Paykit wire 5.3).
    Other,
}

impl From<sdk::PayeeStatus> for PayeeStatus {
    fn from(status: sdk::PayeeStatus) -> Self {
        match status {
            sdk::PayeeStatus::Requested => Self::Requested,
            sdk::PayeeStatus::Accepted => Self::Accepted,
            sdk::PayeeStatus::Rejected => Self::Rejected,
            sdk::PayeeStatus::Cancelled => Self::Cancelled,
            sdk::PayeeStatus::ProofReceived => Self::ProofReceived,
            sdk::PayeeStatus::Receipted => Self::Receipted,
            _ => Self::Other,
        }
    }
}

/// The payee's activity and how many of its records it leaves out, from one read (Paykit
/// spec 6).
#[derive(uniffi::Record)]
pub struct PayeeActivityList {
    /// Every request sent and payment received without a request that the wallet can show.
    pub entries: Vec<PayeeRequest>,
    /// How many payee records the wallet holds and can't open or bind (Paykit wire 5.3). One
    /// of them may be a request this identity sent, so only while this is zero does a
    /// request's absence from `entries` show that the wallet holds no record of it. The count
    /// doesn't tell what such a record holds: a request, a Billing Period or a payment without
    /// a request. A record held under a policy that isn't Paykit's doesn't count, nor does a
    /// write the wallet didn't take and keeps no record of.
    pub left_out: u64,
    /// How many payments whose records moved to the user's Homeserver this device hasn't loaded
    /// from there yet, as after a restore (Paykit spec 6.1). `update_history` loads them, and the
    /// entries show them from then on. It is for display only: nothing waits for it, and it may
    /// never be zero again, as with a file that can't be read. No request that is still open is
    /// among them.
    pub not_loaded: u64,
    /// Whether the wallet has listed the identity's records. While `false`, as right after a
    /// restore or a provider loss, once its approval reads more than before, or after a feed item
    /// that it missed, the entries are what the device has: others may be missing, and one may be
    /// behind. Then nothing here says that something wasn't paid or doesn't exist: show no request
    /// or Billing Period as unpaid, and decide nothing by the list, such as whether an order was
    /// paid or a request ever went out. The `receive` that finishes the listing ends it, and no
    /// event says so: read the list again after each. A paused wallet lists nothing more, so there
    /// it stays as it is.
    pub complete: bool,
}

/// A count of records as the bindings carry it.
pub(crate) fn count(records: usize) -> u64 {
    u64::try_from(records).unwrap_or(u64::MAX)
}

/// The side of a request that stopped it, by a rejection or a cancellation (Paykit spec 8.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum StoppedBy {
    /// The payer rejected or cancelled the request.
    Payer,
    /// The payee cancelled the request.
    Payee,
}

impl From<sdk::StoppedBy> for StoppedBy {
    fn from(side: sdk::StoppedBy) -> Self {
        match side {
            sdk::StoppedBy::Payer => Self::Payer,
            sdk::StoppedBy::Payee => Self::Payee,
        }
    }
}

/// One Billing Period's record as this app holds it (Paykit spec 8.2, Paykit wire 5.3), or,
/// on the payer's side, a period attempted with no record the app can read that is or may be
/// paid.
#[derive(uniffi::Record)]
pub struct PeriodView {
    /// The period record key (Paykit wire 5.3). `verify_payment` and `confirm_payment` take
    /// the key a `PayeeRequest` lists; the payer's key for the same period is another one.
    pub record: Vec<u8>,
    /// The Billing Period (Paykit wire 4.4).
    pub billing_period: BillingPeriod,
    /// The payee's signed period details valid against the request, latest first. Each stays
    /// valid until its own expiry (Paykit wire 4.9, 5.3).
    pub details: Vec<PeriodDetailsView>,
    /// Whether the record holds a proof of the period's payment, credited or not (Paykit wire
    /// 4.10). The payer's also where the wallet keeps that the period was paid, as a one-time
    /// request's `Paid` (Paykit spec 7.1). On both sides also where the request's record notes
    /// that it was paid (Paykit spec 6.1, "Paid periods").
    pub paid: bool,
    /// The period is shown paid, on the payee's side credited, by the note in its request's
    /// record alone: its own record moved to the user's Homeserver, and what that held can't be
    /// read now (Paykit spec 6.1, "Paid periods"). What `details`, `receipt` and `allowance` lack
    /// then says nothing: show the period as paid and its details as not readable now, never a
    /// receipt as still to come. There is nothing to do for it.
    pub record_unread: bool,
    /// The payer's: the period isn't shown paid, but a payment of it may have been made or may
    /// still be: one is being made, by this wallet or another own one, or its outcome isn't
    /// known (Paykit spec 7.2, 7.3). Show it as a status, also on a cancelled subscription,
    /// where it stays set until the payment's outcome (Paykit spec 8.2, "Ending"). Never set
    /// on the payee's side.
    pub may_be_paid: bool,
    /// The payer's: this wallet is paying the period now, as a one-time request's
    /// `BeingPaidHere`: its own attempt is open, and no restore left it in doubt (Paykit spec
    /// 7.2). Show it as a payment in progress. `may_be_paid` is set then too. Never set on the
    /// payee's side.
    pub being_paid_here: bool,
    /// Whether the payee issued a receipt for this period (Paykit wire 4.11). The payee's also
    /// where the request's record notes the period.
    pub credited: bool,
    /// The receipt shown for the credit, when present (Paykit wire 4.11). Its Payment Reference
    /// is unset here: the request's is on the request itself.
    pub receipt: Option<Receipt>,
    /// The payer's: the record key of the Allowance the period was paid under
    /// (`AllowanceView::record`), as the proof the record holds names it (Paykit wire 4.10).
    /// Absent for a payment by hand, and always on the payee's side.
    pub allowance: Option<Vec<u8>>,
    /// The payer's: the proof the payment method gave of the payment, encoded as a JSON object,
    /// as `OneTimeRequest.proof_json` is for a one-time request. Always absent on the payee's
    /// side.
    pub proof_json: Option<Vec<u8>>,
}

impl TryFrom<sdk::PeriodView> for PeriodView {
    type Error = WalletError;

    fn try_from(period: sdk::PeriodView) -> Result<Self, Self::Error> {
        Ok(Self {
            record: period.record.into(),
            billing_period: period.billing_period.into(),
            details: period.details.into_iter().map(Into::into).collect(),
            paid: period.paid,
            record_unread: period.record_unread,
            may_be_paid: period.may_be_paid,
            being_paid_here: period.being_paid_here,
            credited: period.credited,
            receipt: period.receipt.map(TryInto::try_into).transpose()?,
            allowance: period.allowance.map(Vec::from),
            proof_json: period.proof.map(crate::opaque::proof),
        })
    }
}

/// A payee's signed period details (Paykit wire 4.9).
#[derive(uniffi::Record)]
pub struct PeriodDetailsView {
    /// The signed message ID (Dispatch wire 5.1).
    pub msg_id: String,
    /// The App ID that owns the destinations (Paykit wire 4.9).
    pub app_id: Vec<u8>,
    /// The signed creation time, in Unix milliseconds (Paykit wire 4.9).
    pub created_at_ms: u64,
    /// The inclusive expiry, in Unix milliseconds (Paykit wire 4.9).
    pub expires_at_ms: u64,
    /// Identifiers of the supplied Payment Endpoints (Paykit wire 4.9).
    pub endpoint_ids: Vec<String>,
    /// Conversion Rates supplied for the period (Paykit wire 4.9).
    pub rates: Vec<ConversionRate>,
}

impl From<sdk::PeriodDetailsView> for PeriodDetailsView {
    fn from(details: sdk::PeriodDetailsView) -> Self {
        Self {
            msg_id: details.msg_id,
            app_id: details.app_id.into(),
            created_at_ms: details.created_at_ms,
            expires_at_ms: details.expires_at_ms,
            endpoint_ids: identifiers(details.endpoint_ids),
            rates: details.rates.into_iter().map(Into::into).collect(),
        }
    }
}

/// A sent request or a payment received without a request (Paykit spec 6, 8.1, 8.4). The
/// request's own terms are absent for a payment without a request.
#[derive(uniffi::Record)]
pub struct PayeeRequest {
    /// The payee's activity record key (Paykit wire 5.3).
    pub record: Vec<u8>,
    /// The payer identity (Paykit wire 5.3).
    pub payer: Vec<u8>,
    /// The request hash, absent for a payment without a request (Paykit wire 5.3).
    pub request_hash: Option<Vec<u8>>,
    /// The signed request's Payment Reference, absent for a payment without a request
    /// (Paykit wire 4.5).
    pub payment_reference: Option<String>,
    /// Where the signed request is paid, absent for a payment without a request
    /// (Paykit wire 4.5).
    pub destination: Option<RequestDestination>,
    /// The amount from the request or the proof (Paykit wire 4.5, 4.10).
    pub amount: Option<Amount>,
    /// The label of the selling scope (Paykit spec 3.1).
    pub label: Option<String>,
    /// The attempt reported by the proof (Paykit wire 4.10).
    pub attempt_id: Option<String>,
    /// The status of the request or payment (Paykit wire 5.3).
    pub status: PayeeStatus,
    /// The reason the payer gave when it rejected or cancelled the request, absent when it
    /// gave none or didn't stop it (Paykit wire 4.7, 4.8). Free text from the payer: show it
    /// as such, and never take it as proof of a payment.
    pub stop_reason: Option<String>,
    /// Who stopped the request, when it is `Rejected`, always by the payer, or `Cancelled`
    /// (Paykit spec 8.1), never which of that side's apps. Absent otherwise.
    pub stopped_by: Option<StoppedBy>,
    /// Whether this record or one of its period records was seen divergent (Paykit spec 6).
    pub divergent: bool,
    /// Whether the request is recurring (Paykit spec 8.2).
    pub recurring: bool,
    /// The recurrence defining a recurring request's periods (Paykit wire 4.4).
    pub recurrence: Option<Recurrence>,
    /// Whether a recurring request's endpoints serve only its first period, each later one
    /// being paid to the endpoints of its period details (Paykit spec 8.2). False when the
    /// request doesn't say, and without a recurring request.
    pub per_period_endpoints: bool,
    /// The request's signed creation time, in Unix milliseconds, by the clock of the app that
    /// sent it; informational (Dispatch spec 5.3).
    pub created_at_ms: Option<u64>,
    /// The signed creation time of the payer's acceptance, in Unix milliseconds, by the payer
    /// app's clock; informational (Dispatch spec 5.3). Absent while the record holds no
    /// acceptance.
    pub acceptance_created_at_ms: Option<u64>,
    /// The proposal expiry in Unix milliseconds, when present. It bounds when the payer may
    /// start paying a one-time request or accept a recurring one, never the credit of a
    /// payment (Paykit wire 4.5).
    pub proposal_expires_at_ms: Option<u64>,
    /// A one-time request's payment deadline in Unix milliseconds, when present. Enforced: a
    /// payment dated after it isn't credited (Paykit spec 7.1, Paykit wire 4.4).
    pub payment_deadline_ms: Option<u64>,
    /// A recurring request's payment deadline, in seconds after each period's start, when
    /// present. Enforced for each period, as `payment_deadline_ms` is (Paykit wire 4.4).
    pub period_deadline_s: Option<u64>,
    /// The only Payment Endpoint Identifiers the payer may use, when the request limits them
    /// (Paykit wire 4.5).
    pub accepted_endpoint_identifiers: Option<Vec<String>>,
    /// How the request prices endpoints in other assets, when it does (Paykit wire 4.4).
    pub conversion: Option<RequestConversion>,
    /// The request's metadata encoded as a JSON object, when present, as the app of this
    /// identity that sent it wrote it (Paykit wire 4.5). Treat it as untrusted text. A number
    /// the wallet can't hold exactly reads with other digits than that app signed.
    pub metadata_json: Option<Vec<u8>>,
    /// A recurring request's period records, in period order. A period's own record key is
    /// what `verify_payment` and `confirm_payment` take (Paykit spec 8.2, Paykit wire 5.3).
    pub periods: Vec<PeriodView>,
}

impl TryFrom<sdk::PayeeActivity> for PayeeRequest {
    type Error = WalletError;

    fn try_from(entry: sdk::PayeeActivity) -> Result<Self, Self::Error> {
        let (payment_deadline_ms, period_deadline_s) = deadlines(entry.payment_deadline);
        Ok(Self {
            record: entry.record.into(),
            payer: entry.payer.into(),
            request_hash: entry.request_hash.map(Vec::from),
            payment_reference: entry.payment_reference.map(|r| r.as_str().into()),
            destination: entry.destination.map(Into::into),
            amount: entry.amount.as_ref().map(Into::into),
            label: entry.label,
            attempt_id: entry.attempt_id.map(|id| id.to_text()),
            status: entry.status.into(),
            stop_reason: entry.stop_reason,
            stopped_by: entry.stopped_by.map(Into::into),
            divergent: entry.divergent,
            recurring: entry.recurring,
            recurrence: entry.recurrence.map(Into::into),
            per_period_endpoints: entry.per_period_endpoints,
            created_at_ms: entry.created_at_ms,
            acceptance_created_at_ms: entry.acceptance_created_at_ms,
            proposal_expires_at_ms: entry.proposal_expires_at_ms,
            payment_deadline_ms,
            period_deadline_s,
            accepted_endpoint_identifiers: entry.accepted_endpoint_identifiers.map(identifiers),
            conversion: entry.conversion.map(Into::into),
            metadata_json: entry.metadata.map(crate::opaque::text),
            periods: entry
                .periods
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
        })
    }
}

/// The payee's choices when issuing a Payment Receipt (Paykit wire 4.11, 5.7).
#[derive(Default, uniffi::Record)]
pub struct ReceiptDetails {
    /// Store the receipt in shared activity without delivering it (Paykit spec 8.1).
    #[uniffi(default = false)]
    pub store_only: bool,
    /// Opaque seller metadata encoded as a JSON object (Paykit wire 1.1, 4.11).
    #[uniffi(default = None)]
    pub metadata_json: Option<Vec<u8>>,
    /// The payee's reference for a payment without a request (Paykit wire 4.11). A receipt of
    /// a request refuses one: it carries the request's own.
    #[uniffi(default = None)]
    pub payment_reference: Option<String>,
    /// The user accepts a possible second credit when the settlement mark cannot be written (Paykit wire 5.7).
    #[uniffi(default = false)]
    pub unmarked_credit_confirmed: bool,
    /// The user accepts that another occurrence may already hold an unseen credit (Paykit spec 8.1).
    #[uniffi(default = false)]
    pub maybe_credited_confirmed: bool,
}

impl TryFrom<ReceiptDetails> for sdk::ReceiptDetails {
    type Error = WalletError;

    fn try_from(input: ReceiptDetails) -> Result<Self, Self::Error> {
        let mut details = Self::new();
        if input.store_only {
            details = details.store_only();
        }
        if let Some(bytes) = input.metadata_json {
            details = details.with_metadata(metadata(&bytes)?);
        }
        if let Some(reference) = input.payment_reference {
            details = details.with_payment_reference(payment_reference(&reference)?);
        }
        if input.unmarked_credit_confirmed {
            details = details.with_unmarked_credit_confirmed(UserConfirmed::new());
        }
        if input.maybe_credited_confirmed {
            details = details.with_maybe_credited_confirmed(UserConfirmed::new());
        }
        Ok(details)
    }
}

/// A verified receipt the payee app keeps, with its original signature (Paykit spec 6,
/// "Verified receipts").
#[derive(uniffi::Record)]
pub struct RetainedReceipt {
    /// The original activity record key (Paykit wire 5.3).
    pub record: Vec<u8>,
    /// The original verified receipt signed by the payee (Paykit wire 4.11, 5.2).
    pub receipt: SignedReceipt,
}

/// A Payment Receipt with its signed message frame and app certificate (Paykit wire 4.11, 5.2).
#[derive(uniffi::Record)]
pub struct SignedReceipt {
    /// The original receipt's message ID (Dispatch wire 5.1).
    pub msg_id: String,
    /// The identity that signed the app certificate (Paykit wire 5.2).
    pub sender: Vec<u8>,
    /// The certificate's exact body bytes, base64url (Dispatch wire 2.2).
    pub certificate_body: String,
    /// The certificate signature, base64url (Dispatch wire 2.2).
    pub certificate_signature: String,
    /// The original signed message frame, including the receipt JSON (Dispatch wire 4.5).
    pub plaintext: Vec<u8>,
    /// The inbox acceptance time in Unix milliseconds, when recorded (Paykit wire 5.2).
    pub accepted_at_ms: Option<u64>,
}

impl From<sdk::RetainedPayeeReceipt> for RetainedReceipt {
    fn from(value: sdk::RetainedPayeeReceipt) -> Self {
        let receipt = value.receipt;
        let cert = receipt.cert().signed();
        Self {
            record: value.record.into(),
            receipt: SignedReceipt {
                msg_id: receipt.message().msg_id.clone(),
                sender: receipt.sender().into(),
                certificate_body: cert.body.clone(),
                certificate_signature: cert.sig.clone(),
                plaintext: receipt.plaintext().encode(),
                accepted_at_ms: receipt.accepted_at(),
            },
        }
    }
}

/// Messages to ask a counterparty to re-send (Paykit wire 4.12).
#[derive(Default, uniffi::Record)]
pub struct ResendSelection {
    /// Select original messages by ID (Paykit wire 4.12).
    #[uniffi(default = [])]
    pub msg_ids: Vec<String>,
    /// Select messages accepted at or after this Unix time in milliseconds (Paykit wire 4.12).
    #[uniffi(default = None)]
    pub accepted_from_ms: Option<u64>,
    /// Select messages accepted at or before this Unix time in milliseconds (Paykit wire 4.12).
    #[uniffi(default = None)]
    pub accepted_until_ms: Option<u64>,
    /// Select requests and all messages referring to their 32-byte hashes (Paykit wire 4.12).
    #[uniffi(default = [])]
    pub request_hashes: Vec<Vec<u8>>,
}

impl TryFrom<ResendSelection> for sdk::ResendSelection {
    type Error = WalletError;

    fn try_from(selection: ResendSelection) -> Result<Self, Self::Error> {
        let hashes = selection
            .request_hashes
            .into_iter()
            .map(|h| fixed(h, "request_hashes"))
            .collect::<Result<_, _>>()?;
        if selection
            .msg_ids
            .iter()
            .any(|id| pubky_dispatch_core::json::check_uuid_v4(id).is_err())
        {
            return Err(WalletError::invalid("msg_ids"));
        }
        let mut value = Self::default()
            .with_msg_ids(selection.msg_ids)
            .with_request_hashes(hashes);
        if let Some(at) = selection.accepted_from_ms {
            value = value.with_accepted_from_ms(timestamp(at, "accepted_from_ms")?);
        }
        if let Some(at) = selection.accepted_until_ms {
            value = value.with_accepted_until_ms(timestamp(at, "accepted_until_ms")?);
        }
        Ok(value)
    }
}

// Debug shows the shape of what the host gave, never its text: references, payloads and
// metadata can identify a buyer.
impl std::fmt::Debug for RequestDestination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Endpoints { endpoints } => f
                .debug_struct("Endpoints")
                .field("endpoints", endpoints)
                .finish(),
            Self::RequiredApp { .. } => f.write_str("RequiredApp"),
            Self::Any => f.write_str("Any"),
        }
    }
}

impl std::fmt::Debug for RequestDraft {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestDraft")
            .field("destination", &self.destination)
            .field("payment_reference_bytes", &self.payment_reference.len())
            .field("recurring", &self.recurrence.is_some())
            .field("metadata_bytes", &self.metadata_json.as_ref().map(Vec::len))
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for ReceiptDetails {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReceiptDetails")
            .field("store_only", &self.store_only)
            .field("metadata_bytes", &self.metadata_json.as_ref().map(Vec::len))
            .field("unmarked_credit_confirmed", &self.unmarked_credit_confirmed)
            .field("maybe_credited_confirmed", &self.maybe_credited_confirmed)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for SignedReceipt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignedReceipt")
            .field("msg_id", &self.msg_id)
            .field("plaintext_bytes", &self.plaintext.len())
            .finish_non_exhaustive()
    }
}

#[uniffi::export]
impl NativeWallet {
    /// Sign a one-time or recurring request under the wallet's selling label, record and queue
    /// it together, and return: the delivery to the admitting payer goes on without the call.
    /// A request to a blocked payer creates nothing. While the wallet's copy of the deny list
    /// is old or not known, the request is recorded and its message waits for a read of the
    /// list. A kept batch retries automatically (Paykit spec 8.1, 8.2, Paykit wire 4.5).
    ///
    /// A call that fails left no request, and none goes out later, whatever its error,
    /// `Storage` included. The one exception is the code `maybe_sent` (`OutcomeUnknown`), for a
    /// store that failed and couldn't be read then either: the request may be recorded and may
    /// still go out. After it, and after a stop during the call, `receive` to the end of the
    /// feed with no `KeptBatchesWaiting` reported, then look for the order's own Payment
    /// Reference in `payee_activity`. Only if no record has it, its `left_out` is zero and its
    /// `complete` is `true`, show the request as not sent. The host never sends it again by itself: that is the choice of
    /// the user or the shop operator. A replacement, also for a cancelled request, needs a fresh
    /// reference, saved before this call; keep the first request's hash for a late proof.
    pub async fn send_request(
        &self,
        to: Vec<u8>,
        draft: RequestDraft,
    ) -> Result<SentRequest, WalletError> {
        let to = fixed(to, "to")?;
        let draft = draft.try_into()?;
        let transport = self.transport.clone();
        self.save_with_wallet(move |app| {
            Box::pin(async move {
                let sent = crate::wallet::first_try(app.send_request(to, draft)).await?;
                if sent.gave_way {
                    transport.no_answer();
                }
                Ok(sent.into())
            })
        })
        .await
    }

    /// List all bound requests sent and payments received without a request. A failed read
    /// returns an error for the whole list (Paykit spec 6, Paykit wire 5.3). Until the wallet has
    /// listed the records, as after a join or a restore, `complete` is `false`: a payment server
    /// waits for it before it decides anything by this list. A record the wallet can't open or
    /// bind isn't in the entries; `left_out` counts those, from the same read.
    pub async fn payee_activity(&self) -> Result<PayeeActivityList, WalletError> {
        self.read_wallet(|app| {
            Box::pin(async move {
                let activity = app.payee_activity().await?;
                Ok(PayeeActivityList {
                    left_out: count(activity.left_out),
                    not_loaded: count(activity.not_loaded),
                    complete: activity.complete,
                    entries: activity
                        .into_iter()
                        .map(TryInto::try_into)
                        .collect::<Result<_, WalletError>>()?,
                })
            })
        })
        .await
    }

    /// Check the proof against its destination, amount and time limits. Return the method's
    /// verified payment time in Unix milliseconds, or no time when this call credits nothing
    /// (Paykit spec 8.1, 8.4). Only no time for a settlement credited to another occurrence
    /// raises the `SettlementCreditedElsewhere` notice, naming this record and its proof
    /// (Paykit spec 8.1 step 4). No time without that notice doesn't say why: the method may
    /// not confirm the payment, the proof may fall outside the request's terms, or a retained
    /// receipt may credit this occurrence already.
    ///
    /// `confirm_payment` runs every check this call runs, so either can fail with
    /// `maybe_credited`, `settlement_bucket_full` and `record_unreadable` (`NeedsUser`) and
    /// `payment_time_outside` (`Permanent`), or with
    /// `dispatch_unavailable` (`RetryLater`) while the settlement's bucket can't be read for
    /// now, with no notice: call again once the Dispatch answers (Paykit spec 8.1 step 4). A time
    /// from this call doesn't promise a credit: `confirm_payment` can also fail with
    /// `divergent` (`NeedsUser`), with `settlement_bucket_full` when the Dispatch refuses the
    /// bucket's write for its size, and with `conflict`. It writes no receipt, but reads the
    /// settlement's bucket and can raise the `CreditNeedsUser` and `SettlementBucketFull`
    /// notices. It can't carry the user's confirmation: only `confirm_payment` with
    /// `ReceiptDetails` can.
    pub async fn verify_payment(&self, record: Vec<u8>) -> Result<Option<u64>, WalletError> {
        let record = fixed(record, "record")?;
        self.with_wallet(move |app| Box::pin(async move { Ok(app.verify_payment(&record).await?) }))
            .await
    }

    /// Verify the payment, record its signed receipt and send it unless storing only. Return the
    /// existing receipt ID on repeat, also when another own app credited the payment and this
    /// app's payment method can't tell of it, or no ID when this call credits nothing. Only a
    /// settlement already credited to another occurrence raises the
    /// `SettlementCreditedElsewhere` notice
    /// (Paykit spec 8.1 step 4); no ID without it doesn't say why, as for `verify_payment`.
    /// A requested payment uses the request's reference (Paykit spec 8.1, Paykit wire
    /// 4.11).
    ///
    /// It can fail with `maybe_credited`, `settlement_bucket_full` and `record_unreadable`
    /// (`NeedsUser`) and `payment_time_outside` (`Permanent`), as `verify_payment` does, and with `dispatch_unavailable` (`RetryLater`),
    /// whatever the user confirmed, while the settlement's bucket can't be read for now: nothing
    /// is credited, and the same call decides again later. It can also fail with `divergent` (`NeedsUser`)
    /// while this record, or another of the same payer, is held as divergent. A payment without
    /// a request fails with none of the refusals a user can confirm: it returns no ID while its
    /// credit can't be made, and is never credited by hand (Paykit spec 8.1). Show the risk, and
    /// only on the user's explicit confirmation call again with the `ReceiptDetails` flag
    /// that answers that refusal: `maybe_credited_confirmed` for `maybe_credited`,
    /// `unmarked_credit_confirmed` for `settlement_bucket_full`. Each flag lifts a different
    /// double-credit check, so set each one only after the user confirms the risk its own
    /// refusal names. When calling again for the same record, keep every flag the user has
    /// already confirmed for it: one credit can need both, as when the bucket is full and an
    /// earlier credit can't be ruled out.
    pub async fn confirm_payment(
        &self,
        record: Vec<u8>,
        details: Option<ReceiptDetails>,
    ) -> Result<Option<String>, WalletError> {
        let record = fixed(record, "record")?;
        let details = details.map(sdk::ReceiptDetails::try_from).transpose()?;
        let work = sdk::HistoryWork::before_credit(&record);
        self.once_looked_up(work, move |app| {
            Box::pin(async move {
                Ok(match details {
                    Some(details) => app.confirm_payment_with(&record, details).await?,
                    None => app.confirm_payment(&record).await?,
                })
            })
        })
        .await
    }

    /// Cancel the sent request and return the cancellation's message ID. It goes to the payer's
    /// paying apps without a label. A crossing proof still counts (Paykit spec 3.4, 8.1, Paykit wire 4.8).
    /// A request still waiting to be delivered never goes, and the cancellation isn't sent when no
    /// try of the request can have reached the payer. A subscription's cancellation that the payer
    /// never got goes again once the payer accepts or pays after all.
    pub async fn cancel_sent_request(
        &self,
        record: Vec<u8>,
        reason: Option<String>,
    ) -> Result<String, WalletError> {
        let record = fixed(record, "record")?;
        self.save_with_wallet(move |app| {
            Box::pin(async move { Ok(app.cancel_sent_request(&record, reason).await?) })
        })
        .await
    }

    /// Return each retained signed receipt once, including restored receipts, at the record it
    /// was credited in, whatever the payment method can say now (Paykit spec 6).
    pub async fn retained_payee_receipts(&self) -> Result<Vec<RetainedReceipt>, WalletError> {
        self.read_wallet(|app| {
            Box::pin(async move {
                Ok(app
                    .retained_payee_receipts()
                    .await?
                    .into_iter()
                    .map(Into::into)
                    .collect())
            })
        })
        .await
    }

    /// Ask the counterparty to re-send selected messages and return the request's message ID.
    /// A reply is best effort. Holds on sends and owed floor raises can prevent queuing
    /// (Paykit spec 8.1, 9, Paykit wire 4.12).
    pub async fn request_resend(
        &self,
        counterparty: Vec<u8>,
        selection: ResendSelection,
    ) -> Result<String, WalletError> {
        let counterparty = fixed(counterparty, "counterparty")?;
        let selection = selection.try_into()?;
        self.with_wallet(move |app| {
            Box::pin(async move { Ok(app.request_resend(counterparty, selection).await?) })
        })
        .await
    }
}
