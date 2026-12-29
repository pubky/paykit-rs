//! Original one-time payment requests, choices and outcomes for the host.
use crate::{
    fixed,
    payee::{deadlines, identifiers},
    Amount, NativeWallet, PaymentOutcome, PaymentRefusal, Receipt, RecurringRequestList,
    RequestConversion, RequestId, WalletError,
};
use paykit_sdk::{
    ActivityList, HistoryWork, PayOptions, PaymentMode, Refusal, RequestView, UserConfirmed,
};
use std::sync::Arc;

/// The one-time requests the payer holds, and how many payer records the wallet leaves out,
/// from one read (Paykit spec 6).
#[derive(uniffi::Record)]
pub struct OneTimeRequestList {
    /// The one-time requests the wallet can show.
    pub entries: Vec<OneTimeRequest>,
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
    /// behind. Then nothing here says that something wasn't paid or doesn't exist. The `receive`
    /// that finishes the listing ends it, and no event says so: read the list again after each. A
    /// paused wallet lists nothing more, so there it stays as it is.
    pub complete: bool,
}

/// Both lists of the requests the payer holds, from one read of the wallet.
#[derive(uniffi::Record)]
pub struct RequestLists {
    /// What `requests` answers.
    pub one_time: OneTimeRequestList,
    /// What `recurring_requests` answers.
    pub recurring: RecurringRequestList,
}

/// What a read of the requests counts, the same for both lists made of it.
#[derive(Clone, Copy)]
pub(crate) struct ReadCounts {
    pub(crate) left_out: u64,
    pub(crate) not_loaded: u64,
    pub(crate) complete: bool,
}

impl ReadCounts {
    pub(crate) fn of(requests: &ActivityList<RequestView>) -> Self {
        Self {
            left_out: crate::payee::count(requests.left_out),
            not_loaded: crate::payee::count(requests.not_loaded),
            complete: requests.complete,
        }
    }
}

impl OneTimeRequestList {
    /// The one-time requests among `views`, with the counts of their read.
    fn of(
        counts: ReadCounts,
        views: impl IntoIterator<Item = RequestView>,
    ) -> Result<Self, WalletError> {
        Ok(Self {
            entries: views
                .into_iter()
                .filter(|r| !r.recurring)
                .map(OneTimeRequest::from_view)
                .collect::<Result<_, WalletError>>()?,
            left_out: counts.left_out,
            not_loaded: counts.not_loaded,
            complete: counts.complete,
        })
    }
}

/// A request the payer holds.
#[derive(uniffi::Record)]
pub struct OneTimeRequest {
    /// The payee and authenticated request hash used to select this payment.
    pub id: RequestId,
    /// The record key of the payer's request record.
    pub record: Vec<u8>,
    /// The amount requested.
    pub amount: Amount,
    /// The payment reference.
    pub payment_reference: String,
    /// The label of the selling scope it was sent under.
    pub label: Option<String>,
    /// The proposal expiry in Unix milliseconds, when present. The payee signed it, and it is
    /// enforced: no attempt starts after it (Paykit spec 7.1, Paykit wire 4.5).
    pub proposal_expires_at_ms: Option<u64>,
    /// The request's signed creation time, in Unix milliseconds, by the payee app's clock;
    /// informational (Dispatch spec 5.3). It and `AllowanceView::acceptance_created_at_ms` are
    /// signed claims from two different clocks, so a host comparing them chooses its own
    /// clock tolerance; a payee can always date its own request later, so the comparison keeps
    /// older requests out of automatic payment and is no proof. The SDK compares neither.
    pub created_at_ms: u64,
    /// The payment deadline in Unix milliseconds, when present. The payee signed it, and it is
    /// enforced: no attempt starts after it, and the payee credits no payment dated after it
    /// (Paykit spec 7.1, Paykit wire 4.4).
    pub payment_deadline_ms: Option<u64>,
    /// The only Payment Endpoint Identifiers the payer may use, when the request limits them
    /// (Paykit wire 4.5).
    pub accepted_endpoint_identifiers: Option<Vec<String>>,
    /// The payee's signed terms for endpoints in other assets, when present (Paykit wire 4.4).
    pub conversion: Option<RequestConversion>,
    /// The payee's metadata encoded as a JSON object, when present (Paykit wire 4.5). The
    /// payee wrote it: treat it as untrusted text. A number the wallet can't hold exactly
    /// reads with other digits than the payee signed.
    pub metadata_json: Option<Vec<u8>>,
    /// What the user sees.
    pub status: OneTimeRequestStatus,
    /// The reason the payee gave when it cancelled the request, absent when it gave none or
    /// didn't stop it (Paykit wire 4.8). Free text from the payee: show it as such, and never
    /// take it as proof of a payment.
    pub stop_reason: Option<String>,
    /// Who stopped the request, when it is `Rejected`, always by the payer, or `Cancelled`
    /// (Paykit spec 8.1), never which of that side's apps. Absent otherwise.
    pub stopped_by: Option<crate::StoppedBy>,
    /// The original restored hold. Pass it back only after showing the risk of cancellation:
    /// in `PaymentOptions.confirmed_refusals`, or to `confirm_possibly_cancelled` for a payment
    /// already started.
    pub held: Option<Arc<PaymentRefusal>>,
    /// A formerly blocked request can be paid only after an explicit user action. So can one
    /// that may be an old request sent again after a restore or a `missed` item (Paykit spec
    /// 7.2): it isn't `held`, and needs no confirmation of a possible cancellation. So can one
    /// that came only 30 days after its date or later (Paykit spec 6.1), and one whose rejection
    /// or cancellation by the user isn't recorded yet (Paykit spec 8.1).
    pub manual_only: bool,
    /// Its request record is paused after a view showed it divergent, or its latest view shows it
    /// divergent (Paykit spec 6): shown whatever the status (`Paykit::divergent_records`).
    pub divergent: bool,
    /// The payee's receipt the record holds, if any (Paykit wire 4.11), as this app's copy shows
    /// it: for display.
    pub receipt: Option<Receipt>,
    /// The record key of the Allowance the request was paid under (`AllowanceView::record`), as
    /// the proof its record holds names it (Paykit wire 4.10), so it is known after a restore
    /// too. Absent while the record holds no proof, and for a payment by hand.
    pub allowance: Option<Vec<u8>>,
    /// The proof the payment method gave of the payment, encoded as a JSON object, as the proof
    /// its record holds has it (Paykit wire 4.10): the same in every own wallet, after a restore
    /// and once the record moved to the user's Homeserver. Only the method can read it, and it
    /// stays out of logs. Absent while the record holds no proof, also where the user said that
    /// the payment was made, and where `receipt` is for another payment than the proof held.
    pub proof_json: Option<Vec<u8>>,
}
/// What the payer sees for a request (Paykit spec 8.5).
#[derive(uniffi::Enum)]
pub enum OneTimeRequestStatus {
    /// Nothing done yet.
    Open,
    /// This app's attempt is open.
    BeingPaidHere,
    /// "Being handled by your other wallet": another own app's attempt is open, and no
    /// restore left an attempt of this app's in doubt.
    BeingHandledByOtherWallet,
    /// An attempt has an unknown outcome or is orphaned, or one another of the user's apps
    /// made was recorded failed, or a restore left an open attempt of this app's in doubt,
    /// or one of this app's failed though the payment method had shown it running, unless the
    /// method's history settled that since, or the payer's one-time request lost its payment
    /// history to deletion. The wallet offers no confirmation to pay a deletion-marked request
    /// (Paykit spec 6, 7.1, 7.2, 8.3).
    MayBePaid,
    /// SETTLED, now or as this app saw it before; or the record holds the proof of a payment,
    /// or this app keeps that it made the payment, as after a restore (Paykit spec 7.1):
    /// "Paid" only then.
    Paid,
    /// Rejected by this identity.
    Rejected,
    /// Cancelled by either side.
    Cancelled,
    /// Its proposal expired unpaid.
    Expired,
    /// Held after a restore or a `missed` item: the payee may have cancelled it since the backup,
    /// or among the entries the service deleted, and it is paid only once the user has seen that
    /// (Paykit spec 7.2): pass `held` back in `PaymentOptions.confirmed_refusals`, or to
    /// `confirm_possibly_cancelled` for a payment already started.
    Held,
    /// Received, but its record couldn't be written: the Dispatch refused the write for good, such
    /// as over a quota (Dispatch spec 8.2).
    Unrecorded,
    /// From a payee the identity's deny list holds, as the app last read it: paused, and paid
    /// only once the user confirms (Paykit spec 8.1, `Refusal::Blocked`).
    Blocked,
    /// Its request record is divergent after a provider loss, or was seen so, and the user hasn't
    /// confirmed it: the payee may have cancelled it.
    Divergent,
    /// A native case that this binding does not recognize.
    Other,
}
impl From<paykit_sdk::RequestStatus> for OneTimeRequestStatus {
    fn from(s: paykit_sdk::RequestStatus) -> Self {
        use paykit_sdk::RequestStatus as R;
        match s {
            R::Open => Self::Open,
            R::BeingPaidHere => Self::BeingPaidHere,
            R::BeingHandledByOtherWallet => Self::BeingHandledByOtherWallet,
            R::MayBePaid => Self::MayBePaid,
            R::Paid => Self::Paid,
            R::Rejected => Self::Rejected,
            R::Cancelled => Self::Cancelled,
            R::Expired => Self::Expired,
            R::Held => Self::Held,
            R::Unrecorded => Self::Unrecorded,
            R::Blocked => Self::Blocked,
            R::Divergent => Self::Divergent,
            _ => Self::Other,
        }
    }
}
/// A manual payment's choices.
#[derive(Default, uniffi::Record)]
pub struct PaymentOptions {
    /// The Payment Endpoint Identifier to pay; the first usable one when `None`.
    pub endpoint: Option<String>,
    /// The payee app to pay, for a destination that isn't the request's own; any current one
    /// when `None`. It selects the app whose Private Payment List is paid and, with
    /// `public_endpoints_confirmed`, the app whose public endpoints are paid (Paykit spec 4).
    /// Several apps of a payee may publish the same identifier with different payloads; the
    /// payment method is then handed each of them, ordered by App ID, and may pay an app other
    /// than the one the user chose. `list_app` and `endpoint` select an app and identifier on
    /// the read made when paying, not a payload: to pay the `PayeePublicEndpoint` the user
    /// chose, set `list_app` to its `app_id`, `endpoint` to its `identifier` and
    /// `expected_payload_hash` to its `payload_hash`, which alone pins the payload.
    pub list_app: Option<Vec<u8>>,
    /// The user explicitly chose to pay using public endpoints.
    pub public_endpoints_confirmed: bool,
    /// The user has seen that the payee's Dispatch couldn't confirm the payee's apps, and pays
    /// anyway (`Refusal::IdentityUnconfirmed`; Dispatch spec 4.3, Paykit spec 7.2).
    pub unconfirmed_identity_confirmed: bool,
    /// Exact refusals the user has reviewed and explicitly confirmed for this payment, of kind
    /// `HeldAfterRestore`, `MayBePaid` with a `doubt`, `PricedByRate`, `Transfer` or `Blocked`;
    /// any other is refused as invalid input. A preview takes only the first two, which hold
    /// the payment wherever it goes: the other three belong to one destination, and the
    /// preview lists them in its `confirmations`.
    pub confirmed_refusals: Vec<Arc<PaymentRefusal>>,
    /// With `public_endpoints_confirmed`, the `payload_hash` of the `PayeePublicEndpoint` the
    /// user reviewed, with `list_app` and `endpoint` set to its `app_id` and `identifier`:
    /// only that endpoint is paid, and only while it offers that payload. When the record
    /// read at payment time offers another payload there, the payment is refused as
    /// `NeedsUser` with `public_endpoint_changed` before an attempt, an activity record or a
    /// journal entry is made; the newer signed record is kept. A replacement or a withdrawal
    /// found after the attempt is recorded comes as `NotSent` with `attempt_failed` for
    /// `destination`, the attempt written failed, and an endpoint withdrawn before the attempt
    /// is recorded as `NotSent` with `no_destination`. A repeat after a handoff that may have
    /// paid stays open instead.
    /// On each, the host reads the endpoints again, shows the current row and asks again
    /// (Paykit spec 7.2, 8.4). Refused as invalid input without `public_endpoints_confirmed`,
    /// `list_app` or `endpoint`.
    ///
    /// For `pay_request`, `pay_period` or `pay_without_request` to a Private Payment List, or
    /// to the request's own endpoints or a period's signed details', without
    /// `public_endpoints_confirmed`, the `payload_hash` of the
    /// `ShownDestination` the user was shown, with `list_app` and `endpoint` set to its
    /// `app_id` and `identifier`, which select as they always do: the payment is made only to that payload, and refused before
    /// any write as `NeedsUser` with `destination_changed` when that destination is no longer
    /// the one offered, whatever the new one needs, also when the method now pays nothing the
    /// payee offers. When the payee offers nothing to pay any more, it is refused with what a
    /// payment naming nothing would answer (Paykit spec 8.1, 8.4). Refused
    /// as invalid input without `list_app`, `endpoint` or `expected_amount`, and as `NotSent`
    /// with `usage` for a request that requires another app than `list_app`.
    #[uniffi(default = None)]
    pub expected_payload_hash: Option<Vec<u8>>,
    /// The `amount` of the `ShownDestination` the user was shown, as the preview gave it: the
    /// amount and asset the payment method transfers, excluding its fee. When the method would
    /// now transfer another amount, or one it can't say, the payment is refused before any write
    /// as `NeedsUser` with `destination_changed` (Paykit spec 7.2, 8.1). An endpoint a rate
    /// prices asks for its rate first; with a rate confirmed that no longer gives this amount,
    /// the payment is refused as changed. Refused as invalid input when it is missing beside a
    /// hash without `public_endpoints_confirmed`, and without a hash. With
    /// `public_endpoints_confirmed` it may be `None`: the user may choose a public endpoint
    /// without a preview. When it is set there and the method no longer pays that endpoint, the
    /// payment is refused with `destination_changed` too, whether or not it pays another one.
    #[uniffi(default = None)]
    pub expected_amount: Option<Amount>,
    /// The user explicitly chose to pay the Billing Period before it starts (Paykit spec 8.2):
    /// without it, `pay_period` and `period_destination_preview` refuse such a period as
    /// `NeedsUser` with `period_not_started`. It changes nothing for any other payment.
    #[uniffi(default = false)]
    pub early_payment_confirmed: bool,
}
impl TryFrom<PaymentOptions> for PayOptions {
    type Error = WalletError;
    fn try_from(o: PaymentOptions) -> Result<Self, Self::Error> {
        pay_options(o)
    }
}
impl PaymentOptions {
    /// The options of a preview, which lists every destination the payment can be made to with
    /// what each needs confirmed: it takes none that names one, nor a rate, a transfer or a
    /// blocked payee confirmed (Paykit spec 8.1, "Showing the destination").
    pub(crate) fn for_preview(self) -> Result<PayOptions, WalletError> {
        if self.list_app.is_some()
            || self.endpoint.is_some()
            || self.expected_payload_hash.is_some()
            || self.expected_amount.is_some()
        {
            return Err(WalletError::invalid("preview options"));
        }
        let options = pay_options(self)?;
        if options.rate_authorized.is_some()
            || options.transfer_confirmed.is_some()
            || options.blocked_confirmed.is_some()
        {
            return Err(WalletError::invalid("preview options"));
        }
        Ok(options)
    }
}
fn pay_options(o: PaymentOptions) -> Result<PayOptions, WalletError> {
    let mut p = PayOptions::default();
    p.endpoint = o
        .endpoint
        .as_deref()
        .map(paykit_lib::PaymentEndpointIdentifier::new)
        .transpose()
        .map_err(|_| WalletError::invalid("endpoint identifier"))?;
    p.list_app = o.list_app.map(|id| fixed(id, "list app")).transpose()?;
    if let Some(hash) = o.expected_payload_hash {
        // A reviewed payload is one app's under one identifier (Paykit spec 8.4).
        if p.list_app.is_none() || p.endpoint.is_none() {
            return Err(WalletError::invalid("expected payload hash"));
        }
        p.expected_payload_hash = Some(fixed(hash, "expected payload hash")?);
    }
    // The amount shown goes with the hash it was shown with; only a public endpoint may be
    // named without one, chosen without a preview (Paykit spec 8.1).
    let named = p.expected_payload_hash.is_some();
    let fits = match &o.expected_amount {
        Some(_) => named,
        None => !named || o.public_endpoints_confirmed,
    };
    if !fits {
        return Err(WalletError::invalid("expected amount"));
    }
    p.expected_amount = o
        .expected_amount
        .map(TryInto::try_into)
        .transpose()
        .map_err(|_| WalletError::invalid("expected amount"))?;
    if o.public_endpoints_confirmed {
        p.mode = PaymentMode::Public(UserConfirmed::new())
    }
    if o.unconfirmed_identity_confirmed {
        p.unconfirmed_identity_confirmed = Some(UserConfirmed::new())
    }
    if o.early_payment_confirmed {
        p.early_payment_confirmed = Some(UserConfirmed::new())
    }
    for confirmed in o.confirmed_refusals {
        match &confirmed.0 {
            Refusal::HeldAfterRestore { held } => {
                p.possibly_cancelled_confirmed = Some(*held.clone())
            }
            Refusal::MayBePaid {
                doubt: Some(doubt), ..
            } => p.may_be_paid_confirmed = Some(*doubt.clone()),
            Refusal::Blocked { payment } => p.blocked_confirmed = Some(*payment.clone()),
            Refusal::Transfer { quote, .. } => p.transfer_confirmed = Some(*quote.clone()),
            Refusal::PricedByRate { payment } => p.rate_authorized = Some(*payment.clone()),
            _ => return Err(WalletError::invalid("payment confirmation")),
        }
    }
    Ok(p)
}

/// A destination a payment can be made to now (Paykit spec 8.1, "Showing the destination"), one
/// of those `request_destination_preview`, `period_destination_preview` or
/// `contact_destination_preview` lists. To pay the one
/// the user chose, pass `PaymentOptions` with `list_app` set to `app_id`, `endpoint` to
/// `identifier`, `expected_payload_hash` to `payload_hash` and `expected_amount` to `amount`,
/// and its `confirmations` in `confirmed_refusals` (Paykit spec 8.4).
#[derive(uniffi::Record)]
pub struct ShownDestination {
    /// The payee app whose endpoint it is, for `PaymentOptions.list_app`.
    pub app_id: Vec<u8>,
    /// The Payment Endpoint Identifier (Paykit wire 1.4), for `PaymentOptions.endpoint`.
    pub identifier: String,
    /// The opaque Payment Endpoint Payload (Paykit wire 1.4), which only the payment method
    /// interprets: the host's method shows it, such as an address.
    pub payload: String,
    /// The 32-byte hash of `payload`, for `PaymentOptions.expected_payload_hash`.
    pub payload_hash: Vec<u8>,
    /// The amount the payment moves to this endpoint, excluding the method's fee: the amount
    /// asked or computed by the request's rate, or the other amount the method transfers. An
    /// endpoint whose amount the method can't say is never listed. It goes back unchanged as
    /// `PaymentOptions.expected_amount`.
    pub amount: Amount,
    /// What the user must have confirmed before this destination is paid, empty for none: the
    /// refusals the payment gives without them, whose `kind()` is `PricedByRate`, `Transfer` or
    /// `Blocked`. Show each before the user pays, a blocked payee as such, then pass them all
    /// back in the `PaymentOptions.confirmed_refusals` of the payment, never of a preview: the
    /// payment asks nothing more. A blocked payee's destinations are listed because the user
    /// may pay one without unblocking it (Paykit spec 8.1); each then carries `Blocked`, so a
    /// host that never pays a blocked payee tells it from any of them.
    pub confirmations: Vec<Arc<PaymentRefusal>>,
}
impl std::fmt::Debug for ShownDestination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShownDestination")
            .field("app_id", &self.app_id)
            .field("identifier", &self.identifier)
            .field("payload_bytes", &self.payload.len())
            .field("confirmations", &self.confirmations.len())
            .finish()
    }
}
impl From<paykit_sdk::ShownDestination> for ShownDestination {
    fn from(d: paykit_sdk::ShownDestination) -> Self {
        Self {
            app_id: d.app_id.into(),
            identifier: d.endpoint_id.as_str().into(),
            payload: d.payload.as_str().into(),
            payload_hash: d.payload_hash.into(),
            amount: (&d.amount).into(),
            confirmations: d
                .confirmations
                .into_iter()
                .map(|refusal| Arc::new(PaymentRefusal(refusal)))
                .collect(),
        }
    }
}

/// The result of the payment decision, alongside the enclosing per-app failures.
#[derive(uniffi::Enum)]
pub enum PaymentDecision {
    /// The SDK recorded a payment outcome.
    Outcome {
        /// The outcome for the original attempt.
        outcome: PaymentOutcome,
    },
    /// The SDK returned a refusal or operational failure.
    Error {
        /// The payment refusal or failure.
        error: WalletError,
    },
}
/// The payment outcome or error and any payee apps whose public endpoints the call could not
/// use, with the reason for each (Paykit spec 4).
#[derive(uniffi::Record)]
pub struct PaymentResult {
    /// The original payment outcome or failure.
    pub decision: PaymentDecision,
    /// The payee's apps whose public endpoints couldn't be used in this call's read, in
    /// `PaymentMode::Public`; empty for a call that read no public endpoints.
    pub public_failures: Vec<PublicEndpointFailure>,
}
/// A payee app whose public endpoints couldn't be used in one read (Paykit spec 4): its
/// failure is its own, and the other apps' usable endpoints stay available.
#[derive(uniffi::Record)]
pub struct PublicEndpointFailure {
    /// The payee app.
    pub app_id: Vec<u8>,
    /// The reason this app's public endpoints were unavailable.
    pub kind: PublicFailureKind,
    /// Why its endpoints couldn't be used.
    pub reason: String,
}
/// Why a payee app's public endpoints couldn't be used (Paykit spec 4).
#[derive(uniffi::Enum)]
pub enum PublicFailureKind {
    /// The payee's Homeserver couldn't serve the app's record now.
    Homeserver,
    /// The reader refuses the record: it doesn't verify as the app's (Dispatch wire 3.2), its
    /// Paykit member doesn't read (Paykit wire 3.2), the app isn't current in the payee's
    /// `identity.json` with the record's certificate or that certificate doesn't allow
    /// `paykit_request`, the app's records conflict (Dispatch spec 4.2), or its newest records are
    /// more than the reader keeps of them.
    Refused,
    /// The record has expired: past its `expires_at`, or its `updated_at` plus the identity's
    /// `record_max_age`, or made ahead of the payer's clock (Paykit spec 4).
    Expired,
    /// The app's usable endpoints don't fit in what is left of `MAX_PUBLIC_ENDPOINTS` and
    /// `MAX_PUBLIC_PAYLOAD_BYTES` after the apps before it: none of them is taken.
    OverBound,
    /// A native case that this binding does not recognize.
    Other,
}
impl PaymentResult {
    /// The answer of a payment refused with `error` before the wallet made it.
    pub(crate) fn refused(error: WalletError) -> Self {
        Self {
            decision: PaymentDecision::Error { error },
            public_failures: Vec::new(),
        }
    }

    /// Whether the call, whose wait the host ended, lacks an answer for it: refused, or paid
    /// with the outcome still to be written.
    pub(crate) fn is_unanswered(&self) -> bool {
        match &self.decision {
            PaymentDecision::Error { error } => error.is_no_answer(),
            PaymentDecision::Outcome { outcome } => {
                matches!(outcome, PaymentOutcome::PaidOutcomeUnwritten { .. })
            }
        }
    }
}

impl From<paykit_sdk::PayResult> for PaymentResult {
    fn from(r: paykit_sdk::PayResult) -> Self {
        Self {
            decision: match r.outcome {
                Ok(outcome) => PaymentDecision::Outcome {
                    outcome: outcome.into(),
                },
                Err(error) => PaymentDecision::Error {
                    error: error.into(),
                },
            },
            public_failures: r.public_failures.into_iter().map(Into::into).collect(),
        }
    }
}
impl From<paykit_sdk::app_records::PublicAppFailure> for PublicEndpointFailure {
    fn from(f: paykit_sdk::app_records::PublicAppFailure) -> Self {
        use paykit_sdk::app_records::PublicAppFailureReason as F;
        Self {
            app_id: f.app_id.into(),
            reason: f.reason.to_string(),
            kind: match f.reason {
                F::Homeserver(_) => PublicFailureKind::Homeserver,
                F::Refused(_) => PublicFailureKind::Refused,
                F::Expired(_) => PublicFailureKind::Expired,
                F::OverBound => PublicFailureKind::OverBound,
                _ => PublicFailureKind::Other,
            },
        }
    }
}

impl OneTimeRequest {
    fn from_view(request: paykit_sdk::RequestView) -> Result<Self, WalletError> {
        let (payment_deadline_ms, _) = deadlines(request.payment_deadline);
        Ok(Self {
            id: request.request.into(),
            record: request.record.into(),
            amount: (&request.amount).into(),
            payment_reference: request.payment_reference,
            label: request.label,
            proposal_expires_at_ms: request.proposal_expires_at_ms,
            created_at_ms: request.created_at_ms,
            payment_deadline_ms,
            accepted_endpoint_identifiers: request.accepted_endpoint_identifiers.map(identifiers),
            conversion: request.conversion.map(Into::into),
            metadata_json: request.metadata.map(crate::opaque::text),
            held: request.held.map(|held| {
                Arc::new(PaymentRefusal(Refusal::HeldAfterRestore {
                    held: Box::new(held),
                }))
            }),
            manual_only: request.manual_only,
            status: request.status.into(),
            stop_reason: request.stop_reason,
            stopped_by: request.stopped_by.map(Into::into),
            divergent: request.divergent,
            receipt: request.receipt.map(TryInto::try_into).transpose()?,
            allowance: request.allowance.map(Vec::from),
            proof_json: request.proof.map(crate::opaque::proof),
        })
    }
}

#[uniffi::export]
impl NativeWallet {
    /// Allow an explicitly chosen identity to start a conversation with this payer (Dispatch spec 7).
    pub async fn allow_connect(&self, payee: Vec<u8>) -> Result<(), WalletError> {
        let identity = fixed(payee, "payee identity")?;
        self.with_wallet(move |app| {
            Box::pin(async move { Ok(app.allow_connect(&identity).await?) })
        })
        .await
    }

    /// List one-time payment requests and their verified current status. A record the wallet
    /// can't open or bind isn't in the entries; `left_out` counts those, from the same read.
    pub async fn requests(&self) -> Result<OneTimeRequestList, WalletError> {
        self.read_wallet(|app| {
            Box::pin(async move {
                let requests = app.requests().await?;
                OneTimeRequestList::of(ReadCounts::of(&requests), requests)
            })
        })
        .await
    }

    /// What `requests` and `recurring_requests` answer, from one read of the wallet. Use it
    /// wherever both lists are wanted: two calls read every request record twice.
    pub async fn request_lists(&self) -> Result<RequestLists, WalletError> {
        self.read_wallet(|app| {
            Box::pin(async move {
                let requests = app.requests().await?;
                let counts = ReadCounts::of(&requests);
                let (recurring, one_time): (Vec<_>, Vec<_>) =
                    requests.into_iter().partition(|r| r.recurring);
                Ok(RequestLists {
                    one_time: OneTimeRequestList::of(counts, one_time)?,
                    recurring: RecurringRequestList::of(counts, recurring)?,
                })
            })
        })
        .await
    }

    /// One one-time request, as `requests` shows it. It doesn't read the wallet's other
    /// request records, so use it to show or refresh one request.
    ///
    /// # Errors
    ///
    /// `not_found` for a request the wallet doesn't hold or can't open or bind, and for a
    /// recurring one, which `recurring_request` reads.
    pub async fn request(&self, id: RequestId) -> Result<OneTimeRequest, WalletError> {
        let id = id.try_into()?;
        self.read_wallet(move |app| {
            Box::pin(async move {
                let request = app.request(&id).await?;
                if request.recurring {
                    return Err(paykit_sdk::PaykitError::from(Refusal::NotFound).into());
                }
                OneTimeRequest::from_view(request)
            })
        })
        .await
    }

    /// The user dismisses a request to pay: record the rejection on the original request and
    /// return the signed message ID (Paykit spec 8.1, Paykit wire 4.7). The request then shows
    /// `Rejected`, after a restore too, and the payee's request does once the rejection
    /// reaches it. A rejection held because sends to the payee are held stays with the SDK
    /// for delivery, for at most 30 days (Paykit spec 8.1).
    ///
    /// A subscription is rejected only before it is accepted and up to its proposal expiry:
    /// later the call fails with `subscribed` or `deadline_passed`. A one-time request that
    /// is already accepted fails with `already_accepted`: `cancel_request` ends it. It also fails with
    /// `rejected`, `cancelled` or `already_paid` once the request is so, with
    /// `payment_in_progress` while a payment of it is being made, and with
    /// `may_be_paid_reconcile` while one's outcome is unknown.
    ///
    /// When a limit of the Dispatch is full (`serviceCode` `quota_exceeded`), the rejection is
    /// kept, the request shows `manualOnly`, and `receive` or `resumePayments` records and sends
    /// it once there is room, unless a payment of the request was attempted since or the
    /// identity lost its provider.
    pub async fn reject_request(
        &self,
        id: RequestId,
        reason: Option<String>,
    ) -> Result<String, WalletError> {
        let request = id.try_into()?;
        self.with_wallet(move |app| {
            Box::pin(async move { Ok(app.reject_request(&request, reason).await?) })
        })
        .await
    }
    /// Record the user's cancellation on the original request and return the signed message ID.
    /// A held outgoing cancellation stays with the SDK for delivery (Paykit spec 8.1).
    /// It ends a subscription, or a request already accepted, which `reject_request` refuses.
    /// A request not yet answered isn't refused either, but it then shows `Cancelled`: to
    /// dismiss one, call `reject_request`. It fails with `rejected`, `cancelled` or
    /// `already_paid` once the request is so. A one-time request's also fails with
    /// `payment_in_progress` or `may_be_paid_reconcile` while a payment of it is being made or
    /// its outcome is unknown.
    ///
    /// A subscription's goes also while a payment of one of its Billing Periods is being made
    /// or its outcome is unknown, and no payment of a period starts after it (Paykit spec 8.2,
    /// "Ending"). Show each period whose `may_be_paid` is set as one that may still be paid,
    /// as a status, and ask the user nothing: a payment already handed to the method goes on
    /// to its outcome, and its proof counts. When the call fails with a kept batch, or for a
    /// full limit of the Dispatch (`serviceCode` `quota_exceeded`), don't
    /// call it again: the subscription shows `Cancelled`, this app starts no payment of it,
    /// and `receive` or `resume_payments` finishes the cancellation. The same holds when the
    /// app ends during the call, or the store can't tell whether it kept the cancellation,
    /// and the subscription then shows `Cancelled`.
    pub async fn cancel_request(
        &self,
        id: RequestId,
        reason: Option<String>,
    ) -> Result<String, WalletError> {
        let request = id.try_into()?;
        self.with_wallet(move |app| {
            Box::pin(async move { Ok(app.cancel_request(&request, reason).await?) })
        })
        .await
    }
    /// The user has seen that the payee may have cancelled the request since the backup this
    /// wallet was restored from, or among messages it missed, and lets a payment already
    /// started go on (Paykit spec 7.2). `held` is the refusal the user was shown: `held` of the
    /// one-time or recurring request, or the `refusal` of a `held_after_restore` failure. Then
    /// call `resume_payments`, or `swap_fund_payment` again for a swap that waits for its
    /// funding. A payment not started yet needs no call: it takes the same refusal in
    /// `PaymentOptions.confirmed_refusals`.
    ///
    /// It never overrides a cancellation this wallet knows of, and messages missed later hold
    /// the request again. When the hold isn't the one the user saw any more, the call is
    /// refused as `NeedsUser` with `held_after_restore` and the hold to show now, and nothing
    /// is confirmed. Any other refusal is invalid input.
    pub async fn confirm_possibly_cancelled(
        &self,
        id: RequestId,
        held: Arc<PaymentRefusal>,
    ) -> Result<(), WalletError> {
        let request = id.try_into()?;
        let Refusal::HeldAfterRestore { held } = &held.0 else {
            return Err(WalletError::invalid("held"));
        };
        let held = (**held).clone();
        self.with_wallet(move |app| {
            Box::pin(async move {
                Ok(app
                    .confirm_possibly_cancelled(&request, &held, UserConfirmed::new())
                    .await?)
            })
        })
        .await
    }
    /// The destinations a payment of the request can be made to now, in the payment method's
    /// order, for the approval screen (Paykit spec 8.1, "Showing the destination"). Preview
    /// with the payment's `options`, then set `list_app`, `endpoint`, `expected_payload_hash`
    /// and `expected_amount` from the one the user chose, add its `confirmations` to
    /// `confirmed_refusals` and pay with `pay_request`: only that destination is paid, and only
    /// that amount. Pay with the `public_endpoints_confirmed` you previewed with: a
    /// `ShownDestination` doesn't say whether it is public. `destination_changed` asks for a
    /// new preview. A payment naming none takes the first without confirmations. The list is
    /// never empty: with nothing to show, the preview is refused as the payment is.
    ///
    /// The preview never calls the payment method to pay or look a payment up, and writes no
    /// payment state; it answers from what the wallet keeps (paid, or a payment in progress)
    /// and keeps only the public records it saw and a divergence it found. With no usable
    /// list it sends a list request only when one is due, as any list request is sent, and
    /// answers `waiting_for_list`, or `no_private_lists` when no app of the payee's sends any.
    /// What holds the payment wherever it goes answers with the same
    /// refusal, and passes with the same confirmation. When the deny list held names the payee
    /// as blocked, every destination carries `blocked` with its own amount in `confirmations`,
    /// which the host must show before the user pays, and with nothing to pay the preview
    /// answers `counterparty_blocked` where the payee would have to be asked for a list. As
    /// `pay_request`, a method without a history lookup is refused. Invalid input with
    /// `list_app`, `endpoint`, `expected_payload_hash` or `expected_amount` set, or a rate, a
    /// transfer or a blocked payee in `confirmed_refusals`: each destination lists what it
    /// needs.
    pub async fn request_destination_preview(
        &self,
        id: RequestId,
        options: PaymentOptions,
    ) -> Result<Vec<ShownDestination>, WalletError> {
        let options = options.for_preview()?;
        let request = id.try_into()?;
        let rail = self.rail();
        self.once_looked_up(HistoryWork::before(request, None), move |app| {
            Box::pin(async move {
                // Refused as the payment would be, on Paykit's thread like every callback.
                if !rail.has_lookup() {
                    return Err(WalletError::PaymentMethodWithoutLookup);
                }
                let shown = app.request_destination_preview(&request, options).await?;
                Ok(shown.into_iter().map(Into::into).collect())
            })
        })
        .await
    }
    /// Pay the original request by identity and hash under the supplied confirmations.
    pub async fn pay_request(
        &self,
        id: RequestId,
        options: PaymentOptions,
    ) -> Result<PaymentResult, WalletError> {
        let request = id.try_into()?;
        let options = options.try_into()?;
        let rail = self.rail();
        self.pay_by_hand(HistoryWork::before(request, None), move |app| {
            Box::pin(async move {
                // Before anything is journaled, on Paykit's thread like every callback.
                if !rail.has_lookup() {
                    return Err(WalletError::PaymentMethodWithoutLookup);
                }
                Ok(app.pay_request(&request, options).await.into())
            })
        })
        .await
    }
}
