//! Paying (Paykit spec 7.1, 7.2, 8.1, 8.4, 8.5): the paying order, with the payment journal.
//!
//! 1. **Attempt.** The transfer is checked first: the payment method must transfer exactly
//!    the amount paid, which the payer computes before paying ([`crate::conversion`]): the
//!    request's amount, or, to an endpoint a rate of the request's conversion terms prices,
//!    the exact amount authorized for the payment ([`PricedPayment`]). An automatic
//!    rate-priced payment requires an eligible own-policy period. The claim and the own
//!    `identity.json` are read at the same time, and the claim is judged first; before any
//!    write the own `identity.json` is confirmed within the last 60 s, and the payee's is
//!    checked. The payment is journaled; then the `attempt` is written on the obligation's
//!    claim, conditioned on the version of the request record the app read and carrying the
//!    request's deadline. A payment without a request writes its `payer_activity` record in
//!    the same batch, and a single-use endpoint its `payment_lists` mark. The client checks the attempt's proof: only a verified answer
//!    showing this app's own open attempt lets money move.
//! 2. **Check, then pay.** The own `identity.json` is still confirmed, the destination checked
//!    ([`crate::destination`]), the method's transfer still the amount paid, and the rates a
//!    priced payment was confirmed by still usable; a failure writes `failed` instead of
//!    paying. The start of the payment is journaled, then the rail pays with the attempt ID
//!    as its idempotency key.
//!    A one-time request's acceptance, signed and journaled before, goes into the outbox
//!    only once that call is made, so a payee never sees one for a payment that never ran.
//! 3. **Outcome.** `done` (basis `owner`) or `failed` on the claim and the payer's activity
//!    record, with the acceptance and the proof, in one batch, which also queues the proof
//!    and finishes the journal entry once applied.
//! 4. **Proof**, to the payee, sent once that batch is applied.
//!
//! Every step commits before the next acts, so [`Paykit::resume_payments`] finishes a
//! payment a crash interrupted without paying twice (Paykit spec 7.2, "Starting to pay", "No
//! second execution").

mod offline;
mod shown;

pub use shown::{payload_hash, ShownDestination};
pub(crate) use shown::{Named, Planned, Reads};

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;

use paykit_lib::bodies::{
    PaymentProof, PaymentRequest, PaymentRequestAcceptance, PrivatePaymentListRequest,
    RequestDestination,
};
use paykit_lib::derive::natural_key;
use paykit_lib::identifiers::MAX_ENDPOINT_IDENTIFIER_LEN;
use paykit_lib::kinds::Kind;
use paykit_lib::periods::PeriodRef;
use paykit_lib::records::{
    ActivityRecord, ActivitySide, DestinationSource, PaymentListRecord, StoredMessage, UsedEndpoint,
};
use paykit_lib::{
    AllowanceId, AttemptId, Body, Decimal, ListVersion, PaymentAmount, PaymentEndpointIdentifier,
    PaymentEndpointPayload, Rate,
};
use pubky_dispatch_client::app::{
    claim_conflict, AppError, ClaimAttempt, ClaimEvidence, ClaimLookup, ClaimOp, ClaimRead,
    Delivery, DispatchAnswer, DispatchCopy, IdentityRefresh, Initiator, KeptBatch, KeptBatchDrop,
    KeptBatchStatus, LocalWrite, ObligationDeadline, OpBatch, PeerIdentity, RecordContent,
    RecordRead, RecordTarget, Refusal as ClientRefusal, SignedMessage, UserConfirmed,
    REVALIDATION_MS,
};
use pubky_dispatch_client::transport::BoxFuture;
use pubky_dispatch_core::chain::TransitionProof;
use pubky_dispatch_core::claims::{
    Basis, ClaimStatus, ClaimView, Outcome, MAX_CLAIM_AGE_MS, RECONCILIATION_MS,
};
use pubky_dispatch_core::http::ErrorCode;
use pubky_dispatch_core::ops::{Condition, OpKind, RecordVersion};
use pubky_dispatch_core::records::{CLOCK_TOLERANCE_MS, DAY_MS};
use serde_json::{Map, Value};

use crate::activity::{self, ActivityTarget, Role};
use crate::app_records::PublicAppFailure;
use crate::conversion::{self, Priced, PricedPayment, RateSource};
use crate::destination::{payee_copy_usable, Carrier, Confirmation, Need};
use crate::error::{PaykitError, Refusal, Result};
use crate::heap::on_heap;
use crate::journal::{
    AttemptFacts, Destination, JournalEntry, KeptAmount, KeptPrice, PaymentView, Stage,
    TransferBound,
};
use crate::loss::ClaimAndIdentity;
use crate::notices::NoticeKind;
use crate::paykit::Paykit;
use crate::rail::{
    CandidateId, EndpointSource, PaidFor, PaymentEndpointCandidate, RailDeclaration, RailError,
    RailOutcome, RailPaid, RailPayment, Transfer,
};
use crate::records::{bind_list, list_target, KeptMessage};
use crate::requests::{
    cancelled, payment_ended, rejected, request_of, unreadable_request, Fresh, RequestRef,
};
use crate::state::{self, key};

/// How long after the latest time it has seen a payment without a request's attempt pins its
/// deadline: 10 minutes (Paykit spec 8.4).
pub const UNREQUESTED_DEADLINE_MS: u64 = 10 * 60_000;

/// Private or public payment, chosen explicitly (Paykit spec 8.4): a payer never changes from
/// one to the other on its own.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum PaymentMode {
    /// A Private Payment List endpoint.
    #[default]
    Private,
    /// The payee's public endpoints, chosen by the user.
    Public(UserConfirmed),
}

/// A manual payment's choices.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PayOptions {
    /// The Payment Endpoint Identifier to pay; the first usable one when `None`.
    pub endpoint: Option<PaymentEndpointIdentifier>,
    /// The payee app to pay, for a destination that isn't the request's own; any current one
    /// when `None`. It selects the app whose Private Payment List is paid and, in
    /// [`PaymentMode::Public`], the app whose public endpoints are paid (Paykit spec 4).
    pub list_app: Option<[u8; 16]>,
    /// Private or public, for a destination that isn't the request's own.
    pub mode: PaymentMode,
    /// In [`PaymentMode::Public`], the hash of the payload the user reviewed
    /// ([`crate::app_records::PublicEndpoint::payload_hash`]), with `list_app` and `endpoint`
    /// set to the app and identifier it was reviewed under: only that endpoint is paid, and
    /// only while it offers that payload (Paykit spec 8.4). When the record read at payment
    /// time offers another payload there, the payment is refused with
    /// [`crate::HeldForUserReason::PublicEndpointChanged`] before an attempt, an activity
    /// record or a journal entry is made; the newer signed record is still kept (Paykit
    /// spec 4). One withdrawn before the attempt is recorded is refused with
    /// [`Refusal::NoDestination`]. One the payment method no longer pays is refused with
    /// [`crate::HeldForUserReason::DestinationChanged`] when `expected_amount` is set, whether
    /// or not it pays another public endpoint of the payee, and with
    /// [`Refusal::UnsupportedEndpoint`] without it. A replacement or a withdrawal found by a check
    /// after the attempt is recorded refuses its first handoff with [`Refusal::AttemptFailed`]
    /// for [`Refusal::Destination`], the attempt written `failed`; a repeat after a handoff
    /// that may have paid is never written `failed` on it, and stays open (Paykit spec 7.2).
    ///
    /// For a payment of a one-time request ([`Paykit::pay_request`]), of a Billing Period
    /// ([`Paykit::pay_period`]) or without a request ([`Paykit::pay_without_request`]) to a
    /// Private Payment List, or to the request's own endpoints or a period's signed details',
    /// the hash of the payload of the [`ShownDestination`] the user was shown, with
    /// `list_app` set to its `app_id` and `endpoint` to its `endpoint_id`. Those select as
    /// they always do, and the payment is
    /// made only when the destination selected offers that payload under that app and
    /// identifier; otherwise it is refused before an attempt, an activity record or a journal
    /// entry is made, with [`crate::HeldForUserReason::DestinationChanged`], whatever the
    /// destination offered instead needs, also when the method now pays nothing the payee
    /// offers. When the payee offers nothing to pay any more, it is refused as a payment naming
    /// nothing is (Paykit spec 8.1, 8.4). `rate_authorized`
    /// and `transfer_confirmed` count only for the destination named. Naming never widens
    /// what may be paid: every check runs as without it, and a resumed attempt pays the
    /// destination its journal entry holds. A payment to public endpoints binds the read as above.
    ///
    /// Refused as [`Refusal::Usage`] without `list_app` and `endpoint`, or there without
    /// `expected_amount`.
    pub expected_payload_hash: Option<[u8; 32]>,
    /// The amount the user was shown for the destination `expected_payload_hash` names:
    /// [`ShownDestination::amount`] as the preview gave it, the amount and asset the payment
    /// method transfers, excluding its fee. When the method would now transfer another amount,
    /// or one it can't say, the payment is refused with
    /// [`crate::HeldForUserReason::DestinationChanged`] before any write, whatever was
    /// confirmed; read again before the money moves, an amount that changed since refuses the
    /// first handoff, the attempt written `failed` (Paykit spec 7.2 step 1, 8.1). An endpoint a
    /// rate prices asks for its rate first ([`Refusal::PricedByRate`]); with a rate authorized
    /// that no longer gives this amount, the payment is refused as changed.
    ///
    /// Required with a hash naming a Private Payment List's endpoint, the request's own or a
    /// period's; optional for a public endpoint, which the user may choose without a preview.
    /// [`Refusal::Usage`] without a hash.
    pub expected_amount: Option<PaymentAmount>,
    /// The doubt the user was shown and chose to pay over, as a [`Refusal::MayBePaid`]
    /// gave it (Paykit spec 7.1, 7.2). Only that same doubt is passed: the SDK reads the
    /// claim again, and a doubt that changed since, such as another own app's attempt turned
    /// `unknown` or flagged `possibly_duplicate`, is refused again with the new one. For a
    /// Billing Period in doubt after a provider loss, the payment also confirms the
    /// subscription's later periods (Paykit spec 7.3, Going on with a subscription).
    pub may_be_paid_confirmed: Option<PaymentDoubt>,
    /// The transfer the user was shown and chose to pay anyway, as a refusal for another
    /// amount gave it ([`Refusal::Transfer`]; Paykit spec 7.2
    /// step 1). It lets only that destination, with that same transfer, be paid: one chosen
    /// or quoted differently since is refused again with what it would transfer now.
    ///
    /// Consent is needed only for what the user didn't ask for. A destination whose
    /// transfer passes the check, the amount asked for, is paid
    /// without it, on a call carrying a confirmation too: the user asked for that payment
    /// when they called pay, as in v0.1, where the wallet paid the target it resolved. The
    /// confirmed quote is then not used.
    pub transfer_confirmed: Option<TransferQuote>,
    /// The exact quote authorized by the user or by a bounded payment policy the user
    /// approved (Paykit spec 7.2 step 1, 8.2). Return the quote from
    /// [`Refusal::PricedByRate`] for this request and occurrence. The SDK checks its
    /// destination, signed source, rate and resulting amount again before paying.
    pub rate_authorized: Option<PricedPayment>,
    /// Inspect the selected endpoint without opening an attempt or asking for a list.
    pub(crate) quote_only: bool,
    /// List the destinations for a preview, which writes no payment state and asks for a
    /// list only when one is due ([`Paykit::request_destination_preview`],
    /// [`Paykit::period_destination_preview`], [`Paykit::contact_destination_preview`]).
    pub(crate) previewing: bool,
    /// The destination the user was shown, taken from `expected_payload_hash` for a payment
    /// to a Private Payment List or to a request's or a period's own endpoints: selection only
    /// looks it up, asking no app for a list, and refuses it replaced before the method is
    /// asked ([`Named`]; Paykit spec 8.4).
    pub(crate) named: Option<Named>,
    /// The signed rate details to use for a Billing Period, identified by their message ID.
    /// By default the latest usable details that price the chosen endpoint are used.
    pub period_details: Option<String>,
    /// The user has seen that the payee's Dispatch couldn't confirm the payee's apps, and pays
    /// anyway ([`Refusal::IdentityUnconfirmed`]; Dispatch spec 4.3, Paykit spec 7.2).
    pub unconfirmed_identity_confirmed: Option<UserConfirmed>,
    /// The user has seen that the payee may have cancelled this request since the backup the
    /// app was restored from, or a `missed` item, and pays it anyway
    /// ([`Refusal::HeldAfterRestore`]; Paykit spec 7.2, "What a restore loses"). It ends the
    /// request's hold; it never overrides a cancellation the app holds. Return the exact
    /// hold shown: another restore or missed item requires a new confirmation.
    pub possibly_cancelled_confirmed: Option<crate::HeldRequest>,
    /// The payment of a request from a blocked payee the user was shown and chose to make,
    /// as a [`Refusal::Blocked`] gave it (Paykit spec 8.1): only that same payment is made.
    pub blocked_confirmed: Option<BlockedPayment>,
    /// The user has confirmed paying a Billing Period before it starts (Paykit spec 8.2,
    /// "Not before its start"): without it a period that hasn't started is
    /// [`Refusal::PeriodNotStarted`].
    pub early_payment_confirmed: Option<UserConfirmed>,
    /// Override this attempt's `orphan_after` horizon, in seconds (Dispatch spec 10.2;
    /// Paykit spec 7.2, "Handoff window"). Must be at least [`crate::orphan_floor_s`]
    /// for the rail's declaration; `None` uses [`crate::PaykitConfig::orphan_after_s_for`].
    pub orphan_after_s: Option<u64>,
}

impl PayOptions {
    /// The Payment Endpoint Identifier to pay; the first usable one when not set.
    #[must_use]
    pub fn with_endpoint(mut self, endpoint: PaymentEndpointIdentifier) -> Self {
        self.endpoint = Some(endpoint);
        self
    }

    /// The payee app to pay, for a destination that isn't the request's own: the app whose
    /// Private Payment List, or in [`PaymentMode::Public`] whose public endpoints, are paid.
    #[must_use]
    pub fn with_list_app(mut self, list_app: [u8; 16]) -> Self {
        self.list_app = Some(list_app);
        self
    }

    /// In [`PaymentMode::Public`], pay only the payload the user reviewed, named by its
    /// hash ([`crate::app_records::PublicEndpoint::payload_hash`]; Paykit spec 8.4); for a
    /// one-time request, a Billing Period or a payment without a request, in either mode, the
    /// [`ShownDestination::payload_hash`] the user was shown.
    #[must_use]
    pub fn with_expected_payload_hash(mut self, hash: [u8; 32]) -> Self {
        self.expected_payload_hash = Some(hash);
        self
    }

    /// The [`ShownDestination::amount`] the user was shown, with
    /// [`PayOptions::with_expected_payload_hash`]: the payment is made only while the method
    /// transfers that amount (Paykit spec 8.1).
    #[must_use]
    pub fn with_expected_amount(mut self, amount: PaymentAmount) -> Self {
        self.expected_amount = Some(amount);
        self
    }

    /// Confirm the rate or transfer `refusal` asks for, as a preview does to judge a
    /// destination as the payment would once its user confirmed it. `false`, with nothing taken,
    /// for any other refusal and where one of its kind is confirmed already: the payment would be
    /// refused again, and the preview would ask forever.
    fn confirm_for_preview(&mut self, refusal: &Refusal) -> bool {
        let unconfirmed = match refusal {
            Refusal::PricedByRate { .. } => self.rate_authorized.is_none(),
            Refusal::Transfer { .. } => self.transfer_confirmed.is_none(),
            _ => false,
        };
        unconfirmed && self.confirm_refusal(refusal)
    }

    /// Take `refusal`, which the user was shown and confirmed, into the choices of the payment.
    /// `false`, with nothing taken, for one that can't be confirmed this way.
    ///
    /// These can be confirmed: [`Refusal::HeldAfterRestore`], [`Refusal::MayBePaid`] with a doubt,
    /// [`Refusal::Blocked`], [`Refusal::Transfer`] and [`Refusal::PricedByRate`]. Each lifts only
    /// itself, and only while it is what the payment would be refused with again. Of two of the same
    /// kind the later one counts: where the payment meets the earlier one, it is refused again.
    ///
    /// Two more can be confirmed, each with a choice of its own, as they carry nothing to give
    /// back: [`Refusal::IdentityUnconfirmed`] with
    /// [`PayOptions::with_unconfirmed_identity_confirmed`], and [`Refusal::PeriodNotStarted`] with
    /// [`PayOptions::with_early_payment_confirmed`]. No confirmation lifts any other.
    #[must_use = "a refusal that can't be confirmed isn't taken"]
    pub fn confirm_refusal(&mut self, refusal: &Refusal) -> bool {
        match refusal {
            Refusal::HeldAfterRestore { held } => {
                self.possibly_cancelled_confirmed = Some((**held).clone());
            }
            Refusal::MayBePaid {
                doubt: Some(doubt), ..
            } => self.may_be_paid_confirmed = Some((**doubt).clone()),
            Refusal::Blocked { payment } => self.blocked_confirmed = Some((**payment).clone()),
            Refusal::Transfer { quote, .. } => self.transfer_confirmed = Some((**quote).clone()),
            Refusal::PricedByRate { payment } => self.rate_authorized = Some((**payment).clone()),
            _ => return false,
        }
        true
    }

    /// Whether these choices name a destination or confirm something of one: a rate, a transfer or
    /// a blocked payee. A payment takes them. A preview takes none of them, as it lists every
    /// destination the payment can be made to, each with what it needs confirmed (Paykit spec 8.1,
    /// "Showing the destination"). It does take the confirmations that hold wherever the payment
    /// goes, such as those of [`Refusal::HeldAfterRestore`] and [`Refusal::MayBePaid`].
    #[must_use]
    pub fn decides_destination(&self) -> bool {
        self.endpoint.is_some()
            || self.list_app.is_some()
            || self.expected_payload_hash.is_some()
            || self.expected_amount.is_some()
            || self.rate_authorized.is_some()
            || self.transfer_confirmed.is_some()
            || self.blocked_confirmed.is_some()
    }

    /// Private or public, for a destination that isn't the request's own.
    #[must_use]
    pub fn with_mode(mut self, mode: PaymentMode) -> Self {
        self.mode = mode;
        self
    }

    /// The doubt the user was shown and chose to pay over (Paykit spec 7.1, 7.2): only that
    /// same doubt is passed.
    #[must_use]
    pub fn with_may_be_paid_confirmed(mut self, doubt: PaymentDoubt) -> Self {
        self.may_be_paid_confirmed = Some(doubt);
        self
    }

    /// The transfer the user was shown and chose to pay anyway, as a refusal for another
    /// amount gave it ([`Refusal::Transfer`]; Paykit spec 7.2
    /// step 1). Only that destination, with that same transfer, is paid.
    #[must_use]
    pub fn with_transfer_confirmed(mut self, quote: TransferQuote) -> Self {
        self.transfer_confirmed = Some(quote);
        self
    }

    /// Authorize the exact quote from [`Refusal::PricedByRate`] for this payment,
    /// after user confirmation or under a bounded policy the user approved.
    #[must_use]
    pub fn with_rate_authorized(mut self, payment: PricedPayment) -> Self {
        self.rate_authorized = Some(payment);
        self
    }

    /// Select the signed details supplying this Billing Period's destination, rates, or both (Paykit spec 8.2).
    #[must_use]
    pub fn with_period_details(mut self, msg_id: impl Into<String>) -> Self {
        self.period_details = Some(msg_id.into());
        self
    }

    /// An explicit choice, or the still-valid signed details whose amount the user accepted.
    pub(crate) fn selected_period_rate(&self) -> Option<&str> {
        self.period_details
            .as_deref()
            .or_else(|| match &self.rate_authorized.as_ref()?.source {
                RateSource::PeriodDetails { msg_id } => Some(msg_id.as_str()),
                RateSource::Request => None,
            })
    }

    /// The user has seen that the payee's Dispatch couldn't confirm the payee's apps, and pays
    /// anyway ([`Refusal::IdentityUnconfirmed`]; Dispatch spec 4.3, Paykit spec 7.2).
    #[must_use]
    pub fn with_unconfirmed_identity_confirmed(mut self, confirmed: UserConfirmed) -> Self {
        self.unconfirmed_identity_confirmed = Some(confirmed);
        self
    }

    /// The user has seen that the payee may have cancelled this request since the backup the
    /// app was restored from, and pays it anyway ([`Refusal::HeldAfterRestore`]; Paykit spec
    /// 7.2, "What a restore loses"). It ends the request's hold; it never overrides a
    /// cancellation the app holds.
    #[must_use]
    pub fn with_possibly_cancelled_confirmed(mut self, confirmed: crate::HeldRequest) -> Self {
        self.possibly_cancelled_confirmed = Some(confirmed);
        self
    }

    /// The payment of a request from a blocked payee the user was shown and chose to make,
    /// as a [`Refusal::Blocked`] gave it (Paykit spec 8.1): only that same payment is made.
    #[must_use]
    pub fn with_blocked_confirmed(mut self, payment: BlockedPayment) -> Self {
        self.blocked_confirmed = Some(payment);
        self
    }

    /// The user has confirmed paying a Billing Period before it starts (Paykit spec 8.2,
    /// "Not before its start"): its attempt is applied from the latest service time verified
    /// once the user confirmed, never earlier.
    #[must_use]
    pub fn with_early_payment_confirmed(mut self, confirmed: UserConfirmed) -> Self {
        self.early_payment_confirmed = Some(confirmed);
        self
    }

    /// Override this attempt's `orphan_after` horizon, in seconds (Dispatch spec 10.2;
    /// Paykit spec 7.2, "Handoff window"). Must be at least [`crate::orphan_floor_s`]
    /// for the rail's declaration.
    #[must_use]
    pub fn with_orphan_after_s(mut self, orphan_after_s: u64) -> Self {
        self.orphan_after_s = Some(orphan_after_s);
        self
    }
}

/// Verified Paykit attempt passed to a staged commit callback between step 1 (writing and
/// verifying the `attempt`) and step 2 (funding handoff; Paykit spec 7.2).
///
/// The payee's acceptance has not been released yet. Sensitive fields (`payload`,
/// `payment_reference`) stay out of `Debug`.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct StagedAttempt {
    /// The verified attempt ID (also the payment method's idempotency key).
    pub attempt_id: AttemptId,
    /// The claim's obligation key.
    pub obligation: [u8; 32],
    /// The payee's identity.
    pub payee: [u8; 32],
    /// The payee app whose endpoint was chosen.
    pub payee_app_id: [u8; 16],
    /// The selected Payment Endpoint Identifier.
    pub endpoint_id: PaymentEndpointIdentifier,
    /// The selected Payment Endpoint Payload (sensitive; omitted from `Debug`).
    pub payload: PaymentEndpointPayload,
    /// The amount passed to the payment method.
    pub amount: PaymentAmount,
    /// The exact amount transferred, excluding fees: another than `amount` where the user
    /// confirmed the method's own, and `None` where it couldn't tell one, as
    /// [`crate::PaymentView::paid`].
    pub paid: Option<PaymentAmount>,
    /// The request's payment reference, when paying a request (sensitive; omitted from `Debug`).
    pub payment_reference: Option<String>,
    /// The verified `orphan_after` horizon written on the claim, in seconds.
    pub orphan_after_s: u64,
}

impl std::fmt::Debug for StagedAttempt {
    // The payload and payment reference stay out of logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StagedAttempt")
            .field("attempt_id", &self.attempt_id)
            .field("endpoint_id", &self.endpoint_id)
            .field("amount", &self.amount)
            .field("paid", &self.paid)
            .field("orphan_after_s", &self.orphan_after_s)
            .finish()
    }
}

/// Result of a provider commit stage between attempt verification and funding handoff
/// (Paykit spec 7.2).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CommitOutcome {
    /// The provider accepted the commit and funding may proceed. The SDK immediately runs
    /// fresh pre-handoff checks before calling [`crate::Rail::pay`].
    Proceed,
    /// The provider explicitly refused the commit with proof that no swap or order exists
    /// and nothing was funded. The SDK writes `failed` on the claim without releasing
    /// acceptance and returns [`PayOutcome::Failed`].
    Refused(String),
    /// The commit outcome is ambiguous (for example `pending`, `internal_error`, or a lost
    /// response). The SDK leaves the attempt open without releasing acceptance and without
    /// calling [`crate::Rail::pay`], returning [`PayOutcome::Pending`]. Later, once the
    /// provider's state is known, call [`Paykit::fund_staged_attempt`] or
    /// [`Paykit::fail_staged_attempt`].
    Pending,
}

/// Which automatic execution flow invoked an Executor pre-execution authorization hook
/// (Paykit spec 8.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExecutionMode {
    /// Automatic payment of a one-time Payment Request under an Allowance.
    OneTimeAllowance,
    /// Automatic payment of a recurring Billing Period under an Allowance.
    BillingPeriodAllowance,
}

/// Verified context passed to an Executor pre-execution authorization hook before an
/// automatic Allowance payment opens an attempt (Paykit spec 8.3).
///
/// Sensitive fields (`metadata`, `payment_reference`) stay out of `Debug`.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExecutorContext {
    /// The verified payment request reference (`payee` and `request_hash`).
    pub request: RequestRef,
    /// The Billing Period when executing a recurring request; `None` for a one-time request.
    pub period: Option<PeriodRef>,
    /// The Allowance ID authorizing this payment.
    pub allowance_id: AllowanceId,
    /// The shared record key of the Allowance.
    pub allowance_record_key: [u8; 32],
    /// The requested Payment Amount (in the Allowance's Asset).
    pub amount: PaymentAmount,
    /// The request's payment reference (sensitive; omitted from `Debug`).
    pub payment_reference: String,
    /// The request's opaque `metadata` object, if present (sensitive; omitted from `Debug`).
    pub metadata: Option<Map<String, Value>>,
    /// Payment Endpoint Identifiers allowed by both the request and the Allowance terms;
    /// `None` when neither restricts the set.
    pub accepted_endpoints: Option<Vec<PaymentEndpointIdentifier>>,
    /// The request's or period's payment deadline in Unix milliseconds, if any.
    pub deadline_ms: Option<u64>,
    /// Whether this execution is for a one-time request or a recurring Billing Period.
    pub mode: ExecutionMode,
}

impl std::fmt::Debug for ExecutorContext {
    // Metadata and payment reference stay out of logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutorContext")
            .field("request", &self.request)
            .field("period", &self.period)
            .field("allowance_id", &self.allowance_id)
            .field("amount", &self.amount)
            .field("accepted_endpoints", &self.accepted_endpoints)
            .field("deadline_ms", &self.deadline_ms)
            .field("mode", &self.mode)
            .finish()
    }
}

/// Optional per-attempt routing overrides returned by an Executor pre-execution hook.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExecutorPayOptions {
    /// Restrict payment to this specific Payment Endpoint Identifier (must still be
    /// permitted by both the request and the Allowance terms).
    pub endpoint: Option<PaymentEndpointIdentifier>,
    /// Override this attempt's `orphan_after` horizon, in seconds (must be at least
    /// [`crate::orphan_floor_s`] for the rail's declaration).
    pub orphan_after_s: Option<u64>,
}

impl ExecutorPayOptions {
    /// Restrict payment to `endpoint`.
    #[must_use]
    pub fn with_endpoint(mut self, endpoint: PaymentEndpointIdentifier) -> Self {
        self.endpoint = Some(endpoint);
        self
    }

    /// Override this attempt's `orphan_after` horizon, in seconds (Dispatch spec 10.2).
    #[must_use]
    pub fn with_orphan_after_s(mut self, orphan_after_s: u64) -> Self {
        self.orphan_after_s = Some(orphan_after_s);
        self
    }
}

/// Decision returned by an Executor pre-execution authorization hook (Paykit spec 8.3).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExecutorDecision {
    /// Permit automatic execution, with optional per-payment overrides.
    Allow(ExecutorPayOptions),
    /// Refuse automatic execution for this request or Billing Period, leaving it payable
    /// by hand (returns [`Refusal::NotAutomatic`]).
    Refuse(String),
}

pub(crate) type ExecutorAuthorizer<'a> =
    Box<dyn FnOnce(ExecutorContext) -> BoxFuture<'a, ExecutorDecision> + Send + 'a>;

pub(crate) type StagedCommit<'a> =
    Box<dyn FnOnce(StagedAttempt) -> BoxFuture<'a, CommitOutcome> + Send + 'a>;

/// A payment to a payee the identity's deny list holds, as a [`Refusal::Blocked`] shows it
/// to the user (Paykit spec 8.1, "Blocked counterparties"): the payee, the request paid, if
/// any, and the amount. A payment the user then makes anyway carries it back
/// ([`PayOptions::with_blocked_confirmed`]): the SDK judges the payment again, by the deny
/// list as read in the last 10 minutes or read first, as at the first try, and pays only
/// when what it would show now is this, field for field.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct BlockedPayment {
    /// The blocked payee.
    pub payee: [u8; 32],
    /// The request paid, `None` for a payment without one.
    pub request: Option<RequestRef>,
    /// The Billing Period paid, for a recurring request.
    pub period: Option<PeriodRef>,
    /// The amount paid.
    pub amount: PaymentAmount,
}

/// Refuse a payment the user starts to a payee the deny list holds, `blocked`, unless the
/// user `confirmed` `shown`, the same payment (Paykit spec 8.1).
pub(crate) fn refuse_blocked(
    blocked: bool,
    shown: BlockedPayment,
    confirmed: Option<&BlockedPayment>,
) -> Result<()> {
    if blocked && confirmed != Some(&shown) {
        return Err(Refusal::Blocked {
            payment: Box::new(shown),
        }
        .into());
    }
    Ok(())
}

/// Why a payment may already have been made, as a [`Refusal::MayBePaid`] shows it to the
/// user (Paykit spec 6.1, 7.1, 7.2, 7.3): the obligation, the claim's step read, the attempts
/// that make it doubtful by name, the claim's flags, and whether a provider loss or a record
/// that may have been moved leaves it in doubt. A payment the user then makes anyway carries
/// it back ([`PayOptions::with_may_be_paid_confirmed`]): the SDK reads the claim again and
/// goes on only when the doubt now is this one, field for field. No automatic payment goes
/// over [`PaymentDoubt::before_loss`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PaymentDoubt {
    /// The claim key.
    pub obligation: [u8; 32],
    /// The claim's step read; `None` for no claim.
    pub step: Option<u64>,
    /// This app's attempts a restore left unresolved (Dispatch spec 12.4).
    pub restored: Vec<AttemptId>,
    /// Attempts marked `unknown`.
    pub unknown: Vec<AttemptId>,
    /// Open attempts orphaned now.
    pub orphaned: Vec<AttemptId>,
    /// The next attempt would be flagged `possibly_duplicate`.
    pub next_possibly_duplicate: bool,
    /// Attempts the claim shows `failed` that this app's payment method still reports
    /// pending, or whose paid history does not survive a restore: handed off and neither
    /// reliably paid nor failed here, so their money may still move (Paykit spec 7.1, No
    /// automatic payment of doubtful claims; 8.3, Pending holds a failure).
    pub pending_at_method: Vec<AttemptId>,
    /// Attempts the claim shows `failed` that another own app made. Only the app that made
    /// an attempt answers for it from its payment-method history, and no answer of that app
    /// reaches this one in this release: another of the user's apps may already have paid,
    /// or its payment may still complete, so paying again could pay twice. A new attempt is
    /// made only by a user who has seen that, never automatically, until the claim settles
    /// or a payer record holds the attempt's proof (Paykit spec 7.1, No automatic payment of
    /// doubtful claims; 8.3, Pending holds a failure).
    pub other_app_failed: Vec<AttemptId>,
    /// Uploads after a provider loss conflict.
    pub divergent: bool,
    /// An entry by an app the own `identity.json` lists as removed, after its
    /// `distrust_from`.
    pub after_distrust: bool,
    /// The pinned deadline is earlier than the app's own, or the app computes none.
    pub early_pin: bool,
    /// The provider loss, when the obligation was payable before it and its claim at the new
    /// service isn't SETTLED: another own app, or this one, may have paid it at the old
    /// service, and nothing of that reaches the new one (Paykit spec 7.3). It names the loss
    /// that decides the doubt now, so a confirmation of a doubt shown under an older loss
    /// is refused again once a newer one decides. The host shows the user that it may
    /// already be paid, or cancelled by the payee since, and for a Billing Period that a later
    /// one may be too, and that paying goes on with the subscription. The user can pay a
    /// one-time request or a Billing Period over the doubt, or state that a one-time request
    /// wasn't paid before that loss ([`Paykit::confirm_not_paid_before_loss`]).
    pub before_loss: Option<crate::LossBoundary>,
    /// History continuity or the provider-loss boundary is unverified (for example, an app
    /// that joined after a provider loss without a local `LossBoundary`, or an active
    /// unverified chain gap): another own app may have paid the obligation before the gap or
    /// loss (Paykit spec 6, "Missing history"; Paykit spec 7.3). No automatic payment runs; a
    /// user can still confirm paying by hand over this doubt.
    pub unverified_history: bool,
    /// The record of this payment, or of its recurring request, may have been moved to the
    /// user's Homeserver with a payment, a rejection or a cancellation in it, or the app read a
    /// delete of it, and the service no longer has to hold its claim (Paykit spec 6.1, "Not
    /// here"). No automatic payment runs; a user can still confirm paying by hand over this
    /// doubt.
    pub may_be_moved: bool,
    /// The obligation has no deadline, its payer record holds no proof, and an earlier claim
    /// of it may have been deleted by its age: a user can settle a claim without a proof, and
    /// nothing shows that payment once the claim is gone (Paykit spec 7.2, A claim deleted by
    /// age). No automatic payment runs; a user can still confirm paying by hand over it.
    pub claim_deleted_by_age: bool,
}

impl PaymentDoubt {
    /// Whether anything in it makes the payment doubtful.
    pub fn doubtful(&self) -> bool {
        !self.restored.is_empty()
            || !self.unknown.is_empty()
            || !self.orphaned.is_empty()
            || self.next_possibly_duplicate
            || !self.pending_at_method.is_empty()
            || !self.other_app_failed.is_empty()
            || self.divergent
            || self.after_distrust
            || self.early_pin
            || self.before_loss.is_some()
            || self.unverified_history
            || self.may_be_moved
            || self.claim_deleted_by_age
    }
}

/// Whether an earlier claim of an obligation may have been deleted by its age, so that a
/// payment on it settled without a proof shows nowhere (Paykit spec 7.2, A claim deleted by
/// age): the obligation of `request`, or of its Billing Period `period`, whose attempts carry
/// `deadline` and whose payer record is `record`. `view` is its claim as answered, and
/// `service_time` the highest one verified.
///
/// The Dispatch deletes a claim without a deadline no sooner than [`MAX_CLAIM_AGE_MS`] after
/// its last entry, so there is none to miss until that long after the first attempt could have
/// been made: at the request's time, or for a period at its start if that is later, as only a
/// payment by hand goes before the start, and marks the period's record. A record without the
/// request's `accepted_at` may be of any age, since the payee alone chose its `created_at`. The
/// record of a one-time request shows by its marks whether an attempt was ever made. A claim
/// whose every attempt was opened at that time or later may be a new one.
pub(crate) fn claim_deleted_by_age(
    record: Option<&ActivityRecord>,
    request: &StoredMessage,
    period: Option<PeriodRef>,
    deadline: Option<u64>,
    view: Option<&ClaimView>,
    service_time: Option<u64>,
) -> bool {
    let (Some(record), Some(now), None) = (record, service_time, deadline) else {
        return false;
    };
    if record.shows_paid() {
        return false;
    }
    let created = request.message().created_at_ms;
    let requested = request.accepted_at().map_or(0, |at| at.min(created));
    let first_attempt = match period {
        Some(period) if !record.manual_only => period.starts_at.max(requested),
        None if !record.manual_only && record.allowance_id.is_none() => return false,
        _ => requested,
    };
    let deletable = first_attempt.saturating_add(MAX_CLAIM_AGE_MS);
    now >= deletable
        && view.is_none_or(|view| view.attempts.iter().all(|a| a.opened_at >= deletable))
}

/// What a destination would transfer, as a payment shows it to the user before paying it on
/// their explicit choice (Paykit spec 7.2 step 1): the destination, named by its payee app,
/// Payment Endpoint Identifier and a hash of its payload, never the payload itself; the
/// amount passed to the method; and the whole [`Transfer`] the payment method reported. A
/// [`Refusal::Transfer`] carries it, and a payment the user then makes anyway carries it
/// back ([`PayOptions::with_transfer_confirmed`]): the SDK chooses and asks the method
/// again, and pays a destination failing the transfer check only when it and its transfer
/// are this one, field for field.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct TransferQuote {
    /// The payee.
    pub payee: [u8; 32],
    /// The payee app whose destination it is.
    pub app_id: [u8; 16],
    /// The Payment Endpoint Identifier.
    pub endpoint_id: PaymentEndpointIdentifier,
    /// The hash of the Payment Endpoint Payload, which names it without showing it.
    pub payload_hash: [u8; 32],
    /// The amount passed to the payment method: the request's computed amount, or the
    /// amount chosen for a payment without a request. `transfer.amount` separately names
    /// what the method would actually transfer, if known.
    pub amount: PaymentAmount,
    /// What the method said it would transfer: its amount.
    pub transfer: Transfer,
}

/// The payment outcome or error and any payee apps whose public endpoints the call
/// could not use, with the reason for each (Paykit spec 4).
///
/// Returned by [`Paykit::pay_request`], [`Paykit::pay_under_allowance`], [`Paykit::pay_period`],
/// [`Paykit::pay_period_automatically`], [`Paykit::pay_period_under_allowance`]
/// and [`Paykit::pay_without_request`].
///
/// The failures come with every outcome and every error alike, so the host can tell the user
/// of each failed app, as it must of records that conflict (Dispatch wire 3.2), whatever the
/// payment did. A failure doesn't mean the payment went to another app: an app whose records
/// conflict is listed and can still be paid from the earlier record it holds (module docs of
/// [`crate::app_records`]). A payment resumed or repaired later ([`Paykit::resume_payments`],
/// [`Paykit::repair_activity_record`]) reads no public endpoints and returns its outcome
/// alone.
#[derive(Debug)]
#[non_exhaustive]
#[must_use = "a payment's outcome or error, and the failed apps to tell the user of"]
pub struct PayResult {
    /// The payment's outcome, or the error that stopped it, as a payment call returned
    /// before: `outcome?` gives the outcome.
    pub outcome: Result<PayOutcome>,
    /// The payee's apps whose public endpoints couldn't be used in this call's read, in
    /// [`PaymentMode::Public`]; empty for a call that read no public endpoints. A payment
    /// refused with [`Refusal::NoDestination`] names them in its text as well.
    pub public_failures: Vec<PublicAppFailure>,
}

/// The result of a payment.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PayOutcome {
    /// Paid: `done` written, the proof queued.
    #[non_exhaustive]
    Paid {
        /// The attempt.
        attempt_id: AttemptId,
        /// The proof's `msg_id`.
        proof_msg_id: Option<String>,
    },
    /// Paid by the method, but the wallet as a whole stopped before the outcome was
    /// recorded: the app isn't current any more, its certificate expired, the account awaits
    /// a recovery, the local store failed, another copy of the app took over, or an alarm. The
    /// journal keeps the proof and the attempt stays open, so nothing pays again.
    ///
    /// The outcome says that money moved, not what stopped the wallet. The next call that
    /// meets the stop returns it as its own error: a store failure at any call that uses the
    /// store, an alarm, a stopped app or a recovery notice at any call that asks the Dispatch,
    /// and the Dispatch's own answer at the next request, so [`Paykit::receive`] shows each
    /// that still stands: a store that failed once and works again shows nothing.
    /// Once it is lifted, a resume ([`Paykit::resume_payments`]) writes the outcome and sends
    /// the proof. An app that stays not current writes nothing more: its attempt is reconciled
    /// through the receipt or by another app (Paykit spec 7.3).
    #[non_exhaustive]
    PaidUnreported {
        /// The attempt.
        attempt_id: AttemptId,
    },
    /// Definitively not paid: `failed` written.
    #[non_exhaustive]
    Failed {
        /// The attempt.
        attempt_id: AttemptId,
        /// Why, without content. Never empty in an outcome the SDK gives.
        reason: String,
    },
    /// Nothing yet: the attempt stays open until the payment method reports (Paykit spec
    /// 7.2, "Failed means definitively not paid").
    #[non_exhaustive]
    Pending {
        /// The attempt.
        attempt_id: AttemptId,
    },
    /// The payment method's history can't tell: "may be paid", resolved only by a receipt or
    /// by the user (Paykit spec 7.2, 7.3).
    #[non_exhaustive]
    Uncertain {
        /// The attempt.
        attempt_id: AttemptId,
    },
    /// Paid by the method, but the outcome's batch didn't go through (the Dispatch didn't
    /// answer, or the write failed otherwise). The journal keeps the proof and the attempt
    /// stays open, so nothing pays again; a resume ([`Paykit::resume_payments`]) writes the
    /// outcome and sends the proof (Paykit spec 7.2 steps 3 and 4).
    #[non_exhaustive]
    PaidOutcomeUnwritten {
        /// The attempt.
        attempt_id: AttemptId,
    },
    /// Paid by the method. The journal keeps the proof and the attempt stays open while
    /// its activity update waits (Paykit spec 7.2 step 3). For an unreadable value, resume
    /// once it reads or use [`Paykit::repair_activity_record`]. When recovery shows another
    /// signed write at the held version, resume once the client accepts a matching write or
    /// a successor.
    #[non_exhaustive]
    RecordHeld {
        /// The attempt.
        attempt_id: AttemptId,
    },
    /// Paid by the method, but the outcome waits: the payer's activity record is divergent
    /// after a provider loss and the user hasn't confirmed it, and an own write over it
    /// that adds no stop waits for that (Paykit spec 6). Nothing was written; the attempt
    /// stays open, so nothing pays again, and the journal keeps the proof. Once the user
    /// confirms `record` ([`Paykit::confirm_divergent`]), a resume writes the outcome and
    /// sends the proof.
    #[non_exhaustive]
    RecordDivergent {
        /// The attempt.
        attempt_id: AttemptId,
        /// The payer's activity record.
        record: [u8; 32],
    },
    /// Over, with nothing of this call's to tell: the attempt was resolved by the user or by
    /// another app, or it finished with nothing of this call's to report. The claim and
    /// [`Paykit::payments`] say which. It is not a statement that no payment was made.
    #[non_exhaustive]
    Resolved {
        /// The attempt.
        attempt_id: AttemptId,
    },
}

impl PayOutcome {
    /// The attempt the outcome reports: every outcome names one.
    pub fn attempt_id(&self) -> AttemptId {
        match self {
            Self::Paid { attempt_id, .. }
            | Self::PaidUnreported { attempt_id, .. }
            | Self::Failed { attempt_id, .. }
            | Self::Pending { attempt_id, .. }
            | Self::Uncertain { attempt_id, .. }
            | Self::PaidOutcomeUnwritten { attempt_id, .. }
            | Self::RecordHeld { attempt_id, .. }
            | Self::RecordDivergent { attempt_id, .. }
            | Self::Resolved { attempt_id, .. } => *attempt_id,
        }
    }

    /// Whether the payment was made, as far as this outcome says. Only [`WasPaid::No`] allows
    /// another payment.
    #[must_use]
    pub fn was_paid(&self) -> WasPaid {
        match self {
            // The method reported it paid. All but the first still wait to be recorded.
            Self::Paid { .. }
            | Self::PaidUnreported { .. }
            | Self::PaidOutcomeUnwritten { .. }
            | Self::RecordHeld { .. }
            | Self::RecordDivergent { .. } => WasPaid::Yes,
            // `Resolved` also stands for an attempt that the user or another app ended as paid.
            Self::Pending { .. } | Self::Uncertain { .. } | Self::Resolved { .. } => WasPaid::Maybe,
            Self::Failed { .. } => WasPaid::No,
        }
    }
}

/// Whether a payment was made ([`PayOutcome::was_paid`]). Only [`WasPaid::No`] allows another
/// payment. There are no other answers, so a host can match each of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WasPaid {
    /// The payment method made the payment, whether or not the wallet has recorded it yet.
    Yes,
    /// The payment may have been made, or may still be made.
    Maybe,
    /// The payment was not made, and this attempt won't make it: no payment started, or the payment
    /// method or the user said that it failed.
    No,
}

/// A payment without a request (Paykit spec 8.4).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct UnrequestedPayment {
    /// The payee.
    pub payee: [u8; 32],
    /// The amount.
    pub amount: PaymentAmount,
    /// The choices.
    pub options: PayOptions,
}

impl UnrequestedPayment {
    /// A payment of `amount` to `payee`, with the default choices.
    pub fn new(payee: [u8; 32], amount: PaymentAmount) -> Self {
        Self {
            payee,
            amount,
            options: PayOptions::default(),
        }
    }

    /// The choices.
    #[must_use]
    pub fn with_options(mut self, options: PayOptions) -> Self {
        self.options = options;
        self
    }
}

/// What held a payment back at [`Paykit::pay_gate`].
pub(crate) enum Held {
    /// The Dispatch client holds attempts back (check 1): an alarm, an app that left, a
    /// recovery notice, a pause for another copy, reconcile mode or the clocks disagreeing.
    Client(ClientRefusal),
    /// The own `identity.json` isn't confirmed in the last 60 s (check 4).
    OwnIdentity(Refusal),
    /// The own `identity.json` removes this app, or names another generation or service than
    /// the attempt's (checks 5 and 6): this app writes nothing more of the attempt.
    NoWrite(Refusal),
    /// Any other check.
    Check(Refusal),
}

/// A `payment_lists` record a payment selected from, with the version of the write whose
/// content it is ([`Paykit::lists_read_of`]).
pub(crate) type ListRead = (PaymentListRecord, RecordVersion);

/// The identifiers that both the request and any funding Allowance permit.
pub(crate) fn accepted_request_endpoints(
    request: &PaymentRequest,
    allowance_endpoints: Option<&[PaymentEndpointIdentifier]>,
) -> Option<Vec<PaymentEndpointIdentifier>> {
    match &request.accepted_payment_endpoint_identifiers {
        Some(ids) => Some(
            ids.iter()
                .filter(|id| allowance_endpoints.is_none_or(|allowed| allowed.contains(id)))
                .cloned()
                .collect(),
        ),
        None => allowance_endpoints.map(<[_]>::to_vec),
    }
}

/// What one attempt needs beyond its journal entry.
pub(crate) struct Plan {
    pub(crate) entry: JournalEntry,
    pub(crate) record: ActivityTarget,
    pub(crate) carrier: Carrier,
    pub(crate) step: u64,
    /// For a list endpoint, the `payment_lists` record of its list and the version selected
    /// from: the attempt is conditioned on it, and its batch writes a single-use mark.
    pub(crate) reserve: Option<ListRead>,
    /// The record a payment without a request creates in the attempt's batch.
    pub(crate) create: Option<ActivityRecord>,
    /// The condition on the request record as the plan judged it, which the attempt's batch
    /// carries (Paykit spec 7.2 step 1); `None` for a payment without a request. Taken where
    /// the plan reads the record, never later: a rejection or a cancellation read in between
    /// would be conditioned on, and the attempt would start after it.
    pub(crate) on_record: Option<Condition>,
    pub(crate) allowance: Option<crate::executor::AllowanceReservation>,
    /// Who starts the payment: the user, or an executor (Dispatch spec 4.3).
    pub(crate) by: Initiator,
    /// The user's confirmation of a payee identity its Dispatch couldn't confirm.
    pub(crate) unconfirmed: Option<UserConfirmed>,
    /// The blocked payment the user confirmed, checked against the selected payment.
    pub(crate) blocked_confirmed: Option<BlockedPayment>,
    /// The earlier attempts whose doubt the user confirmed, as the check of the claim matched
    /// it ([`Paykit::payable_claim`]).
    pub(crate) doubt_confirmed: Vec<AttemptId>,
    /// The restore or `missed` hold the user's confirmation ends, in the attempt's batch: a
    /// call refused before it keeps the hold.
    pub(crate) end_hold: Option<crate::hold::HoldEnd>,
    /// Whether the user confirmed a provider loss's doubt about the Billing Period paid: the
    /// attempt's batch keeps that for its subscription ([`Paykit::subscription_confirmed`]).
    pub(crate) subscription_confirmed: bool,
    /// More conditions of the attempt, such as a Billing Period's `server_time_in`.
    pub(crate) conditions: Vec<Condition>,
    /// Record writes of the attempt's batch, such as a Billing Period's `attempted_periods`
    /// and `manual_only` (Paykit spec 8.2, 8.3).
    pub(crate) record_writes: Vec<(Vec<Condition>, OpKind)>,
    /// Optional per-attempt `orphan_after` override in seconds (Dispatch spec 10.2).
    pub(crate) orphan_after_s: Option<u64>,
}

/// A Payment Endpoint a payment may take: its identifier and payload, handed to the payment
/// method as a candidate ([`crate::Rail::select_endpoints`]), and what paying it needs: the
/// destination journaled, its carrier, and, for a list endpoint, the `payment_lists` record
/// and the version the attempt is conditioned on, which its batch marks for a single-use one.
pub(crate) struct Choice {
    endpoint_id: PaymentEndpointIdentifier,
    payload: PaymentEndpointPayload,
    destination: Destination,
    carrier: Carrier,
    reserve: Option<ListRead>,
}

impl Choice {
    pub(crate) fn new(
        endpoint_id: &PaymentEndpointIdentifier,
        payload: &PaymentEndpointPayload,
        destination: Destination,
        carrier: Carrier,
        reserve: Option<ListRead>,
    ) -> Self {
        Self {
            endpoint_id: endpoint_id.clone(),
            payload: payload.clone(),
            destination,
            carrier,
            reserve,
        }
    }

    /// Where the endpoint comes from, for the payment method. The journal writes a Billing
    /// Period's details as `request`, as the wire does (Paykit wire 5.3): the message that
    /// carries them tells.
    fn source(&self) -> Result<EndpointSource> {
        Ok(match self.destination.source()? {
            DestinationSource::Public => EndpointSource::Public,
            DestinationSource::List => EndpointSource::PrivatePaymentList,
            DestinationSource::Request => match &self.carrier {
                Carrier::Message(message)
                    if matches!(message.body(), Body::PaymentPeriodDetails(_)) =>
                {
                    EndpointSource::PeriodDetails
                }
                _ => EndpointSource::Request,
            },
        })
    }
}

/// A selected destination with its call argument, exact transfer evidence and kept price.
pub(crate) struct Chosen {
    pub(crate) destination: Destination,
    pub(crate) carrier: Carrier,
    pub(crate) reserve: Option<ListRead>,
    pub(crate) bound: TransferBound,
    pub(crate) payment_amount: PaymentAmount,
    pub(crate) paid: Option<PaymentAmount>,
    pub(crate) price: Option<KeptPrice>,
    /// In a preview, what the payment still needs confirmed to be made to it, as the refusals
    /// it would give (Paykit spec 8.1); empty for a payment, which is made without a question.
    pub(crate) confirmations: Vec<Refusal>,
}

/// The destinations [`Paykit::choose`] took: the one a payment is made to, or for a preview
/// every one it can be made to, in the payment method's order.
pub(crate) struct Found {
    pub(crate) first: Chosen,
    /// The rest, in order; none for a payment.
    others: Vec<Chosen>,
}

impl Found {
    fn one(first: Chosen) -> Self {
        Self {
            first,
            others: Vec::new(),
        }
    }

    /// All of them, in order.
    pub(crate) fn every(self) -> impl Iterator<Item = Chosen> {
        std::iter::once(self.first).chain(self.others)
    }

    /// The deny list holds the payee: a payment is refused unless its user `confirmed` it with
    /// the amount moved, and a preview lists that confirmation with each destination, naming
    /// its own amount, for the host to show before the user pays (Paykit spec 8.1).
    pub(crate) fn hold_blocked(
        &mut self,
        reads: Reads,
        confirmed: Option<&BlockedPayment>,
        payment: impl Fn(PaymentAmount) -> BlockedPayment,
    ) -> Result<()> {
        if reads == Reads::Writing {
            return refuse_blocked(true, payment(self.first.moved_amount()?), confirmed);
        }
        for chosen in std::iter::once(&mut self.first).chain(&mut self.others) {
            let payment = Box::new(payment(chosen.moved_amount()?));
            chosen.confirmations.push(Refusal::Blocked { payment });
        }
        Ok(())
    }
}

/// What a payment's own check makes of one candidate ([`Paykit::judge_choice`]).
enum ChoiceCheck {
    /// The payment is made to it.
    Pay(Pays),
    /// The payment is made to it only once its user confirms this rate or transfer, or
    /// accepts the subscription ([`Refusal::NotSubscribed`]).
    Asks(Refusal),
    /// The conversion terms leave it unusable, or the proof of a payment without a request
    /// can't carry what it transfers, and why.
    Unusable(&'static str),
}

/// What a payment pays to a candidate: the amount handed to the method, the rate it is priced
/// by, and the bound of its transfer.
struct Pays {
    amount: PaymentAmount,
    price: Option<KeptPrice>,
    bound: TransferBound,
}

/// This app's journal entries of one obligation, as the checks before a new attempt read them
/// ([`Paykit::earlier_attempts`]).
pub(crate) struct EarlierAttempts {
    /// Every entry of the obligation, each checked in full.
    entries: Vec<JournalEntry>,
    /// Those of them a restore left unresolved, in order.
    restored: Vec<AttemptId>,
}

/// An obligation's claim as a payment reads it, for [`Paykit::payable_claim`] to judge.
pub(crate) struct ClaimForPayment {
    /// The mark that it was SETTLED, held before the read.
    settled: Option<crate::state::SettledObligation>,
    /// The claim, and what the read of the own `identity.json` beside it came to, `None` where
    /// that wasn't asked for, or not waited for.
    read: Result<ClaimAndIdentity>,
}

/// Whether checking a payment's doubt asks the payment method about earlier attempts
/// ([`Paykit::refuse_doubtful`]).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MethodHistory {
    /// Asked, as a payment asks it: its answer may be kept.
    Ask,
    /// Asked nothing, as a preview judges it (Paykit spec 8.1, "Showing the destination").
    AsKept,
}

/// Whether a payee whose verified `identity.json` is at `generation` has reached the one `list`
/// names. A number an app signs is no evidence of the identity's generation, so a Private
/// Payment List of a higher one plays no part yet: a payer neither pays from it nor takes a
/// withdrawal from it (Paykit spec 7.2, 8.4; Paykit wire 4.13).
fn generation_reached(list: ListVersion, generation: u64) -> bool {
    list.generation() <= generation
}

impl Chosen {
    /// The amount the payment moves, excluding the method's fee, as the user is shown it
    /// before paying (Paykit spec 7.2 step 1, 8.1): a blocked payee's confirmation and a
    /// preview name it. A transfer the user confirmed whose amount the method can't say has
    /// none to show, and is refused.
    pub(crate) fn moved_amount(&self) -> Result<PaymentAmount> {
        self.paid.clone().ok_or_else(|| {
            Refusal::Destination(
                "Paykit spec 7.2 step 1: the transfer amount is unknown, so it can't be shown"
                    .into(),
            )
            .into()
        })
    }
}

/// How a payment's amount to each endpoint is computed (Paykit spec 7.2 step 1,
/// [`conversion::price`]): the amount asked, the request paid, and, under conversion terms,
/// the rates and where they come from.
pub(crate) struct Pricing<'a> {
    /// The amount asked: the request's, or the payment without a request's.
    requested: &'a PaymentAmount,
    /// The request paid; `None` for a payment without a request, which pays its own amount.
    request: Option<RequestRef>,
    period: Option<PeriodRef>,
    paid_for: PaidFor,
    rates: Rates<'a>,
    by: Initiator,
    under_allowance: bool,
    /// Whether the subscription isn't accepted yet, so its period rates are still to come.
    unanswered: bool,
}

/// The signed sources of prices for the endpoints of a payment (Paykit wire 4.4, 4.9).
enum Rates<'a> {
    None,
    Fixed(&'a [Rate]),
    /// Usable details of the selected occurrence, latest first.
    Period(Vec<&'a StoredMessage>),
}

impl<'a> Pricing<'a> {
    pub(crate) fn unrequested(amount: &'a PaymentAmount) -> Self {
        Self {
            requested: amount,
            request: None,
            period: None,
            paid_for: PaidFor::Unrequested,
            rates: Rates::None,
            by: Initiator::User,
            under_allowance: false,
            unanswered: false,
        }
    }

    pub(crate) fn of_request(
        body: &'a PaymentRequest,
        request: RequestRef,
        period: Option<PeriodRef>,
        by: Initiator,
    ) -> Self {
        let conversion = body.conversion.as_ref();
        let rates = match conversion::fixed_rates(conversion) {
            Some(rates) => Rates::Fixed(rates),
            None if conversion.is_some() => Rates::Period(Vec::new()),
            None => Rates::None,
        };
        Self {
            requested: &body.amount,
            request: Some(request),
            period,
            paid_for: if body.is_recurring() {
                PaidFor::BillingPeriod
            } else {
                PaidFor::Request
            },
            rates,
            by,
            under_allowance: false,
            unanswered: false,
        }
    }

    pub(crate) fn under_allowance(mut self) -> Self {
        self.under_allowance = true;
        self
    }

    pub(crate) fn unanswered(mut self, unanswered: bool) -> Self {
        self.unanswered = unanswered;
        self
    }

    pub(crate) fn with_period_rates(mut self, details: Vec<&'a StoredMessage>) -> Self {
        self.rates = Rates::Period(details);
        self
    }

    /// Price this endpoint and retain the exact signed details supplying its rate.
    pub(crate) fn price(
        &self,
        rail: &dyn crate::Rail,
        endpoint: &PaymentEndpointIdentifier,
        usable: impl Fn(&StoredMessage) -> bool,
    ) -> (Priced, Option<&'a StoredMessage>) {
        let (rates, source) = match &self.rates {
            Rates::None => (None, None),
            Rates::Fixed(rates) => (Some(*rates), None),
            Rates::Period(details) => {
                let selected = details
                    .iter()
                    .copied()
                    .filter(|signed| usable(signed))
                    .find_map(|signed| {
                        let Body::PaymentPeriodDetails(body) = signed.body() else {
                            return None;
                        };
                        let rates = body.rates.as_deref()?;
                        matches!(paykit_lib::rate_for_endpoint(rates, endpoint), Ok(Some(_)))
                            .then_some((rates, signed))
                    });
                match selected {
                    Some((rates, signed)) => (Some(rates), Some(signed)),
                    None => (None, None),
                }
            }
        };
        let price = conversion::price(rail, self.requested, rates, endpoint);
        if matches!(self.rates, Rates::Period(_))
            && source.is_none()
            && matches!(price, Priced::ByHand(_))
        {
            // No rate can name an endpoint without an asset segment (Paykit wire 4.4).
            let price = if self.unanswered && endpoint.asset_segment().is_some() {
                Priced::AwaitsPeriodRates
            } else {
                Priced::Unusable(conversion::NO_PERIOD_RATE)
            };
            return (price, None);
        }
        (price, source)
    }
}

/// What a payment pays to one destination, as [`Paykit::price_choice`] judges it.
enum Taken {
    /// The amount paid, and the price its user confirmed for one priced by a rate.
    Pay(PaymentAmount, Option<KeptPrice>),
    /// The amount handed to the method for a payment made only by hand
    /// ([`Priced::ByHand`]): paid only on its user's confirmation of what the method would
    /// transfer for it ([`Paykit::check_transfer`]).
    ByHand(PaymentAmount),
    /// Unusable for the payment, and why.
    Unusable(&'static str),
}

/// The payment method's answer, as [`Paykit::rail_order`] checked it: the places of the
/// candidates it pays, in its order, and the first error of one it couldn't judge, by the
/// order handed in.
struct Ordered {
    payable: Vec<usize>,
    error: Option<RailError>,
}

/// Outcome of checking Allowance spending eligibility across gathered payment candidates
/// before invoking an Executor pre-execution hook (Paykit spec 7.2, 8.3).
enum GatheredEligibility {
    Eligible,
    Limit(PaykitError),
    Error(PaykitError),
    Unusable(&'static str),
    NonePayable,
}

/// Private Payment List candidates and state gathered for destination selection or
/// pre-hook Allowance eligibility checks (Paykit spec 4, 6, 7.2, 8.4).
struct GatheredLists {
    gathered: Vec<Choice>,
    identity: Option<PeerIdentity>,
    held: Vec<([u8; 16], ListVersion)>,
    installed: Vec<([u8; 16], ListVersion)>,
    others: Vec<[u8; 16]>,
    paused_apps: Vec<[u8; 16]>,
    paused_lists: Vec<[u8; 32]>,
    paused_held_records: Vec<[u8; 32]>,
    offered: bool,
    live: bool,
    outdated: bool,
    used_up: bool,
    device_clock_behind: bool,
}

/// Why the transfer check refuses `transfer` for `amount` (Paykit spec 7.2 step 1): another
/// amount or asset, or one the method can't tell. Paykit makes no check of the fee: it is
/// the payment method's. `None` when it passes.
fn transfer_refused(transfer: &Transfer, amount: &PaymentAmount) -> Option<&'static str> {
    (transfer.amount.as_ref() != Some(amount)).then_some(
        "the destination transfers another amount or asset, or one the method can't tell",
    )
}

/// Whether `quote`, the transfer the method reports now, is the one the user confirmed,
/// `confirmed` (Paykit spec 7.2 step 1): the same destination, amount and transfer amount.
/// Amounts compare as values, whatever their spelling (Paykit wire 1.2).
fn confirms(confirmed: &TransferQuote, quote: &TransferQuote) -> bool {
    confirmed == quote
}

/// A fixed rate lasts as long as its request. A period rate needs both clocks.
fn rates_usable(
    source: &RateSource,
    selected: Option<&StoredMessage>,
    device: u64,
    service: Option<u64>,
) -> bool {
    match source {
        RateSource::Request => true,
        RateSource::PeriodDetails { msg_id } => selected.is_some_and(|details| {
            &details.message().msg_id == msg_id
                && crate::periods::rates_current(details, device, service)
        }),
    }
}

/// The amount a payment of a request that no rate prices pays now, `priced` without rates,
/// at the final payment check (Paykit spec 7.2 step 1), and whether it is made only by hand.
/// A payment made only by hand is never a first handoff of an automatic payment
/// (`automatic_first`): planning refuses it, and this check refuses it again just before
/// the call. `Err` inside holds the refusal of an endpoint unusable now.
///
/// # Errors
///
/// A corrupt store for an amount a rate prices, which no selection without rates gives.
fn unpriced_now(
    priced: Priced,
    automatic_first: bool,
) -> Result<std::result::Result<(PaymentAmount, bool), Refusal>> {
    Ok(match priced {
        Priced::Plain(now) => Ok((now, false)),
        Priced::ByHand(_) if automatic_first => Err(Refusal::UnsupportedEndpoint(
            conversion::BY_HAND_ONLY.into(),
        )),
        Priced::ByHand(now) => Ok((now, true)),
        Priced::ByRate { .. } | Priced::AwaitsPeriodRates => return Err(PaykitError::corrupt()),
        Priced::Unusable(why) => Err(Refusal::UnsupportedEndpoint(format!("{why}, now"))),
    })
}

/// The refusal of a destination whose endpoints the payment method pays none of.
fn unsupported(what: &str) -> PaykitError {
    Refusal::UnsupportedEndpoint(format!(
        "Paykit spec 7.2: the payment method pays none of {what}"
    ))
    .into()
}

impl Paykit {
    /// Refuse a payment at its start for what no read of the payment clears: an alarm, an
    /// app that left or one paused for another copy of it (Dispatch spec 3.6, 12.3), before the
    /// reads a payment makes first. A recovery notice, which those reads may clear, reconcile mode
    /// and the clocks are judged with the rest of `may_attempt` just before the attempt.
    pub(crate) fn refuse_held_back(&self) -> Result<()> {
        match self.app.may_attempt(false) {
            Err(refusal) if refused_for_good(&refusal) => Err(held_back(refusal)),
            _ => Ok(()),
        }
    }
}

/// Whether the Dispatch client refuses attempts until the user or a recovery acts: an alarm, an
/// app that left or a pause for another copy. A recovery notice may clear on the next own request,
/// and its `NotNow` on a wait.
fn refused_for_good(refusal: &ClientRefusal) -> bool {
    !matches!(
        refusal,
        ClientRefusal::NotNow(_) | ClientRefusal::RecoveryRequired { .. }
    )
}

/// What holds a request from automatic payment (Paykit spec 7.2, 8.1; Paykit wire 5.6).
#[derive(Clone, Copy, Debug)]
pub(crate) enum AutomaticHold {
    /// The deny list holds the payee.
    Blocked,
    /// The block floor holds the request, as this app holds the floor.
    Floor(crate::floor::SharedFloor),
    /// A restore's or a `missed` item's hold the user hasn't confirmed.
    Restore,
    /// A pause that blocks automatic payment.
    Paused,
}

impl AutomaticHold {
    /// The user answers a block, a floor known to hold the request, a hold or a pause: by an
    /// unblock, a confirmation or a payment by hand. A floor not known waits for a read of
    /// it.
    pub(crate) fn refusal(self) -> Refusal {
        match self {
            // A floor not read yet: a later read tells it. One that is gone is no wait: the
            // request is paid by hand, as under any hold below.
            Self::Floor(crate::floor::SharedFloor::Unknown(crate::floor::FloorUnknown::Unread)) => {
                Refusal::NotNow(crate::NotNowReason::ReadAgain(
                    "this request is held from automatic payment while the block floor isn't \
                     known",
                ))
            }
            // Rewritten at the next receive of an app holding `paykit_pay` (Paykit wire 5.6,
            // Rewriting the floor).
            Self::Floor(crate::floor::SharedFloor::Rewrite(_)) => {
                Refusal::NotNow(crate::NotNowReason::ReadAgain(
                    "this request is held from automatic payment until the block floor is \
                     rewritten",
                ))
            }
            Self::Blocked
            | Self::Floor(
                crate::floor::SharedFloor::Known(_)
                | crate::floor::SharedFloor::Unknown(crate::floor::FloorUnknown::Gone),
            )
            | Self::Restore
            | Self::Paused => Refusal::HeldForUser(crate::HeldForUserReason::HeldFromAutomatic),
        }
    }
}

/// What a first handoff does with what held it at the pay gate.
enum FirstHold {
    /// Returned as it is: nothing is paid and the attempt stays `Attempted`, known
    /// unsubmitted, for a resume to write it `failed` once the client lets it write.
    Return(PaykitError),
    /// The attempt is written `failed` for this refusal ([`Paykit::fail_attempt`]).
    Fail(Refusal),
}

fn first_handoff_hold(held: Held) -> FirstHold {
    match held {
        // Writes still go on in reconcile mode and with the clocks apart: the attempt is
        // closed, so a later payment of the obligation isn't held behind it.
        Held::Client(refusal @ ClientRefusal::NotNow(_)) => {
            FirstHold::Fail(attempt_not_now(&refusal))
        }
        Held::Client(refusal) => FirstHold::Return(held_back(refusal)),
        Held::NoWrite(refusal) => FirstHold::Return(refusal.into()),
        Held::OwnIdentity(refusal) | Held::Check(refusal) => FirstHold::Fail(refusal),
    }
}

/// The payee app a request's payment that isn't to its own endpoints selects: the one it
/// requires, else `list_app`. A `list_app` naming another app than the one the request
/// requires is the caller's mistake, never paid to either (Paykit spec 8.1, 8.4).
pub(crate) fn selected_app(
    destination: &RequestDestination,
    options: &PayOptions,
) -> Result<Option<[u8; 16]>> {
    match destination {
        RequestDestination::RequiredApp(app) => match options.list_app {
            Some(chosen) if chosen != *app => Err(Refusal::Usage(
                "Paykit spec 8.1: list_app names another app than the one the request requires"
                    .into(),
            )
            .into()),
            _ => Ok(Some(*app)),
        },
        _ => Ok(options.list_app),
    }
}

/// The outcome of a repeat the pay gate held, its first handoff made: never paid now.
fn repeat_hold(held: Held, attempt_id: AttemptId) -> Result<PayOutcome> {
    match held {
        // No payment of this app goes on without its own identity.json confirmed.
        Held::OwnIdentity(refusal) => Err(refusal.into()),
        // What may pass later: reconcile mode or the clocks, the payee's identity.json not
        // confirmed yet, or the payer pass a reconcile owes since a restore, which a repeat
        // waits for (Paykit spec 7.3).
        Held::Client(ClientRefusal::NotNow(_))
        | Held::Check(
            Refusal::NotNow(_)
            | Refusal::RecoveryNeeded(crate::RecoveryReason::PayerPassOwed)
            | Refusal::IdentityUnavailable(_)
            | Refusal::IdentityUnconfirmed,
        ) => Ok(PayOutcome::Pending { attempt_id }),
        // An alarm, an app that left, a recovery notice or a pause: returned, so
        // the caller recovers rather than waits.
        Held::Client(refusal) => Err(held_back(refusal)),
        // A destination refused, an attempt the claim or the identity no longer backs: "may
        // be paid", for a receipt or the user.
        Held::NoWrite(_) | Held::Check(_) => Ok(PayOutcome::Uncertain { attempt_id }),
    }
}

/// Whether `error` stops the wallet as a whole: an alarm, the local store failing, the
/// Dispatch client's word that the app stopped, left, is gone or paused because another copy
/// of it took over, or holds a recovery notice, or the Dispatch's answer that the app is no
/// longer current, that its certificate expired, or that the account awaits a recovery
/// (Dispatch spec 3.6, 8.2, 12.2, 12.3, 12.4, Dispatch wire 7.6).
/// A resume ends at it at once and returns it: nothing more is written, looked up or
/// pruned.
pub(crate) fn stops_resume(error: &PaykitError) -> bool {
    use pubky_dispatch_core::http::ErrorCode as E;
    let client = match error {
        PaykitError::Client(client) => client,
        PaykitError::Refused(Refusal::AppRemoved) => return true,
        _ => return false,
    };
    if matches!(
        error.code(),
        Some(E::NotCurrent | E::CertExpired | E::RecoveryRequired)
    ) {
        return true;
    }
    matches!(
        client.unkept(),
        AppError::Alarm(_)
            | AppError::Store(_)
            | AppError::Protocol(_)
            | AppError::Refused(
                ClientRefusal::Stopped
                    | ClientRefusal::Left
                    | ClientRefusal::Gone
                    | ClientRefusal::RecoveryRequired { .. }
                    | ClientRefusal::Paused
            )
    )
}

/// The one rule for a failure a step meets after work it can't take back, which the step
/// otherwise reports as its own outcome, best effort: a wallet-wide stop ([`stops_resume`])
/// is returned, so nothing more is written, looked up or pruned; anything else is the step's
/// own uncertainty, left to the outcome it reports and to a later resume.
pub(crate) fn unless_stop(error: impl Into<PaykitError>) -> Result<()> {
    let error = error.into();
    if stops_resume(&error) {
        return Err(error);
    }
    Ok(())
}

/// Whether a read of the own `identity.json` confirmed the copy held. `Missing`, `Older` and
/// `Unavailable` confirm nothing. An error is more than an unreadable Homeserver: a copy that
/// doesn't verify, a store that fails, or an alarm, such as the own identity.json equivocating
/// (Dispatch wire 3.3); a wallet-wide stop is returned as it is ([`unless_stop`]), and any
/// other failure refuses (Paykit spec 4).
fn own_identity_confirms(
    refreshed: std::result::Result<IdentityRefresh, AppError>,
) -> Result<std::result::Result<bool, Refusal>> {
    match refreshed {
        Ok(read) => Ok(Ok(read.confirmed_at().is_some())),
        Err(error) => {
            let why = format!("Paykit spec 4: the own identity.json can't be read again: {error}");
            unless_stop(error)?;
            Ok(Err(Refusal::IdentityUnavailable(why)))
        }
    }
}

/// What a payment call answers when it fails with `error` after it called the payment method:
/// never an error that would read as "not paid" for money that moved or may have (Paykit spec
/// 7.2, "Failed means definitively not paid"). `entry` is the call's own, `held` the same one
/// as the journal holds it now, `None` where it can't be read. A resume goes by the journal,
/// so a failure the call couldn't journal counts for nothing. `doubted` where the wallet saw,
/// or may have seen, the payment made or running ([`Paykit::failure_in_doubt`]).
///
/// - Either holds the method's proof: [`PayOutcome::PaidUnreported`]. Only a wallet-wide stop
///   leaves an error then, as the report takes any other failure as
///   [`PayOutcome::PaidOutcomeUnwritten`] ([`unless_stop`]).
/// - Either is still `Paying`, the journal can't be read, or the failure is `doubted`:
///   [`PayOutcome::Pending`]. The attempt stays open, and a resume settles it.
/// - Otherwise the journal holds the method's refusal or failure, and the call learned
///   nothing else: nothing was paid, and the error stands.
///
/// The host learns of the stop at its next call ([`PayOutcome::PaidUnreported`]).
fn told_of_a_failed_call(
    entry: &JournalEntry,
    held: Option<&JournalEntry>,
    doubted: bool,
    error: PaykitError,
) -> Result<PayOutcome> {
    let attempt_id = entry.attempt()?;
    let either = |of: fn(&JournalEntry) -> bool| of(entry) || held.is_some_and(of);
    if either(|entry| entry.rail_proof.is_some()) {
        Ok(PayOutcome::PaidUnreported { attempt_id })
    } else if doubted || held.is_none() || either(|entry| entry.stage == Stage::Paying) {
        Ok(PayOutcome::Pending { attempt_id })
    } else {
        Err(error)
    }
}

/// [`unless_stop`] for a failure that may come from another identity's Dispatch, such as a
/// lookup of a payee: only a stop of this app's own state counts there, an alarm, a store
/// failure or the Dispatch client's refusal. A service answer in it may be about the other
/// identity's account, never this wallet's.
pub(crate) fn unless_local_stop(error: impl Into<PaykitError>) -> Result<()> {
    let error = error.into();
    if error.code().is_none() && stops_resume(&error) {
        return Err(error);
    }
    Ok(())
}

/// Whether a failure of one entry's step is a wait, which may pass at a later resume with no
/// one acting. A wallet-wide stop is never one ([`stops_resume`]). Of the Dispatch client's
/// failures, [`client_waits`] decides; of this SDK's own: the own Dispatch or `identity.json`
/// unavailable for now (Paykit spec 4, 8.4), a conflict a later resume reads again, and the
/// payment method's history unreachable for now (Paykit spec 7.2).
///
/// The resume leaves such an entry for the next one and reports it as its outcome, but for
/// the Dispatch client's refusal for now ([`left_for_next_resume`]). Any other
/// failure of one entry, which a later resume would meet again until the user or the host
/// acts, also leaves only that entry, and the call returns it once every entry is visited,
/// so the caller learns the reason rather than seeing the entry pending at every resume.
pub(crate) fn entry_waits(error: &PaykitError) -> bool {
    if stops_resume(error) {
        return false;
    }
    match error {
        PaykitError::Client(client) => client_waits(client),
        PaykitError::Refused(refusal) => refusal_waits(refusal),
        PaykitError::Conflict(_) | PaykitError::Rail(RailError::Unavailable(_)) => true,
        PaykitError::Rail(RailError::Refused(_) | RailError::InvalidSelection(_))
        | PaykitError::SettlementNoticeUnavailable { .. }
        | PaykitError::PublicEndpointChangePending(_)
        | PaykitError::MaybeSent(_)
        | PaykitError::Lib(_)
        | PaykitError::Homeserver(_) => false,
    }
}

/// Whether a refusal of this SDK's own is a wait: the Dispatch or the wallet's own
/// `identity.json` not answering now, and `NotNow`, every reason of which clears with no one
/// acting. Every other refusal waits for the user, the host or the counterparty, or is final.
fn refusal_waits(refusal: &Refusal) -> bool {
    match refusal {
        Refusal::DispatchUnavailable(_) | Refusal::IdentityUnavailable(_) | Refusal::NotNow(_) => {
            true
        }
        Refusal::NotFound
        | Refusal::ScopeMissing(_)
        | Refusal::Label(_)
        | Refusal::Rejected
        | Refusal::HeldAfterRestore { .. }
        | Refusal::Cancelled
        | Refusal::AllowanceEnded
        | Refusal::AllowanceConflicted
        | Refusal::AllowanceConfirmationNeeded { .. }
        | Refusal::AlreadyPaid
        | Refusal::BeingHandledByOtherWallet
        | Refusal::MayBePaid { .. }
        | Refusal::LossChanged { .. }
        | Refusal::DeadlinePassed
        | Refusal::Recurring
        | Refusal::MaybeCredited
        | Refusal::PaymentTimeOutside { .. }
        | Refusal::SettlementBucketFull { .. }
        | Refusal::Subscribed
        | Refusal::AlreadyAccepted
        | Refusal::NotSubscribed
        | Refusal::PeriodNotStarted
        | Refusal::ManualOnly
        | Refusal::NotAutomatic(_)
        | Refusal::AttemptedPeriodsFull
        | Refusal::Destination(_)
        | Refusal::AttemptFailed(_)
        | Refusal::NoDestination(_)
        | Refusal::UnsupportedEndpoint(_)
        | Refusal::NoPrivateLists
        | Refusal::EndpointReused { .. }
        | Refusal::WaitingForList { .. }
        | Refusal::ListDeliveryUnknown(_)
        | Refusal::Transfer { .. }
        | Refusal::PricedByRate { .. }
        | Refusal::IdentityUnconfirmed
        | Refusal::PaymentInProgress
        | Refusal::NotCurrent(_)
        | Refusal::AppRemoved
        | Refusal::HeldForUser(_)
        | Refusal::RecoveryNeeded(_)
        | Refusal::Usage(_)
        | Refusal::MessageTooLarge { .. }
        | Refusal::RecordHeld(_)
        | Refusal::Blocked { .. }
        | Refusal::Divergent { .. } => false,
    }
}

/// Whether a failure met after work a step can't take back (a payment made, an outcome
/// written) is judged by the resume's table rather than taken as best effort: the Dispatch
/// client's, which [`client_waits`] classifies exactly. This SDK's own refusals stay best
/// effort there, as before.
fn judged_at_resume(error: &PaykitError) -> bool {
    matches!(error, PaykitError::Client(_))
}

/// Whether a failure of the pinned Dispatch client is temporary by its own documentation: the
/// same call may pass later with no one acting. Kept and ahead batches are judged by the
/// failure inside them. The waits:
/// - a batch retired before its first handoff, nothing of it applied (`ExpiredUnsent`);
/// - the network, as the transport says ([`transport_waits`]);
/// - the account-erasure check still waiting (`NotAnsweringAsAccount`, Dispatch spec 12.7);
/// - an answer whose signature doesn't verify with a `5xx` status, as from a proxy in front
///   of the service, nothing of it used (Dispatch wire 7.1);
/// - a `429` given before the body was read, final for nothing (Dispatch wire 7.1), and a
///   signed public read whose time is outside the reader's window, which a fresh read
///   replaces;
/// - a Dispatch answer whose Retry column (Dispatch spec 6.4) lets the same request pass as it
///   is, after `Retry-After`, with a new timestamp or after a fresh read;
/// - a Dispatch answer with a code the pinned client doesn't know, where its status asks for a
///   later try (Dispatch wire 7.6);
/// - a write behind batches the client keeps.
///
/// A failure inside a kept or ahead batch (`Kept`, `Ahead`) is judged as the same failure
/// bare: the client keeps a batch after failures that need the host too.
///
/// No wait: a Dispatch answer that needs a key bundle, a new signature or seal, the sender's
/// `identity.json`, another service or a freed quota first, or none passes; one with an unknown
/// code under any other status; an answer that doesn't verify otherwise, or that doesn't read; a head or proof that doesn't verify,
/// which the client handles as a rollback; a refused origin, an answer too large, a request
/// that can't be built; a body over its cap, no pinned
/// key, a client usage error; data that doesn't verify or read; a display read the host owes
/// (`DisplayReadPending`); and the client's refusals but for two. Its refusal for now
/// (`NotNow`) and a batch behind kept ones are waits: the refusal that waits for the user, of
/// an attempt in reconcile mode, is [`may_not_attempt`]'s before anything is written, and it
/// is no wait. A resume still returns the client's refusal for now ([`left_for_next_resume`]). A
/// wallet-wide stop is decided first ([`stops_resume`]): the store, the protocol's store, an
/// alarm, and the client's word that the app stopped, left, is gone, is paused or holds a
/// recovery notice (its own `OwnRecoveryRequired` included, which the client turns into one).
pub(crate) fn client_waits(error: &AppError) -> bool {
    use pubky_dispatch_client::error::ClientError as C;
    use pubky_dispatch_core::http::Retry;
    // A kept or ahead batch is judged by the failure inside it, by the same table: the
    // client keeps one the host's own transport refused too, which no resend clears.
    match error.unkept() {
        AppError::ExpiredUnsent | AppError::NotAnsweringAsAccount { .. } => true,
        AppError::Transport(transport) | AppError::Dispatch(C::Transport(transport)) => {
            transport_waits(transport)
        }
        AppError::Dispatch(dispatch) => match dispatch {
            C::Dispatch { code, .. } => matches!(
                code.retry(),
                Retry::Yes | Retry::AfterRetryAfter | Retry::WithNewTimestamp | Retry::AfterReread
            ),
            C::UnknownCode { .. } => dispatch.retry().is_some(),
            C::BadServiceSignature { status } => *status >= 500,
            // Before the body was read only a `429` passes by itself: a `413` or a `404` comes
            // again for the same bytes.
            C::BodyUnread { code, .. } => code.retry() == Retry::AfterRetryAfter,
            C::StaleAnswer { .. } => true,
            C::DisplayReadPending
            | C::OwnRecoveryRequired { .. }
            | C::Chain(_)
            | C::InvalidResponse(_)
            | C::Core(_)
            | C::Usage(_)
            | C::BodyOverCap { .. }
            | C::Unpinned => false,
            // Open to new variants (`#[non_exhaustive]`): every variant of the pinned client is
            // named above, and one a later pin adds is no wait until it is classified here.
            _ => false,
        },
        AppError::Refused(ClientRefusal::KeptBatchesAhead(_) | ClientRefusal::NotNow(_)) => true,
        AppError::Refused(_)
        | AppError::Store(_)
        | AppError::Protocol(_)
        | AppError::InvalidData(_)
        | AppError::Alarm(_) => false,
        // `unkept` took the failure out of either: none is left here.
        AppError::Kept { .. } | AppError::Ahead { .. } => false,
        // The client's error is open to new variants (`#[non_exhaustive]`), so the compiler
        // asks for this arm: every variant of the pinned client is named above, and one a
        // later pin adds is no wait until it is classified here.
        _ => false,
    }
}

/// Whether a transport failure is the network's, which the client sends again with the same
/// bytes: no connection, a timeout, or another failure of the transport; and a signed header that can't be read,
/// which the client takes as an answer whose signature doesn't verify, under a `5xx` status.
/// No first handoff at all, which a host transport without that facility gives every time,
/// a guarded first send past its deadline, which is never released,
/// an origin the client may not connect to, an answer larger than the transport takes and a
/// request that can't be built are no waits.
fn transport_waits(error: &pubky_dispatch_client::error::TransportError) -> bool {
    use pubky_dispatch_client::error::TransportError as T;
    match error {
        T::Connect(_) | T::Timeout | T::Other(_) => true,
        // Taken as an answer whose signature doesn't verify: a wait under a `5xx` status, as
        // [`client_waits`] judges one.
        T::UnreadableSignedHeader { status } => *status >= 500,
        // A host transport without a first-handoff facility gives it every time.
        // A guarded first send past its deadline is never released.
        T::FirstSendUnavailable
        | T::FirstSendExpired
        | T::Refused(_)
        | T::TooLarge(_)
        | T::InvalidRequest(_) => false,
        // Open to new variants (`#[non_exhaustive]`): every variant of the pinned client is
        // named above, and one a later pin adds is no wait until it is classified here.
        _ => false,
    }
}

/// The error of a read that failed: [`Refusal::DispatchUnavailable`] where no answer of the
/// Dispatch came and the next try may get one, that is a failure of the network
/// ([`transport_waits`]) or an answer with a `5xx` status that isn't signed by the service, as
/// from a proxy in front of it (Dispatch wire 7.1). As the client's own errors both read as a
/// call that may have taken effect, and a read has no effect to be unsure of. Any other
/// failure stays as it is: an answer of the Dispatch keeps its code and the time it asks for,
/// and one that comes again until someone acts, such as a refused origin, says so.
pub(crate) fn failed_read(error: AppError) -> PaykitError {
    use pubky_dispatch_client::error::ClientError as C;
    let unanswered = match &error {
        AppError::Transport(transport) | AppError::Dispatch(C::Transport(transport)) => {
            transport_waits(transport)
        }
        AppError::Dispatch(C::BadServiceSignature { status }) => *status >= 500,
        _ => false,
    };
    if unanswered {
        Refusal::DispatchUnavailable(error.to_string()).into()
    } else {
        error.into()
    }
}

/// The reason of a failed outcome written after the payment method reported a failure.
const METHOD_FAILED: &str = "the payment method reported a failure";
/// The reason of a failed outcome written for an attempt no payment started for.
const NO_PAYMENT_STARTED: &str = "Paykit spec 7.2: no payment started";

/// The reason returned for an attempt the host or its provider ended before any payment started:
/// the `given` one, and for an empty one the text the kept outcome has. A `Failed` with an empty
/// reason is never kept ([`crate::outcomes::StoredOutcome::check`]), so none is returned either.
fn reason_or_kept(given: String) -> String {
    if given.is_empty() {
        NO_PAYMENT_STARTED.to_owned()
    } else {
        given
    }
}

/// The reason of a failed outcome for an attempt its user resolved as failed.
const USER_FAILED: &str = "the user resolved it as failed";

/// What a resume gathered at the entries' turns that the journal doesn't hold when the call
/// ends ([`resume_outcomes`]): what a step told of an entry it left open that says more than
/// its stage does, that the method's history can't tell, that the app isn't current, or
/// that the payer's record holds the outcome back.
#[derive(Default)]
struct Turns {
    open: HashMap<AttemptId, PayOutcome>,
}

/// What a failure kept at a resume failed at, so the call returns it only while that work
/// is still to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Work {
    /// An entry's own step.
    Step,
    /// Placing an acceptance owed.
    Acceptance,
    /// The recheck's lookup of a failure the method reported.
    Recheck,
}

/// A failure a resume met short of a wallet-wide stop, judged once the call's work is done.
struct Pending {
    error: PaykitError,
    /// The attempt and its claim, where the failure is one entry's.
    attempt: Option<(AttemptId, [u8; 32])>,
    work: Work,
}

impl Turns {
    /// Keep what a step told, where it says more of an open entry than its stage does.
    fn tell(&mut self, outcome: PayOutcome) {
        match outcome {
            PayOutcome::Uncertain { .. }
            | PayOutcome::PaidUnreported { .. }
            | PayOutcome::RecordHeld { .. }
            | PayOutcome::RecordDivergent { .. } => {
                self.open.insert(outcome.attempt_id(), outcome);
            }
            // What the journal holds when the call ends says these: nothing to keep.
            PayOutcome::Paid { .. }
            | PayOutcome::Failed { .. }
            | PayOutcome::Pending { .. }
            | PayOutcome::PaidOutcomeUnwritten { .. }
            | PayOutcome::Resolved { .. } => {}
        }
    }
}

/// A journal entry at its turn in a step of a resume ([`Paykit::at_its_turn`]).
enum Turn {
    /// Of a payment that is over, only looked at: how it stands.
    Over(EntryFacts),
    /// With work left, read in full.
    Open(Box<JournalEntry>),
}

/// What a resume's result reads of one journal entry ([`resume_outcomes`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EntryFacts {
    attempt_id: AttemptId,
    stage: Stage,
    /// The method's proof is held.
    proof: bool,
    proof_msg_id: Option<String>,
    /// The method said the payment failed ([`AttemptFacts::method_failed`]).
    method_failed: bool,
    /// The recheck still asks the method's history about it.
    ask_again: bool,
    failed_before_call: bool,
    user_resolved: Option<crate::journal::UserResolution>,
}

impl EntryFacts {
    /// The facts of the entry of `attempt_id`, read through the method's word, `facts`.
    pub(crate) fn of(attempt_id: AttemptId, entry: &JournalEntry, facts: &AttemptFacts) -> Self {
        Self {
            attempt_id,
            stage: entry.stage,
            proof: entry.rail_proof.is_some(),
            proof_msg_id: entry.proof_msg_id.clone(),
            method_failed: facts.method_failed || entry.failed_by_method,
            ask_again: entry.failed_by_method || entry.ask_method,
            failed_before_call: entry.failed_before_call,
            user_resolved: entry.user_resolved,
        }
    }

    /// The facts of every entry of `journal`, in its order.
    fn all(journal: &[state::ListedEntry]) -> Vec<Self> {
        journal.iter().map(state::ListedEntry::standing).collect()
    }

    /// Whether the entry still has work a resume does, as [`JournalEntry::open`].
    fn open(&self) -> bool {
        !matches!(
            self.stage,
            Stage::AcceptanceOwed | Stage::Finished | Stage::Abandoned
        )
    }
}

/// What a resume returns (Paykit spec 7.2 steps 3 and 4): one function of the journal as
/// the call found it (`before`), the journal as the call leaves it (`after`), and what the
/// entries' turns gathered that the journal doesn't hold (`turns`). Nothing a step told
/// while the call ran is returned as it was told: a write kept at one step may go through
/// at another, and a batch kept from before the call may replace any entry when it is sent.
///
/// Each entry is reported at most once, in the journal's order:
///
/// - **still open:** its open form ([`open_outcome`]);
/// - **found open and left over**, whichever step or kept batch ended it: exactly one
///   outcome, read from the entry ([`over_outcome`]); only an entry abandoned before its
///   attempt reached the claim reports none, having no attempt to report;
/// - **already over when the call began:** nothing, unless the call found its payment made
///   after all, which it reports paid.
fn resume_outcomes(before: &[EntryFacts], after: &[EntryFacts], turns: &Turns) -> Vec<PayOutcome> {
    let mut out = Vec::new();
    for now in after {
        let was = before.iter().find(|was| was.attempt_id == now.attempt_id);
        let outcome = if now.open() {
            // Open, or opened again by a payment found made after its failure was written.
            Some(open_outcome(now, turns))
        } else if was.is_some_and(|was| !was.open()) {
            let gained = now.proof && was.is_some_and(|was| !was.proof);
            gained.then(|| PayOutcome::Paid {
                attempt_id: now.attempt_id,
                proof_msg_id: now.proof_msg_id.clone(),
            })
        } else {
            over_outcome(now)
        };
        out.extend(outcome);
    }
    out
}

/// The open form of an entry still open: with the method's proof, paid and unwritten, or
/// what its step told of the write that waits (the app not current, the record held or
/// divergent); without one, pending, or uncertain where its step found the method's history
/// can't tell.
fn open_outcome(now: &EntryFacts, turns: &Turns) -> PayOutcome {
    let attempt_id = now.attempt_id;
    let told = turns.open.get(&attempt_id);
    if now.proof {
        match told {
            Some(
                told @ (PayOutcome::PaidUnreported { .. }
                | PayOutcome::RecordHeld { .. }
                | PayOutcome::RecordDivergent { .. }),
            ) => told.clone(),
            // Nothing told, or a doubt told before the proof came: paid and unwritten.
            None
            | Some(
                PayOutcome::Uncertain { .. }
                | PayOutcome::Paid { .. }
                | PayOutcome::Failed { .. }
                | PayOutcome::Pending { .. }
                | PayOutcome::PaidOutcomeUnwritten { .. }
                | PayOutcome::Resolved { .. },
            ) => PayOutcome::PaidOutcomeUnwritten { attempt_id },
        }
    } else {
        match told {
            Some(told @ PayOutcome::Uncertain { .. }) => told.clone(),
            // Nothing told, or a wait told of a write for a proof the entry no longer
            // holds: pending.
            None
            | Some(
                PayOutcome::PaidUnreported { .. }
                | PayOutcome::RecordHeld { .. }
                | PayOutcome::RecordDivergent { .. }
                | PayOutcome::Paid { .. }
                | PayOutcome::Failed { .. }
                | PayOutcome::Pending { .. }
                | PayOutcome::PaidOutcomeUnwritten { .. }
                | PayOutcome::Resolved { .. },
            ) => PayOutcome::Pending { attempt_id },
        }
    }
}

fn failure_past(work: Work, entry: &EntryFacts) -> bool {
    match work {
        Work::Step => !entry.open(),
        Work::Acceptance => matches!(entry.stage, Stage::Finished | Stage::Abandoned),
        Work::Recheck => !entry.ask_again,
    }
}

/// The one outcome of an entry over, `None` only for one abandoned before
/// its attempt reached the claim. Read from the entry, in this order:
///
/// 1. the method's proof: paid, whatever else the entry says;
/// 2. an acceptance still owed, which only a payment `done` says was made owes, and the
///    user's resolution ([`JournalEntry::user_resolved`]): [`PayOutcome::Resolved`] when
///    the user said `done` or `unknown` (never a failure the user didn't state), and failed
///    where the user said so, with the method's failure as the reason when both the method
///    and the user said it failed;
/// 3. the method's word that the payment failed ([`AttemptFacts::method_failed`]): failed,
///    as the method reported (also the reason when both the method and the user said it
///    failed);
/// 4. this app's own `failed` written on the claim while the attempt was before the
///    method's call, or the method's refusal of a first call
///    ([`JournalEntry::failed_before_call`]): failed, no payment started. The
///    mark is in the journal copy that write's batch carries, so it is there only once the
///    write applied, and only where the claim this call read didn't show the attempt
///    otherwise ended; a write that didn't go through leaves the entry open, and it is
///    reported pending;
/// 5. anything else: [`PayOutcome::Resolved`]. An entry finished with no such evidence, as
///    one another own app resolved on the claim, is never reported failed: a failure is
///    reported only on positive evidence that no payment was made (Paykit spec 7.2, 8.4).
fn over_outcome(now: &EntryFacts) -> Option<PayOutcome> {
    use crate::journal::UserResolution;
    let attempt_id = now.attempt_id;
    let failed = |reason: &str| PayOutcome::Failed {
        attempt_id,
        reason: reason.into(),
    };
    if now.proof {
        return Some(PayOutcome::Paid {
            attempt_id,
            proof_msg_id: now.proof_msg_id.clone(),
        });
    }
    if now.stage == Stage::Abandoned {
        return None;
    }
    // An acceptance is owed only for a payment `done` says was made: never a failure.
    if now.stage == Stage::AcceptanceOwed {
        return Some(PayOutcome::Resolved { attempt_id });
    }
    // The user's word that it was paid, or may have been, outlasts the method's failure; where
    // both the method and the user said it failed, the method's word is the reason.
    Some(match now.user_resolved {
        Some(UserResolution::Done | UserResolution::Unknown) => PayOutcome::Resolved { attempt_id },
        Some(UserResolution::Failed) | None if now.method_failed => failed(METHOD_FAILED),
        Some(UserResolution::Failed) => failed(USER_FAILED),
        None if now.failed_before_call => failed(NO_PAYMENT_STARTED),
        None => PayOutcome::Resolved { attempt_id },
    })
}

/// How what a resume returned disagrees with the journals it was computed from, `None` when
/// it agrees. Written apart from [`resume_outcomes`], as the rule that function must keep:
///
/// - no attempt is reported twice, and every outcome names an entry the journal holds;
/// - no entry the call found is gone before its end, and none lost a proof it held;
/// - an entry still open is reported once, in an open form that agrees with its proof;
/// - an entry the call found open and leaves over is reported exactly once: paid with a
///   proof, resolved without one, failed only without a proof and on evidence that no
///   payment was made (the method's word, this app's failure before the call, or the
///   user's), never for an entry the user resolved as paid or unknown; one abandoned is not
///   reported;
/// - an entry already over when the call began is reported only when it gained a proof.
#[cfg(any(test, feature = "test-support"))]
fn resume_disagreement(
    before: &[EntryFacts],
    after: &[EntryFacts],
    out: &[PayOutcome],
) -> Option<String> {
    use crate::journal::UserResolution;
    let mut reported: HashMap<AttemptId, &PayOutcome> = HashMap::new();
    for outcome in out {
        if reported.insert(outcome.attempt_id(), outcome).is_some() {
            return Some(format!("{:?} is reported twice", outcome.attempt_id()));
        }
    }
    for was in before {
        if !after.iter().any(|now| now.attempt_id == was.attempt_id) {
            return Some(format!("{:?} is gone from the journal", was.attempt_id));
        }
    }
    for now in after {
        let attempt_id = now.attempt_id;
        let was = before.iter().find(|was| was.attempt_id == attempt_id);
        if !now.proof && was.is_some_and(|was| was.proof) {
            return Some(format!("{attempt_id:?} lost its proof"));
        }
        let outcome = reported.remove(&attempt_id);
        let agrees = if now.open() {
            match outcome {
                Some(
                    PayOutcome::PaidOutcomeUnwritten { .. }
                    | PayOutcome::PaidUnreported { .. }
                    | PayOutcome::RecordHeld { .. }
                    | PayOutcome::RecordDivergent { .. },
                ) => now.proof,
                Some(PayOutcome::Pending { .. } | PayOutcome::Uncertain { .. }) => !now.proof,
                Some(
                    PayOutcome::Paid { .. }
                    | PayOutcome::Failed { .. }
                    | PayOutcome::Resolved { .. },
                )
                | None => false,
            }
        } else if was.is_some_and(|was| !was.open()) {
            let gained = now.proof && was.is_some_and(|was| !was.proof);
            match outcome {
                Some(PayOutcome::Paid { .. }) => gained,
                None => !gained,
                Some(_) => false,
            }
        } else if now.stage == Stage::Abandoned && !now.proof {
            outcome.is_none()
        } else {
            match outcome {
                Some(PayOutcome::Paid { .. }) => now.proof,
                Some(PayOutcome::Failed { .. }) => {
                    !now.proof
                        && now.stage == Stage::Finished
                        && match now.user_resolved {
                            Some(UserResolution::Failed) => true,
                            Some(UserResolution::Done | UserResolution::Unknown) => false,
                            None => now.method_failed || now.failed_before_call,
                        }
                }
                Some(PayOutcome::Resolved { .. }) => !now.proof,
                Some(
                    PayOutcome::Pending { .. }
                    | PayOutcome::Uncertain { .. }
                    | PayOutcome::PaidOutcomeUnwritten { .. }
                    | PayOutcome::PaidUnreported { .. }
                    | PayOutcome::RecordHeld { .. }
                    | PayOutcome::RecordDivergent { .. },
                )
                | None => false,
            }
        };
        if !agrees {
            return Some(format!(
                "{attempt_id:?} is reported {outcome:?}; its entry was {:?} and is {:?}, proof \
                 {}, resolved by the user {:?}",
                was.map(|was| was.stage),
                now.stage,
                now.proof,
                now.user_resolved
            ));
        }
    }
    reported
        .keys()
        .next()
        .map(|attempt_id| format!("{attempt_id:?} is reported and not in the journal"))
}

/// The wallet-wide stop a read of this app's own record carries in the reason it kept the
/// earlier copy: the Dispatch refusing the read with an answer [`stops_resume`] counts, which
/// the read keeps as its code. `None` for any other reason.
pub(crate) fn kept_read_stop(
    reason: &pubky_dispatch_client::app::KeptReason,
) -> Option<PaykitError> {
    let pubky_dispatch_client::app::KeptReason::DispatchRefused { code } = reason else {
        return None;
    };
    let error = PaykitError::Client(AppError::Dispatch(
        pubky_dispatch_client::error::ClientError::Dispatch {
            status: code.status(),
            code: *code,
            message: "the Dispatch refused the record's read".into(),
            current: serde_json::Value::Null,
            known_version: None,
            retry_after: None,
            head_present: false,
        },
    ));
    stops_resume(&error).then_some(error)
}

/// The Dispatch client's refusal of an attempt (Dispatch spec 3.6, 10.1, 12.3, 12.4), carried as
/// the client reports it: an alarm, an app that left or a recovery notice is not a wait, and
/// the caller tells them apart by the refusal.
pub(crate) fn held_back(refusal: ClientRefusal) -> PaykitError {
    PaykitError::Client(AppError::Refused(refusal))
}

/// The Dispatch client's refusal for now of an attempt: reconcile mode, a display read still
/// open, or for an automatic attempt the clocks apart (Dispatch spec 10.1, 12.4). It waits for
/// the user or the host, not for time.
fn attempt_not_now(refusal: &ClientRefusal) -> Refusal {
    Refusal::HeldForUser(crate::HeldForUserReason::DispatchClient(
        refusal.to_string(),
    ))
}

/// The Dispatch client's refusal of an attempt this app would make now
/// ([`pubky_dispatch_client::app::App::may_attempt`]), before anything of it is written: held
/// for the user where the client refuses it for now, as at the first handoff, and
/// [`held_back`] otherwise.
pub(crate) fn may_not_attempt(refusal: ClientRefusal) -> PaykitError {
    match refusal {
        ClientRefusal::NotNow(_) => attempt_not_now(&refusal).into(),
        refusal => held_back(refusal),
    }
}

/// The Dispatch client's refusal of an attempt's batch, which left nothing kept. The app may
/// have come to a hold on attempts since the gate before the batch, such as a reconcile that
/// began at a read between them: `now`, what the client says of an attempt after the refusal,
/// tells that from a refusal for now of another cause.
fn attempt_refused(
    refusal: ClientRefusal,
    now: std::result::Result<(), ClientRefusal>,
) -> PaykitError {
    match (refusal, now) {
        (ClientRefusal::NotNow(_), Err(held)) => may_not_attempt(held),
        (refusal, _) => held_back(refusal),
    }
}

/// Whether a resume leaves an entry that failed with `error` for the next one without a word:
/// a wait ([`entry_waits`]), but for the Dispatch client's refusal for now. That one carries
/// its reason as text only, and a few of its causes last until someone acts, such as a
/// display read the host owes, or a counterparty whose `identity.json` equivocated: the call
/// returns it, so no entry waits on one unseen.
fn left_for_next_resume(error: &PaykitError) -> bool {
    let not_now = matches!(error, PaykitError::Client(client)
        if matches!(client.unkept(), AppError::Refused(ClientRefusal::NotNow(_))));
    entry_waits(error) && !not_now
}

/// How old, on the device clock, the highest service time verified may be and still be
/// taken as the latest seen for a payment's deadline (Paykit spec 8.4): older, the Dispatch is
/// read first.
const SERVICE_TIME_RECENT_MS: u64 = 60_000;

/// What [`Paykit::write_outcome`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Written {
    /// The outcome is written, with the record's update, or was already.
    Done,
    /// The outcome waits for the payer's activity record, which doesn't read: nothing was
    /// written ([`JournalEntry::record_held`]).
    Held,
    /// The outcome waits for the user's confirmation of the payer's activity record, which is
    /// divergent (Paykit spec 6): nothing was written.
    Divergent([u8; 32]),
    /// The method answered that the payment failed, but this installation saw it made, by a
    /// strong source ([`Paykit::paid_seen`]): nothing was written, so no `failed` goes over a
    /// payment that may have been made; the method's history or the user settles it (Paykit
    /// spec 7.2, "Failed means definitively not paid").
    PaidSeen,
    /// A failure over an attempt the claim shows `unknown`, while the method's history shows
    /// the payment still running, or paid where it can't vouch for that after a restore
    /// ([`Paykit::verdict`]): nothing was written, and the attempt stays in doubt
    /// until the method or the user settles it (Paykit spec 7.2, 7.3).
    Unsettled,
}

/// What a failure over an attempt the claim shows `unknown` does, once the method is asked
/// whether the payment was made after all ([`Paykit::failed_over_unknown`]).
enum OverUnknown {
    /// Nothing shows the payment made or running: `failed` goes.
    Fail,
    /// The method shows the payment made: the outcome goes the paid way.
    Paid,
    /// The payment may still complete, or was made on a record that can't vouch for it:
    /// nothing is written.
    Hold,
}

/// A new proof for the outcome, or the original already held for this payment.
enum PaidProof {
    New(Box<SignedMessage>),
    /// The record supplies the original payment evidence. Any pending delivery
    /// remains with the outbox that holds the signed message (Paykit spec 7.2).
    Original(Box<StoredMessage>),
}

impl PaidProof {
    fn msg_id(&self) -> &str {
        match self {
            Self::New(proof) => proof.msg_id(),
            Self::Original(proof) => &proof.message().msg_id,
        }
    }

    fn hash(&self) -> [u8; 32] {
        match self {
            Self::New(proof) => proof.hash(),
            Self::Original(proof) => proof.hash(),
        }
    }
}

/// Whether an authenticated payer proof records the journaled payment.
fn matches_paid_proof(
    original: &StoredMessage,
    payer: [u8; 32],
    app: [u8; 16],
    payee: [u8; 32],
    refs: &[[u8; 32]],
    expected: &PaymentProof,
) -> bool {
    original.sender() == payer
        && original.cert().app_id() == app
        && original.message().to == payee
        && original.message().refs == refs
        && matches!(original.body(), Body::PaymentProof(held) if held == expected)
}

/// The payer's activity record's part of an outcome's batch.
enum OutcomeRecord {
    /// This write.
    Write(Box<(Vec<Condition>, OpKind)>),
    /// A correctly bound original proof is already present at this record revision.
    Compared(Condition),
    /// None: the record already holds what the outcome places.
    Unchanged,
    /// None: the record of a payment made isn't here, and its file may hold more than this
    /// app does. The app keeps the proof in its own state alone (Paykit spec 6.1, "A late
    /// message or payment").
    NotHere,
    /// The record can't be updated now: the outcome waits.
    Held,
    /// The record is divergent and the user hasn't confirmed it: the outcome waits.
    Divergent([u8; 32]),
}

/// When a first handoff's attempt was answered: its service time, and the device's wall
/// and monotonic clocks just before it was sent, for its age at the final payment check and
/// the fence.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Answered {
    /// The attempt's `opened_at`, the service time its verified proof shows.
    pub(crate) opened_at_ms: u64,
    /// The device clock just before the attempt was sent: earlier than the service's
    /// acceptance, so the age counted from it is never short.
    pub(crate) wall_ms: u64,
    /// The monotonic clock just before the attempt was sent.
    pub(crate) at: web_time::Instant,
}

impl Answered {
    /// The attempt's age, in milliseconds, at device time `now`: the longer of the device
    /// clock's and the monotonic clock's elapsed time, so a clock set back can't hide time
    /// that passed, and the time a test clock moves counts.
    pub(crate) fn age_ms(&self, now: u64) -> u64 {
        let monotonic = u64::try_from(self.at.elapsed().as_millis()).unwrap_or(u64::MAX);
        now.saturating_sub(self.wall_ms).max(monotonic)
    }
}

/// A waiting attempt's staged marks, as [`Paykit::handoff`] restores them when it writes the
/// entry back to `Attempted`: `commit_pending`, the blocked payee's confirmation, and the payee
/// version the user's confirmation over an unconfirmed lookup was given for.
type StagedFlags = (bool, bool, Option<String>, Vec<String>);

/// The view of the claim `kept` that a judgement made without a read goes by, as the payment
/// goes by the one the Dispatch shows it: none of a claim known to be gone, whose attempts are
/// then in doubt ([`pubky_dispatch_client::app::App::claim_doubt`]) and no other wallet's to
/// finish. A claim seen SETTLED stays paid (Paykit spec 7.2, Kept proofs; Dispatch spec 6.3,
/// 12.6).
pub(crate) fn counted_view(kept: ClaimEvidence) -> Option<ClaimView> {
    let settled = kept.view.status == ClaimStatus::Settled;
    (settled || !kept.gone).then_some(kept.view)
}

/// The earlier attempts `doubt` names: those the payment method still reports pending, other
/// own apps' failures and those the claim shows `unknown`, which may since read failed and
/// pending, the doubts a waiting attempt's renewed view, or a repeat's check, can find again
/// (Paykit spec 7.1). None for a claim in no doubt.
fn doubtful_attempts(doubt: &PaymentDoubt) -> Vec<AttemptId> {
    doubt
        .pending_at_method
        .iter()
        .chain(&doubt.other_app_failed)
        .chain(&doubt.unknown)
        .copied()
        .collect()
}

/// Which handoff [`Paykit::final_payment_check`] judges.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Handoff {
    /// The first: nothing was submitted before.
    First {
        /// When its attempt was answered.
        answered: Answered,
        /// The user confirmed this selected payment to the blocked payee.
        blocked_confirmed: bool,
        /// For a handoff that ends a journaled wait ([`Paykit::end_wait`]), on a view renewed
        /// after it (Paykit spec 7.2 step 1, "Waiting before the handoff"): the claim's
        /// `orphan_after` (seconds) and the renewing claim read's `(service_time_ms,
        /// instant)`, so the fence verifies the payment completes before the attempt can be
        /// orphaned (Dispatch spec 10.2). A rejection or cancellation then stops it for good,
        /// and a hold placed since the `attempt` until the user confirms.
        renewed: Option<(u64, (u64, web_time::Instant))>,
        /// The payee `identity.json` version, by its hash, that the user's confirmation over
        /// an unconfirmed Dispatch lookup was given for: it covers that version only (Paykit
        /// spec 7.2 step 1).
        confirmed_for: Option<[u8; 32]>,
    },
    /// A repeat under the same idempotency key, harmless only within the method's
    /// idempotency retention (Paykit spec 7.2), and made only while it can complete before
    /// its attempt is orphaned.
    Repeat {
        /// The retention the method declares; `None` for good.
        idempotency_retention_ms: Option<u64>,
        /// The attempt's `opened_at`, service time, from the claim read before the repeat.
        opened_at_ms: u64,
        /// The attempt's `orphan_after`, in seconds, from the same read.
        orphan_after_s: u64,
        /// The longest the method takes to complete or fail, as it declares.
        longest_completion_ms: u64,
        /// The highest service time verified once that read is answered, with the monotonic
        /// clock taken before it was sent: their sum later is never short of service time,
        /// the read's own time included, whatever the device clock was set to meanwhile.
        read_at: (u64, web_time::Instant),
    },
}

/// What ended the one-time request `record` holds, if anything did: its payment, a rejection
/// or a cancellation (Paykit spec 8.1).
pub(crate) fn request_ended(record: &ActivityRecord) -> Option<Refusal> {
    if record.shows_paid() {
        Some(Refusal::AlreadyPaid)
    } else if rejected(record) {
        Some(Refusal::Rejected)
    } else {
        cancelled(record).then_some(Refusal::Cancelled)
    }
}

/// Whether `record`, its request's or its own, notes the Billing Period `entry` pays as paid
/// (Paykit spec 6.1, "Paid periods"). Only a recurring request's record notes any.
fn notes_period_of(entry: &JournalEntry, record: &ActivityRecord) -> Result<bool> {
    let period = entry.period()?;
    Ok(period.is_some_and(|period| record.paid_periods.notes(period.start_secs())))
}

/// Whether a handoff of `entry` is the first of a Billing Period paid by hand that ends no
/// wait: a read of its records that fails before the journal shows the payment starting ends
/// the attempt ([`Paykit::unread_at_the_fence`]).
fn reads_period_by_hand(entry: &JournalEntry, by: Initiator, kind: Handoff) -> bool {
    by == Initiator::User
        && entry.billing_period.is_some()
        && matches!(kind, Handoff::First { renewed: None, .. })
}

/// Whether `entry` pays a one-time request.
fn pays_one_time_request(entry: &JournalEntry) -> bool {
    entry.request_hash.is_some() && entry.billing_period.is_none()
}

/// The payee whose cancellation a handoff of `entry` crosses: a first one that ends no wait
/// finishes across it (Paykit spec 8.1, "Messages that cross").
fn crossing_payee(entry: &JournalEntry, kind: Handoff) -> Option<[u8; 32]> {
    matches!(kind, Handoff::First { renewed: None, .. }).then_some(entry.payee)
}

/// What the Allowance's check says of a handoff of `kind`: a first one that ends a wait ends
/// with an Allowance found ended or conflicted, its obligation found paid, or a limit with no
/// room that comes back (Paykit spec 7.1, 8.3).
fn allowance_stop(kind: Handoff, held: Result<bool>) -> Result<Option<FinalCheck>> {
    match held {
        Ok(held) => Ok(held.then_some(FinalCheck::Hold)),
        Err(PaykitError::Refused(
            refusal @ (Refusal::AllowanceEnded
            | Refusal::AllowanceConflicted
            | Refusal::AlreadyPaid
            | Refusal::NotAutomatic(_)),
        )) if WaitClaim::renewed(kind).is_some() => Ok(Some(FinalCheck::Refused(refusal))),
        Err(error) => Err(error),
    }
}

/// What a handoff of `kind` that its request's records or a message of the payee withhold is:
/// a first one is held, and a repeat, whose first handoff may have paid, leaves its attempt
/// "may be paid" (Paykit spec 7.2, 8.1).
fn withheld(kind: Handoff) -> FinalCheck {
    match kind {
        Handoff::First { .. } => FinalCheck::Hold,
        Handoff::Repeat { .. } => FinalCheck::Lapsed,
    }
}

/// Whether `earlier`, this app's journal entries of `entry`'s obligation, show it paid: an
/// earlier handoff of it no claim showed was paid ([`JournalEntry::user_paid`]), or another
/// attempt of it holds the method's proof (Paykit spec 7.1, No new attempt once paid; 7.2, "no
/// second execution"). The proof counts where only the journal holds it, such as a Billing
/// Period's whose record write is held.
fn paid_beside(earlier: &[JournalEntry], entry: &JournalEntry) -> bool {
    earlier.iter().any(|other| {
        other.user_paid || other.attempt_id != entry.attempt_id && other.rail_proof.is_some()
    })
}

/// What shows an own attempt ended, for [`Paykit::finish_resolved`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShownEnded {
    /// Its claim, just read, at this outcome: of one `done` the read kept the obligation's
    /// SETTLED mark ([`Paykit::read_claim`]).
    OnClaim(Outcome),
    /// The payee's receipt, where no claim shows the attempt: its payment was made.
    ByReceipt,
}

/// What [`Paykit::final_payment_check`] decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FinalCheck {
    /// Pay now.
    Pay,
    /// Not now: nothing is paid and the attempt stays open.
    Hold,
    /// Not now, as [`FinalCheck::Hold`], for a first handoff that every check but one lets
    /// go: a copy is no longer read in the last 10 minutes, the payee's `identity.json` for a
    /// destination a verified message carries, or, once `Paying` is journaled, the deny list
    /// for a payment by hand ([`Paykit::handoff`] may read it again).
    AgedCopy,
    /// Not now, for a first handoff that ends a wait: a record holds it for this refusal, which
    /// is the caller's, and the attempt goes on waiting ([`WaitStop::Held`]).
    Held(Refusal),
    /// A repeat past the idempotency retention or the obligation's payment deadline, one
    /// that might not complete before its attempt is orphaned, one under an Allowance that
    /// has expired, or one its request's records withhold ([`withheld`]): not made, and the
    /// attempt stays "may be paid".
    Lapsed,
    /// The client refused the payee's late Dispatch answer, such as an equivocation (Dispatch
    /// wire 3.3): nothing is paid, and the refusal is the caller's.
    Refused(Refusal),
}

/// Why an attempt that waits before its handoff can't go on now ([`Paykit::wait_ended`]).
#[derive(Clone, Debug)]
pub(crate) enum WaitStop {
    /// It can no longer end in a handoff: nothing is paid and the attempt is written `failed`.
    Ended(Refusal),
    /// Held until the user confirms, or until its record reads again: the attempt stays
    /// open while it still fits.
    Held(Refusal),
}

/// What a renewed view knows of a waiting attempt's claim ([`Paykit::wait_ended`]): when the
/// attempt opened and its `orphan_after`, and the service time and instant of the claim's read.
pub(crate) struct WaitClaim<'a> {
    /// The claim's view and this app's journal entries of the obligation, where they were just
    /// read. `None` for the later judgments of the same handoff: the journal is written only
    /// through this handle, and what it learns of another attempt's payment ends the handoff.
    pub(crate) read: Option<(&'a ClaimView, &'a [JournalEntry])>,
    pub(crate) opened_at_ms: u64,
    pub(crate) orphan_after_s: u64,
    pub(crate) read_at: (u64, web_time::Instant),
}

impl WaitClaim<'_> {
    /// What a first handoff that ends a wait knows of its attempt; `None` for any other.
    fn renewed(kind: Handoff) -> Option<Self> {
        match kind {
            Handoff::First {
                answered,
                renewed: Some((orphan_after_s, read_at)),
                ..
            } => Some(Self {
                read: None,
                opened_at_ms: answered.opened_at_ms,
                orphan_after_s,
                read_at,
            }),
            _ => None,
        }
    }
}

/// What the records of a waiting attempt are judged with, one after the other
/// ([`Paykit::judge_wait_record`]).
struct WaitRecords {
    /// A block floor holds the request from automatic payment for good.
    floor_holds: bool,
    reads: crate::hold::HoldReads,
    /// The first hold met, returned once no record ends the wait.
    held: Option<Refusal>,
}

/// Refuse a payment without a request of an `amount` its proof may not fit. The proof carries
/// the amount and is recorded once the money has moved, when one over the size limit can't be
/// written (Paykit wire 4.1, 4.10). So an asset longer than any Payment Endpoint Identifier, of
/// which an asset is a segment, is refused first (Paykit wire 1.2, 1.4).
fn fits_the_proof(amount: &PaymentAmount) -> Result<()> {
    if !asset_fits_the_proof(amount) {
        return Err(Refusal::MessageTooLarge {
            kind: Kind::PaymentProof.as_str().to_owned(),
            rule: format!(
                "Paykit wire 4.1: a payment without a request names an asset of at most \
                 {MAX_ENDPOINT_IDENTIFIER_LEN} bytes, so that its proof can be written"
            ),
        }
        .into());
    }
    Ok(())
}

/// The length rule of [`fits_the_proof`], also for a transfer a payment without a request would
/// make ([`Paykit::judge_choice`]): it can name another asset than the one asked, and is the
/// amount the proof states (Paykit wire 4.10).
fn asset_fits_the_proof(amount: &PaymentAmount) -> bool {
    amount.asset.as_str().len() <= MAX_ENDPOINT_IDENTIFIER_LEN
}

/// The records a waiting attempt of `entry` goes by: its request's, then the payment's own.
fn wait_targets(entry: &JournalEntry) -> Result<Vec<ActivityTarget>> {
    let own = entry.natural_key.clone();
    let request = entry.request_record()?.filter(|natural| *natural != own);
    Ok(request
        .into_iter()
        .chain([own])
        .map(ActivityTarget::payer)
        .collect())
}

/// Why a waiting attempt stops once the payment method's longest time no longer fits before
/// its orphan age (Paykit spec 7.2 step 1).
const PAST_HANDOFF_WINDOW: &str =
    "Dispatch spec 10.2: the waiting attempt is past its handoff window";

/// Why nothing is handed off once the app's own certificate has expired by the time it would
/// go (Paykit spec 7.2 step 1; Dispatch spec 3.2).
const CERT_EXPIRES_BEFORE_HANDOFF: &str =
    "Dispatch spec 3.2: the app's certificate expires before the handoff";

/// Whether the payment method still keeps what it keeps for `retention` (`None` for good)
/// of a handoff journaled at `journaled_at_ms`, at the device clock `now` (Paykit spec 7.2,
/// "What a payment method declares"): its age counts from the journaling, and the retention
/// is half-open, so at `journaled_at_ms + retention` the history or the idempotency key may
/// be gone already. A clock now behind the journaling can't tell the age, which is outside
/// every finite retention: an empty history proves nothing then, and a repeat may find the
/// key forgotten. A retention kept for good holds whatever the clock.
pub(crate) fn retained(retention: Option<u64>, journaled_at_ms: u64, now: u64) -> bool {
    retention.is_none_or(|r| now.checked_sub(journaled_at_ms).is_some_and(|age| age < r))
}

/// Whether the method's history vouches for a handoff (Paykit spec 7.2, "What a payment
/// method declares"; Dispatch spec 12.4): always for one no restore left in doubt, and for a
/// `restored` one only when the method declares its history survives a restore of the paying
/// device. A device-local history restored with the device may not hold a handoff made after
/// the backup, so neither its record nor its silence finishes such an attempt: a stale
/// `Failed` would free the claim for a second payment of what may be paid.
pub(crate) fn history_vouches(declaration: &RailDeclaration, restored: bool) -> bool {
    !restored || declaration.history_survives_restore
}

/// Whether the method's history still answers for `entry`'s handoff at the device clock `now`:
/// it keeps one, for the entry's age ([`retained`]), and it vouches for the entry
/// ([`history_vouches`]). Only then does a resume still ask about a finished handoff. A
/// receive that leaves the question to the resume also needs to know when the handoff was,
/// where the method declares a retention ([`JournalEntry::handoff_journaled_at`]).
pub(crate) fn history_covers(
    declaration: &RailDeclaration,
    entry: &JournalEntry,
    now: u64,
) -> bool {
    declaration.history
        && retained(declaration.history_retention_ms, entry.journaled_at_ms, now)
        && history_vouches(declaration, entry.restored_for_history())
}

/// Whether the call of a handoff still runs, and the method's own answer to it
/// ([`Paykit::own_answer`]).
pub(crate) type OwnAnswer = (bool, Option<std::result::Result<RailOutcome, RailError>>);

/// The method's answer about a handoff ([`Paykit::method_answer`]): the outcome
/// the method gave, and whether it was its own answer to the handoff
/// ([`crate::Rail::handoff_answer`]) or one read from its history ([`crate::Rail::payment_by`]).
/// Only [`judge`] reads it.
struct MethodAnswer {
    /// What the method answered; `None` when it shows nothing.
    outcome: Option<RailOutcome>,
    /// The outcome is the method's own answer to the handoff, not its history.
    own: bool,
    /// What the method's history itself showed, whichever answer stands.
    history: Shown,
}

/// What the method's history itself showed of a handoff ([`MethodAnswer::history`]), kept
/// beside the answer that stands, so an own answer on a tie never hides it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shown {
    /// Not read ([`reads_history`]).
    NotRead,
    /// Read, and it shows nothing.
    Nothing,
    /// Read, and it shows the handoff failed.
    Failed,
    /// Read, and it shows the payment running.
    Pending,
    /// Read, and it shows the payment made.
    Paid,
}

/// The [`Verdict`] [`judge`] gives, and whether the answer raises the doubt kept beside the
/// attempt ([`AttemptFacts::running_seen`]).
struct Judged {
    /// What the answer means for the attempt.
    verdict: Verdict,
    /// What the history itself showed of the doubt kept beside the attempt
    /// ([`AttemptFacts::see_running`]): `true` where it showed the payment running, or made on
    /// a record that can't vouch for it after a restore, so the doubt is kept; `false` where
    /// it vouches for the handoff and showed it failed, which settles one kept; `None` where
    /// it says nothing of it.
    doubt: Option<bool>,
}

/// What the method's answer about a handoff means for the attempt ([`judge`]). Every reader
/// of a handoff's outcome acts on this and on nothing else of the answer: the resume's journal
/// step and its own step, an offline payment's, the reduced-scope step, the recheck of
/// failures, the check before a `failed` over `unknown`, the reconcile, and the check of
/// doubtful attempts before a new payment (Paykit spec 7.1, 7.2, 7.3).
pub(crate) enum Verdict {
    /// The payment was made, on an answer that may finish the attempt.
    Paid(RailPaid),
    /// The method shows the payment still running.
    Running,
    /// The payment may have been made: shown made on a record that can't vouch for it after
    /// a restore, or shown running before ([`AttemptFacts::running_seen`]) with no
    /// authoritative word since. Nothing is written `failed`, and no repeat is made.
    Doubt,
    /// Authoritative evidence that the payment wasn't made.
    NotMade,
    /// The method refused the attempt's first handoff, for the reason it gave, and nothing
    /// showed the payment made or running: no payment started
    /// ([`Paykit::refusal_stands`]). The only verdict [`judge`] doesn't give.
    Refused(String),
    /// No word that decides, and no doubt kept: the attempt's own step decides, a repeat
    /// included where it may go.
    NoWord,
}

/// Whether a payment the method's complete history lists as running, for an attempt of this
/// app's Allowance ledger on the claim `obligation`, keeps the doubt it leaves
/// ([`AttemptFacts::running_seen`]). `entry` is the attempt's journal entry, if any: one on
/// that claim keeps it past its wait before the handoff ([`JournalEntry::past_staging`]), so a
/// host's funding record of an attempt it never handed off pins nothing. An attempt the
/// journal doesn't hold keeps it: this installation can't tell that it never left its wait
/// (Paykit spec 7.2, "What a restore loses").
fn shown_running(entry: Option<&state::StoredEntry>, obligation: &[u8; 32]) -> bool {
    entry.is_none_or(|entry| entry.obligation() == *obligation && entry.past_staging())
}

/// The one rule that turns the method's `answer` into a [`Verdict`], for an attempt a restore
/// left in doubt or not (`restored`), whose payment the method showed running before or not
/// (`running_seen`, [`AttemptFacts::running_seen`]), journaled at `journaled_at_ms`, judged at
/// `now_ms`. It is pure: the answer may be one read earlier, and each use judges it with its
/// own time. The history still covers the handoff (*retained*) while `now_ms` is within
/// [`RailDeclaration::history_retention_ms`] of the journaling ([`retained`]); an attempt
/// with no journaling time here (`None`: one this installation never journaled, or an entry a
/// reconcile rebuilt, whose handoff time is not known, [`JournalEntry::handoff_journaled_at`])
/// is never retained, so the history's silence about it is no evidence, as past the
/// retention: only an answer that vouches decides. An answer *settles* when it is the method's own
/// answer to the handoff, or one from a history that vouches for it ([`history_vouches`]); a
/// history *vouches* when the method declares one ([`RailDeclaration::history`]) and it
/// vouches for the handoff.
///
/// | Answer | Without the doubt | With the doubt (`running_seen`) |
/// |---|---|---|
/// | `Paid`, settles | `Paid` | `Paid` |
/// | `Paid`, doesn't settle | `Doubt` | `Doubt` |
/// | `Pending` | `Running` | `Running` |
/// | `Failed`, settles | `NotMade` | `NotMade` only from a history that vouches and shows it failed, else `Doubt` |
/// | `Failed`, doesn't settle | `NoWord` | `Doubt` |
/// | none, a history that vouches, retained | `NotMade` | `Doubt` |
/// | none, otherwise | `NoWord` | `Doubt` |
///
/// The doubt is raised or settled ([`Judged::doubt`]) only by what the method's history itself
/// showed ([`MethodAnswer::history`]), whichever answer stands:
///
/// | The history showed | The doubt |
/// |---|---|
/// | `Pending` | raised, beside an own `Pending` too, and again after it was settled |
/// | `Paid`, and it doesn't vouch for the handoff | raised |
/// | `Failed`, it vouches for the handoff, and no own answer stands over it | settled |
/// | `Paid` that vouches, any other `Failed`, nothing, or not read | as it was |
///
/// The method's own `Pending` raises none: it is its call still running, and that call's later
/// own `Failed` ends it.
///
/// `restored` is the history's view of the attempt, not the entry's: every caller with a
/// journal entry passes [`JournalEntry::restored_for_history`], which is `false` for an entry
/// a reconcile rebuilt for an attempt no restore left in doubt
/// ([`JournalEntry::history_vouched`]) until the next restore clears that mark; the entry's
/// own `restored` stays what the repeat guard, the journal's state rules and the proof's
/// keeping read. Callers without an entry pass what they judged: the reconcile, the restore
/// hold or the entry's mark for an own attempt; the check before a new payment, `false` for
/// another own app's attempt.
///
/// | Caller | `restored` | `journaled_at_ms` |
/// |---|---|---|
/// | journal step, own step, offline step, `failed` over `unknown`, recheck | `restored_for_history()` | `handoff_journaled_at()`: the entry's, none for a rebuilt entry |
/// | check before a new payment | the entry's `restored_for_history()`, else the restore hold; `false` for another own app | the entry's `handoff_journaled_at()`, else none |
/// | reconcile | the entry's `restored_for_history()`, else whether a restore may have lost it | none |
/// | Allowance executor's own lookups | the entry's `restored_for_history()`, else `false` | the entry's `handoff_journaled_at()`, else none |
/// | moving of finished payments | the entry's `restored_for_history()`, else the restore hold | the entry's `handoff_journaled_at()`, else none |
///
/// `now_ms` is never a caller's: [`Paykit::verdict_on`] reads it once the method's answer and
/// the kept facts are in, so a lookup that returns after the retention ended is judged past it.
///
/// A history that was to be read and couldn't be gives no verdict: the error is returned
/// ([`combined`]). `Running` and `Doubt` are kept as the doubt ([`Paykit::verdict`]), so a
/// later silence, or the method's own `Failed` the doubt already stood over, never fails the
/// payment (Paykit spec 7.2: silence after the history's retention can't prove nonpayment).
fn judge(
    answer: MethodAnswer,
    declaration: &RailDeclaration,
    restored: bool,
    running_seen: bool,
    journaled_at_ms: Option<u64>,
    now_ms: u64,
) -> Judged {
    let within =
        journaled_at_ms.is_some_and(|at| retained(declaration.history_retention_ms, at, now_ms));
    let settles = answer.own || history_vouches(declaration, restored);
    let vouches = declaration.history && history_vouches(declaration, restored);
    let verdict = match answer.outcome {
        Some(RailOutcome::Paid(paid)) if settles => Verdict::Paid(paid),
        Some(RailOutcome::Paid(_)) => Verdict::Doubt,
        Some(RailOutcome::Pending) => Verdict::Running,
        Some(RailOutcome::Failed) if running_seen => {
            if vouches && answer.history == Shown::Failed {
                Verdict::NotMade
            } else {
                Verdict::Doubt
            }
        }
        Some(RailOutcome::Failed) if settles => Verdict::NotMade,
        Some(RailOutcome::Failed) => Verdict::NoWord,
        None if running_seen => Verdict::Doubt,
        None if vouches && within => Verdict::NotMade,
        None => Verdict::NoWord,
    };
    let doubt = match answer.history {
        Shown::Pending => Some(true),
        Shown::Paid if !history_vouches(declaration, restored) => Some(true),
        Shown::Failed if vouches && matches!(verdict, Verdict::NotMade) => Some(false),
        _ => None,
    };
    Judged { verdict, doubt }
}

/// Whether the method's history is read after its own answer to the handoff, `own`
/// ([`Paykit::method_answer`]): wherever the method declares a history (`declared`,
/// [`RailDeclaration::history`]), unless its own answer is `Paid`, which nothing in the
/// history can better. A payment the method reported running or failed may have completed
/// since (Paykit spec 7.1, No new attempt once paid; 7.2). A method that declares no history
/// is never asked for one: it reports nothing there (Paykit spec 7.2, "What a payment method
/// declares").
fn reads_history(own: Option<&RailOutcome>, declared: bool) -> bool {
    declared && !matches!(own, Some(RailOutcome::Paid(_)))
}

/// How strong an answer is, for [`combined`]: `Paid` over `Pending` over `Failed` over none.
fn strength(outcome: Option<&RailOutcome>) -> u8 {
    match outcome {
        None => 0,
        Some(RailOutcome::Failed) => 1,
        Some(RailOutcome::Pending) => 2,
        Some(RailOutcome::Paid(_)) => 3,
    }
}

/// How [`Paykit::method_answer`] looks up the method's history of this app's attempt in a
/// resume (Paykit spec 7.2: at most once per entry per resume).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lookup {
    /// A step of the attempt's follow-up, or the Allowance ledger's own lookups: the answer
    /// this resume got already, if any, else a lookup kept for the rest of the resume.
    Once,
    /// Asked afresh and kept for no other step: a check that decides a write, and an attempt
    /// not in this resume's follow-up.
    Fresh,
}

/// What a lookup of the method's history gave ([`combined`]).
pub(crate) enum History {
    /// Not read: the own answer is `Paid`, or the method declares no history to read
    /// ([`reads_history`]).
    Unread,
    /// Read: what the history shows, `None` when it shows nothing.
    Read(Option<RailOutcome>),
    /// To be read, and the read failed: no answer.
    Unreadable(RailError),
    /// To be read, and not asked: the handoff's own call is still running
    /// ([`Rail::handoff_running`]).
    NotAsked,
}

/// The method's answer from its own answer to the handoff, `own`, and what its history gave,
/// `history` ([`Paykit::method_answer`]): the stronger of the two ([`strength`]), the own
/// answer on a tie. A `Paid` from the history is history, with the restore checks that apply
/// to it ([`Paykit::verdict`]). Three answers of the history stay apart: one not asked while
/// the handoff's own call still runs, one that lists nothing, and one asked that failed.
/// Neither the first nor the last is ever read as listing nothing. A history asked that
/// failed is no answer, whatever the own answer: it may show the payment made or running, so
/// the read's error is returned and the payment stays open for the caller, nothing weaker
/// written in its place. One not asked stands only beside the method's own `Pending`, the
/// call still running; beside any other own answer it is no answer yet (Paykit spec 7.2).
///
/// | Own | History | Answer | Own |
/// |---|---|---|---|
/// | any | asked, failed | the read's error | - |
/// | `Pending` | not asked, the call running | `Pending` | yes |
/// | none / `Failed` / `Paid` | not asked, the call running | an `Unavailable` error | - |
/// | `Paid` | not read | `Paid` | yes |
/// | any, no history declared | not read | the own, none without one | yes, with one |
/// | none / `Pending` / `Failed`, a history declared | read | the stronger, `Paid` over `Pending` over `Failed` over none | the own on a tie |
fn combined(
    own: Option<RailOutcome>,
    history: History,
) -> std::result::Result<MethodAnswer, RailError> {
    let read = match history {
        History::Unread => None,
        History::Read(read) => Some(read),
        History::Unreadable(error) => return Err(error),
        History::NotAsked if matches!(own, Some(RailOutcome::Pending)) => None,
        History::NotAsked => {
            return Err(RailError::Unavailable(
                "the handoff's call is still running; its history is not asked meanwhile".into(),
            ))
        }
    };
    let history = match &read {
        None => Shown::NotRead,
        Some(None) => Shown::Nothing,
        Some(Some(RailOutcome::Failed)) => Shown::Failed,
        Some(Some(RailOutcome::Pending)) => Shown::Pending,
        Some(Some(RailOutcome::Paid(_))) => Shown::Paid,
    };
    Ok(match read {
        Some(read) if strength(read.as_ref()) > strength(own.as_ref()) => MethodAnswer {
            outcome: read,
            own: false,
            history,
        },
        _ => MethodAnswer {
            own: own.is_some(),
            outcome: own,
            history,
        },
    })
}

/// Whether the Allowance an attempt was reserved under has expired by the later of the
/// device clock `now` and the highest service time verified, `service_time`.
fn allowance_expired(entry: &JournalEntry, now: u64, service_time: Option<u64>) -> bool {
    entry.allowance.is_some()
        && entry
            .allowance_expires_at_ms
            .is_some_and(|expiry| expiry <= now.max(service_time.unwrap_or(0)))
}

/// Whether `bound` has passed (Paykit spec 7.2, "Kept proofs"): it lies before the earlier
/// of the highest service time verified, `service`, and the device clock `now` plus 24
/// hours, so one far-future signed time can't pass it; without a verified service time
/// none has.
pub(crate) fn bound_passed(bound: u64, service: Option<u64>, now: u64) -> bool {
    service.is_some_and(|service| {
        bound < service.min(now.saturating_add(pubky_dispatch_core::records::DAY_MS))
    })
}

/// How many times the outcome's batch is built again after `409 conflict`.
const OUTCOME_TRIES: usize = 3;

/// The deadline the app computes itself for an obligation (Dispatch wire 6.8): the attempt's,
/// or none.
pub(crate) fn own_deadline(deadline: Option<u64>) -> ObligationDeadline {
    match deadline {
        Some(at) => ObligationDeadline::At(at),
        None => ObligationDeadline::NoDeadline,
    }
}

/// The last `private_payment_list_request` asked of a payee's app (`lq/<payee>[/<app>]`,
/// Paykit spec 8.4): whom it asked, the version it named, its `msg_id`, by which the outbox
/// tells whether it went and when, and when it was asked, by the device clock. The payee and
/// app repeat the key's, so a restore binds the value to its key.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListAsk {
    #[serde(with = "pubky_dispatch_core::enc::serde_b64")]
    pub(crate) payee: [u8; 32],
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) app_id: Option<[u8; 16]>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) held_version: Option<ListVersion>,
    pub(crate) msg_id: String,
    pub(crate) asked_at_ms: u64,
}

/// What a seller lookup answer that became ready at the fence tells, against the basis the
/// final payment check decided on ([`Paykit::payment_fence`]).
#[derive(Debug, PartialEq, Eq)]
enum FenceNews {
    /// The Dispatch's copy confirms the document the check decided on: the payment goes on
    /// with the answer.
    Confirms,
    /// No news, for a payment by hand: the same document, and no more known of the Dispatch's
    /// copy than the check had. The payment goes on on its basis.
    None,
    /// News, or an automatic payment's unconfirmed answer: the payment holds.
    Holds,
}

/// What the fence knows of a seller lookup answer that became ready after the final payment
/// check ([`fence_news`]).
#[derive(Clone, Copy, Debug)]
struct Answer {
    /// The Dispatch copy state of the identity the answer finished with.
    copy: DispatchCopy,
    /// Whether the Dispatch's answer learned nothing from any service: no verified copy, and so
    /// no freeze or version ([`pubky_dispatch_client::app::DispatchAnswer::learned_nothing`]),
    /// whatever state the finished identity carries. A failed lookup can still carry a copy
    /// or a freeze a service gave before it failed.
    learned_nothing: bool,
    /// Whether the Dispatch's answer confirms the document the check decided on
    /// ([`pubky_dispatch_client::app::DispatchAnswer::confirms`]).
    confirmed: bool,
}

/// The fence catches news since the final payment check (Paykit spec 7.2, "check the
/// destination"; Pubky Dispatch spec, Section 4.3). `same_document` says whether the answer
/// carries the signed document the check decided on, and `basis` what the check knew of the
/// Dispatch's copy. An answer with another document, or one that learned anything from a
/// service (a copy, read or not, or a freeze), is news. One with the same document whose
/// lookup learned nothing, against a basis with no Dispatch copy either, is none for a payment
/// by hand. An automatic payment holds on
/// anything but a confirming answer, as it always has.
fn fence_news(
    same_document: bool,
    basis: DispatchCopy,
    answer: Answer,
    by: Initiator,
) -> FenceNews {
    if answer.confirmed && same_document && answer.copy == DispatchCopy::Read {
        FenceNews::Confirms
    } else if by == Initiator::User
        && same_document
        && answer.learned_nothing
        && unread(answer.copy)
        && unread(basis)
    {
        FenceNews::None
    } else {
        FenceNews::Holds
    }
}

/// Whether `copy` is a Dispatch copy state known to carry no read copy. A state this crate
/// doesn't know reads as one that may: the fence holds on it.
fn unread(copy: DispatchCopy) -> bool {
    matches!(
        copy,
        DispatchCopy::Unavailable | DispatchCopy::Stale | DispatchCopy::Pending
    )
}

impl Paykit {
    /// The local writes that journal `entry` in a batch. The entry is checked first, its
    /// claim key bound to what it pays as every read back binds it
    /// ([`JournalEntry::check_bound`], `state::Stored`), so no path persists a state
    /// recovery would refuse: one that fails is a bug, refused as a corrupt store, with
    /// nothing written.
    pub(crate) fn journal_write(&self, entry: &JournalEntry) -> Result<Vec<LocalWrite>> {
        entry.check_bound(|input| self.app.blind(input))?;
        Ok(state::journal_puts(entry)?.into())
    }

    /// Pay a one-time request by hand (Paykit spec 7.2, 8.1 step 3).
    ///
    /// A payment approved on a [`Paykit::request_destination_preview`] names what was shown
    /// ([`PayOptions::expected_payload_hash`]) and is made only to it, or refused with
    /// [`crate::HeldForUserReason::DestinationChanged`] before any write (Paykit spec 8.4).
    /// One that names nothing is made to the first destination that needs no confirmation, in
    /// the payment method's order (Paykit spec 8.1).
    ///
    /// # Errors
    ///
    /// A [`Refusal`] for a request that isn't payable: rejected, cancelled, paid, being paid
    /// by another own app, may already be paid, expired, recurring, without a usable
    /// destination ([`Refusal::NoPrivateLists`] when no app of the payee's sends lists), or a
    /// check before money moves that refused it: before the attempt was
    /// written, nothing was written but, for [`Refusal::WaitingForList`], the payee's list
    /// request (Paykit spec 8.4); after it, [`Refusal::AttemptFailed`] says `failed` was
    /// written; [`PaykitError::Conflict`] when the request record changed
    /// meanwhile; the client's errors. A failure after money may have moved is never an
    /// error: it is [`PayOutcome::Pending`] or [`PayOutcome::Uncertain`], and one that stops
    /// the wallet once the method paid is [`PayOutcome::PaidUnreported`]. At an app holding
    /// `paykit_contacts`, the deny list as read at most 10 minutes ago, or read first, decides: a
    /// request from a blocked payee is [`Refusal::Blocked`] until the user confirms paying
    /// it. A request whose record is divergent, or was seen so, is [`Refusal::Divergent`]
    /// until the user confirms it ([`Paykit::confirm_divergent`]), except in three cases
    /// that can't be paid anyway: one past its deadline goes on to the checks after the
    /// pause, its deadline refusing it at the latest; one carrying endpoints whose app the
    /// payee's `identity.json` no longer lists as current, and one requiring an app that
    /// copy lists as removed, are [`Refusal::Destination`], that copy read fresh, a read
    /// that fails being the refusal. After a provider loss, a request payable before it
    /// whose new claim is not SETTLED is [`Refusal::MayBePaid`] with
    /// [`PaymentDoubt::before_loss`] (Paykit spec 7.3). The user must confirm that exact
    /// doubt or state it was not paid with [`Paykit::confirm_not_paid_before_loss`].
    ///
    /// While a message of the payee that may stop a payment waits to be judged,
    /// it may be their cancellation. The call then looks the payee up first, where it does so
    /// anyway, and reads the feed as [`Paykit::receive`] does, so a cancellation that can be
    /// judged now refuses the payment as [`Refusal::Cancelled`] (Paykit spec 8.1, "Messages not
    /// judged yet"). The next [`Paykit::receive`] reports what that read brought.
    ///
    /// The call returns a [`PayResult`]: these errors are its `outcome`'s, and its
    /// `public_failures` come with them, as with any outcome.
    pub async fn pay_request(&mut self, request: &RequestRef, options: PayOptions) -> PayResult {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        let reads = self.begin_reads();
        let mut public_failures = Vec::new();
        // The call's future goes on the heap, as `receive`'s does: it nests deep.
        let outcome = on_heap(|| {
            self.pay_request_inner(
                request,
                options,
                Initiator::User,
                None,
                None,
                None,
                &mut public_failures,
            )
        })
        .await;
        self.finish_pay_result(reads.told(outcome), public_failures)
            .await
    }

    /// Pay a one-time request with a staged provider commit between step 1 (writing and
    /// verifying the `attempt`) and step 2 (funding handoff; Paykit spec 7.2).
    ///
    /// After the `attempt` is written and verified on the Dispatch, `commit` runs with the
    /// verified [`StagedAttempt`] while the payee's acceptance remains unreleased:
    ///
    /// - [`CommitOutcome::Proceed`] runs fresh pre-handoff checks and calls [`crate::Rail::pay`].
    /// - [`CommitOutcome::Refused`] closes the attempt `failed` without releasing acceptance.
    /// - [`CommitOutcome::Pending`] leaves the attempt open without releasing acceptance or
    ///   calling [`crate::Rail::pay`]; finish it later with [`Paykit::fund_staged_attempt`] or
    ///   [`Paykit::fail_staged_attempt`].
    pub async fn pay_request_staged<F, Fut>(
        &mut self,
        request: &RequestRef,
        options: PayOptions,
        commit: F,
    ) -> PayResult
    where
        F: FnOnce(StagedAttempt) -> Fut + Send,
        Fut: Future<Output = CommitOutcome> + Send,
    {
        let _delivery = self.delivery_operation();
        let mut public_failures = Vec::new();
        let commit: StagedCommit<'_> = Box::new(move |staged| Box::pin(commit(staged)));
        let outcome = on_heap(|| {
            self.pay_request_inner(
                request,
                options,
                Initiator::User,
                None,
                None,
                Some(commit),
                &mut public_failures,
            )
        })
        .await;
        self.finish_pay_result(outcome, public_failures).await
    }

    /// [`Paykit::pay_request`] started as an automatic payment ([`Initiator::Automatic`]), for
    /// tests only (feature `test-support`). This exercises a first handoff after the attempt
    /// is journaled. Wallet callers use [`Paykit::pay_under_allowance`] to check and reserve
    /// the payment under the executor grant.
    ///
    /// # Errors
    ///
    /// As [`Paykit::pay_request`].
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub async fn pay_request_automatically(
        &mut self,
        request: &RequestRef,
        options: PayOptions,
    ) -> PayResult {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        let mut public_failures = Vec::new();
        let outcome = on_heap(|| {
            self.pay_request_inner(
                request,
                options,
                Initiator::Automatic,
                None,
                None,
                None,
                &mut public_failures,
            )
        })
        .await;
        self.finish_pay_result(outcome, public_failures).await
    }

    /// Pay an eligible one-time request under this app's accepted Allowance. The
    /// signed opening claim, reservation and request association are one Dispatch batch.
    /// Before each new payment, the wallet must account for its complete payment-method
    /// history and the authenticated current ledger (Paykit spec 8.3).
    ///
    /// The returned outcome reports a refusal when the grant, ledger, payment history
    /// or current request cannot authorize the transfer, including when the payment
    /// would exceed a limit. Method, Dispatch and storage failures follow the ordinary
    /// payment request flow.
    ///
    /// Where the Allowance itself stops it, the refusal says whether that is for good:
    /// [`Refusal::AllowanceEnded`] (ended, or its terms expired), [`Refusal::AllowanceConflicted`],
    /// [`Refusal::Rejected`], [`Refusal::Usage`] (this app isn't its executor, or the request
    /// is another counterparty's) and [`Refusal::NotAutomatic`] (outside its terms, its
    /// lifetime limit used up with nothing reserved that could come back, set up before a
    /// provider loss and never granted here, or a request that may be an old one sent again
    /// after a restore or a `missed` item) stop automatic payment for good;
    /// [`Refusal::ScopeMissing`] stops it
    /// until the signer renews this app's certificate with the scope;
    /// [`Refusal::AllowanceConfirmationNeeded`] waits for the
    /// user ([`Paykit::confirm_allowance_executor`]);
    /// [`crate::HeldForUserReason::AllowanceNotResumedAfterRestore`] waits for the user to
    /// confirm a resume, or to end the Allowance where none is offered
    /// ([`Paykit::allowance_resume`]); [`Refusal::NotNow`] waits for a later read or answer,
    /// such as the receive that judges a message of the payee waiting until then (Paykit spec
    /// 8.1) or an unblock of the counterparty. [`Refusal::DispatchUnavailable`], or the
    /// Dispatch's own answer, while the Allowance or its ledger can't be read for now: nothing
    /// was opened or paid, and the host makes the same call again after its next receive.
    /// Where only the last check before the payment starts can't read them, the attempt stays
    /// [`PayOutcome::Pending`] instead, for [`Paykit::resume_payments`] to settle.
    pub async fn pay_under_allowance(
        &mut self,
        request: &RequestRef,
        allowance: &[u8; 32],
    ) -> PayResult {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        let mut public_failures = Vec::new();
        let outcome = on_heap(|| {
            self.pay_request_inner(
                request,
                PayOptions::default(),
                Initiator::Automatic,
                Some(*allowance),
                None,
                None,
                &mut public_failures,
            )
        })
        .await;
        self.finish_pay_result(outcome, public_failures).await
    }

    /// Pay an eligible one-time request under this app's accepted Allowance after consulting
    /// `authorize` with the verified [`ExecutorContext`] (Paykit spec 8.3).
    ///
    /// Every Paykit Section 8.3 precondition is verified before `authorize` runs. The hook
    /// may refuse automatic execution (returning [`Refusal::NotAutomatic`] and leaving the
    /// request payable by hand) or allow it with optional endpoint or `orphan_after_s`
    /// overrides constrained to what the request and Allowance already permit.
    pub async fn pay_under_allowance_with<A, AFut>(
        &mut self,
        request: &RequestRef,
        allowance: &[u8; 32],
        authorize: A,
    ) -> PayResult
    where
        A: FnOnce(ExecutorContext) -> AFut + Send,
        AFut: Future<Output = ExecutorDecision> + Send,
    {
        let _delivery = self.delivery_operation();
        let mut public_failures = Vec::new();
        let authorize: ExecutorAuthorizer<'_> = Box::new(move |ctx| Box::pin(authorize(ctx)));
        let outcome = on_heap(|| {
            self.pay_request_inner(
                request,
                PayOptions::default(),
                Initiator::Automatic,
                Some(*allowance),
                Some(authorize),
                None,
                &mut public_failures,
            )
        })
        .await;
        self.finish_pay_result(outcome, public_failures).await
    }

    /// Pay an eligible one-time request under this app's accepted Allowance with both an
    /// Executor pre-execution authorization hook and a staged provider commit callback
    /// (Paykit spec 7.2, 8.3).
    pub async fn pay_under_allowance_staged<A, AFut, F, Fut>(
        &mut self,
        request: &RequestRef,
        allowance: &[u8; 32],
        authorize: A,
        commit: F,
    ) -> PayResult
    where
        A: FnOnce(ExecutorContext) -> AFut + Send,
        AFut: Future<Output = ExecutorDecision> + Send,
        F: FnOnce(StagedAttempt) -> Fut + Send,
        Fut: Future<Output = CommitOutcome> + Send,
    {
        let _delivery = self.delivery_operation();
        let mut public_failures = Vec::new();
        let authorize: ExecutorAuthorizer<'_> = Box::new(move |ctx| Box::pin(authorize(ctx)));
        let commit: StagedCommit<'_> = Box::new(move |staged| Box::pin(commit(staged)));
        let outcome = on_heap(|| {
            self.pay_request_inner(
                request,
                PayOptions::default(),
                Initiator::Automatic,
                Some(*allowance),
                Some(authorize),
                Some(commit),
                &mut public_failures,
            )
        })
        .await;
        self.finish_pay_result(outcome, public_failures).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn pay_request_inner(
        &mut self,
        request: &RequestRef,
        options: PayOptions,
        by: Initiator,
        allowance: Option<[u8; 32]>,
        mut authorize: Option<ExecutorAuthorizer<'_>>,
        commit: Option<StagedCommit<'_>>,
        public_failures: &mut Vec<PublicAppFailure>,
    ) -> Result<PayOutcome> {
        // Lives as long as the payment, which then doesn't look the payee up twice.
        let mut _judging = None;
        // Finish the request reads before polling the payment and its outgoing messages.
        let plan = loop {
            let planned = on_heap(|| {
                self.plan_request(
                    request,
                    options.clone(),
                    by,
                    allowance,
                    authorize.take(),
                    Reads::Writing,
                    public_failures,
                )
            })
            .await?;
            match planned {
                Planned::Pay(plan) => break plan,
                Planned::JudgeFirst(judging) => {
                    _judging = Some(judging);
                    on_heap(|| self.judge_before_payment()).await?;
                }
                Planned::Shown(_) => return Err(PaykitError::corrupt()),
            }
        };
        on_heap(|| self.execute_with_commit(*plan, commit)).await
    }

    /// What holds back a payment started by `by`, before anything of it is read (Paykit spec
    /// 7.2, 7.3): an alarm, an app that left, a restore's first read or listing still owed, a
    /// missing scope, reconcile mode, a payer pass a reconcile owes and an own certificate its
    /// signer closed ([`Paykit::own_certificate_current`]), which is asked again once the
    /// payment has read the own `identity.json`. A payment makes the reads owed first. They can
    /// write, so with [`Reads::Only`] a preview is refused until they are made, as a quote is.
    pub(crate) async fn payment_gates(&mut self, reads: Reads, by: Initiator) -> Result<()> {
        self.refuse_held_back()?;
        self.refresh_own()?;
        if reads == Reads::Only {
            self.require_first_read()?;
            self.refuse_while_unlisted().await?;
        } else {
            on_heap(|| self.first_read_before_writing()).await?;
            self.refresh_own()?;
            self.records_known().await?;
        }
        self.require_pay()?;
        self.app
            .may_attempt(by == Initiator::Automatic)
            .map_err(may_not_attempt)?;
        self.own_certificate_current()?;
        self.refuse_while_payer_pass_owed().await
    }

    /// Whether the deny list holds `payee`, for a payment the user starts or its preview
    /// (Paykit spec 8.1). With [`Reads::Only`] no list is read, which a read may act on by
    /// writing: a payee is denied only as the copy held names it.
    pub(crate) async fn denied_reading(&mut self, payee: &[u8; 32], reads: Reads) -> Result<bool> {
        match reads {
            Reads::Only => self.denied_as_last_read(payee).await,
            Reads::Writing => self.denied_for_user(payee).await,
        }
    }

    /// The claim a payment of `obligation` is planned on, once it passes what
    /// [`Paykit::payable_claim`] checks. With [`Reads::Only`] it is the claim as kept: reading
    /// it from the Dispatch, or asking the method about an earlier attempt, may write what it
    /// learns. A doubt a preview already knows holds it as it holds the payment.
    // Each input is a separate part of the claim's state.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn claim_reading(
        &mut self,
        obligation: &[u8; 32],
        record: Option<&ActivityRecord>,
        request: &StoredMessage,
        period: Option<PeriodRef>,
        may_be_moved: bool,
        deadline: Option<u64>,
        earlier: EarlierAttempts,
        options: &PayOptions,
        by: Initiator,
        reads: Reads,
        asked: Option<ClaimForPayment>,
    ) -> Result<(Option<ClaimView>, Vec<AttemptId>)> {
        if reads == Reads::Writing {
            return self
                .payable_claim(
                    obligation,
                    record,
                    request,
                    period,
                    may_be_moved,
                    deadline,
                    earlier,
                    options,
                    by,
                    asked,
                )
                .await;
        }
        let view = self.claim_as_kept(obligation).await?;
        let doubtful = self
            .refuse_doubtful(
                obligation,
                record,
                request,
                period,
                may_be_moved,
                deadline,
                view.as_ref(),
                earlier,
                options,
                by,
                MethodHistory::AsKept,
            )
            .await?;
        Ok((view, doubtful))
    }

    /// Plan the payment of a one-time request, or with [`Reads::Only`] list the destinations it
    /// can be made to and stop there, having written nothing (Paykit spec 8.1, "Showing the
    /// destination"). Both judge them in the same code.
    // Each input is a separate part of the plan, and the failures are this call's sink.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn plan_request(
        &mut self,
        request: &RequestRef,
        mut options: PayOptions,
        by: Initiator,
        allowance: Option<[u8; 32]>,
        authorize: Option<ExecutorAuthorizer<'_>>,
        reads: Reads,
        public_failures: &mut Vec<PublicAppFailure>,
    ) -> Result<Planned> {
        options.previewing = reads == Reads::Only;
        self.payment_gates(reads, by).await?;
        let (target, record) = if reads == Reads::Only {
            // No kept cancellation is placed: `kept_stop` below still refuses it.
            self.read_payer_request(request).await?
        } else {
            on_heap(|| self.payer_request(request)).await?
        };
        let judged = self.judged_record(&target).await?;
        let (stored, body) = request_of(&record).ok_or(Refusal::NotFound)?;
        let (stored, body) = (stored.clone(), body.clone());
        if body.is_recurring() {
            return Err(Refusal::Recurring.into());
        }
        // The payload and amount the user was shown, compared with the destination chosen
        // (Paykit spec 8.4).
        let own_endpoints = matches!(body.destination, RequestDestination::Endpoints(_));
        let shown_amount = Named::take(&mut options, own_endpoints)?;
        if record.shows_paid() {
            return Err(Refusal::AlreadyPaid.into());
        }
        if rejected(&record) {
            return Err(Refusal::Rejected.into());
        }
        // A payer that has recorded a cancellation, or keeps one not yet placed, makes no new
        // attempt (Paykit spec 8.1, the kept-copy stop).
        if cancelled(&record) || self.kept_stop(&target).await? {
            return Err(Refusal::Cancelled.into());
        }
        self.refuse_by_files(&stored, None)?;
        // A payment of the obligation seen made: paid, whatever the claim shows now or whether
        // it is still there, and read before any warning a user could confirm (Paykit spec
        // 7.1, No new attempt once paid).
        let obligation = self.obligation(&request.payee, &request.request_hash, 0);
        if self.obligation_seen_paid(&obligation).await? {
            return Err(Refusal::AlreadyPaid.into());
        }
        // No automatic one-time payment while the block floor needs rewriting (Paykit wire
        // 5.6, Rewriting the floor), nor of one an own write of the floor settled as dated
        // before it, which the floor holds for good ([`Paykit::floor_settled`]). Refused
        // after the terminal refusals, which answer first as in `wait_ended` and
        // `requests()`, and before any journal entry, claim or reservation.
        if by == Initiator::Automatic {
            // The user's rejection or cancellation, not recorded yet, leaves the payment to the
            // user (Paykit spec 8.1, "An answer not recorded yet").
            if self.floor_settled(&stored).await?
                || self.user_stopped(&target, Some(&record)).await?
            {
                return Err(
                    Refusal::HeldForUser(crate::HeldForUserReason::HeldFromAutomatic).into(),
                );
            }
            let floor = self.shared_floor().await?;
            if matches!(floor, crate::floor::SharedFloor::Rewrite(_)) {
                return Err(AutomaticHold::Floor(floor).refusal().into());
            }
            if let Some(refusal) = self.unjudged_message(&request.payee).await? {
                return Err(refusal.into());
            }
        }
        // Held after a restore: paid only once the user has seen the payee may have
        // cancelled it, which ends the hold (Paykit spec 7.2, "What a restore loses").
        let record_key = self.activity_key(&target)?;
        // Divergent after a provider loss, or seen so: paid by hand only once the user has
        // seen that the payee may have cancelled it (Paykit spec 6). Three requests that can't
        // be paid anyway are refused for what stops them instead, as a list that couldn't be
        // paid anyway pauses nothing (Paykit spec 8.4): one past its deadline goes on to the
        // checks below, its deadline refusing it at the latest, which the service's time only
        // moves further past; one whose endpoints' app is no longer current is refused as the
        // destination check refuses it; and one requiring an app the payee removed is refused
        // for that.
        let deadline = body.attempt_deadline(None)?;
        // Past the payment deadline by the clocks the last check before the handoff takes
        // (Paykit spec 7.2 step 1). Judged once: the device clock can go back, and a request
        // that skips the pause for its deadline is refused for it.
        let late = self.payment_deadline_passed(body.payment_deadline_ms(), self.now());
        if !late && !self.deadline_passed(deadline) {
            if by == Initiator::User && reads == Reads::Writing {
                let judging = on_heap(|| {
                    self.judges_first(
                        &request.payee,
                        own_endpoints,
                        Some(&body.destination),
                        &options,
                    )
                })
                .await?;
                if let Some(judging) = judging {
                    return Ok(Planned::JudgeFirst(judging));
                }
            }
            on_heap(|| {
                self.look_ahead_payment(
                    &request.payee,
                    own_endpoints,
                    Some(&body.destination),
                    &options,
                    by,
                )
            })
            .await?;
        }
        // What the client holds as `judged` names it, for the pause and for a moved record.
        let held = self.app.shared_record(&record_key).await?;
        let may_be_moved = self
            .record_moved_for_payment(
                &stored,
                None,
                held.as_ref(),
                Some(record.manual_only),
                by,
                None,
            )
            .await?;
        let pause = match &held {
            Some(held) => on_heap(|| self.pause_of(held)).await?,
            None => on_heap(|| self.pause_at(&record_key)).await?,
        };
        if pause.blocks_by_hand() && !late && !self.deadline_passed(deadline) {
            on_heap(|| {
                self.refuse_unpayable_request(&request.payee, &stored, &body.destination, &options)
            })
            .await?;
            Box::pin(self.refuse_while_paused(&[record_key])).await?;
        }
        let end_hold = self
            .pass_hold(
                &record_key,
                &record,
                options.possibly_cancelled_confirmed.as_ref(),
            )
            .await?;
        // A blocked payee's request is paid only once the user confirms it (Paykit spec 8.1).
        let blocked = self.denied_reading(&request.payee, reads).await?;
        let earlier = self.earlier_attempts(&obligation).await?;
        let (claim, doubt_confirmed) = self
            .claim_reading(
                &obligation,
                Some(&record),
                &stored,
                None,
                may_be_moved,
                deadline,
                earlier,
                &options,
                by,
                reads,
                None,
            )
            .await?;
        let step = claim.as_ref().map_or(0, |view| view.step);
        // No attempt once the deadline is at or before the highest service time verified
        // (Paykit spec 7.1); the service refuses one from its own clock anyway. The claim is
        // read first: a payment made, or another wallet's open attempt, is what the request
        // shows, though its deadline has passed; then the request record, read again, which a
        // preview answers without.
        if late || self.deadline_passed(deadline) {
            return Err(match reads {
                Reads::Only => Refusal::DeadlinePassed.into(),
                Reads::Writing => self.past_deadline(&target, None).await?,
            });
        }
        // An occurrence marked manual-only is never paid automatically, whatever else holds
        // (Paykit spec 8.3, "Manual only").
        if allowance.is_some() && record.manual_only {
            return Err(Refusal::ManualOnly.into());
        }
        // Nor is a request past a restore's or a `missed` item's hold that may be an old one
        // sent again (Paykit spec 7.2, "What a restore loses"). Judged once nothing else
        // about the request stops it, so the refusal names what does.
        if by == Initiator::Automatic && self.left_to_the_user(&record).await? {
            return Err(crate::hold::may_be_sent_again().into());
        }
        let allowance_key = allowance;
        let allowance = if let Some(key) = allowance {
            let reservation = on_heap(|| self.allowance_reservation(&key, &request.payee)).await?;
            reservation.refuse_seen_paid(self, &obligation).await?;
            reservation.refuse_pending_at_method(&obligation, None)?;
            reservation.request(&record, claim.as_ref(), None)?;
            let hold = if blocked {
                Some(AutomaticHold::Blocked)
            } else if self.floor_holds(&stored).await? {
                Some(AutomaticHold::Floor(self.shared_floor().await?))
            } else if self.held(&record_key, &record).await? {
                Some(AutomaticHold::Restore)
            } else if self.pause_at(&record_key).await?.blocks_automatic() {
                Some(AutomaticHold::Paused)
            } else {
                None
            };
            if let Some(hold) = hold {
                return Err(hold.refusal().into());
            }
            Some(reservation)
        } else {
            None
        };
        let allowed = allowance.as_ref().and_then(|a| a.endpoints());
        let accepted = match (
            body.accepted_payment_endpoint_identifiers.as_deref(),
            allowed,
        ) {
            (Some(request), Some(terms)) => Some(
                request
                    .iter()
                    .filter(|id| terms.contains(id))
                    .cloned()
                    .collect::<Vec<_>>(),
            ),
            (request, terms) => request.or(terms).map(<[_]>::to_vec),
        };
        if accepted.as_ref().is_some_and(Vec::is_empty) {
            return Err(Refusal::Destination(
                "the request and Allowance share no permitted endpoint".into(),
            )
            .into());
        }
        // The amount to each endpoint, by the request's fixed rates under conversion terms
        // (Paykit spec 7.2 step 1); a one-time request has no period details to price it.
        let pricing = Pricing::of_request(&body, *request, None, by);
        let pricing = if allowance.is_some() {
            pricing.under_allowance()
        } else {
            pricing
        };
        let mut payee_identity = None;
        if let (Some(hook), Some((key, reservation))) = (
            authorize,
            allowance
                .as_ref()
                .zip(allowance_key.as_ref())
                .map(|(r, k)| (*k, r)),
        ) {
            reservation.check_window_and_asset(&body.amount)?;
            Box::pin(self.check_request_allowance_eligible(
                &request.payee,
                &stored,
                &body,
                &options,
                accepted.as_deref(),
                &pricing,
                reservation,
                &mut payee_identity,
                public_failures,
            ))
            .await?;
            let ctx = ExecutorContext {
                request: *request,
                period: None,
                allowance_id: reservation.id.clone(),
                allowance_record_key: key,
                amount: body.amount.clone(),
                payment_reference: body.payment_reference.as_str().to_owned(),
                metadata: body.metadata.clone(),
                accepted_endpoints: accepted.clone(),
                deadline_ms: deadline,
                mode: ExecutionMode::OneTimeAllowance,
            };
            match hook(ctx).await {
                ExecutorDecision::Allow(overrides) => {
                    if let Some(endpoint) = overrides.endpoint {
                        options.endpoint = Some(endpoint);
                    }
                    if let Some(orphan_after_s) = overrides.orphan_after_s {
                        options.orphan_after_s = Some(orphan_after_s);
                    }
                }
                ExecutorDecision::Refuse(why) => {
                    return Err(Refusal::NotAutomatic(why).into());
                }
            }
        }
        let chosen = Box::pin({
            self.request_destination(
                &request.payee,
                &stored,
                &body,
                &options,
                accepted.as_deref(),
                &pricing,
                &mut payee_identity,
                public_failures,
            )
        })
        .await;
        // Before the journal entry, the attempt and any record write (Paykit spec 8.4).
        let mut found = match Named::judge(&options, shown_amount.as_ref(), chosen)? {
            Ok(found) => found,
            Err(gone) => {
                // Read again for every app: the failures told are that read's.
                public_failures.clear();
                let current = Box::pin(self.request_destination(
                    &request.payee,
                    &stored,
                    &body,
                    &gone.unnamed,
                    accepted.as_deref(),
                    &pricing,
                    &mut payee_identity,
                    public_failures,
                ))
                .await;
                return Err(gone.refusal(current));
            }
        };
        // A blocked payee's request is paid only once the user confirms it (Paykit spec 8.1).
        if blocked {
            found.hold_blocked(reads, options.blocked_confirmed.as_ref(), |amount| {
                BlockedPayment {
                    payee: request.payee,
                    request: Some(*request),
                    period: None,
                    amount,
                }
            })?;
        }
        if reads == Reads::Only {
            let shown = on_heap(|| {
                self.shown_destinations(
                    &request.payee,
                    Some(&request.request_hash),
                    found,
                    &options,
                )
            })
            .await?;
            return Ok(Planned::Shown(shown));
        }
        let Chosen {
            destination,
            carrier,
            reserve,
            bound,
            payment_amount,
            price,
            ..
        } = found.first;
        let entry = JournalEntry {
            user_started: by == Initiator::User,
            attempt_id: AttemptId::generate()?.to_text(),
            allowance: None,
            obligation,
            payee: request.payee,
            request_hash: Some(pubky_dispatch_core::enc::b64(&request.request_hash)),
            natural_key: target.natural_key.clone(),
            amount: KeptAmount::of(&body.amount),
            payment_amount: KeptAmount::of(&payment_amount),
            destination,
            deadline,
            stage: Stage::Recorded,
            step: None,
            label: body.label.as_ref().map(|l| l.as_str().to_owned()),
            payment_reference: Some(body.payment_reference.as_str().to_owned()),
            acceptance_owed: record.response.is_none(),
            acceptance_msg_id: None,
            acceptance_plaintext: None,
            acceptance_cert: None,
            acceptance_released: false,
            acceptance_withdrawn: false,
            rail_proof: None,
            paid_at_ms: None,
            proof_msg_id: None,
            offline: None,
            commit_pending: false,
            staged_blocked_confirmed: false,
            staged_unconfirmed_identity: None,
            staged_doubt_confirmed: Vec::new(),
            ended_unfunded: false,
            history_vouched: false,
            restored: false,
            journaled_at_ms: self.now(),
            allowance_expires_at_ms: None,
            carrier: None,
            carrier_record: None,
            read_limits: None,
            attempt_proof: None,
            failed_by_method: false,
            ask_method: false,
            never_dispatched: false,
            user_paid: false,
            request: Some(KeptMessage::of(&stored)),
            record_held: false,
            record_not_here: false,
            transfer_bound: Some(bound),
            price,
            failed_on_claim: false,
            failed_before_call: false,
            user_resolved: None,
            billing_period: None,
        };
        let unmarked = !record.manual_only || self.kept_over_a_delete(&target).await?;
        Ok(Planned::Pay(Box::new(Plan {
            entry,
            record: target,
            carrier,
            step,
            reserve,
            create: if allowance.is_some() || by == Initiator::User && unmarked {
                Some(record)
            } else {
                None
            },
            allowance,
            on_record: Some(judged),
            by,
            unconfirmed: options.unconfirmed_identity_confirmed,
            blocked_confirmed: options.blocked_confirmed,
            doubt_confirmed,
            end_hold,
            subscription_confirmed: false,
            conditions: Vec::new(),
            record_writes: Vec::new(),
            orphan_after_s: options.orphan_after_s,
        })))
    }

    /// Choose the request's destination under its accepted identifiers and pricing
    /// (Paykit spec 7.2, 8.1; Paykit wire 4.5). `accepted` may further restrict the request's
    /// identifiers, as an Allowance does.
    // Each input is a separate part of the choice, and the failures are this call's sink.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn request_destination(
        &mut self,
        payee: &[u8; 32],
        stored: &StoredMessage,
        body: &PaymentRequest,
        options: &PayOptions,
        accepted: Option<&[PaymentEndpointIdentifier]>,
        pricing: &Pricing<'_>,
        identity: &mut Option<PeerIdentity>,
        public_failures: &mut Vec<PublicAppFailure>,
    ) -> Result<Found> {
        // Judged first, so a Billing Period paid to its own details refuses a list_app the
        // request's required app rules out, as every other destination does (Paykit spec 8.1).
        let app = selected_app(&body.destination, options)?;
        let accepted_ids = accepted_request_endpoints(body, accepted);
        let accepted = accepted_ids.as_deref();
        let endpoints = match (&body.destination, stored.body()) {
            (_, Body::PaymentPeriodDetails(details)) => Some(
                details
                    .payment_endpoints
                    .as_ref()
                    .ok_or_else(PaykitError::corrupt)?,
            ),
            (RequestDestination::Endpoints(endpoints), _) => Some(endpoints),
            _ => None,
        };
        if let Some(endpoints) = endpoints {
            let allowed =
                |id: &PaymentEndpointIdentifier| accepted.is_none_or(|ids| ids.contains(id));
            // They are the sender's: a name of another app selects none (Paykit spec 8.4).
            let sender = &stored.message().from.app_id;
            let named_here = options.named.as_ref().is_none_or(|n| n.is_of(sender));
            // The request's endpoints the payment may use, by identifier.
            let gathered: Vec<Choice> = endpoints
                .iter()
                .filter(|(id, _)| {
                    named_here
                        && allowed(id)
                        && options.endpoint.as_ref().is_none_or(|want| want == *id)
                })
                .map(|(id, payload)| {
                    let destination = Destination::new(
                        stored.message().from.app_id,
                        id,
                        payload,
                        DestinationSource::Request,
                        None,
                        false,
                    );
                    let carrier = Carrier::Message(Box::new(stored.clone()));
                    Choice::new(id, payload, destination, carrier, None)
                })
                .collect();
            let Some(first) = gathered.first() else {
                return Err(Refusal::NoDestination(
                    "Paykit spec 8.1: the request has no such endpoint".into(),
                )
                .into());
            };
            let period_destination = matches!(stored.body(), Body::PaymentPeriodDetails(_));
            let period_rates =
                matches!(&pricing.rates, Rates::Period(details) if !details.is_empty());
            if identity.is_none() && (period_destination || period_rates) {
                *identity = Some(
                    self.payee_identity(
                        payee,
                        Need::FreshCopy,
                        pricing.by,
                        options
                            .unconfirmed_identity_confirmed
                            .map(Confirmation::any),
                    )
                    .await??,
                );
            }
            // All endpoints in this message have the same sender. Skip its offer before
            // choosing a price if its certificate no longer counts (Paykit spec 4, 8.2).
            if let Some(peer) = identity.as_ref().filter(|_| period_destination) {
                crate::destination::current(
                    &peer.doc,
                    &stored.message().from.app_id,
                    &first.carrier,
                    self.clocks(),
                )
                .map_err(Refusal::NoDestination)?;
            }
            let replaced = options
                .named
                .as_ref()
                .map_or(Ok(()), |named| named.refuse_replaced(&gathered));
            if !period_destination {
                replaced?;
                return self
                    .choose(payee, gathered, pricing, options, identity.as_ref())?
                    .ok_or_else(|| unsupported("the signed endpoints"));
            }
            let chosen = self
                .choose(payee, gathered, pricing, options, identity.as_ref())
                .and_then(|found| found.ok_or_else(|| unsupported("the signed endpoints")));
            return match &chosen {
                // Later period details replace none (Paykit spec 8.2): where the method can
                // pay none of theirs, the payment goes on to the earlier ones, which may
                // carry the one named.
                Err(error) if matches!(error.refusal(), Some(Refusal::UnsupportedEndpoint(_))) => {
                    chosen
                }
                _ => replaced.and(chosen),
            };
        }
        on_heap(|| self.list_destination(payee, app, accepted, pricing, options, public_failures))
            .await
    }

    /// Check Allowance spending eligibility against every usable, payable candidate endpoint
    /// before invoking an Executor pre-execution hook (Paykit spec 7.2, 8.3).
    ///
    /// Reuses the payment path's destination filtering (inline request endpoints, per-period
    /// destination details, public records, and usable Private Payment Lists), validated rail
    /// selection ([`Paykit::rail_order`]), and endpoint pricing ([`Paykit::price_choice`]) so
    /// errored rail candidates and expired, paused, replaced, or consumed list versions never
    /// admit authorization when every usable transfer exceeds the Allowance.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn check_request_allowance_eligible(
        &mut self,
        payee: &[u8; 32],
        stored: &StoredMessage,
        body: &PaymentRequest,
        options: &PayOptions,
        accepted: Option<&[PaymentEndpointIdentifier]>,
        pricing: &Pricing<'_>,
        reservation: &crate::executor::AllowanceReservation,
        identity: &mut Option<PeerIdentity>,
        public_failures: &mut Vec<PublicAppFailure>,
    ) -> Result<()> {
        // Judged first, so a Billing Period paid to its own details refuses a list_app the
        // request's required app rules out, as every other destination does (Paykit spec 8.1).
        let app = selected_app(&body.destination, options)?;
        let accepted_ids = accepted_request_endpoints(body, accepted);
        let accepted = accepted_ids.as_deref();
        let endpoints = match (&body.destination, stored.body()) {
            (_, Body::PaymentPeriodDetails(details)) => Some(
                details
                    .payment_endpoints
                    .as_ref()
                    .ok_or_else(PaykitError::corrupt)?,
            ),
            (RequestDestination::Endpoints(endpoints), _) => Some(endpoints),
            _ => None,
        };
        if let Some(endpoints) = endpoints {
            let allowed =
                |id: &PaymentEndpointIdentifier| accepted.is_none_or(|ids| ids.contains(id));
            let gathered: Vec<Choice> = endpoints
                .iter()
                .filter(|(id, _)| {
                    allowed(id) && options.endpoint.as_ref().is_none_or(|want| want == *id)
                })
                .map(|(id, payload)| {
                    let destination = Destination::new(
                        stored.message().from.app_id,
                        id,
                        payload,
                        DestinationSource::Request,
                        None,
                        false,
                    );
                    let carrier = Carrier::Message(Box::new(stored.clone()));
                    Choice::new(id, payload, destination, carrier, None)
                })
                .collect();
            let Some(first) = gathered.first() else {
                return Err(Refusal::NoDestination(
                    "Paykit spec 8.1: the request has no such endpoint".into(),
                )
                .into());
            };
            let period_destination = matches!(stored.body(), Body::PaymentPeriodDetails(_));
            let period_rates =
                matches!(&pricing.rates, Rates::Period(details) if !details.is_empty());
            if identity.is_none() && (period_destination || period_rates) {
                *identity = Some(
                    self.payee_identity(
                        payee,
                        Need::FreshCopy,
                        pricing.by,
                        options
                            .unconfirmed_identity_confirmed
                            .map(Confirmation::any),
                    )
                    .await??,
                );
            }
            if let Some(peer) = identity.as_ref().filter(|_| period_destination) {
                crate::destination::current(
                    &peer.doc,
                    &stored.message().from.app_id,
                    &first.carrier,
                    self.clocks(),
                )
                .map_err(Refusal::NoDestination)?;
            }
            return match self.check_gathered_allowance_eligible(
                payee,
                &gathered,
                pricing,
                options,
                reservation,
                identity.as_ref(),
            )? {
                GatheredEligibility::Eligible => Ok(()),
                GatheredEligibility::Limit(err) | GatheredEligibility::Error(err) => Err(err),
                GatheredEligibility::Unusable(why) => {
                    Err(Refusal::UnsupportedEndpoint(why.into()).into())
                }
                GatheredEligibility::NonePayable => Err(unsupported("the signed endpoints")),
            };
        }
        if let PaymentMode::Public(_) = options.mode {
            let (peer_identity, gathered) = self
                .gather_public_choices(payee, app, accepted, pricing.by, options, public_failures)
                .await?;
            return match self.check_gathered_allowance_eligible(
                payee,
                &gathered,
                pricing,
                options,
                reservation,
                Some(&peer_identity),
            )? {
                GatheredEligibility::Eligible => Ok(()),
                GatheredEligibility::Limit(err) | GatheredEligibility::Error(err) => Err(err),
                GatheredEligibility::Unusable(why) => {
                    Err(Refusal::UnsupportedEndpoint(why.into()).into())
                }
                GatheredEligibility::NonePayable => {
                    Err(unsupported("the payee's public endpoints"))
                }
            };
        }
        let lists =
            on_heap(|| self.gather_private_list_choices(payee, app, accepted, pricing, options))
                .await?;
        match self.check_gathered_allowance_eligible(
            payee,
            &lists.gathered,
            pricing,
            options,
            reservation,
            lists.identity.as_ref(),
        )? {
            GatheredEligibility::Eligible => Ok(()),
            GatheredEligibility::Limit(err) | GatheredEligibility::Error(err) => Err(err),
            GatheredEligibility::Unusable(why) => {
                let err = Refusal::UnsupportedEndpoint(why.into()).into();
                self.finish_no_private_list(payee, app, options, lists, Some(err), pricing.by)
                    .await
                    .map(|_| ())
            }
            GatheredEligibility::NonePayable => self
                .finish_no_private_list(payee, app, options, lists, None, pricing.by)
                .await
                .map(|_| ()),
        }
    }

    fn check_gathered_allowance_eligible(
        &self,
        payee: &[u8; 32],
        gathered: &[Choice],
        pricing: &Pricing<'_>,
        options: &PayOptions,
        reservation: &crate::executor::AllowanceReservation,
        identity: Option<&PeerIdentity>,
    ) -> Result<GatheredEligibility> {
        if gathered.is_empty() {
            return Ok(GatheredEligibility::NonePayable);
        }
        let ordered = self.rail_order(gathered, pricing)?;
        let mut first_limit = None;
        let mut unusable = None;
        let mut refused = None;
        for at in ordered.payable {
            let Some(choice) = gathered.get(at) else {
                continue;
            };
            match self.price_choice(choice, pricing, options, identity) {
                Ok(Taken::Pay(rounded, price)) => {
                    let bound = match self.check_transfer(
                        payee,
                        &choice.destination,
                        &rounded,
                        price.as_ref(),
                        false,
                        None,
                    ) {
                        Ok(bound) => bound,
                        Err(err) if matches!(err.refusal(), Some(Refusal::Transfer { .. })) => {
                            refused.get_or_insert(err);
                            continue;
                        }
                        Err(err) => return Err(err),
                    };
                    let paid = bound.paid_amount(&rounded)?.unwrap_or(rounded);
                    match reservation.check_amount_limits(&paid) {
                        Ok(()) => return Ok(GatheredEligibility::Eligible),
                        Err(err) => {
                            first_limit.get_or_insert(err);
                        }
                    }
                }
                Ok(Taken::ByHand(_)) => {
                    unusable.get_or_insert(conversion::BY_HAND_ONLY);
                }
                Ok(Taken::Unusable(why)) => {
                    unusable.get_or_insert(why);
                }
                Err(err) if matches!(err.refusal(), Some(Refusal::PricedByRate { .. })) => {
                    refused.get_or_insert(err);
                }
                Err(err) => return Err(err),
            }
        }
        if let Some(err) = first_limit {
            return Ok(GatheredEligibility::Limit(err));
        }
        if let Some(err) = ordered.error {
            return Ok(GatheredEligibility::Error(err.into()));
        }
        if let Some(err) = refused {
            return Ok(GatheredEligibility::Error(err));
        }
        if let Some(why) = unusable {
            return Ok(GatheredEligibility::Unusable(why));
        }
        Ok(GatheredEligibility::NonePayable)
    }

    /// Pay without a request (Paykit spec 8.4): to the payee's Private Payment List, or its
    /// public endpoints when the user chose them. The attempt, its `payer_activity` record and
    /// a single-use endpoint's mark go in one batch, so two own apps can't both pay one
    /// single-use endpoint. When the payer's Dispatch is unavailable, the user can still
    /// pay an explicitly selected reusable public endpoint with current identity and
    /// deny-list evidence. A successful transfer stays in the journal until the
    /// original attempt and its payer activity can be recorded (Paykit spec 8.4).
    ///
    /// A payment approved on a [`Paykit::contact_destination_preview`] names what was shown
    /// ([`PayOptions::expected_payload_hash`], [`PayOptions::expected_amount`]) and is made only
    /// to it and for that amount. When that can't be paid as shown any more, it is refused
    /// before any write with [`crate::HeldForUserReason::DestinationChanged`], or
    /// [`crate::HeldForUserReason::PublicEndpointChanged`] for a public payload replaced. When
    /// the payee offers nothing to pay any more, it is refused as a payment naming nothing is,
    /// such as with [`Refusal::WaitingForList`] once the payee was asked for a list,
    /// [`Refusal::NoPrivateLists`] or [`Refusal::NoDestination`]. A change found after the
    /// attempt is recorded refuses the handoff with [`Refusal::AttemptFailed`], nothing paid
    /// (Paykit spec 7.2, 8.4). The payment never changes between private and public on its own:
    /// the caller passes the mode it previewed with, which a [`ShownDestination`] doesn't
    /// carry. One that names nothing is made to the first destination that needs no
    /// confirmation, in the payment method's order (Paykit spec 8.1).
    ///
    /// # Errors
    ///
    /// As [`Paykit::pay_request`]; [`PaykitError::Conflict`] when the `payment_lists` record
    /// changed meanwhile, after which the caller pays to the next usable endpoint. As there,
    /// they are the [`PayResult`]'s `outcome`.
    pub async fn pay_without_request(&mut self, payment: UnrequestedPayment) -> PayResult {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        let reads = self.begin_reads();
        let mut public_failures = Vec::new();
        // The call's future goes on the heap, as `receive`'s does: it nests deep.
        let outcome =
            on_heap(|| self.pay_without_request_inner(payment, None, &mut public_failures)).await;
        self.finish_pay_result(reads.told(outcome), public_failures)
            .await
    }

    /// Pay without a request with a staged provider commit between attempt verification and
    /// funding handoff (Paykit spec 7.2, 8.4).
    ///
    /// Unlike [`Paykit::pay_without_request`], a staged payment requires an online Dispatch
    /// attempt and does not fall back to offline public payment when the Dispatch is
    /// unavailable.
    pub async fn pay_without_request_staged<F, Fut>(
        &mut self,
        payment: UnrequestedPayment,
        commit: F,
    ) -> PayResult
    where
        F: FnOnce(StagedAttempt) -> Fut + Send,
        Fut: Future<Output = CommitOutcome> + Send,
    {
        let _delivery = self.delivery_operation();
        let mut public_failures = Vec::new();
        let commit: StagedCommit<'_> = Box::new(move |staged| Box::pin(commit(staged)));
        let outcome =
            on_heap(|| self.pay_without_request_inner(payment, Some(commit), &mut public_failures))
                .await;
        self.finish_pay_result(outcome, public_failures).await
    }

    /// The destination a payment without a request uses now, chosen under the same checks for
    /// the payment and, with [`Reads::Only`], for its preview (Paykit spec 8.1, "Showing the
    /// destination"; 8.4). A name in `options` is taken into [`PayOptions::named`], and only
    /// that destination is returned. The payee's `identity.json` judged every list or public
    /// record chosen from, so the destination passes the checks the payment makes of it
    /// before its first write ([`Paykit::payee_checks_before_write`]) at this moment.
    pub(crate) async fn unrequested_destination(
        &mut self,
        payee: &[u8; 32],
        amount: &PaymentAmount,
        options: &mut PayOptions,
        reads: Reads,
        public_failures: &mut Vec<PublicAppFailure>,
    ) -> Result<Found> {
        fits_the_proof(amount)?;
        options.previewing = reads == Reads::Only;
        self.payment_gates(reads, Initiator::User).await?;
        let shown_amount = Named::take(options, false)?;
        on_heap(|| self.look_ahead_payment(payee, false, None, options, Initiator::User)).await?;
        // A payment to a blocked payee is made only once the user confirms it (Paykit spec
        // 8.1; v0.1 refused any payment to a blocked peer).
        let blocked = self.denied_reading(payee, reads).await?;
        let pricing = Pricing::unrequested(amount);
        let chosen = Box::pin(self.list_destination(
            payee,
            options.list_app,
            None,
            &pricing,
            options,
            public_failures,
        ))
        .await;
        // Before the journal entry, the attempt and any record write (Paykit spec 8.4).
        let mut found = match Named::judge(options, shown_amount.as_ref(), chosen)? {
            Ok(found) => found,
            Err(gone) => {
                // Read again for every app: the failures told are that read's.
                public_failures.clear();
                let current = Box::pin(self.list_destination(
                    payee,
                    None,
                    None,
                    &pricing,
                    &gone.unnamed,
                    public_failures,
                ))
                .await;
                return Err(gone.refusal(current));
            }
        };
        if blocked {
            found.hold_blocked(reads, options.blocked_confirmed.as_ref(), |amount| {
                BlockedPayment {
                    payee: *payee,
                    request: None,
                    period: None,
                    amount,
                }
            })?;
        }
        Ok(found)
    }

    async fn pay_without_request_inner(
        &mut self,
        mut payment: UnrequestedPayment,
        commit: Option<StagedCommit<'_>>,
        public_failures: &mut Vec<PublicAppFailure>,
    ) -> Result<PayOutcome> {
        // The proof carries the amount: any number of leading zeros goes here, for the reason
        // [`Paykit::unrequested_destination`] bounds the asset.
        payment.amount.value = Decimal::from_scaled(payment.amount.value.scaled());
        // Lives as long as the payment, which then doesn't look the payee up twice.
        let mut _judging = None;
        // The payee's newer list, or their withdrawal of it, may wait to be judged. Nothing
        // that waits changes what a public endpoint is paid (Paykit spec 8.1, "Messages not
        // judged yet").
        if matches!(payment.options.mode, PaymentMode::Private) {
            self.payment_gates(Reads::Writing, Initiator::User).await?;
            while let Some(judging) =
                on_heap(|| self.judges_first(&payment.payee, false, None, &payment.options)).await?
            {
                _judging = Some(judging);
                on_heap(|| self.judge_before_payment()).await?;
            }
        }
        let mut options = payment.options;
        let Chosen {
            destination,
            carrier,
            reserve,
            bound,
            payment_amount,
            ..
        } = on_heap(|| {
            self.unrequested_destination(
                &payment.payee,
                &payment.amount,
                &mut options,
                Reads::Writing,
                public_failures,
            )
        })
        .await?
        .first;
        let attempt_id = AttemptId::generate()?;
        let obligation = self.payment_obligation(&attempt_id);
        let deadline = match self.read_claim(&obligation).await {
            Ok(_) => Some(
                self.recent_service_time(&obligation)
                    .await?
                    .saturating_add(UNREQUESTED_DEADLINE_MS),
            ),
            // A read the host ended says nothing about the Dispatch, so it is no reason to pay
            // offline.
            Err(PaykitError::Client(error))
                if dispatch_unavailable(&error) && !crate::outbound::gave_way(&error) =>
            {
                if commit.is_some()
                    || !matches!(options.mode, PaymentMode::Public(_))
                    || options.endpoint.as_ref() != Some(&destination.endpoint_id()?)
                    || destination.source()? != DestinationSource::Public
                    || destination.single_use
                    || reserve.is_some()
                {
                    return Err(Refusal::DispatchUnavailable(error.to_string()).into());
                }
                None
            }
            Err(error) => return Err(error),
        };
        let own = self.identity();
        let natural = natural_key::payer_payment_record(&own, &attempt_id);
        let entry = JournalEntry {
            user_started: true,
            allowance: None,
            attempt_id: attempt_id.to_text(),
            obligation: self.payment_obligation(&attempt_id),
            payee: payment.payee,
            request_hash: None,
            natural_key: natural.clone(),
            amount: KeptAmount::of(&payment.amount),
            payment_amount: KeptAmount::of(&payment_amount),
            destination,
            deadline,
            stage: Stage::Recorded,
            step: None,
            label: None,
            payment_reference: None,
            acceptance_owed: false,
            acceptance_msg_id: None,
            acceptance_plaintext: None,
            acceptance_cert: None,
            acceptance_released: false,
            acceptance_withdrawn: false,
            rail_proof: None,
            paid_at_ms: None,
            proof_msg_id: None,
            offline: None,
            commit_pending: false,
            staged_blocked_confirmed: false,
            staged_unconfirmed_identity: None,
            staged_doubt_confirmed: Vec::new(),
            ended_unfunded: false,
            history_vouched: false,
            restored: false,
            journaled_at_ms: self.now(),
            allowance_expires_at_ms: None,
            carrier: None,
            carrier_record: None,
            read_limits: None,
            attempt_proof: None,
            failed_by_method: false,
            ask_method: false,
            never_dispatched: false,
            user_paid: false,
            request: None,
            record_held: false,
            record_not_here: false,
            transfer_bound: Some(bound),
            price: None,
            failed_on_claim: false,
            failed_before_call: false,
            user_resolved: None,
            billing_period: None,
        };
        if deadline.is_none() {
            crate::paykit::check_orphan_window_override(
                options.orphan_after_s,
                &self.config,
                self.rail.as_ref(),
            )?;
            return on_heap(|| self.pay_public_offline(entry, carrier, &options)).await;
        }
        // The other plans read it beside the claim they judge ([`Paykit::payable_claim`]).
        self.own_identity_confirmed(true).await??;
        let record = self.rebuilt_record(&entry)?;
        on_heap(|| {
            self.execute_with_commit(
                Plan {
                    entry,
                    record: ActivityTarget::payer(natural),
                    carrier,
                    step: 0,
                    reserve,
                    create: Some(record),
                    on_record: None,
                    allowance: None,
                    by: Initiator::User,
                    unconfirmed: options.unconfirmed_identity_confirmed,
                    blocked_confirmed: options.blocked_confirmed,
                    // Its obligation is its own, with no earlier attempt to doubt.
                    doubt_confirmed: Vec::new(),
                    end_hold: None,
                    subscription_confirmed: false,
                    conditions: Vec::new(),
                    record_writes: Vec::new(),
                    orphan_after_s: options.orphan_after_s,
                },
                commit,
            )
        })
        .await
    }

    /// The payments in the journal, each with the payee's receipt of it, if the payer's
    /// record holds one, and the Allowance it was made under, if any. A `Finished` or
    /// `Abandoned` payment leaves the journal once past its claim's window
    /// ([`Paykit::resume_payments`], "Journal pruning"). A payment settled since the backup a
    /// restore came from isn't brought back here: its request shows it paid, and under which
    /// Allowance ([`crate::RequestView::allowance`], [`crate::PeriodView::allowance`]).
    ///
    /// # Errors
    ///
    /// A store failure.
    pub async fn payments(&self) -> Result<Vec<PaymentView>> {
        let mut out = Vec::new();
        let journal = self.shown_journal().await?;
        self.make_room(journal.len());
        for payment in journal {
            out.push(self.payment_view(payment).await?);
        }
        Ok(out)
    }

    /// The payment of `attempt`, as [`Paykit::payments`] shows it; `None` when the journal
    /// doesn't hold it. No other payment is read.
    ///
    /// # Errors
    ///
    /// A store failure.
    pub async fn payment(&self, attempt: &AttemptId) -> Result<Option<PaymentView>> {
        let facts = self
            .local_get::<state::StoredFacts>(&key::attempt_facts(attempt))
            .await?;
        let entry = self
            .local_get::<state::ShownEntry>(&key::journal(attempt))
            .await?;
        match entry {
            Some(entry) => {
                let shown = entry.with_facts(facts.as_ref())?;
                self.payment_view(shown).await.map(Some)
            }
            None => Ok(None),
        }
    }

    /// `payment` with the payee's receipt of it and the Allowance it was made under.
    async fn payment_view(&self, payment: state::ShownPayment) -> Result<PaymentView> {
        let state::ShownPayment {
            mut view,
            allowance,
            natural_key,
        } = payment;
        if let Some(under) = allowance {
            view.allowance = Some(self.allowance_key(&view.payee, &under)?);
        }
        let target = ActivityTarget::payer(natural_key);
        let key = self.activity_key(&target)?;
        let held = self.app.shared_record(&key).await?;
        let its_own = |receipt: &crate::ReceivedReceipt| receipt.attempt_id == view.attempt_id;
        let here = held
            .as_ref()
            .and_then(|held| self.bind_shown(held, target.side.side(), None));
        let mut receipt = match here {
            Some(record) => self.received_receipt_of(key, &record).await?,
            None => None,
        }
        .filter(its_own);
        // The history files are read only for one that the record here doesn't have.
        if receipt.is_none() {
            if let Some((record, _)) = self.shown_activity(&target, held.as_ref()).await? {
                let shown = self.received_receipt_of(key, &record).await?;
                receipt = shown.filter(its_own);
            }
        }
        view.receipt = receipt;
        Ok(view)
    }

    /// The payments in the journal, by their entries and what the payment method said of them.
    pub(crate) async fn shown_journal(&self) -> Result<Vec<state::ShownPayment>> {
        let mut facts = self.facts_by_attempt().await?;
        self.local_scan::<state::ShownEntry>(key::JOURNAL)
            .await?
            .into_iter()
            .map(|(attempt, entry)| entry.with_facts(facts.remove(&attempt).as_ref()))
            .collect()
    }

    /// Write the payer's activity record of a payment whose outcome waits on it again, and
    /// settle the outcome with it ([`PayOutcome::RecordHeld`], Paykit spec 7.2 step 3): the
    /// user has seen that the record holds a value that doesn't read, and has it replaced.
    /// The record is rebuilt from the journal, the request kept with the entry or a payment
    /// without a request's own members, with the acceptance and the proof, and written over
    /// the version the app holds, in the batch that writes `done` and queues the proof. A
    /// record that changed since is read again and refused with
    /// [`PaykitError::Conflict`]: the user looks again. A record that reads by then is
    /// updated as at any outcome. When recovery shows a different signed write at the held
    /// version, the payment stays [`PayOutcome::RecordHeld`] until the client accepts the
    /// matching write or a successor.
    ///
    /// Replacing it drops whatever the unreadable value held: a reader that saw a role the
    /// rebuilt record lacks ignores and flags the write (Paykit wire 5.3, "Seen roles").
    ///
    /// # Errors
    ///
    /// [`Refusal::NotFound`] for an attempt whose outcome doesn't wait on its record;
    /// [`PaykitError::Conflict`] as above; [`Refusal::NotNow`] naming the scope keys while
    /// the record's value is sealed under a key the app doesn't hold yet, which opens once
    /// it comes and is never replaced meanwhile; the client's errors.
    pub async fn repair_activity_record(&mut self, attempt_id: &AttemptId) -> Result<PayOutcome> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        // The call's future goes on the heap, as `receive`'s does: it nests deep.
        on_heap(|| self.repair_activity_record_inner(attempt_id)).await
    }

    async fn repair_activity_record_inner(&mut self, attempt_id: &AttemptId) -> Result<PayOutcome> {
        self.refresh_own()?;
        on_heap(|| self.first_read_before_writing()).await?;
        self.refresh_own()?;
        // A repair writes over a value the app can't read, on the user's word: it waits for
        // the records to be listed, a wider certificate's keys included.
        self.records_known().await?;
        self.require_pay()?;
        let mut entry = self
            .journal_entry(attempt_id)
            .await?
            .filter(|e| e.record_held && e.stage == Stage::RailPaid)
            .ok_or(Refusal::NotFound)?;
        match on_heap(|| self.write_outcome(&mut entry, true, true, None)).await? {
            Written::Done => {}
            Written::Held => {
                return Ok(PayOutcome::RecordHeld {
                    attempt_id: *attempt_id,
                })
            }
            Written::Divergent(record) => {
                return Ok(PayOutcome::RecordDivergent {
                    attempt_id: *attempt_id,
                    record,
                })
            }
            // Only a failure is refused this way; this writes a payment made.
            Written::PaidSeen | Written::Unsettled => {
                return Ok(PayOutcome::Uncertain {
                    attempt_id: *attempt_id,
                })
            }
        }
        if let Some(msg_id) = entry.proof_msg_id.clone() {
            // The outcome is written and the proof queued with it: the payment is reported
            // `Paid`, and a delivery failure, a stop included, is the outbox's to meet again.
            let _ = self.send_message(&msg_id, Initiator::User).await;
        }
        Ok(PayOutcome::Paid {
            attempt_id: *attempt_id,
            proof_msg_id: entry.proof_msg_id.clone(),
        })
    }

    /// The journal, every entry read back bound to its key (`state::Stored`), as the
    /// method's word says it stands ([`JournalEntry::with_facts`]).
    pub(crate) async fn journal(&self) -> Result<Vec<JournalEntry>> {
        Ok(self
            .journal_with_facts()
            .await?
            .into_iter()
            .map(|(entry, _)| entry)
            .collect())
    }

    /// The journal entries a resume goes over, by attempt: those whose row is open
    /// ([`state::JournalRow`]). An entry whose row isn't is over, with nothing left to ask
    /// about it, and isn't read. The entry of a payment that is over is only looked at
    /// ([`state::ListedEntry`]): the step needs how it stands, and reads it in full before it
    /// does anything about it. Any other entry is checked in full here, so one with work left
    /// that doesn't bind stops the call, and so does a row whose entry is missing or pays
    /// another claim.
    async fn listed_journal(&self) -> Result<Vec<state::ListedEntry>> {
        Ok(self.listed_and_bounds().await?.0)
    }

    /// [`Paykit::listed_journal`], and from when each entry that isn't on the list may be
    /// pruned, by its row, from the same read of the rows: the claim, the attempt and the
    /// bound, none for one kept for good.
    async fn listed_and_bounds(
        &self,
    ) -> Result<(Vec<state::ListedEntry>, Vec<([u8; 32], AttemptId, u64)>)> {
        let mut journal = Vec::new();
        let mut bounds = Vec::new();
        for (obligation, attempt, row) in self.journal_rows().await? {
            if let state::JournalRow::Over { prune_from_ms } = row {
                bounds.extend(prune_from_ms.map(|bound| (obligation, attempt, bound)));
                continue;
            }
            let listed = self.listed_entry(&attempt, &obligation).await?;
            if !listed.over() {
                self.listed_in_full(&listed).await?;
            }
            journal.push(listed);
        }
        journal.sort_by_cached_key(|listed| listed.attempt().to_text());
        Ok((journal, bounds))
    }

    /// The row of every journal entry, with the claim and the attempt it names.
    pub(crate) async fn journal_rows(
        &self,
    ) -> Result<Vec<([u8; 32], AttemptId, state::JournalRow)>> {
        self.local_scan::<state::JournalRow>(key::JOURNAL_ROWS)
            .await?
            .into_iter()
            .map(|(rest, row)| {
                let (obligation, attempt) = state::journal_row_names(&rest)?;
                Ok((obligation, attempt, row))
            })
            .collect()
    }

    /// Refuse a store where a payment or a resume would miss an entry of `journal`, the whole
    /// of it as a reconcile reads it: one without a row, or whose row says it is over while it
    /// isn't settled ([`state::JournalRow`]). Refuse one with a row whose entry is gone too: the
    /// payment it stood for would be missed. An entry's row is written and deleted in its own
    /// commit, so only a damaged store holds either.
    pub(crate) async fn check_journal_rows(&self, journal: &[JournalEntry]) -> Result<()> {
        let rows: HashMap<_, _> = self
            .journal_rows()
            .await?
            .into_iter()
            .map(|(obligation, attempt, row)| ((obligation, attempt), row))
            .collect();
        for entry in journal {
            match rows.get(&(entry.obligation, entry.attempt()?)) {
                Some(state::JournalRow::Open) => {}
                Some(state::JournalRow::Over { .. }) if entry.settled() => {}
                Some(state::JournalRow::Over { .. }) | None => return Err(PaykitError::corrupt()),
            }
        }
        // Every entry has its own row by now, so one row more has no entry.
        if rows.len() != journal.len() {
            return Err(PaykitError::corrupt());
        }
        Ok(())
    }

    /// The entry that the row of `attempt` under `obligation` names, only looked at, through
    /// the method's word. One that is missing or pays another claim is a corrupt store.
    async fn listed_entry(
        &self,
        attempt: &AttemptId,
        obligation: &[u8; 32],
    ) -> Result<state::ListedEntry> {
        self.looked_at(attempt)
            .await?
            .filter(|listed| listed.obligation() == obligation)
            .ok_or_else(PaykitError::corrupt)
    }

    /// The journal entry of `attempt`, only looked at ([`state::ListedEntry`]), through the
    /// method's word.
    async fn looked_at(&self, attempt: &AttemptId) -> Result<Option<state::ListedEntry>> {
        let Some(listed) = self
            .local_get::<state::ListedEntry>(&key::journal(attempt))
            .await?
        else {
            return Ok(None);
        };
        let facts = self.local_get(&key::attempt_facts(attempt)).await?;
        listed.with_facts(facts).map(Some)
    }

    /// Every journal entry only looked at ([`state::ListedEntry`]), whatever its stage, and the
    /// facts no journal entry holds, from the same two scans.
    pub(crate) async fn listed_and_loose_facts(
        &self,
    ) -> Result<(Vec<state::ListedEntry>, Vec<AttemptFacts>)> {
        let mut facts = self.facts_by_attempt().await?;
        let mut journal = Vec::new();
        for (rest, listed) in self.local_scan::<state::ListedEntry>(key::JOURNAL).await? {
            journal.push(listed.with_facts(facts.remove(&rest))?);
        }
        let loose = facts.into_values().map(state::StoredFacts::into_facts);
        Ok((journal, loose.collect()))
    }

    /// The entry `listed` as the journal holds it, read in full ([`Paykit::journal_entry`]).
    pub(crate) async fn listed_in_full(&self, listed: &state::ListedEntry) -> Result<JournalEntry> {
        self.journal_entry_on(listed.attempt(), listed.obligation())
            .await?
            .ok_or_else(PaykitError::corrupt)
    }

    /// What the payment method said of every attempt, each named by its key past the prefix,
    /// the attempt ID, as a scan of the journal names its entry.
    async fn facts_by_attempt(&self) -> Result<HashMap<String, state::StoredFacts>> {
        Ok(self
            .local_scan::<state::StoredFacts>(key::ATTEMPT_FACTS)
            .await?
            .into_iter()
            .collect())
    }

    /// [`Paykit::journal`], each entry with the facts laid over it ([`AttemptFacts`]): the
    /// one read of the whole journal in full.
    pub(crate) async fn journal_with_facts(&self) -> Result<Vec<(JournalEntry, AttemptFacts)>> {
        Ok(self.journal_and_loose_facts().await?.0)
    }

    /// [`Paykit::journal_with_facts`], and the facts no journal entry holds, from the same two
    /// scans.
    pub(crate) async fn journal_and_loose_facts(
        &self,
    ) -> Result<(Vec<(JournalEntry, AttemptFacts)>, Vec<AttemptFacts>)> {
        let mut facts = self.facts_by_attempt().await?;
        let journal = self
            .local_scan::<state::StoredEntry>(key::JOURNAL)
            .await?
            .into_iter()
            .map(|(_, stored)| {
                let attempt = stored.attempt()?;
                // A scan names each value by its key past the prefix: the attempt ID.
                let kept = facts.remove(&attempt.to_text());
                Ok((
                    stored.with_facts(kept.as_ref())?,
                    kept.map_or_else(
                        || AttemptFacts::of(&attempt),
                        state::StoredFacts::into_facts,
                    ),
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let loose = facts
            .into_values()
            .map(state::StoredFacts::into_facts)
            .collect();
        Ok((journal, loose))
    }

    /// Every journal entry of `obligation`, finished ones included, each read in full with the
    /// facts laid over it ([`Paykit::journal_entry`]). They are found by their rows
    /// ([`state::JournalRow`]), so no entry of another claim is read. A row that doesn't read,
    /// or whose entry is missing or pays another claim, is a corrupt store.
    pub(crate) async fn journal_for_obligation(
        &self,
        obligation: &[u8; 32],
    ) -> Result<Vec<JournalEntry>> {
        let mut out = Vec::new();
        let rows = key::journal_rows_of(obligation);
        for (attempt, _) in self.local_scan::<state::JournalRow>(&rows).await? {
            let attempt = AttemptId::parse(&attempt).map_err(|_| PaykitError::corrupt())?;
            out.push(
                self.journal_entry_on(&attempt, obligation)
                    .await?
                    .ok_or_else(PaykitError::corrupt)?,
            );
        }
        Ok(out)
    }

    /// The journal entry of `attempt`, read back checked and bound to its key: of that
    /// attempt, its claim key the one its payee and request, or its attempt for a payment
    /// without a request, blind to, its record the one its request or attempt names
    /// (`state::Stored`).
    ///
    /// # Errors
    ///
    /// A store failure, or an entry that doesn't read or isn't the attempt its key names.
    pub(crate) async fn journal_entry(&self, attempt: &AttemptId) -> Result<Option<JournalEntry>> {
        let facts = self
            .local_get::<state::StoredFacts>(&key::attempt_facts(attempt))
            .await?;
        self.local_get::<state::StoredEntry>(&key::journal(attempt))
            .await?
            .map(|entry| entry.with_facts(facts.as_ref()))
            .transpose()
    }

    /// What this app keeps beside `attempt`'s journal entry ([`AttemptFacts`]).
    pub(crate) async fn attempt_facts(&self, attempt: &AttemptId) -> Result<Option<AttemptFacts>> {
        Ok(self
            .local_get::<state::StoredFacts>(&key::attempt_facts(attempt))
            .await?
            .map(state::StoredFacts::into_facts))
    }

    /// Keep that the method's history is still to be asked about `attempt`, a handoff about to
    /// finish with no word from the method ([`JournalEntry::ask_method`], Paykit spec 7.2,
    /// "What a payment method declares"): one local commit of its facts alone, made before
    /// the batch that finishes the entry is submitted. The entry reads as asked about only
    /// where its facts ask ([`JournalEntry::with_facts`]), so the facts lead: a crash between
    /// the two leaves them asking beside an entry not yet finished, which reads as asked about
    /// once the batch applies, never the other way round. Facts that hold a proof or the
    /// method's failure are left as they are: the method has answered.
    ///
    /// # Errors
    ///
    /// A store failure; a corrupt store for facts that don't read or a change that doesn't
    /// grow them.
    pub(crate) async fn keep_asking_method(&mut self, attempt: &AttemptId) -> Result<()> {
        let held = self
            .attempt_facts(attempt)
            .await?
            .unwrap_or_else(|| AttemptFacts::of(attempt));
        if held.proof.is_some() || held.method_failed || held.ask_again {
            return Ok(());
        }
        let next = AttemptFacts {
            ask_again: true,
            ..held.clone()
        };
        next.check()?;
        if !held.grows_to(&next) {
            return Err(PaykitError::corrupt());
        }
        let mut tx = state::Tx::default();
        tx.put(&key::attempt_facts(attempt), &next)?;
        self.local_commit(tx).await
    }

    /// Keep that this installation saw `attempt`'s payment made, for `obligation`, where
    /// `source` shows it ([`AttemptFacts::paid_seen`]), whether this installation journaled
    /// the attempt or not, and name the obligation paid, by `deadline`, in the same local
    /// commit ([`state::ObligationPaidSeen`]), never touching a journal entry: a claim that
    /// later shows the attempt `unknown`, or is rebuilt or deleted, a payer record written
    /// again without its proof, or a SETTLED mark no longer kept, doesn't hide the payment,
    /// and no confirmation of a doubt passes it (Paykit spec 7.1, No new attempt once paid).
    /// Only a strong source is kept ([`PaidSource::is_strong`]): a weak one changes nothing.
    /// A sighting takes the place of one it stands above ([`PaidSource::standing`]): a weak
    /// one a record kept from before holds, or the method's proof kept as the sighting, which
    /// keeps the facts no longer than its entry and record, where a source independent of it
    /// now shows the payment, which keeps them while the Allowance ledger may list the
    /// attempt (Paykit spec 8.3). Otherwise the first stays.
    ///
    /// # Errors
    ///
    /// A store failure; a corrupt store for a sighting of another obligation than the one
    /// held.
    ///
    /// [`PaidSource::is_strong`]: crate::journal::PaidSource::is_strong
    /// [`PaidSource::standing`]: crate::journal::PaidSource::standing
    pub(crate) async fn saw_paid(
        &mut self,
        attempt: &AttemptId,
        obligation: [u8; 32],
        source: crate::journal::PaidSource,
        deadline: Option<u64>,
    ) -> Result<()> {
        let mut tx = state::Tx::default();
        let sighting = KeptSighting {
            attempt: *attempt,
            obligation,
            source,
            deadline,
        };
        if self.stage_kept_reads(&mut tx, &[sighting], &[]).await? {
            self.local_commit(tx).await?;
        }
        Ok(())
    }

    /// Add to `tx` what [`Paykit::saw_paid`] keeps of each of `sightings`, and what
    /// [`Paykit::keep_history_listed`] keeps of each attempt in `listed`, for a caller that
    /// keeps them in the commit of what it read them for: each attempt's facts and each
    /// obligation's paid record are built up across all of them and put once, so several
    /// attempts of one obligation are all named. `false` where nothing changes.
    ///
    /// # Errors
    ///
    /// As [`Paykit::saw_paid`].
    pub(crate) async fn stage_kept_reads(
        &self,
        tx: &mut state::Tx,
        sightings: &[KeptSighting],
        listed: &[(AttemptId, [u8; 32], bool)],
    ) -> Result<bool> {
        let mut facts: std::collections::BTreeMap<AttemptId, (AttemptFacts, AttemptFacts)> =
            std::collections::BTreeMap::new();
        // Each obligation's paid record as held, and as built up so far.
        type Named = Option<state::ObligationPaidSeen>;
        let mut named: std::collections::BTreeMap<[u8; 32], (Named, Named)> =
            std::collections::BTreeMap::new();
        for sighting in sightings.iter().filter(|s| s.source.is_strong()) {
            let attempt = &sighting.attempt;
            if let std::collections::btree_map::Entry::Vacant(slot) = facts.entry(*attempt) {
                let held = self
                    .attempt_facts(attempt)
                    .await?
                    .unwrap_or_else(|| AttemptFacts::of(attempt));
                slot.insert((held.clone(), held));
            }
            let (_, next) = facts.get_mut(attempt).ok_or_else(PaykitError::corrupt)?;
            match &next.paid_seen {
                Some(seen) if seen.obligation != sighting.obligation => {
                    return Err(PaykitError::corrupt())
                }
                Some(seen) if seen.source.standing() >= sighting.source.standing() => {}
                _ => {
                    next.paid_seen = Some(crate::journal::PaidSeen {
                        source: sighting.source,
                        obligation: sighting.obligation,
                        first_seen_ms: self.now(),
                    });
                }
            }
            if let std::collections::btree_map::Entry::Vacant(slot) =
                named.entry(sighting.obligation)
            {
                let held = self
                    .local_get::<state::ObligationPaidSeen>(&key::obligation_paid_seen(
                        &sighting.obligation,
                    ))
                    .await?;
                slot.insert((held.clone(), held));
            }
            let (_, so_far) = named
                .get_mut(&sighting.obligation)
                .ok_or_else(PaykitError::corrupt)?;
            *so_far = Some(state::ObligationPaidSeen::with(
                so_far.take(),
                attempt,
                sighting.deadline,
            ));
        }
        for (attempt, obligation, pending) in listed {
            // Kept as [`Paykit::keep_history_listed`] keeps them: the listing only for an
            // entry on this claim, the doubt also with no entry.
            let entry = self
                .local_get::<state::StoredEntry>(&key::journal(attempt))
                .await?;
            let running = *pending && shown_running(entry.as_ref(), obligation);
            let on_claim = entry.is_some_and(|entry| entry.obligation() == *obligation);
            if !on_claim && !running {
                continue;
            }
            if let std::collections::btree_map::Entry::Vacant(slot) = facts.entry(*attempt) {
                let held = self
                    .attempt_facts(attempt)
                    .await?
                    .unwrap_or_else(|| AttemptFacts::of(attempt));
                slot.insert((held.clone(), held));
            }
            let (_, next) = facts.get_mut(attempt).ok_or_else(PaykitError::corrupt)?;
            next.history_listed |= on_claim;
            if running {
                next.see_running(obligation, true)?;
            }
        }
        let mut changed = false;
        for (attempt, (held, next)) in facts {
            if next == held {
                continue;
            }
            next.check()?;
            if !held.grows_to(&next) {
                return Err(PaykitError::corrupt());
            }
            tx.put(&key::attempt_facts(&attempt), &next)?;
            changed = true;
        }
        for (obligation, (held, next)) in named {
            let Some(next) = next.filter(|next| held.as_ref() != Some(next)) else {
                continue;
            };
            tx.put(&key::obligation_paid_seen(&obligation), &next)?;
            changed = true;
        }
        Ok(changed)
    }

    /// The sighting `attempt`'s facts hold ([`AttemptFacts::paid_seen`]), of `obligation`,
    /// `None` where they hold none. A sighting standing at least as high as another source
    /// ([`PaidSource::standing`]) is one [`Paykit::saw_paid`] wouldn't replace with it.
    ///
    /// # Errors
    ///
    /// A store failure; a corrupt store for a sighting of another obligation.
    ///
    /// [`PaidSource::standing`]: crate::journal::PaidSource::standing
    pub(crate) async fn held_sighting(
        &self,
        attempt: &AttemptId,
        obligation: [u8; 32],
    ) -> Result<Option<crate::journal::PaidSeen>> {
        match self
            .attempt_facts(attempt)
            .await?
            .and_then(|facts| facts.paid_seen)
        {
            Some(seen) if seen.obligation != obligation => Err(PaykitError::corrupt()),
            seen => Ok(seen),
        }
    }

    /// Add to `tx` that `attempt` of `obligation` was seen paid, by the claim's `deadline`
    /// ([`state::ObligationPaidSeen`]): `false` where the record already says so. The caller
    /// writes the attempt's strong sighting of `obligation` in the same commit.
    async fn name_seen_paid(
        &self,
        tx: &mut state::Tx,
        obligation: &[u8; 32],
        attempt: &AttemptId,
        deadline: Option<u64>,
    ) -> Result<bool> {
        let key = key::obligation_paid_seen(obligation);
        let held = self.local_get::<state::ObligationPaidSeen>(&key).await?;
        let next = state::ObligationPaidSeen::with(held.clone(), attempt, deadline);
        if held.as_ref() == Some(&next) {
            return Ok(false);
        }
        tx.put(&key, &next)?;
        Ok(true)
    }

    /// Whether `obligation` was named seen paid ([`state::ObligationPaidSeen`]): each attempt
    /// named must hold a strong sighting of it in its facts, written in the same commit, or
    /// the store is corrupt.
    pub(crate) async fn obligation_seen_paid(&self, obligation: &[u8; 32]) -> Result<bool> {
        let Some(named) = self
            .local_get::<state::ObligationPaidSeen>(&key::obligation_paid_seen(obligation))
            .await?
        else {
            return Ok(false);
        };
        for attempt in named.attempt_ids()? {
            let facts = self.attempt_facts(&attempt).await?;
            state::ObligationPaidSeen::named_sighting(obligation, facts.as_ref())?;
        }
        Ok(true)
    }

    /// Whether the record of an obligation seen paid (`ps/`) names `attempt`, for the
    /// obligation its facts' sighting is of: such facts stay while it names them.
    async fn named_seen_paid(&self, attempt: &AttemptId, facts: &AttemptFacts) -> Result<bool> {
        let Some(seen) = &facts.paid_seen else {
            return Ok(false);
        };
        Ok(self
            .local_get::<state::ObligationPaidSeen>(&key::obligation_paid_seen(&seen.obligation))
            .await?
            .is_some_and(|named| named.attempts.contains(&attempt.to_text())))
    }

    /// Where `attempt`'s payment was first seen made by a strong source, `None` where none
    /// showed it: the sighting kept ([`Paykit::saw_paid`]), or the method's proof its journal
    /// entry holds. A weak sighting a record kept from before holds reads as none
    /// ([`PaidSource::is_strong`]): it neither stops a `failed` nor keeps a failed attempt
    /// counted (Paykit spec 7.2, "Failed means definitively not paid"; 8.3, `failed`
    /// releases).
    ///
    /// [`PaidSource::is_strong`]: crate::journal::PaidSource::is_strong
    pub(crate) async fn paid_seen(
        &self,
        attempt: &AttemptId,
    ) -> Result<Option<crate::journal::PaidSeen>> {
        // One read of the facts serves both: the sighting kept, and the overlay the journal
        // entry is read through, as [`Paykit::journal_entry`] lays it.
        let stored = self
            .local_get::<state::StoredFacts>(&key::attempt_facts(attempt))
            .await?;
        if let Some(seen) = stored
            .as_ref()
            .and_then(|facts| facts.facts().paid_seen)
            .filter(|seen| seen.source.is_strong())
        {
            return Ok(Some(seen));
        }
        Ok(self
            .local_get::<state::StoredEntry>(&key::journal(attempt))
            .await?
            .map(|entry| entry.with_facts(stored.as_ref()))
            .transpose()?
            .filter(|entry| entry.rail_proof.is_some())
            .map(|entry| crate::journal::PaidSeen {
                source: crate::journal::PaidSource::MethodProof,
                obligation: entry.obligation,
                first_seen_ms: entry.paid_at_ms.unwrap_or(entry.journaled_at_ms),
            }))
    }

    /// [`Paykit::paid_seen`] for each of `attempts`, those seen paid only.
    pub(crate) async fn paid_seen_of(
        &self,
        attempts: &[AttemptId],
    ) -> Result<std::collections::BTreeMap<AttemptId, crate::journal::PaidSeen>> {
        let mut seen = std::collections::BTreeMap::new();
        for attempt in attempts {
            if let Some(sighting) = self.paid_seen(attempt).await? {
                seen.insert(*attempt, sighting);
            }
        }
        Ok(seen)
    }

    /// Add to `tx` what changes of `attempt`'s facts once an Allowance ledger read this
    /// installation accepts no longer lists the attempt: deleted where no journal entry is
    /// left beside them, and marked dropped where one is, so the journal's pruning deletes
    /// them with the entry ([`AttemptFacts::ledger_dropped`]); marked too, with no entry,
    /// where they keep the doubt a running payment left ([`AttemptFacts::running_seen`]),
    /// which goes only by its own ends. Nothing where none are kept.
    /// The facts are read now and only grow ([`AttemptFacts::grows_to`]); `tx` goes in a
    /// local commit, never in a batch, whose kept copy could put an older snapshot back.
    /// Corrupt facts, an entry they don't bind to or a change that doesn't grow them, fail
    /// the ledger read that would accept the drop, as the same record of a listed attempt
    /// whose sighting the read asks for fails it ([`Paykit::paid_seen`]).
    pub(crate) async fn ledger_dropped(
        &self,
        attempt: &AttemptId,
        tx: &mut state::Tx,
    ) -> Result<()> {
        let key = key::attempt_facts(attempt);
        let Some(stored) = self.local_get::<state::StoredFacts>(&key).await? else {
            return Ok(());
        };
        // Facts the record of an obligation seen paid (`ps/`) names stay while it names
        // them, marked, and go with it (`Paykit::prune_journal`): the obligation is paid
        // whatever the ledger lists.
        let named = self.named_seen_paid(attempt, stored.facts()).await?;
        // The entry is read through the facts just read, as [`Paykit::journal_entry`] reads
        // it, so an entry the facts don't bind to is still a corrupt store.
        let journaled = self
            .local_get::<state::StoredEntry>(&key::journal(attempt))
            .await?
            .map(|entry| entry.with_facts(Some(&stored)))
            .transpose()?
            .is_some();
        // The doubt a running payment left stays too, marked, until its own ends retire it
        // (`Paykit::retire_doubts`): the ledger's drop says nothing of whether the money
        // moved (Paykit spec 7.2; 8.3, Pending holds a failure).
        let running = stored.facts().running_seen.is_some();
        if !journaled && !named && !running {
            tx.delete(&key);
            return Ok(());
        }
        let held = stored.into_facts();
        if held.ledger_dropped {
            return Ok(());
        }
        let next = AttemptFacts {
            ledger_dropped: true,
            ..held.clone()
        };
        if !held.grows_to(&next) {
            return Err(PaykitError::corrupt());
        }
        tx.put(&key, &next)?;
        Ok(())
    }

    /// Keep what the payment method said of `entry`'s attempt, with the entry, in one commit
    /// ([`AttemptFacts`]): `change` makes the new facts from the ones held. Only the places
    /// that learn the method's word call it: the history pass, a payment's own answer, the
    /// recheck, a reconcile, the outcome that sent the proof, and the outcome that reads the
    /// claim's failure beside a proof. The facts only grow ([`AttemptFacts::grows_to`]): a
    /// change that would lose a proof, the `msg_id` it was sent under or the method's failure
    /// is refused as a corrupt store and writes nothing, in every build.
    ///
    /// The commit that first gives the facts a proof learned while the claim showed the
    /// attempt `failed` (`failed_on_claim`) also names the obligation paid, by the entry's
    /// deadline, with a strong sighting of it beside the proof
    /// ([`state::ObligationPaidSeen`]): whichever caller learns it, the obligation stays paid
    /// once no claim lists the attempt (Paykit spec 7.1, No new attempt once paid).
    pub(crate) async fn learn(
        &mut self,
        entry: &mut JournalEntry,
        change: impl FnOnce(&mut AttemptFacts),
    ) -> Result<()> {
        self.learn_with(entry, None, change).await
    }

    /// [`Paykit::learn`] with an optional extra local write committed atomically alongside the
    /// journal entry and its [`AttemptFacts`].
    async fn learn_with(
        &mut self,
        entry: &mut JournalEntry,
        extra: Option<LocalWrite>,
        change: impl FnOnce(&mut AttemptFacts),
    ) -> Result<()> {
        let attempt = entry.attempt()?;
        let held = self
            .attempt_facts(&attempt)
            .await?
            .unwrap_or_else(|| AttemptFacts::of(&attempt));
        let mut next = held.clone();
        change(&mut next);
        let on_failed_claim = |facts: &AttemptFacts| facts.proof.is_some() && facts.failed_on_claim;
        let named = on_failed_claim(&next) && !on_failed_claim(&held);
        if named {
            match &next.paid_seen {
                Some(seen) if seen.obligation != entry.obligation => {
                    return Err(PaykitError::corrupt())
                }
                Some(seen) if seen.source.is_strong() => {}
                _ => {
                    next.paid_seen = Some(crate::journal::PaidSeen {
                        source: crate::journal::PaidSource::MethodProof,
                        obligation: entry.obligation,
                        first_seen_ms: self.now(),
                    });
                }
            }
        }
        next.check()?;
        if !held.grows_to(&next) {
            return Err(PaykitError::corrupt());
        }
        *entry = entry.clone().with_facts(Some(&next))?;
        entry.check_bound(|input| self.app.blind(input))?;
        let mut tx = state::Tx::default();
        tx.journal(entry)?
            .put(&key::attempt_facts(&attempt), &next)?;
        if named {
            self.name_seen_paid(&mut tx, &entry.obligation, &attempt, entry.deadline)
                .await?;
        }
        let mut writes = tx.into_writes();
        if let Some(extra) = extra {
            writes.push(extra);
        }
        self.app
            .protocol_commit(crate::protocol::BACKUP_NAME, &writes)
            .await?;
        Ok(())
    }

    /// [`Paykit::journal_entry`], bound to `obligation` as well, the claim the caller looks
    /// the attempt up for ([`JournalEntry::on_claim`]).
    ///
    /// # Errors
    ///
    /// As [`Paykit::journal_entry`]; a corrupt store for an entry of the attempt on another
    /// claim.
    pub(crate) async fn journal_entry_on(
        &self,
        attempt: &AttemptId,
        obligation: &[u8; 32],
    ) -> Result<Option<JournalEntry>> {
        JournalEntry::on_claim(self.journal_entry(attempt).await?, obligation)
    }

    /// Journal `entry`, checked first as [`Paykit::journal_write`] does: only a state a
    /// resume and a restore read back is persisted.
    pub(crate) async fn save(&mut self, entry: &JournalEntry) -> Result<()> {
        let mut tx = state::Tx::default();
        tx.extend(self.journal_write(entry)?);
        self.local_commit(tx).await
    }

    /// End `entry`, still waiting before its handoff, there: journaled ended with no call to
    /// the payment method, its staged confirmations dropped, before any batch writes its
    /// `failed`. A `failed` batch kept for a later submit then never sits beside an entry a
    /// staged call could still fund, and both staged calls answer it resolved (Paykit spec
    /// 7.2, "Waiting before the handoff").
    ///
    /// A restored entry, or one not waiting, is left as it is, for every caller: a restored
    /// entry came from a backup, and the original device may have funded it after the
    /// backup was taken, so it never ends unfunded and stays on the history reconciliation
    /// path (Paykit spec 7.2, "Starting to pay").
    pub(crate) async fn end_wait_unfunded(&mut self, entry: &mut JournalEntry) -> Result<()> {
        if entry.restored || entry.stage != Stage::Attempted || !entry.commit_pending {
            return Ok(());
        }
        entry.end_unfunded();
        entry.failed_before_call = true;
        self.set_stage(entry, Stage::RailFailed).await
    }

    pub(crate) async fn set_stage(&mut self, entry: &mut JournalEntry, stage: Stage) -> Result<()> {
        if matches!(stage, Stage::Finished | Stage::Abandoned) {
            entry.end_before_the_call();
        }
        entry.enter_stage(stage);
        self.save(entry).await
    }

    /// This app's journal entries of the obligation, read once for all of a payment's checks
    /// before its attempt, with the attempts a restore left unresolved, which make it "may be
    /// paid" (Paykit spec 7.2); an open entry of this app's otherwise is a payment in
    /// progress. An entry that shows the obligation paid ([`JournalEntry::shows_paid`]) is
    /// [`Refusal::AlreadyPaid`].
    pub(crate) async fn earlier_attempts(&self, obligation: &[u8; 32]) -> Result<EarlierAttempts> {
        let entries = self.journal_for_obligation(obligation).await?;
        let mut restored = Vec::new();
        for entry in &entries {
            // A handoff no claim showed was paid, or the entry holds the method's proof: its
            // obligation is paid, as a `done` on its claim would show (Paykit spec 7.1, 7.2,
            // 8.4).
            if entry.shows_paid() {
                return Err(Refusal::AlreadyPaid.into());
            }
            if !entry.open() {
                continue;
            }
            if !entry.restored {
                return Err(Refusal::PaymentInProgress.into());
            }
            restored.push(entry.attempt()?);
        }
        restored.sort();
        Ok(EarlierAttempts { entries, restored })
    }

    /// Whether an automatic attempt of `obligation` that this app opened stands before its
    /// handoff. One only saved counts unless it is known over ([`Paykit::known_over`]). A
    /// restored one may have been handed off since the backup, so it doesn't count.
    pub(crate) async fn automatic_attempt_waits(&self, obligation: &[u8; 32]) -> Result<bool> {
        for entry in self.journal_for_obligation(obligation).await? {
            if entry.restored || entry.user_started {
                continue;
            }
            let waits = match entry.stage {
                Stage::Attempted => true,
                Stage::Recorded => !self.known_over(&entry).await?,
                _ => false,
            };
            if waits {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether this app knows, with no read, that the attempt of `entry`, only saved, was never
    /// opened or has ended: its batch was refused for good or never sent, or the claim held
    /// shows it `failed` or `done`. A claim that shows it `unknown`, or doesn't show it, says
    /// neither: the copy may be older than the attempt, and `unknown` is no end.
    async fn known_over(&self, entry: &JournalEntry) -> Result<bool> {
        let attempt = ClaimAttempt {
            claim_key: entry.obligation,
            attempt_id: entry.attempt()?.to_bytes(),
        };
        let batch = self.app.kept_attempt(attempt).await?;
        match batch.map(|batch| batch.status) {
            Some(KeptBatchStatus::Kept { .. }) => return Ok(false),
            Some(KeptBatchStatus::Dropped {
                reason: KeptBatchDrop::Refused { .. } | KeptBatchDrop::Unsent,
                ..
            }) => return Ok(true),
            _ => {}
        }
        let held = self.app.claim_evidence(&entry.obligation).await?;
        Ok(held.and_then(counted_view).is_some_and(|view| {
            view.attempt(&attempt.attempt_id)
                .is_some_and(|a| matches!(a.outcome, Outcome::Failed | Outcome::Done))
        }))
    }

    /// Whether this app's journal holds an automatic attempt on `request`, of any Billing
    /// Period, that isn't over, whatever its stage.
    pub(crate) async fn automatic_attempt_left(&self, request: &RequestRef) -> Result<bool> {
        let record = natural_key::request_record(&request.payee, &request.request_hash);
        for listed in self.listed_journal().await? {
            if listed.over() {
                continue;
            }
            let entry = self
                .journal_entry_on(listed.attempt(), listed.obligation())
                .await?
                .ok_or_else(PaykitError::corrupt)?;
            if entry.open()
                && !entry.user_started
                && entry.request_record()?.as_ref() == Some(&record)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Keep the SETTLED mark of `claim_key` (`so/`) from the evidence the client keeps of
    /// it, where that shows the claim SETTLED: a proof from the answer to this app's own
    /// write or a feed item, or the signed answer of a read (Paykit spec 7.2, Kept proofs;
    /// Dispatch wire 6.8). The mark keeps the later of the bounds the two give, so a claim
    /// later shown FREE or gone stays paid. Nothing is written where neither shows the claim
    /// SETTLED, so no mark stands without a settled claim behind it.
    ///
    /// `read` is the claim as the Dispatch followed now has just shown it, if it was read, which
    /// counts also where the client kept another view. The mark names the generation followed
    /// then, since only it says, once a restore dropped the client's evidence, that this service
    /// held the claim SETTLED ([`crate::state::SettledObligation::rolled_back`]).
    pub(crate) async fn keep_settled_mark(
        &mut self,
        claim_key: &[u8; 32],
        read: Option<&ClaimView>,
    ) -> Result<()> {
        let generation = self.app.cursor().generation;
        let shown =
            read.and_then(|view| crate::state::SettledObligation::from_view(view, generation));
        let kept = self
            .app
            .claim_evidence(claim_key)
            .await?
            .as_ref()
            .and_then(|kept| crate::state::SettledObligation::from_evidence(kept, generation));
        let Some(seen) = crate::state::SettledObligation::merge_opt(shown, kept) else {
            return Ok(());
        };
        let slot = key::settled_obligation(claim_key);
        let existing = self
            .local_get::<crate::state::SettledObligation>(&slot)
            .await?;
        let merged = match existing.clone() {
            Some(existing) => existing.merge(seen),
            None => seen,
        };
        if existing.as_ref() != Some(&merged) {
            self.local_put(&slot, &merged).await?;
        }
        Ok(())
    }

    /// Keep in each SETTLED mark from before the newest provider loss that a service since showed
    /// its claim SETTLED too ([`Paykit::keep_settled_mark`]). The client tells no change of a
    /// claim that one shows just as the lost one did, such as from another app's upload
    /// (Dispatch spec 12.6 step 3). An app whose identity names no loss reads nothing.
    ///
    /// A mark waits for this only while the client keeps the lost service's SETTLED view of the
    /// claim: of any other claim it tells every sighting. Once none waits, the app notes the
    /// loss it is done with, and reads only that note from then on, until a newer loss.
    pub(crate) async fn keep_settled_marks_since_loss(&mut self) -> Result<()> {
        let followed = self.app.cursor().generation;
        let lost = self.app.own_identity().body().recovery_from;
        let Some(lost) = lost.filter(|lost| *lost < followed) else {
            return Ok(());
        };
        if self.local_get::<u64>(key::SETTLED_SINCE_LOSS).await? == Some(lost) {
            return Ok(());
        }
        let now = self.service_time();
        let mut waiting = false;
        for (key, mark) in self
            .local_scan::<crate::state::SettledObligation>(key::SETTLED_OBLIGATION)
            .await?
        {
            // Past its bounds the mark raises no alarm, and the same view shown since gives no
            // later one.
            if mark.shown_after(lost) || mark.deletable_after(None, now) {
                continue;
            }
            let claim_key = pubky_dispatch_core::enc::unb64_array::<32>(&key)
                .map_err(|_| PaykitError::corrupt())?;
            match self.app.claim_evidence(&claim_key).await? {
                Some(kept) if kept.view_lost => {
                    waiting |= kept.view.status == ClaimStatus::Settled;
                }
                Some(_) => self.keep_settled_mark(&claim_key, None).await?,
                None => {}
            }
        }
        if !waiting {
            self.local_put(key::SETTLED_SINCE_LOSS, &lost).await?;
        }
        Ok(())
    }

    /// The claim `claim_key` read now, with its SETTLED mark kept where the answer shows it
    /// SETTLED ([`Paykit::keep_settled_mark`]). Paykit reads an obligation's claim only here, in
    /// [`Paykit::read_claims`], in [`Paykit::claim_and_own_identity`] and in
    /// [`Paykit::record_claim_and_own_identity`], so none it saw SETTLED goes without its mark.
    pub(crate) async fn read_claim(&mut self, claim_key: &[u8; 32]) -> Result<Option<ClaimRead>> {
        let read = self.app.read_claim(claim_key).await?;
        if let Some(read) = &read {
            self.keep_mark_of_read(claim_key, read).await?;
        }
        Ok(read)
    }

    /// The claims `claim_keys` read now, together, each with its SETTLED mark kept as
    /// [`Paykit::read_claim`] keeps it. The client reads every other claim it keeps evidence of
    /// with them, and one of those shown SETTLED keeps its mark too.
    pub(crate) async fn read_claims(
        &mut self,
        claim_keys: &[[u8; 32]],
    ) -> Result<BTreeMap<[u8; 32], ClaimLookup>> {
        let claims = self.app.read_claims(claim_keys).await?;
        for (claim_key, lookup) in &claims {
            if let ClaimLookup::Found { read, .. } = lookup {
                self.keep_mark_of_read(claim_key, read).await?;
            }
        }
        Ok(claims)
    }

    /// Keep the SETTLED mark of `claim_key` where `read`, its claim just read, shows it SETTLED.
    pub(crate) async fn keep_mark_of_read(
        &mut self,
        claim_key: &[u8; 32],
        read: &ClaimRead,
    ) -> Result<()> {
        if read.view.status == ClaimStatus::Settled {
            on_heap(|| self.keep_settled_mark(claim_key, Some(&read.view))).await?;
        }
        Ok(())
    }

    /// The write of `obligation`'s SETTLED mark that goes in the batch carrying its `done`,
    /// committed only once the Dispatch applies it (Paykit spec 7.2, Kept proofs): the mark
    /// held, if any, merged with the one the `done` gives before its answer
    /// ([`state::SettledObligation::at_done`]), whose bound the answer's proof can only
    /// raise, once the next read of the feed keeps it ([`Paykit::keep_settled_mark`]). The
    /// mark never comes down, so `deadline` is the one the claim is pinned to: a bound later
    /// than its proof gives would raise a false rollback alarm once the claim is deleted.
    pub(crate) async fn settled_mark_with_done(
        &self,
        obligation: &[u8; 32],
        deadline: Option<u64>,
    ) -> Result<LocalWrite> {
        let slot = key::settled_obligation(obligation);
        let generation = self.app.cursor().generation;
        let at_done = state::SettledObligation::at_done(deadline, self.service_time(), generation);
        let held = self.local_get::<state::SettledObligation>(&slot).await?;
        let mark = match held {
            Some(held) => held.merge(at_done),
            None => at_done,
        };
        state::local_put(&slot, &mark)
    }

    /// The mark that `obligation`'s claim was SETTLED, for the read of the claim that follows. It
    /// is kept from the client's evidence before that read, so a recreated FREE claim at step >= a
    /// kept proofless SETTLED tombstone view cannot overwrite that before it is checked (Paykit
    /// spec 7.2, Kept proofs; Dispatch spec 6.3; Dispatch wire 6.8).
    async fn settled_before_read(
        &mut self,
        obligation: &[u8; 32],
    ) -> Result<Option<crate::state::SettledObligation>> {
        self.keep_settled_mark(obligation, None).await?;
        self.local_get(&key::settled_obligation(obligation)).await
    }

    /// The record at `target` read now, for what decides before the claim, and beside it the claim
    /// of `obligation` with the own `identity.json` for [`Paykit::payable_claim`] (Paykit spec 14).
    /// The caller judges the record first, whatever the claim's read came to. The own
    /// `identity.json` is missing from what was read where the Homeserver hadn't answered by then:
    /// [`Paykit::payable_claim`] reads it for a payment that goes on.
    ///
    /// # Errors
    ///
    /// What refuses the reads before they are made.
    pub(crate) async fn record_beside_claim(
        &mut self,
        target: &RecordTarget,
        obligation: &[u8; 32],
    ) -> Result<(Result<RecordRead>, ClaimForPayment)> {
        let settled = self.settled_before_read(obligation).await?;
        let (record, read) = self
            .record_claim_and_own_identity(target, obligation)
            .await?;
        Ok((record, ClaimForPayment { settled, read }))
    }

    /// `claim`, unless its reads raised an alarm: that stopped the app, so nothing else is told
    /// instead of it (Dispatch spec 10.1), but that the obligation is paid (Paykit spec 7.2). The
    /// claim read beside an own `identity.json` that raised one says so, once the period's record,
    /// which decides first, was `read`. Any other failure is told where the claim is judged.
    pub(crate) async fn unless_alarm(
        &mut self,
        claim: ClaimForPayment,
        read: bool,
    ) -> Result<ClaimForPayment> {
        let ClaimForPayment {
            settled,
            read: asked,
        } = claim;
        match asked {
            Err(alarm @ PaykitError::Client(AppError::Alarm(_))) => Err(alarm),
            Ok((claim, Some(Err(alarm @ AppError::Alarm(_))))) => {
                if read {
                    let view = claim.map(|claim| claim.view);
                    self.refuse_settled(settled, view.as_ref()).await?;
                }
                Err(alarm.into())
            }
            read => Ok(ClaimForPayment { settled, read }),
        }
    }

    /// Refused as paid where the claim's `view` is SETTLED, or `settled`, the mark kept from
    /// before its read, says it was ([`Paykit::payable_claim`]).
    async fn refuse_settled(
        &mut self,
        settled: Option<crate::state::SettledObligation>,
        view: Option<&ClaimView>,
    ) -> Result<()> {
        const SETTLED_CLAIM_ROLLBACK: &str =
            "Paykit spec 7.2: claim shown FREE or missing within the retention of its SETTLED mark";
        if view.is_some_and(|view| view.status == ClaimStatus::Settled) {
            return Err(Refusal::AlreadyPaid.into());
        }
        let Some(settled) = settled else {
            return Ok(());
        };
        // The mark says which service showed the claim SETTLED: a restore keeps it, and not the
        // client's evidence.
        if settled.rolled_back(
            self.app.cursor().generation,
            self.app.own_identity().body().recovery_from,
            self.service_time(),
            view.is_some(),
        ) {
            let alarm = self
                .app
                .raise_rollback(crate::protocol::BACKUP_NAME, SETTLED_CLAIM_ROLLBACK)
                .await?;
            return Err(AppError::Alarm(alarm).into());
        }
        // Past the claim's deletion time the service may show no claim or a later FREE claim
        // while this app still keeps its SETTLED view or proof and treats the obligation as paid
        // (Paykit spec 7.2, Kept proofs; Dispatch spec 6.3; Dispatch wire 6.8).
        Err(Refusal::AlreadyPaid.into())
    }

    /// The claim to attempt at, after its checks (Paykit spec 7.1, 7.2, 7.3): a
    /// SETTLED claim is paid, including kept SETTLED claim evidence when the service shows
    /// FREE or no claim (Paykit spec 7.2, Kept proofs; Dispatch spec 6.3; Dispatch wire 6.8),
    /// raising a rollback alarm if a FREE view, or none, appears before the kept tombstone's
    /// deletion bound, unless a service lost since settled it
    /// ([`crate::state::SettledObligation::rolled_back`]);
    /// another open attempt is another wallet's; a pinned deadline other than this app's may
    /// already be paid, with no confirmation passing it. Otherwise the doubt,
    /// `earlier`'s with the claim's and a provider loss's for `request`, or its Billing Period
    /// named by `period`, read now: a doubtful one is refused with it ([`PaymentDoubt`])
    /// unless the user confirmed exactly it, and one a provider loss leaves in doubt is
    /// refused an automatic payment `by` whatever was confirmed. Its callers have already
    /// refused an obligation seen paid ([`Paykit::obligation_seen_paid`]), before any warning.
    ///
    /// The own `identity.json` is read at the same time (Paykit spec 4, 14;
    /// [`Paykit::claim_and_own_identity`]) and judged after the claim: a payment made, or one
    /// in doubt, is told so whatever the Homeserver answers. Then a copy not confirmed in the
    /// last 60 s, or one that shows this app removed, refuses the payment here, and the call
    /// asks for it no second time. A quote ([`PayOptions::quote_only`]) opens no attempt and
    /// reads the claim alone. Nothing is asked for a claim already read, `asked`
    /// ([`Paykit::record_beside_claim`]), a read of it that failed being told here; only its
    /// `identity.json` is read again, where the confirmation is 60 s old by now, and read here
    /// where its answer wasn't waited for.
    ///
    /// With the claim, the earlier attempts of the doubt found here that the user confirmed,
    /// for the attempt opened over it ([`JournalEntry::staged_doubt_confirmed`]): none where
    /// the claim is in no doubt, whatever doubt `options` still carry from another call.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn payable_claim(
        &mut self,
        obligation: &[u8; 32],
        record: Option<&ActivityRecord>,
        request: &StoredMessage,
        period: Option<PeriodRef>,
        may_be_moved: bool,
        deadline: Option<u64>,
        earlier: EarlierAttempts,
        options: &PayOptions,
        by: Initiator,
        asked: Option<ClaimForPayment>,
    ) -> Result<(Option<ClaimView>, Vec<AttemptId>)> {
        let read_ahead = asked.is_some();
        let ClaimForPayment { settled, read } = match asked {
            Some(asked) => asked,
            None => {
                let settled = self.settled_before_read(obligation).await?;
                let read = if options.quote_only {
                    (self.read_claim(obligation).await?, None)
                } else {
                    self.claim_and_own_identity(obligation).await?
                };
                let read = Ok(read);
                ClaimForPayment { settled, read }
            }
        };
        let (read, own_identity) = read?;
        let view = read.map(|read| read.view);
        self.refuse_settled(settled, view.as_ref()).await?;
        if let Some(view) = &view {
            self.refuse_claim(view)?;
        }
        let doubtful = self
            .refuse_doubtful(
                obligation,
                record,
                request,
                period,
                may_be_moved,
                deadline,
                view.as_ref(),
                earlier,
                options,
                by,
                MethodHistory::Ask,
            )
            .await?;
        if options.quote_only {
            return Ok((view, doubtful));
        }
        match own_identity {
            Some(refreshed) => {
                if own_identity_confirms(refreshed)?? && read_ahead {
                    // What was judged since may have outlasted the 60 s: only then it is read
                    // again.
                    self.own_identity_confirmed(false).await??;
                }
            }
            // Not waited for beside the record: no payment goes on without it.
            None => self.own_identity_confirmed(true).await??,
        }
        self.own_identity_confirmed_lately()?;
        // The copy just read may show this app removed: nothing more is asked for a payment it
        // can't make.
        self.refresh_own()?;
        Ok((view, doubtful))
    }

    /// Refused while the claim `view` leaves the payment in doubt and the user hasn't
    /// confirmed exactly that doubt (Paykit spec 7.1, 7.3; [`Paykit::payable_claim`]): an open
    /// attempt under a pinned deadline other than this app's, which no confirmation passes;
    /// else the doubt of `earlier`, the claim's, a provider loss's for `request` or its Billing
    /// Period named by `period`, and that of an earlier claim deleted by age, which the payer's
    /// `record` of it decides ([`claim_deleted_by_age`]). A payment in doubt is refused an
    /// automatic payment `by` whatever was confirmed. With [`MethodHistory::Ask`], the
    /// payment method is asked about earlier failed or `unknown` attempts, as a payment asks;
    /// with [`MethodHistory::AsKept`], as a preview judges it, it is asked nothing: another
    /// own app's failed attempt holds as it holds a payment, and this app's own where the
    /// doubt of a payment the method showed running is kept beside it and not settled
    /// ([`AttemptFacts::running_doubt`]), or the confirmation in `options` names it pending.
    ///
    /// Answers the earlier attempts of the doubt that the user confirmed, none where there is
    /// no doubt ([`Paykit::payable_claim`]).
    // Each input is a separate part of the doubt.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn refuse_doubtful(
        &mut self,
        obligation: &[u8; 32],
        record: Option<&ActivityRecord>,
        request: &StoredMessage,
        period: Option<PeriodRef>,
        may_be_moved: bool,
        deadline: Option<u64>,
        view: Option<&ClaimView>,
        earlier: EarlierAttempts,
        options: &PayOptions,
        by: Initiator,
        history: MethodHistory,
    ) -> Result<Vec<AttemptId>> {
        if let Some(view) = view {
            if !view.attempts.is_empty() && view.deadline != deadline {
                return Err(Refusal::MayBePaid {
                    reason: "Paykit spec 7.1: the claim's pinned deadline isn't this app's".into(),
                    doubt: None,
                }
                .into());
            }
        }
        let kept = self.app.claim_doubt(obligation).await?.unwrap_or_default();
        let ids = |ids: Vec<[u8; 16]>| {
            let mut ids: Vec<AttemptId> = ids.into_iter().map(AttemptId::from_bytes).collect();
            ids.sort();
            ids.dedup();
            ids
        };
        let mut unknown = kept.unknown;
        if let Some(view) = view {
            unknown.extend(
                view.attempts
                    .iter()
                    .filter(|a| a.outcome == Outcome::Unknown)
                    .map(|a| a.attempt_id),
            );
        }
        let (pending_at_method, other_app_failed) = self
            .pending_at_method(
                obligation,
                earlier.entries,
                view,
                history,
                options.may_be_paid_confirmed.as_ref(),
            )
            .await?;
        // A SETTLED claim is refused above.
        // An automatic payment is judged without the user's statement (Paykit spec 7.3).
        let loss_doubt = self
            .loss_doubt(obligation, Some(request), period, by)
            .await?;
        let (before_loss, unverified_history) = match loss_doubt {
            crate::loss::LossDoubt::None => (None, false),
            crate::loss::LossDoubt::Boundary(boundary) => (Some(boundary), false),
            crate::loss::LossDoubt::Unverified { real } => (real, true),
        };
        // Its record may have been moved to the Homeserver with the payment in it, and the
        // claim, judged above, can't tell any more (Paykit spec 6.1, "Not here"). Past its
        // deadline it isn't paid at all, so there is no doubt to ask the user about.
        let may_be_moved = may_be_moved && !self.deadline_passed(deadline);
        let doubt = PaymentDoubt {
            obligation: *obligation,
            step: view.map(|v| v.step),
            restored: earlier.restored,
            unknown: ids(unknown),
            orphaned: ids(kept.orphaned),
            next_possibly_duplicate: kept.next_possibly_duplicate
                || view.is_some_and(|v| v.next_possibly_duplicate),
            pending_at_method,
            other_app_failed,
            divergent: kept.divergent,
            after_distrust: kept.after_distrust,
            early_pin: kept.early_pin,
            before_loss,
            unverified_history,
            may_be_moved,
            claim_deleted_by_age: claim_deleted_by_age(
                record,
                request,
                period,
                deadline,
                view,
                self.service_time(),
            ),
        };
        // No automatic payment of a doubtful claim, whatever the options carry: only a user
        // pays over a doubt (Paykit spec 7.1, No automatic payment of doubtful claims).
        if doubt.doubtful()
            && (by == Initiator::Automatic
                || options.may_be_paid_confirmed.as_ref() != Some(&doubt))
        {
            let reason = if !doubt.restored.is_empty() {
                "Dispatch spec 12.4: a restored attempt is unresolved"
            } else if before_loss.is_some() {
                crate::loss::LOSS_DOUBT
            } else if unverified_history {
                "Paykit spec 7.3: continuity or provider loss boundary is unverified"
            } else if may_be_moved {
                "Paykit spec 6.1: the record of an earlier payment may have been moved"
            } else if !doubt.pending_at_method.is_empty() {
                "Paykit spec 7.1: a failed attempt's payment-method history remains doubtful"
            } else if !doubt.other_app_failed.is_empty() {
                "Paykit spec 7.1: another own app's failed attempt has no answer here"
            } else if doubt.claim_deleted_by_age {
                "Paykit spec 7.2: an earlier claim may have been deleted by its age"
            } else {
                "Paykit spec 7.1: a doubtful claim"
            };
            return Err(Refusal::MayBePaid {
                reason: reason.into(),
                doubt: Some(Box::new(doubt)),
            }
            .into());
        }
        Ok(doubtful_attempts(&doubt))
    }

    /// The attempts `view` shows `failed` that this app's payment method still reports
    /// pending, and those another own app made (Paykit spec 7.1, No automatic payment of
    /// doubtful claims; 8.3, Pending holds a failure). The method may have taken the money
    /// though the attempt was recorded failed, so a new attempt is made only by a user who
    /// has seen that, never automatically. The history this app's method keeps answers for
    /// attempts this app made; one of them it doesn't list holds nothing here. A method that
    /// declares no history (Paykit spec 7.2, What a payment method declares) reports nothing
    /// pending, so it isn't asked of them.
    ///
    /// Only the app that made an attempt answers for it from its history, and no answer of
    /// another own app reaches this one in this release: an attempt another own app made,
    /// as the claim's signed view names its owner, is held whatever else this app's history
    /// says of it, not listed, failed or pending. Only a Paid answer counts: the payment was
    /// made, whoever made the attempt. The same Paid answer counts for an attempt the claim
    /// shows `unknown`, which any other answer leaves doubtful as it is (Paykit spec 7.1,
    /// No new attempt once paid). For this app's restored journal entry, or its entry-less
    /// attempt after a restore, a Paid answer counts only when the method declares that its
    /// history survives a restore. Another own app's Paid answer always counts. The answer is
    /// judged as every reader judges it ([`Paykit::verdict`]): a failed attempt its payment
    /// may still be running for, a Paid answer that can't vouch for it or the doubt kept from
    /// a payment shown running before, is held as pending. This app's own finished attempts
    /// of the obligation that still ask the method, or whose payment it showed running
    /// ([`AttemptFacts::running_seen`]), are judged as its `failed` ones, also where the claim
    /// no longer lists them or is gone. One a restore left open that the claim doesn't list is
    /// judged as an `unknown` one: only a Paid answer counts here, and any other leaves the
    /// doubt that names it already ([`PaymentDoubt::restored`]).
    ///
    /// An obligation one of whose failed attempts is known paid is paid: no new attempt is
    /// made for it, automatically or by hand, whatever the user confirms
    /// ([`Refusal::AlreadyPaid`]; Paykit spec 7.2, "a payment reported failed may still
    /// complete", No second execution). Known paid is a payment this installation saw made
    /// from a strong source, kept beside the attempt ([`Paykit::paid_seen`]), read first, so
    /// a method that keeps no history, or no longer lists the attempt, doesn't hide it; or the
    /// method's history answering paid now, an answer kept before the refusal
    /// ([`Paykit::keep_paid_answer`]), so the payment's proof is sent and the next call
    /// refuses from it without asking again.
    ///
    /// `earlier` is this app's journal entries of the obligation
    /// ([`Paykit::journal_for_obligation`]), read in the same call.
    ///
    /// # Errors
    ///
    /// [`Refusal::AlreadyPaid`] for a failed, `unknown` or restored attempt known paid. A
    /// [`RailError`] when the method's history can't be read now for any of them, whoever
    /// made it: no attempt is made while it may still report one pending or paid, whatever the
    /// user confirms.
    async fn pending_at_method(
        &mut self,
        obligation: &[u8; 32],
        earlier: Vec<JournalEntry>,
        view: Option<&ClaimView>,
        history: MethodHistory,
        confirmed: Option<&PaymentDoubt>,
    ) -> Result<(Vec<AttemptId>, Vec<AttemptId>)> {
        let me = self.app_id();
        // The `failed` attempts, each with whether another own app made it, and the
        // `unknown` ones, for which only a Paid answer counts, each with its maker.
        let asked: Vec<(AttemptId, bool, bool, [u8; 16])> = view
            .map(|view| {
                view.attempts
                    .iter()
                    .filter(|shown| matches!(shown.outcome, Outcome::Failed | Outcome::Unknown))
                    .map(|shown| {
                        let failed = shown.outcome == Outcome::Failed;
                        let id = AttemptId::from_bytes(shown.attempt_id);
                        (id, failed, shown.owner != me, shown.owner)
                    })
                    .collect()
            })
            .unwrap_or_default();
        // A payment seen made, whatever the method can answer now.
        for (attempt, ..) in &asked {
            if let Some(seen) = self.paid_seen(attempt).await? {
                if &seen.obligation != obligation {
                    return Err(PaykitError::corrupt());
                }
                return Err(Refusal::AlreadyPaid.into());
            }
        }
        let mut pending = Vec::new();
        let mut other_apps = Vec::new();
        for (attempt, failed, other_app, maker) in asked {
            // A lookup that fails fails the payment, whoever made the attempt: the error may
            // hide a Paid answer.
            let entry = self.journal_entry_on(&attempt, obligation).await?;
            // The journal holds the attempt and its row doesn't find it: a row is missing, so
            // another entry may be too (`state::JournalRow`).
            if entry.is_some() && !earlier.iter().any(|e| e.attempt_id == attempt.to_text()) {
                return Err(PaykitError::corrupt());
            }
            // An attempt that ended its wait before the handoff was never handed to the
            // method: there is nothing to ask about it (Paykit spec 7.2, "Waiting before the
            // handoff").
            if !other_app && entry.as_ref().is_some_and(|entry| entry.ended_unfunded) {
                continue;
            }
            // Asked nothing, as a preview judges it ([`MethodHistory::AsKept`]).
            if history == MethodHistory::AsKept {
                if failed && other_app {
                    other_apps.push(attempt);
                } else if failed
                    && self
                        .pending_as_kept(&attempt, obligation, confirmed)
                        .await?
                {
                    pending.push(attempt);
                }
                continue;
            }
            let restored = !other_app
                && match entry.as_ref() {
                    Some(entry) => entry.restored_for_history(),
                    None => self
                        .local_get::<crate::hold::RestoreHold>(key::RESTORE_HOLD)
                        .await?
                        .is_some(),
                };
            // Judged with the journaling time where this installation journaled the attempt;
            // only a payment made or one that may be stops or holds a new attempt here.
            let journaled_at = entry.as_ref().and_then(JournalEntry::handoff_journaled_at);
            let verdict = self
                .verdict(attempt, maker, obligation, restored, journaled_at)
                .await?;
            match verdict {
                Verdict::Paid(paid) => {
                    let deadline = view.and_then(|view| view.deadline);
                    self.keep_paid_answer(obligation, attempt, entry, paid, deadline, failed)
                        .await?;
                    return Err(Refusal::AlreadyPaid.into());
                }
                // An `unknown` attempt keeps its doubt, whatever else the method says.
                _ if !failed => {}
                // Only the maker's history answers for a failed attempt.
                _ if other_app => other_apps.push(attempt),
                Verdict::Running | Verdict::Doubt => pending.push(attempt),
                Verdict::NotMade | Verdict::Refused(_) | Verdict::NoWord => {}
            }
        }
        // This app's own finished attempts of the obligation that still ask the method, or
        // that it showed running, and that the claim doesn't list, such as once it holds only
        // stubs of them, is gone or was started anew by a provider loss: judged as the claim's
        // `failed` ones are. A payment the choice of a list found running
        // ([`Paykit::payable_after_failure`]) is so the doubt the next payment shows to
        // confirm, whether or not the recheck still asks. The entries are as `earlier` read
        // them: this call holds the handle, through which alone the journal is written, and
        // since that read it has kept the method's answers only beside attempts the claim
        // lists, passed over here. Whether a payment was seen made or running
        // ([`Paykit::paid_seen`], [`Paykit::seen_running`]) is read afresh for each.
        //
        // Nor may the claim list an attempt a restore left open: the method is asked whether it
        // was paid, unless it is known that no payment started for it.
        for earlier in earlier {
            let id = earlier.attempt()?;
            let left_open = earlier.restored && earlier.open();
            if !(left_open || earlier.stage == Stage::Finished)
                || view.is_some_and(|view| view.attempt(&id.to_bytes()).is_some())
            {
                continue;
            }
            let asks = earlier.ask_method
                || earlier.failed_by_method
                || left_open && !earlier.never_started();
            if !asks
                && (earlier.rail_proof.is_some() || !self.seen_running(&id, obligation).await?)
            {
                continue;
            }
            if let Some(seen) = self.paid_seen(&id).await? {
                if &seen.obligation != obligation {
                    return Err(PaykitError::corrupt());
                }
                return Err(Refusal::AlreadyPaid.into());
            }
            if history == MethodHistory::AsKept {
                if !left_open && self.pending_as_kept(&id, obligation, confirmed).await? {
                    pending.push(id);
                }
                continue;
            }
            let verdict = self
                .verdict(
                    id,
                    me,
                    obligation,
                    earlier.restored_for_history(),
                    earlier.handoff_journaled_at(),
                )
                .await?;
            match verdict {
                Verdict::Paid(paid) => {
                    let deadline = view.and_then(|view| view.deadline);
                    let failed = failed_on_claim_when_paid(&earlier);
                    self.keep_paid_answer(obligation, id, Some(earlier), paid, deadline, failed)
                        .await?;
                    return Err(Refusal::AlreadyPaid.into());
                }
                // Its doubt stands already, whatever else the method says.
                _ if left_open => {}
                Verdict::Running | Verdict::Doubt => pending.push(id),
                Verdict::NotMade | Verdict::Refused(_) | Verdict::NoWord => {}
            }
        }
        pending.sort();
        pending.dedup();
        other_apps.sort();
        other_apps.dedup();
        Ok((pending, other_apps))
    }

    /// [`Paykit::pending_at_method`] for the other attempts on `entry`'s `claim`, asked now,
    /// before `entry`'s handoff or a repeat of it, with the obligation's journal entries as
    /// that handoff read them (`earlier`).
    async fn pending_beside(
        &mut self,
        entry: &JournalEntry,
        claim: &ClaimView,
        earlier: Vec<JournalEntry>,
    ) -> Result<(Vec<AttemptId>, Vec<AttemptId>)> {
        self.pending_at_method(
            &entry.obligation,
            earlier,
            Some(claim),
            MethodHistory::Ask,
            None,
        )
        .await
    }

    /// Whether this app's failed `attempt` on `obligation` holds a payment as a preview judges
    /// it, asking the method nothing ([`MethodHistory::AsKept`]): the doubt of a payment the
    /// method showed running is kept and not settled ([`AttemptFacts::running_doubt`]), or the
    /// user's confirmation names the attempt pending.
    async fn pending_as_kept(
        &self,
        attempt: &AttemptId,
        obligation: &[u8; 32],
        confirmed: Option<&PaymentDoubt>,
    ) -> Result<bool> {
        let facts = self.attempt_facts(attempt).await?;
        Ok(
            facts.and_then(|facts| facts.running_doubt()) == Some(*obligation)
                || confirmed.is_some_and(|d| d.pending_at_method.contains(attempt)),
        )
    }

    /// Whether the method showed the payment of this app's `attempt` on `obligation` running,
    /// whether or not its history settled that since ([`AttemptFacts::running_seen`]).
    async fn seen_running(&self, attempt: &AttemptId, obligation: &[u8; 32]) -> Result<bool> {
        let facts = self.attempt_facts(attempt).await?;
        Ok(facts
            .and_then(|facts| facts.running_seen)
            .is_some_and(|seen| seen.obligation == *obligation))
    }

    /// Keep the method's answer that the failed or `unknown` `attempt` was paid, as the
    /// follow-up of Paykit spec 7.2 would ("An owner that finds a payment it reported failed
    /// completed after all sends its proof"): an attempt this installation journaled
    /// without a proof, finished or restored and possibly handed off, is learned paid with
    /// the method's proof and opened again, so the resume that learned a finished one, and
    /// otherwise the next resume, writes its outcome and sends the proof, the payee's receipt
    /// correcting the claim ([`Paykit::learn_paid`]), and a restored one is refused as paid
    /// from that proof from then on; an entry holding a proof is the resume's to report, as
    /// it is. Any other attempt, another own app's, is kept as a sighting of its payment
    /// ([`Paykit::saw_paid`]). A sighting, and an attempt the claim shows `failed` learned
    /// paid, name the obligation paid by the claim's `deadline`, so the next call stops
    /// without asking again, even once the claim no longer lists the attempt. An own attempt
    /// the claim shows `unknown`
    /// (`failed_on_claim` false), learned paid, names nothing: its entry at `RailPaid`
    /// refuses the next call, and the next resume writes its `done` as its owner (Dispatch
    /// spec 10.2 row 2), which settles the claim.
    pub(crate) async fn keep_paid_answer(
        &mut self,
        obligation: &[u8; 32],
        attempt: AttemptId,
        entry: Option<JournalEntry>,
        paid: RailPaid,
        deadline: Option<u64>,
        failed_on_claim: bool,
    ) -> Result<()> {
        let Some(mut entry) = entry else {
            return self
                .saw_paid(
                    &attempt,
                    *obligation,
                    crate::journal::PaidSource::PaidHistory,
                    deadline,
                )
                .await;
        };
        if &entry.obligation != obligation {
            return Err(PaykitError::corrupt());
        }
        // A finished entry, or a restored one the method may have been handed: its call
        // may have been made, or the method answered it failed. An ordinary open entry is a
        // payment in progress, refused before this check; one at `RailPaid` or
        // `AcceptanceOwed` holds a proof, and an abandoned one was never attempted.
        let learns = match entry.stage {
            Stage::Finished => true,
            Stage::Recorded | Stage::Attempted | Stage::Paying | Stage::RailFailed => {
                entry.restored
            }
            Stage::RailPaid | Stage::AcceptanceOwed | Stage::Abandoned => false,
        };
        if entry.rail_proof.is_some() || !learns {
            return Ok(());
        }
        // An attempt the claim just read shows `failed` takes no claim entry of its owner,
        // and the payee's receipt settles it by evidence (Dispatch spec 10.2 row 3); its
        // owner writes an `unknown` one `done` (row 2).
        entry.failed_on_claim |= failed_on_claim;
        entry.step = None;
        let finished = entry.stage == Stage::Finished;
        self.learn_paid(&mut entry, paid.proof, paid.paid_at_ms)
            .await?;
        // A resume takes no step for a finished entry, so one that may have passed it already
        // reports it at its recheck.
        if finished {
            self.resume_lookups.learn(attempt);
        }
        Ok(())
    }

    /// Refused when the app the destination of `request` must come from can't give one
    /// whatever the user confirms (Paykit spec 4, 7.2, 8.1), judged on the payee's
    /// `identity.json` read fresh, as for a request's endpoint: a request carrying
    /// endpoints, as the destination check refuses it, when the app that sent it, whose
    /// endpoints they are, isn't current; a request requiring an app, when the payee has
    /// removed that app, which is never listed again (Dispatch spec 4.3). An app not listed yet
    /// isn't removed. A request whose destination any current app may give is not judged,
    /// and no copy is read for it. A read that fails is the refusal: no app is taken as
    /// current nor as removed without it.
    pub(crate) async fn refuse_unpayable_request(
        &mut self,
        payee: &[u8; 32],
        request: &StoredMessage,
        destination: &RequestDestination,
        options: &PayOptions,
    ) -> Result<()> {
        if let RequestDestination::Any = destination {
            return Ok(());
        }
        let identity = match self
            .payee_identity(
                payee,
                Need::FreshCopy,
                Initiator::User,
                options
                    .unconfirmed_identity_confirmed
                    .map(Confirmation::any),
            )
            .await?
        {
            Ok(identity) => identity,
            Err(refusal) => return Err(refusal.into()),
        };
        match destination {
            RequestDestination::RequiredApp(app) if identity.doc.lists_removed(app) => {
                Err(Refusal::Destination(
                    "Paykit spec 8.1: the request's required app is removed from the payee's \
                     identity.json"
                        .into(),
                )
                .into())
            }
            RequestDestination::Endpoints(_) => {
                let carrier = Carrier::Message(Box::new(request.clone()));
                let app_id = request.message().from.app_id;
                crate::destination::current(&identity.doc, &app_id, &carrier, self.clocks())
                    .map_err(|why| Refusal::Destination(why).into())
            }
            _ => Ok(()),
        }
    }

    /// The claim as this app keeps it, for a preview, read from nothing else (Paykit spec 8.1,
    /// "Showing the destination"): refused as paid when a settled mark or a SETTLED view is
    /// kept, as in progress while a kept view that counts ([`counted_view`]) shows an open
    /// attempt. A payment reads the claim itself and asks the method about earlier attempts
    /// ([`Paykit::payable_claim`]).
    pub(crate) async fn claim_as_kept(&self, obligation: &[u8; 32]) -> Result<Option<ClaimView>> {
        let settled = self
            .local_get::<crate::state::SettledObligation>(&key::settled_obligation(obligation))
            .await?;
        if settled.is_some() {
            return Err(Refusal::AlreadyPaid.into());
        }
        let kept = self.app.claim_evidence(obligation).await?;
        let view = kept.and_then(counted_view);
        if let Some(view) = &view {
            self.refuse_claim(view)?;
        }
        Ok(view)
    }

    /// Whether an open attempt of `view`, ATTEMPTING, is orphaned: it may be paid, and stays
    /// open until it is reconciled (Paykit spec 7.1, 7.3; Dispatch wire 6.8, "Orphaned"). By
    /// the view's flag, which alone carries that a claim was rebuilt from an upload, or as the
    /// Dispatch would flag it now: its owner is listed as removed in the app's copy of
    /// `identity.json`, or its orphan age has passed on the highest service time verified. The
    /// flag is of when the claim was last read, so neither a later removal nor the passing age
    /// shows in it. An owner that copy doesn't list yet may have just joined, and its attempt
    /// is still live.
    pub(crate) fn orphaned_attempt(&self, view: &ClaimView) -> bool {
        let doc = self.app.own_identity();
        view.attempts.iter().any(|a| {
            let age_ms = a.orphan_after.saturating_mul(1000);
            a.outcome == Outcome::Open
                && (a.orphaned
                    || doc.lists_removed(&a.owner)
                    || self.reached(Some(a.opened_at.saturating_add(age_ms))))
        })
    }

    fn refuse_claim(&self, view: &ClaimView) -> Result<()> {
        match view.status {
            ClaimStatus::Settled => Err(Refusal::AlreadyPaid.into()),
            ClaimStatus::Attempting if view.owner == Some(self.app_id()) => {
                Err(Refusal::PaymentInProgress.into())
            }
            // Another own app's orphaned attempt stays open until reconciled (Paykit spec 7.1,
            // 7.3). No doubt is given: no confirmation passes it, as the Dispatch takes a new
            // attempt only on a FREE claim (Dispatch spec 10.2 row 1), so the user resolves
            // the orphan through reconcile first.
            ClaimStatus::Attempting if self.orphaned_attempt(view) => Err(Refusal::MayBePaid {
                reason: "Paykit spec 7.3: another own app's attempt is orphaned and is \
                         reconciled first"
                    .into(),
                doubt: None,
            }
            .into()),
            ClaimStatus::Attempting => Err(Refusal::BeingHandledByOtherWallet.into()),
            ClaimStatus::Free => Ok(()),
        }
    }

    /// A destination from the payee's Private Payment Lists (Paykit spec 8.4): of the lists
    /// in use, of the app asked for or of every current app, the endpoints the payment may
    /// use, none of a list whose version a single-use endpoint was used at, unless only this
    /// app's own definite failures used it ([`Paykit::payable_after_failure`]), and, for a
    /// request that restricts them, one of its accepted identifiers, `allowed` (Paykit wire
    /// 4.5), are handed to the payment method, which chooses ([`Paykit::choose`]). In
    /// [`PaymentMode::Public`], the endpoints of the payee's public endpoints instead, from
    /// its current apps' records ([`crate::app_records`]), with the same restrictions. With
    /// no usable list, missing, expired, used up or from before a provider loss with no
    /// endpoint left to pay ([`crate::loss::ListsBeforeLoss`]), the payee is asked for its
    /// current one ([`Paykit::ask_for_lists`]) and the refusal is [`Refusal::WaitingForList`],
    /// or [`Refusal::NoPrivateLists`] without asking when none of their apps sends any;
    /// a list in use that offers no endpoint the payment may use is
    /// [`Refusal::NoDestination`]; lists in use whose endpoints the method pays none of, and
    /// no list expired, used up or from before a loss, are [`Refusal::UnsupportedEndpoint`],
    /// without asking. The list of an app the payee's
    /// `identity.json` lists in `apps`, paused as divergent ([`Paykit::confirm_divergent`]),
    /// with no other list to pay, is [`Refusal::Divergent`] naming its record, whatever
    /// certificate it was signed under, and its app isn't asked; the list of an app that
    /// copy doesn't list in `apps`, or lists as removed, or of a higher generation than that
    /// copy (Paykit wire 4.13), plays no part, paused or not; a request to the app of the
    /// latter still names the pair held.
    async fn list_destination(
        &mut self,
        payee: &[u8; 32],
        app: Option<[u8; 16]>,
        allowed: Option<&[PaymentEndpointIdentifier]>,
        pricing: &Pricing<'_>,
        options: &PayOptions,
        public_failures: &mut Vec<PublicAppFailure>,
    ) -> Result<Found> {
        if let PaymentMode::Public(_) = options.mode {
            let (identity, gathered) = self
                .gather_public_choices(payee, app, allowed, pricing.by, options, public_failures)
                .await?;
            return self
                .choose(payee, gathered, pricing, options, Some(&identity))?
                .ok_or_else(|| unsupported("the payee's public endpoints"));
        }
        let lists =
            on_heap(|| self.gather_private_list_choices(payee, app, allowed, pricing, options))
                .await?;
        // A named destination is only looked up: replaced, it is held before the method is
        // asked; offered nowhere the method pays, the payment answers as one naming nothing,
        // which alone asks for a list (Paykit spec 8.4).
        if let Some(named) = &options.named {
            named.refuse_replaced(&lists.gathered)?;
            return self
                .choose(
                    payee,
                    lists.gathered,
                    pricing,
                    options,
                    lists.identity.as_ref(),
                )?
                .ok_or_else(Named::not_offered);
        }
        // Endpoints the conversion terms leave unusable refuse the payment for that, unless a
        // list has expired, is used up or is from before a provider loss: a newer list may
        // serve then, and the payee is asked for it as below.
        let unusable_by_terms = match self.choose(
            payee,
            lists.gathered,
            pricing,
            options,
            lists.identity.as_ref(),
        ) {
            Ok(Some(chosen)) => return Ok(chosen),
            Ok(None) => None,
            Err(error)
                if matches!(
                    error.refusal(),
                    Some(Refusal::UnsupportedEndpoint(_) | Refusal::NotSubscribed)
                ) =>
            {
                Some(error)
            }
            Err(error) => return Err(error),
        };
        let lists = GatheredLists {
            gathered: Vec::new(),
            ..lists
        };
        self.finish_no_private_list(payee, app, options, lists, unusable_by_terms, pricing.by)
            .await
    }

    async fn gather_public_choices(
        &mut self,
        payee: &[u8; 32],
        app: Option<[u8; 16]>,
        allowed: Option<&[PaymentEndpointIdentifier]>,
        pricing_by: Initiator,
        options: &PayOptions,
        public_failures: &mut Vec<PublicAppFailure>,
    ) -> Result<(PeerIdentity, Vec<Choice>)> {
        // A reviewed payload is one app's under one identifier: unpinned, another app or
        // identifier offering the same bytes could be paid in its place (Paykit spec 8.4).
        if options.expected_payload_hash.is_some()
            && (options.list_app.is_none() || options.endpoint.is_none())
        {
            return Err(Refusal::Usage(
                "Paykit spec 8.4: an expected payload needs list_app and endpoint set to the \
                 app and identifier the user reviewed"
                    .into(),
            )
            .into());
        }
        let wanted = |id: &PaymentEndpointIdentifier| {
            options.endpoint.as_ref().is_none_or(|want| want == id)
                && allowed.is_none_or(|ids| ids.contains(id))
        };
        // The failures go into the call's list as each app is judged, so an error later in
        // the read still returns those found before it ([`PayResult`]).
        let (identity, mut records) = on_heap(|| {
            self.public_records(
                payee,
                app,
                pricing_by,
                options
                    .unconfirmed_identity_confirmed
                    .map(Confirmation::any),
                public_failures,
                None,
            )
        })
        .await??;
        // The payee's public Payment List is every current app's public endpoints together
        // (Paykit spec 4), handed to the method by App ID, then by identifier, so every
        // payer device hands the same for the same records.
        records.sort_by_key(|usable| usable.record.body().app_id);
        let mut gathered: Vec<Choice> = records
            .iter()
            .flat_map(|usable| {
                usable
                    .member
                    .public_endpoints
                    .iter()
                    .filter(|(id, _)| wanted(id))
                    .map(|(id, payload)| {
                        let carrier = Carrier::Record(Box::new(usable.record.clone()));
                        Choice::new(id, payload, usable.destination(id, payload), carrier, None)
                    })
            })
            .collect();
        // The user reviewed one payload: a payee that replaced it since is paid only once the
        // user has seen the new one, so a replacement under the same app and identifier is
        // never paid on the earlier review (Paykit spec 8.4). Pinned to that app and
        // identifier, at most their one endpoint is left here; one withdrawn since leaves
        // none, and the payment has no destination.
        if let Some(expected) = options.expected_payload_hash {
            let offered = gathered.len();
            gathered.retain(|choice| {
                pubky_dispatch_core::enc::hash(choice.payload.as_str().as_bytes()) == expected
            });
            if offered > 0 && gathered.is_empty() {
                return Err(
                    Refusal::HeldForUser(crate::HeldForUserReason::PublicEndpointChanged).into(),
                );
            }
        }
        // An app whose record served now failed gave no endpoints (`public_records`), so
        // a request requiring it has no public destination (Paykit spec 4, 8.1), unless
        // its records conflict and it keeps an earlier one (Dispatch spec 4.2). Each failure
        // is in the refusal, and in the call's `PayResult` with any outcome.
        if gathered.is_empty() {
            let mut text = String::from("Paykit spec 4: the payee has no usable public endpoint");
            for failure in public_failures.iter() {
                text.push_str(&format!("; {failure}"));
            }
            return Err(Refusal::NoDestination(text).into());
        }
        Ok((identity, gathered))
    }

    async fn gather_private_list_choices(
        &mut self,
        payee: &[u8; 32],
        app: Option<[u8; 16]>,
        allowed: Option<&[PaymentEndpointIdentifier]>,
        pricing: &Pricing<'_>,
        options: &PayOptions,
    ) -> Result<GatheredLists> {
        let wanted = |id: &PaymentEndpointIdentifier| {
            options.endpoint.as_ref().is_none_or(|want| want == id)
                && allowed.is_none_or(|ids| ids.contains(id))
        };
        let read = self.lists_read_of(payee).await?;
        // The version of each record's write selected from: every attempt on a list endpoint
        // is conditioned on it, never on a write the app refused (Dispatch spec 8.2). Whether
        // that write is doubtful goes with it.
        let versions: Vec<([u8; 16], RecordVersion, bool)> = read
            .iter()
            .map(|(l, v, doubtful)| (l.app_id, *v, *doubtful))
            .collect();
        let mut lists: Vec<PaymentListRecord> = read.into_iter().map(|(l, _, _)| l).collect();
        lists.retain(|l| app.is_none_or(|a| a == l.app_id));
        // A list held over its record, as when the record didn't read when it came, replaces
        // the record's list once placed (Paykit wire 5.4), by the test placement uses. Every
        // list of the payee's held is taken, also over a record that doesn't read: the pair
        // of each app's list held over its record where it is newer (`held_over`), and of
        // each app whose record holds no readable list (`held_only`), never paid to.
        let own = self.identity();
        let mut held_over: Vec<([u8; 16], ListVersion)> = Vec::new();
        let mut held_only: Vec<([u8; 16], ListVersion)> = Vec::new();
        // The apps whose list record is paused: never asked for a newer list, by name or by
        // a request naming no app, which they could answer (Paykit spec 8.4, wire 4.14).
        let mut paused_apps: Vec<[u8; 16]> = Vec::new();
        // Each list held over a paused record that holds no readable list, with its record:
        // judged against the payee's identity.json below, like a readable list, before its
        // pause counts.
        let mut paused_held: Vec<([u8; 16], ListVersion, [u8; 32])> = Vec::new();
        // A held list that doesn't read may replace the list of the record it is held over:
        // that list isn't paid to below, and no other payee's payment stops. A key that names
        // no record could be any list's, so nothing is paid by list over it. One kept under
        // another record's key gives no hint: placing it reports it (Paykit wire 5.4).
        let mut held_unread: Vec<String> = Vec::new();
        for (rest, kept) in self
            .local_scan_or_damaged::<KeptMessage>(key::HELD_LISTS)
            .await?
        {
            let Some(stored) = kept.and_then(|kept| kept.stored(&own).ok()) else {
                held_unread.push(format!("{}{rest}", key::HELD_LISTS));
                continue;
            };
            let app_id = stored.message().from.app_id;
            if stored.sender() != *payee || app.is_some_and(|a| a != app_id) {
                continue;
            }
            let record = self.app.record_key(&list_target(payee, &app_id))?;
            if format!("{}{rest}", key::HELD_LISTS) != key::held_list(&record) {
                continue;
            }
            let Some(version) = crate::receive::list_version(&stored) else {
                continue;
            };
            match lists.iter().find(|l| l.app_id == app_id) {
                Some(list) => {
                    if crate::receive::next_list_record(Some(list.clone()), &stored).is_some() {
                        held_over.push((app_id, version));
                    }
                }
                None if on_heap(|| self.pause_at(&record)).await?.blocks_by_hand() => {
                    paused_held.push((app_id, version, record));
                }
                None => held_only.push((app_id, version)),
            }
        }
        // A list kept over its record until the user confirms it, as one that came after
        // the record was paused, names that record too (Paykit spec 6): its app is judged
        // as one whose list is held over a paused record. A readable record's pause is
        // judged with its list below.
        for (app_id, version, record) in self.lists_kept_over(payee).await? {
            if app.is_some_and(|a| a != app_id)
                || lists.iter().any(|l| l.app_id == app_id)
                || held_only.iter().any(|(a, _)| *a == app_id)
            {
                continue;
            }
            // Held over the same paused record too: the newer pair is the one asked for.
            if let Some(held) = paused_held.iter_mut().find(|(a, _, _)| *a == app_id) {
                held.1 = held.1.max(version);
                continue;
            }
            if on_heap(|| self.pause_at(&record)).await?.blocks_by_hand() {
                paused_held.push((app_id, version, record));
            }
        }
        // The newest pair the wallet holds of each app's list, installed or held over its
        // record, whether or not it may be paid: a request naming the app names it, and
        // every way of asking takes it from here (Paykit wire 4.14).
        let newest = |app_id: [u8; 16], installed: ListVersion| {
            held_over
                .iter()
                .find(|(app, _)| *app == app_id)
                .map_or(installed, |(_, held)| (*held).max(installed))
        };
        let mut installed: Vec<([u8; 16], ListVersion)> = lists
            .iter()
            .filter_map(|l| {
                crate::receive::list_version(&l.list).map(|v| (l.app_id, newest(l.app_id, v)))
            })
            .collect();
        installed.extend(held_only.iter().copied());
        // Only a current app's list counts (Paykit spec 8.4, 7.2): a removed app's list, of
        // whatever version it chose, would shadow the current apps' and then be refused by
        // the destination check. The payee's `identity.json` is the copy that check takes,
        // so a fresh one is read once here, before any list is judged paused: a list of an
        // app that copy doesn't list in `apps`, or lists as removed, is never usable,
        // whatever its upload holds,
        // so it plays no part, paused or not, and only a list that would otherwise be usable
        // pauses the payment (Paykit spec 8.4). A read that fails is the payment's refusal:
        // without it, no list is taken as a current app's, nor as a removed app's.
        let identity = if lists.is_empty() && held_only.is_empty() && paused_held.is_empty() {
            None
        } else {
            match self
                .payee_identity(
                    payee,
                    Need::FreshCopy,
                    pricing.by,
                    options
                        .unconfirmed_identity_confirmed
                        .map(Confirmation::any),
                )
                .await?
            {
                Ok(identity) => Some(identity),
                Err(refusal) => return Err(refusal.into()),
            }
        };
        // Nor does a list of a higher generation than that copy: an app-signed number is no
        // evidence of the identity's generation (Paykit wire 4.13). It stays installed, and a
        // request to its app names its pair, the one held (Paykit wire 4.14).
        let mut ahead: Vec<([u8; 16], ListVersion)> = Vec::new();
        if let Some(identity) = &identity {
            lists.retain(|l| {
                if identity.doc.listed_cert(&l.app_id).is_none()
                    || identity.doc.lists_removed(&l.app_id)
                {
                    return false;
                }
                match crate::receive::list_version(&l.list) {
                    Some(v) if generation_reached(v, identity.doc.generation()) => true,
                    Some(v) => {
                        ahead.push((l.app_id, newest(l.app_id, v)));
                        false
                    }
                    None => false,
                }
            });
        }
        // A list held over a paused record is judged the same: of an app that copy doesn't
        // count, it plays no part; of a higher generation, its pause counts for nothing, and
        // its app is asked naming the pair held. Only then does its pause stop the payment
        // and every request its app could answer (Paykit spec 8.4; wire 4.13, 4.14).
        let mut paused_held_records: Vec<[u8; 32]> = Vec::new();
        if let Some(identity) = &identity {
            for (app_id, version, record) in paused_held {
                if identity.doc.listed_cert(&app_id).is_none()
                    || identity.doc.lists_removed(&app_id)
                {
                    continue;
                }
                if !generation_reached(version, identity.doc.generation()) {
                    installed.push((app_id, version));
                    ahead.push((app_id, version));
                    continue;
                }
                paused_apps.push(app_id);
                paused_held_records.push(record);
            }
        }
        // A list whose record is divergent, or was seen so, may be stale: the upload may hold
        // a newer one, withdrawing or replacing a destination. None of its endpoints,
        // single-use or reusable, is paid until the user confirms it (Paykit spec 6); with no
        // other list to pay, the payment is refused naming those records. The certificate the
        // held list was signed under decides nothing here: the upload's list may be signed
        // under the one its current app is listed with now.
        //
        // A list held over its record, as when the record didn't read when it came, replaces
        // the record's list once placed: until then that payee app's list isn't paid to, so
        // nothing goes to a list a later one, a withdrawal included, replaces (Paykit wire
        // 5.4). A hold the record already holds, placed and not yet cleared, stops nothing:
        // the test is the one placement takes. A divergent record is named first: its held
        // list is placed only once the user confirms it. The pair each app is asked for is
        // the newest it holds, resolved above.
        let mut paused_lists = Vec::new();
        let mut usable = Vec::with_capacity(lists.len());
        // The apps whose list a newer one held over its record replaces: not paid to, and
        // asked naming the held pair.
        let mut replaced: Vec<([u8; 16], ListVersion)> = Vec::new();
        for list in lists {
            let record = self
                .app
                .record_key(&list_target(&list.payee, &list.app_id))?;
            if on_heap(|| self.pause_at(&record)).await?.blocks_by_hand() {
                paused_lists.push(record);
                paused_apps.push(list.app_id);
                continue;
            }
            if held_unread.contains(&key::held_list(&record)) {
                return Err(PaykitError::corrupt());
            }
            if let Some(pair) = held_over.iter().find(|(app, _)| *app == list.app_id) {
                replaced.push(*pair);
                continue;
            }
            usable.push(list);
        }
        let mut lists = usable;
        // Of the lists not paused, only one the destination check takes counts: the
        // certificate it was signed under passes, and counts in the same copy of the payee's
        // `identity.json`.
        if let Some(identity) = &identity {
            let clocks = self.clocks();
            lists.retain(|l| {
                let carrier = Carrier::Message(Box::new(l.list.clone()));
                crate::destination::current(&identity.doc, &l.app_id, &carrier, clocks).is_ok()
            });
        }
        // Taken after the read of the payee's identity.json: a list that expired while it
        // was read is expired here, and the payee asked for its current one, rather than
        // chosen and then refused by the destination check. Expiry is judged by the later of
        // the device clock and the highest verified service time (Paykit spec 7.2).
        let clocks = self.clocks();
        // Highest version first, then by App ID, so every payer device hands the method the
        // same for the same lists. Versions of two publishing apps count apart (Paykit wire
        // 4.13), so this order says nothing about which list is newer.
        lists.sort_by_key(|l| {
            let version = crate::receive::list_version(&l.list);
            (std::cmp::Reverse(version), l.app_id)
        });
        // The version held of each app's list, greater pair first, for a request that names it.
        let mut held: Vec<([u8; 16], ListVersion)> = Vec::new();
        // Whether a list in use, neither expired nor used up, offers an endpoint the payment
        // may use, and whether there is such a list.
        let mut offered = false;
        let mut live = false;
        // Whether some app's list has expired or is from before a provider loss, which its
        // current one may replace, and whether one expired only by the service's time, the
        // device clock behind it.
        let mut outdated = false;
        let mut device_clock_behind = false;
        // The endpoints of the lists in use that the payment may use, in the order above and
        // then by identifier. A single-use endpoint used at a list's version consumes that
        // whole version (Paykit wire 5.4, spec 8.4): every endpoint of the list, single-use or
        // reusable, is left out, and the list is used up, whatever the method pays. One that
        // only this app's own definite failures used is paid again, and still counts as used
        // up when the payment can use none of its endpoints, so a newer one is asked for.
        let mut gathered = Vec::new();
        let mut used_up = false;
        // The obligation being paid: none for a payment without a request, whose own is new.
        let paying = pricing.request.map(|request| {
            let period_start = pricing.period.map_or(0, |period| period.start_secs());
            self.obligation(&request.payee, &request.request_hash, period_start)
        });
        // Only a user pays over a doubt, whatever the options carry (Paykit spec 7.1).
        let confirmed = (pricing.by == Initiator::User)
            .then_some(options.may_be_paid_confirmed.as_ref())
            .flatten();
        let before_loss = self.lists_before_loss().await?;
        for record in lists {
            let Body::PrivatePaymentList(list) = record.list.body() else {
                continue;
            };
            if !held.iter().any(|(app, _)| *app == record.app_id) {
                held.push((record.app_id, list.version));
            }
            // A used-up list is used up whatever the payment would use of it, expired or not:
            // none of its endpoints is a candidate, and a newer list may offer what this one
            // lacks.
            let mut payable = true;
            for used in record.used.iter().filter(|u| u.version == list.version) {
                used_up = true;
                // Every attempt is judged, also after one that leaves the version used up: a
                // later one may be of the obligation being paid.
                payable &= on_heap(|| {
                    self.payable_after_failure(used, paying.as_ref(), confirmed, options.previewing)
                })
                .await?;
            }
            if !payable {
                continue;
            }
            let accepted = record.list.accepted_at().unwrap_or(0);
            let until = list.usable_until(accepted);
            if clocks.past(until) {
                outdated = true;
                device_clock_behind |= until > clocks.device;
                continue;
            }
            // Every endpoint of a list carries its record and the version of the write it
            // was read from: the attempt is conditioned on it, and its batch marks a
            // single-use endpoint used.
            let (version, doubtful) = versions
                .iter()
                .find(|(a, _, _)| *a == record.app_id)
                .map(|(_, v, doubtful)| (*v, *doubtful))
                .ok_or_else(PaykitError::corrupt)?;
            // A list from before a provider loss may be used up or replaced, its record
            // lacking that: the user may pay its reusable endpoints by hand, nothing else is
            // paid from it, and its publisher is asked for a newer one (Paykit spec 6, A list
            // from before a provider loss). So is one in a removed app's doubtful record,
            // brought back after a loss (Dispatch spec 10.3 check 2, 12.2).
            let old = doubtful || before_loss.contains(&record.list);
            outdated |= old;
            if old && pricing.by == Initiator::Automatic {
                continue;
            }
            live |= !old;
            for (id, endpoint) in &list.payment_endpoints {
                if !wanted(id) {
                    continue;
                }
                offered = true;
                if old && endpoint.single_use {
                    continue;
                }
                let destination = Destination::new(
                    record.app_id,
                    id,
                    &endpoint.payload,
                    DestinationSource::List,
                    Some(list.version),
                    endpoint.single_use,
                );
                let carrier = Carrier::Message(Box::new(record.list.clone()));
                let reserve = Some((record.clone(), version));
                gathered.push(Choice::new(
                    id,
                    &endpoint.payload,
                    destination,
                    carrier,
                    reserve,
                ));
            }
        }
        // A list held over a record that doesn't read is asked for by its pair, if its app
        // still counts in the payee's identity.json.
        let current = |app_id: &[u8; 16]| {
            identity.as_ref().is_none_or(|identity| {
                identity.doc.listed_cert(app_id).is_some() && !identity.doc.lists_removed(app_id)
            })
        };
        for pair in replaced
            .into_iter()
            .chain(held_only.into_iter().filter(|(app, _)| current(app)))
        {
            if !held.iter().any(|(app, _)| *app == pair.0) {
                held.push(pair);
            }
        }
        held.extend(ahead);
        // A current app of the payee's whose list the wallet holds none of that counts, or
        // whose installed list the destination check refuses: a request naming it, with no
        // pair, asks it too, beside the ones naming a pair, so a list that can be paid may
        // come (Paykit spec 8.4, wire 4.14).
        let others: Vec<[u8; 16]> = match (&identity, app) {
            (Some(identity), None) if !held.is_empty() || !paused_apps.is_empty() => identity
                .doc
                .body()
                .apps
                .iter()
                .map(|listed| listed.app_id)
                .filter(|app_id| {
                    !identity.doc.lists_removed(app_id)
                        && !held.iter().any(|(a, _)| a == app_id)
                        && !paused_apps.contains(app_id)
                })
                .collect(),
            _ => Vec::new(),
        };
        Ok(GatheredLists {
            gathered,
            identity,
            held,
            installed,
            others,
            paused_apps,
            paused_lists,
            paused_held_records,
            offered,
            live,
            outdated,
            used_up,
            device_clock_behind,
        })
    }

    /// Whether `used` leaves its list version payable by this app: its attempt is one this
    /// installation made, and its payment method reported it failed or no payment started for
    /// it ([`JournalEntry::failed_before_call`]) (Paykit spec 8.4, "After a definite
    /// failure"). Never one still open, as one the method may have been given is, failed only
    /// by the user's word, seen paid, restored from a backup or missing from the journal, as
    /// another own app's is; nor one its claim, as this app keeps it, shows as anything but
    /// `failed`, such as `done` by another own app, whatever the method says. A claim this app
    /// keeps no view of, or whose view doesn't list the attempt, as one rebuilt after a
    /// provider loss, says nothing of it: the journal and the method decide.
    ///
    /// Such an attempt may be of any obligation, so the method is asked about it here, as
    /// before a new payment of its own obligation (Paykit spec 7.1): one it shows running,
    /// or can't answer for now, leaves the version used up, and so does one it shows made,
    /// which is kept to be reported with its proof ([`Paykit::keep_paid_answer`]). Where the
    /// attempt is of the obligation being paid, `paying`, each of the three ends the payment
    /// instead: the method may answer otherwise than when the claim was read, and another
    /// list would pay the obligation a second time. An attempt in the doubt the user
    /// `confirmed` ends nothing by being in doubt still: the user pays over it, from another
    /// list. One that ended in its wait before the handoff isn't asked about, as the method
    /// was never given it. A preview (`previewing`) asks nothing and goes by the journal,
    /// also where the method showed the payment running before it failed
    /// ([`AttemptFacts::running_seen`]): that is kept after the failure, and the payment
    /// asks.
    ///
    /// # Errors
    ///
    /// For an attempt of the obligation being paid: [`Refusal::AlreadyPaid`] when the method
    /// shows it made (Paykit spec 7.1, No new attempt once paid); and, unless `confirmed`
    /// names it pending, [`Refusal::MayBePaid`] with no doubt when the method shows it running
    /// or leaves it in doubt, which the next payment shows to confirm
    /// ([`Paykit::pending_at_method`]), or the [`RailError`] when it can't answer now. A store
    /// failure, or a journal entry that doesn't read.
    async fn payable_after_failure(
        &mut self,
        used: &UsedEndpoint,
        paying: Option<&[u8; 32]>,
        confirmed: Option<&PaymentDoubt>,
        previewing: bool,
    ) -> Result<bool> {
        use crate::journal::UserResolution;
        let attempt = used.attempt_id;
        let Some(entry) = self.journal_entry(&attempt).await? else {
            return Ok(false);
        };
        let method_failed = self
            .attempt_facts(&attempt)
            .await?
            .is_some_and(|facts| facts.method_failed);
        if entry.stage != Stage::Finished
            || entry.restored
            || entry.rail_proof.is_some()
            || !(method_failed || entry.failed_before_call)
            || matches!(
                entry.user_resolved,
                Some(UserResolution::Done | UserResolution::Unknown)
            )
            || self.paid_seen(&attempt).await?.is_some()
        {
            return Ok(false);
        }
        let claim = self.app.claim_evidence(&entry.obligation).await?;
        let shown = claim
            .as_ref()
            .and_then(|c| c.view.attempt(&attempt.to_bytes()));
        if shown.is_some_and(|shown| shown.outcome != Outcome::Failed) {
            return Ok(false);
        }
        if previewing || entry.ended_unfunded {
            return Ok(true);
        }
        let verdict = self
            .verdict(
                attempt,
                self.app_id(),
                &entry.obligation,
                entry.restored_for_history(),
                entry.handoff_journaled_at(),
            )
            .await;
        let own = paying == Some(&entry.obligation);
        let stops = own && !confirmed.is_some_and(|d| d.pending_at_method.contains(&attempt));
        match verdict {
            Ok(Verdict::NotMade | Verdict::Refused(_) | Verdict::NoWord) => Ok(true),
            Ok(Verdict::Running | Verdict::Doubt) if stops => Err(Refusal::MayBePaid {
                reason: "Paykit spec 7.1: a failed attempt's payment became doubtful after its claim was read".into(),
                doubt: None,
            }
            .into()),
            Err(error @ PaykitError::Rail(_)) if stops => Err(error),
            Ok(Verdict::Running | Verdict::Doubt) | Err(PaykitError::Rail(_)) => Ok(false),
            Ok(Verdict::Paid(paid)) => {
                let obligation = entry.obligation;
                let deadline = entry.deadline;
                // Its batch marked the list, so it was on its claim, which shows nothing but
                // `failed` of it (above).
                self.keep_paid_answer(&obligation, attempt, Some(entry), paid, deadline, true)
                    .await?;
                if own {
                    return Err(Refusal::AlreadyPaid.into());
                }
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    async fn finish_no_private_list(
        &mut self,
        payee: &[u8; 32],
        app: Option<[u8; 16]>,
        options: &PayOptions,
        lists: GatheredLists,
        unusable_by_terms: Option<PaykitError>,
        by: Initiator,
    ) -> Result<Found> {
        let GatheredLists {
            held,
            installed,
            others,
            paused_apps,
            paused_lists,
            paused_held_records,
            offered,
            live,
            outdated,
            used_up,
            device_clock_behind,
            ..
        } = lists;
        if let Some(error) = unusable_by_terms {
            if !outdated && !used_up {
                return Err(error);
            }
        }
        // Lists in use that offer only endpoints the method doesn't pay, and no app's list
        // expired, from before a provider loss or used up to ask again: a newer list needn't
        // differ, so the payee isn't asked. A list used up is asked again whatever the method
        // pays of it (Paykit spec 8.4, "No usable list").
        let unsupported_only = offered && !outdated && !used_up;
        // A live list lacking a permitted endpoint gives no reason to ask again unless
        // another app's list has expired, predates a provider loss or is used up.
        let unusable = live && !offered && !outdated && !used_up;
        // A paused list is neither missing, expired nor used up (Paykit spec 8.4): the payment
        // waits for the user's confirmation of it, naming its record, and no app whose list
        // is paused is asked for a newer one, since the upload may hold one. An app whose
        // list isn't paused, and merely expired or is used up, is asked as without a paused
        // list.
        if !paused_lists.is_empty() {
            if !options.quote_only && !held.is_empty() && !unsupported_only && !unusable {
                // Also where no list can come, the refusal is the pause, which the user can lift.
                self.ask_for_lists(
                    payee,
                    app,
                    &held,
                    &installed,
                    &[],
                    &paused_apps,
                    options.previewing,
                    by,
                )
                .await?;
            }
            on_heap(|| self.refuse_while_paused(&paused_lists)).await?;
        }
        if unsupported_only {
            return Err(unsupported("the payee's Private Payment List endpoints"));
        }
        // A list expired only by the service's time tells the user the device clock is
        // behind it, on every way out (Paykit spec 7.2).
        let note = if device_clock_behind {
            "; a list expired by the service's time: the device clock is behind it"
        } else {
            ""
        };
        if unusable {
            return Err(Refusal::NoDestination(format!(
                "Paykit spec 8.4: the payee's Private Payment List has no endpoint this payment \
                 may use{note}"
            ))
            .into());
        }
        if options.quote_only {
            let why = if device_clock_behind {
                "a current Private Payment List is needed to quote this endpoint; a list expired \
                 by the service's time: the device clock is behind it"
            } else {
                "a current Private Payment List is needed to quote this endpoint"
            };
            // A quote sends nothing, so nothing asks the payee for a list: the host shows it;
            // a payment asks for one.
            return Err(Refusal::HeldForUser(crate::HeldForUserReason::Unresolved(why)).into());
        }
        // With nothing to ask but a paused app, as a payment naming one, the payment waits for
        // the user's confirmation of its record, not for a list (Paykit spec 8.4).
        let asks_nothing = match app {
            Some(app) => paused_apps.contains(&app),
            None => held.is_empty() && others.is_empty() && !paused_apps.is_empty(),
        };
        if asks_nothing {
            on_heap(|| self.refuse_while_paused(&paused_held_records)).await?;
        }
        let none_comes = self
            .ask_for_lists(
                payee,
                app,
                &held,
                &installed,
                &others,
                &paused_apps,
                options.previewing,
                by,
            )
            .await?;
        // A list expired only by the service's time tells the user of the device clock, also
        // where no newer one comes (Paykit spec 7.2).
        let none_comes = none_comes.filter(|_| !device_clock_behind);
        let waiting = Refusal::WaitingForList {
            device_clock_behind,
        };
        Err(none_comes.unwrap_or(waiting).into())
    }

    /// The payment method's choice among `gathered` ([`crate::Rail::select_endpoints`]): each one
    /// handed in as a candidate whose ID is its place, in the order gathered, with the amount
    /// asked and what the payment is for (`pricing`).
    /// Returns the places of the ones it pays, in its order, and the first error of one it
    /// couldn't judge, by the order handed in.
    ///
    /// # Errors
    ///
    /// The method's error for the whole call; [`RailError::InvalidSelection`] for an ID that
    /// isn't one of the candidates', or one returned twice, or both as payable and undecided:
    /// the method answered about something it wasn't asked.
    fn rail_order(&self, gathered: &[Choice], pricing: &Pricing<'_>) -> Result<Ordered> {
        let mut candidates = Vec::with_capacity(gathered.len());
        for (at, choice) in gathered.iter().enumerate() {
            let id = u32::try_from(at).map_err(|_| {
                Refusal::NoDestination("more endpoints than a payment method is handed".into())
            })?;
            candidates.push(PaymentEndpointCandidate::new(
                CandidateId::new(id),
                choice.endpoint_id.clone(),
                choice.payload.clone(),
                choice.source()?,
                pricing.paid_for,
            ));
        }
        let selection = self
            .rail
            .select_endpoints(&candidates, Some(pricing.requested))?;
        let place = |id: CandidateId| {
            usize::try_from(id.get())
                .ok()
                .filter(|at| *at < candidates.len())
                .ok_or_else(|| {
                    RailError::InvalidSelection("a candidate ID it wasn't handed".into())
                })
        };
        let mut payable: Vec<usize> = Vec::new();
        for id in selection.payable {
            let at = place(id)?;
            if payable.contains(&at) {
                return Err(RailError::InvalidSelection("a candidate ID twice".into()).into());
            }
            payable.push(at);
        }
        let mut undecided: Vec<(usize, RailError)> = Vec::new();
        for failed in selection.undecided {
            let at = place(failed.id)?;
            if payable.contains(&at) || undecided.iter().any(|(e, _)| *e == at) {
                return Err(RailError::InvalidSelection("a candidate ID twice".into()).into());
            }
            undecided.push((at, failed.error));
        }
        let error = undecided
            .into_iter()
            .min_by_key(|(at, _)| *at)
            .map(|(_, error)| error);
        Ok(Ordered { payable, error })
    }

    /// What a payment takes of `gathered` (Paykit spec 7.2): the first in the payment method's
    /// order ([`Paykit::rail_order`]) that its own check passes ([`Paykit::judge_choice`]), so
    /// a malformed or amount-incompatible payload falls to the next. A preview goes on to the
    /// end of that order: it takes every one, also those the payment makes only once its user
    /// confirms something, each judged again by the same check with exactly what it asked for
    /// confirmed, and leaves out one whose transfer has no amount to show (Paykit spec 8.1,
    /// "Showing the destination"). With none taken: the error of a candidate the method
    /// couldn't judge, which may be payable once it can, so nothing is concluded from the
    /// others; else the first rate or transfer refusal; else, with one that awaits period
    /// rates, [`Refusal::NotSubscribed`]; else the first reason the conversion terms leave one
    /// unusable; else `None`, as when there are none or the method pays none of them. The
    /// choice is journaled with the attempt, and a resume pays it.
    pub(crate) fn choose(
        &self,
        payee: &[u8; 32],
        gathered: Vec<Choice>,
        pricing: &Pricing<'_>,
        options: &PayOptions,
        identity: Option<&PeerIdentity>,
    ) -> Result<Option<Found>> {
        if gathered.is_empty() {
            return Ok(None);
        }
        let ordered = self.rail_order(&gathered, pricing)?;
        let mut gathered: Vec<Option<Choice>> = gathered.into_iter().map(Some).collect();
        let mut found: Option<Found> = None;
        let mut refused = None;
        let mut awaits_rates = false;
        let mut unusable = None;
        for at in ordered.payable {
            let Some(choice) = gathered.get_mut(at).and_then(Option::take) else {
                continue;
            };
            let mut options = std::borrow::Cow::Borrowed(options);
            let mut confirmations = Vec::new();
            let taken = loop {
                match self.judge_choice(payee, &choice, pricing, &options, identity)? {
                    ChoiceCheck::Pay(pays) => break Some(pays),
                    ChoiceCheck::Unusable(why) => {
                        unusable.get_or_insert(why);
                        break None;
                    }
                    ChoiceCheck::Asks(Refusal::NotSubscribed) => {
                        awaits_rates = true;
                        break None;
                    }
                    ChoiceCheck::Asks(refusal) => {
                        let again =
                            options.previewing && options.to_mut().confirm_for_preview(&refusal);
                        refused.get_or_insert_with(|| refusal.clone());
                        if !again {
                            break None;
                        }
                        confirmations.push(refusal);
                    }
                }
            };
            let Some(Pays {
                amount,
                price,
                bound,
            }) = taken
            else {
                continue;
            };
            let paid = bound.paid_amount(&amount)?;
            if options.previewing && paid.is_none() {
                continue;
            }
            // The method now moves exactly the amount asked: there is no transfer to confirm.
            if matches!(bound, TransferBound::Asked {}) {
                confirmations.retain(|needed| !matches!(needed, Refusal::Transfer { .. }));
            }
            let previewing = options.previewing;
            let chosen = Chosen {
                destination: choice.destination,
                carrier: choice.carrier,
                reserve: choice.reserve,
                paid,
                bound,
                payment_amount: amount,
                price,
                confirmations,
            };
            match &mut found {
                Some(found) => found.others.push(chosen),
                None => found = Some(Found::one(chosen)),
            }
            if !previewing {
                break;
            }
        }
        if found.is_some() {
            return Ok(found);
        }
        if let Some(error) = ordered.error {
            return Err(error.into());
        }
        if let Some(refusal) = refused {
            return Err(refusal.into());
        }
        if awaits_rates {
            return Err(Refusal::NotSubscribed.into());
        }
        // Only endpoints the conversion terms or their transfer leave unusable: refused for
        // that, not for a method that pays none.
        unusable.map_or(Ok(None), |why| {
            Err(Refusal::UnsupportedEndpoint(why.into()).into())
        })
    }

    /// A payment's own check of one candidate the method pays, whether the payment names it,
    /// takes it in the method's order or only shows it (Paykit spec 7.2 step 1, 8.1): its
    /// price ([`Paykit::price_choice`]), then its transfer ([`Paykit::check_transfer`]). A
    /// payment without a request can't use one whose transfer its proof can't carry (Paykit
    /// wire 4.1, 4.10), so none is shown or asked about that the payment then refuses.
    ///
    /// # Errors
    ///
    /// A failure that is neither a rate nor a transfer to confirm.
    fn judge_choice(
        &self,
        payee: &[u8; 32],
        choice: &Choice,
        pricing: &Pricing<'_>,
        options: &PayOptions,
        identity: Option<&PeerIdentity>,
    ) -> Result<ChoiceCheck> {
        let asks = |error: PaykitError| match error {
            PaykitError::Refused(
                refusal @ (Refusal::PricedByRate { .. }
                | Refusal::Transfer { .. }
                | Refusal::NotSubscribed),
            ) => Ok(ChoiceCheck::Asks(refusal)),
            error => Err(error),
        };
        let (amount, price, by_hand) = match self.price_choice(choice, pricing, options, identity) {
            Ok(Taken::Pay(amount, price)) => (amount, price, false),
            Ok(Taken::ByHand(amount)) => (amount, None, true),
            Ok(Taken::Unusable(why)) => return Ok(ChoiceCheck::Unusable(why)),
            Err(error) => return asks(error),
        };
        let transfer_confirmed = (pricing.by == Initiator::User)
            .then_some(options.transfer_confirmed.as_ref())
            .flatten();
        let checked = self.check_transfer(
            payee,
            &choice.destination,
            &amount,
            price.as_ref(),
            by_hand,
            transfer_confirmed,
        );
        if pricing.request.is_none() {
            let moved = match &checked {
                Ok(bound) => bound.paid_amount(&amount)?,
                Err(PaykitError::Refused(Refusal::Transfer { quote, .. })) => {
                    quote.transfer.amount.clone()
                }
                Err(_) => None,
            };
            if moved.is_some_and(|moved| !asset_fits_the_proof(&moved)) {
                return Ok(ChoiceCheck::Unusable(
                    "Paykit wire 4.1: it transfers an asset too long for the payment's proof",
                ));
            }
        }
        match checked {
            Ok(bound) => Ok(ChoiceCheck::Pay(Pays {
                amount,
                price,
                bound,
            })),
            Err(error) => asks(error),
        }
    }

    /// What a payment pays to `destination` (Paykit spec 7.2 step 1, 8.2), by `pricing`
    /// ([`conversion::price`]): a payment without a request, its own amount; a payment of a
    /// request to an endpoint of the requested asset no rate prices, the amount asked,
    /// rounded up to the endpoint's smallest unit; for one a rate prices, the amount
    /// computed, once the host authorizes this exact quote ([`PayOptions::rate_authorized`])
    /// for a payment by hand or an eligible own-policy period; for a request
    /// without conversion terms to an endpoint of another asset, the amount asked, only by
    /// hand ([`Taken::ByHand`]), and unusable for an automatic payment; else unusable.
    ///
    /// # Errors
    ///
    /// [`Refusal::PricedByRate`] carries the quote when this payment lacks its authorization;
    /// [`Refusal::NotSubscribed`] for an endpoint that awaits period rates.
    fn price_choice(
        &self,
        choice: &Choice,
        pricing: &Pricing<'_>,
        options: &PayOptions,
        identity: Option<&PeerIdentity>,
    ) -> Result<Taken> {
        let destination = &choice.destination;
        let Some(request) = pricing.request else {
            return Ok(Taken::Pay(pricing.requested.clone(), None));
        };
        let endpoint_id = destination.endpoint_id()?;
        let (priced, details) = pricing.price(&*self.rail, &endpoint_id, |signed| {
            let now = self.now();
            crate::periods::rates_current(signed, now, self.service_time())
                && identity.is_some_and(|peer| {
                    crate::destination::current_rate_source(&peer.doc, signed, now).is_ok()
                })
        });
        let (rate, amount) = match priced {
            Priced::Plain(_)
                if matches!(pricing.rates, Rates::Period(_))
                    && options.selected_period_rate().is_some_and(|id| {
                        !matches!(&choice.carrier, Carrier::Message(signed)
                            if matches!(signed.body(), Body::PaymentPeriodDetails(_)) && signed.message().msg_id == id)
                    }) =>
            {
                return Ok(Taken::Unusable(
                    "Paykit spec 8.2: the selected period rate does not price this endpoint",
                ));
            }
            Priced::Plain(_) | Priced::ByHand(_)
                if options.quote_only || options.rate_authorized.is_some() =>
            {
                return Ok(Taken::Unusable(
                    "Paykit spec 7.2: this endpoint is not priced by the requested signed rate",
                ));
            }
            Priced::Plain(amount) => return Ok(Taken::Pay(amount, None)),
            // Never paid automatically, whatever the method would transfer (Paykit spec 7.2
            // step 1): a method that converts by itself would report the requested amount.
            Priced::ByHand(_) if pricing.by == Initiator::Automatic => {
                return Ok(Taken::Unusable(conversion::BY_HAND_ONLY))
            }
            Priced::ByHand(amount) => return Ok(Taken::ByHand(amount)),
            Priced::Unusable(why) => return Ok(Taken::Unusable(why)),
            Priced::AwaitsPeriodRates => return Err(Refusal::NotSubscribed.into()),
            Priced::ByRate { .. } if pricing.under_allowance => {
                return Ok(Taken::Unusable(
                    "Paykit spec 8.3: an Allowance cannot pay at a rate, so its user pays by hand",
                ));
            }
            Priced::ByRate { rate, amount } => (rate, amount),
        };
        let source = details.map_or(RateSource::Request, |signed| RateSource::PeriodDetails {
            msg_id: signed.message().msg_id.clone(),
        });
        let payload = destination.payload()?;
        let shown = PricedPayment {
            request,
            billing_period: pricing.period,
            rate_source_hash: details.map_or(request.request_hash, StoredMessage::hash),
            app_id: destination.app_id,
            endpoint_id,
            payload_hash: pubky_dispatch_core::enc::hash(payload.as_str().as_bytes()),
            requested: pricing.requested.clone(),
            source,
            rate,
            amount,
        };
        if shown.may_authorize_rate(pricing.by == Initiator::User)
            && options.rate_authorized.as_ref() == Some(&shown)
        {
            return Ok(Taken::Pay(
                shown.amount.clone(),
                Some(KeptPrice::of(&shown, details)),
            ));
        }
        Err(Refusal::PricedByRate {
            payment: Box::new(shown),
        }
        .into())
    }

    /// The refusal of a payment of the request whose record is at `target`,
    /// once its deadline has passed (Paykit spec 7.1), decided on the record the Dispatch holds,
    /// read again, never on a copy held: another own app may have rejected or cancelled the
    /// request, or the payee cancelled it, as the request's status shows before its expiry.
    /// [`Refusal::DeadlinePassed`] only for a record that is there, reads, is bound to this
    /// request's key, holds this request, and leaves it open, as the Dispatch's current write
    /// ([`Paykit::fresh_request`]); a closed one gives what closed it. The Dispatch holding none
    /// (`404`), or a newer write this app refused, is no evidence the request is open: it
    /// gives `otherwise`, as any other record does: the error the attempt met, or, without one,
    /// [`Refusal::NotFound`] for none and [`PaykitError::Conflict`] for one that doesn't read
    /// as this request. The caller has taken the claim's state first.
    ///
    /// # Errors
    ///
    /// The read's failure: a record that couldn't be read again is never taken as unchanged.
    pub(crate) async fn past_deadline(
        &mut self,
        target: &ActivityTarget,
        otherwise: Option<PaykitError>,
    ) -> Result<PaykitError> {
        Ok(match self.fresh_request(target).await? {
            Fresh::Held(fresh) => request_ended(&fresh)
                .unwrap_or(Refusal::DeadlinePassed)
                .into(),
            Fresh::Missing => otherwise.unwrap_or_else(|| Refusal::NotFound.into()),
            Fresh::Unreadable => otherwise.unwrap_or_else(unreadable_request),
        })
    }

    /// The refusal of a payment whose attempt failed on a change of the one-time
    /// request at `target`, decided on the request record read again: what ended the request,
    /// or `changed` for one still payable, or that doesn't read. The copy held is then the
    /// Dispatch's, for the next try.
    async fn changed_request(
        &mut self,
        target: &ActivityTarget,
        changed: PaykitError,
    ) -> Result<PaykitError> {
        Ok(match self.fresh_request(target).await? {
            Fresh::Held(fresh) => request_ended(&fresh).map_or(changed, Into::into),
            Fresh::Missing | Fresh::Unreadable => changed,
        })
    }

    /// Paykit spec 8.4, "No usable list": ask the payee for its current list, with a
    /// `paykit.private_payment_list_request` naming the version held (Paykit wire 4.14). With
    /// `app`, of that app, naming the pair `installed` holds of it whether or not that list
    /// may be paid; without, of each app in `held`, and of each app in `others`, a current
    /// app of the payee's with no list held that counts, naming the pair `installed` holds of
    /// it if any, or one request naming no app when none is held. An app in `paused`, whose
    /// record is paused, is never asked, and while one is, no request names no app (Paykit
    /// spec 8.4, wire 4.14). No app is asked while a request to it is outstanding
    /// ([`Paykit::list_ask_outstanding`]). A request is queued with its mark in one commit.
    /// After a provider loss it stays queued until a list can count as from after the loss
    /// ([`crate::loss::list_request_waits`]).
    ///
    /// Where no list can come, none is made, and the payment's refusal is returned
    /// ([`Paykit::refusal_without_list_sender`]). A request queued before stays queued.
    // Each list held, installed, other and paused is a separate input the asks are judged
    // on; bundling them would hide which one a caller leaves out.
    #[allow(clippy::too_many_arguments)]
    async fn ask_for_lists(
        &mut self,
        payee: &[u8; 32],
        app: Option<[u8; 16]>,
        held: &[([u8; 16], ListVersion)],
        installed: &[([u8; 16], ListVersion)],
        others: &[[u8; 16]],
        paused: &[[u8; 16]],
        previewing: bool,
        by: Initiator,
    ) -> Result<Option<Refusal>> {
        let held_of = |app: [u8; 16]| installed.iter().find(|(a, _)| *a == app).map(|(_, v)| *v);
        let asks: Vec<(Option<[u8; 16]>, Option<ListVersion>)> = match app {
            // An app whose record is paused is never asked (Paykit spec 8.4).
            Some(app) if paused.contains(&app) => Vec::new(),
            Some(app) => vec![(Some(app), held_of(app))],
            // A request naming no app would reach a paused app too: the others are named.
            None if held.is_empty() && !paused.is_empty() => others
                .iter()
                .map(|app| (Some(*app), held_of(*app)))
                .collect(),
            None if held.is_empty() => vec![(None, None)],
            None => held
                .iter()
                .map(|(app, v)| (Some(*app), Some(*v)))
                .chain(others.iter().map(|app| (Some(*app), held_of(*app))))
                .collect(),
        };
        let mut due = Vec::with_capacity(asks.len());
        for (app_id, held_version) in asks {
            let mark = key::list_ask(payee, app_id.as_ref());
            // Read bound to its key: a mark naming another payee or app than its key is a
            // corrupt store (`state::Stored`).
            if let Some(asked) = self.local_get::<ListAsk>(&mark).await? {
                if self.list_ask_outstanding(&asked, held_version).await? {
                    continue;
                }
            }
            due.push((mark, app_id, held_version));
        }
        // A preview enters the send path, with its deny-list read, only for a request due
        // (Paykit spec 8.1, "Showing the destination"). With none due, a payee the copy held
        // names as blocked is refused as the payment refuses it: it is asked for no list.
        if previewing && due.is_empty() {
            if self.denied_reading(payee, Reads::Only).await? {
                return Err(
                    Refusal::HeldForUser(crate::HeldForUserReason::CounterpartyBlocked(
                        crate::receive::SENDS_BLOCKED,
                    ))
                    .into(),
                );
            }
        } else {
            self.refuse_while_sends_held(payee).await?;
        }
        let refusal = on_heap(|| self.refusal_without_list_sender(payee, app)).await?;
        if refusal.is_some() {
            return Ok(refusal);
        }
        for (mark, app_id, held_version) in due {
            let body = PrivatePaymentListRequest {
                held_version,
                app_id,
            }
            .to_body()?;
            let signed = self.sign(*payee, Kind::PrivatePaymentListRequest, Vec::new(), body)?;
            // What ends its outbox copy past its 30 days, in the commit that queues it
            // (Paykit spec 8.1).
            let kept = state::local_put(
                &key::queued_stop(signed.msg_id()),
                &crate::send_holds::QueuedStop::signed(
                    &signed,
                    crate::send_holds::HeldKind::ListRequest,
                    None,
                    None,
                )?,
            )?;
            let asked = state::local_put(
                &mark,
                &ListAsk {
                    payee: *payee,
                    app_id,
                    held_version,
                    msg_id: signed.msg_id().to_owned(),
                    asked_at_ms: self.now(),
                },
            )?;
            let msg_id = self
                .app
                .queue_signed_with(crate::protocol::BACKUP_NAME, signed, &[kept, asked])
                .await?;
            // Queued, the request goes at the next flush if this one fails: the refusal still
            // tells the user the app waits for the payee.
            if let Err(error) = self.send_message(&msg_id, by).await {
                unless_stop(error)?;
            }
        }
        Ok(None)
    }

    /// Whether the request `asked` tells of is outstanding, so its app isn't asked again, now
    /// naming `held_version` (Paykit spec 8.4, "No usable list"). While it is queued it is,
    /// whichever version it names. After that it is until a day has passed since it was asked,
    /// for the version it named: the payee can't be forced to answer, and may have dropped it.
    /// One that went before a provider loss isn't: its answer may have been lost with the
    /// service.
    ///
    /// The day is the device clock's at both ends. What went before the loss is told by the
    /// time the payee's service accepted it at, which may be behind the own service's by the
    /// clock tolerance. A request the outbox doesn't know, as after a restore, goes by when it
    /// was asked: a wrong device clock then costs one more request, or the rest of the day.
    async fn list_ask_outstanding(
        &self,
        asked: &ListAsk,
        held_version: Option<ListVersion>,
    ) -> Result<bool> {
        let went_ms = match self.app.delivery(&asked.msg_id).await? {
            Some(Delivery::Queued { .. } | Delivery::Kept { .. }) => return Ok(true),
            Some(Delivery::Accepted { accepted_at_ms }) => accepted_at_ms,
            _ => asked.asked_at_ms,
        };
        let after_loss = self
            .lists_asked_from_ms()
            .await?
            .is_some_and(|from_ms| went_ms.saturating_add(CLOCK_TOLERANCE_MS) >= from_ms);
        // A mark ahead of the clock (restored, or the clock set back) is due, as a lists read
        // is: it never holds the next request back for longer than a day.
        let since_ms = self.now().checked_sub(asked.asked_at_ms);
        let today = since_ms.is_some_and(|since_ms| since_ms < DAY_MS);
        Ok(after_loss && asked.held_version == held_version && today)
    }

    /// The transfer check (Paykit spec 7.2 step 1): the method transfers exactly the amount
    /// paid; the fee is the payment method's (Paykit spec 7.2 step 1). A transfer that
    /// passes is what the user asked for when they called pay, and is paid with no other
    /// consent. A destination failing it is paid only on the user's explicit choice of
    /// exactly what it would transfer: the method is asked again, and the destination and
    /// its transfer must be the ones the user confirmed ([`TransferQuote`]); otherwise it is
    /// refused with what it would transfer now, for the user to see. A payment made only by
    /// hand (`by_hand`, [`Priced::ByHand`]) is paid only so, even when the method reports
    /// exactly the amount handed to it. Returns the bound the attempt is journaled with,
    /// which the final payment check holds the method to again.
    fn check_transfer(
        &self,
        payee: &[u8; 32],
        destination: &Destination,
        amount: &PaymentAmount,
        price: Option<&KeptPrice>,
        by_hand: bool,
        confirmed: Option<&TransferQuote>,
    ) -> Result<TransferBound> {
        let endpoint_id = destination.endpoint_id()?;
        let payload = destination.payload()?;
        let transfer = self.rail.transfer(&endpoint_id, &payload, amount);
        let reason = transfer_refused(&transfer, amount)
            .or_else(|| by_hand.then_some(conversion::BY_HAND_ONLY_RULE));
        let Some(reason) = reason else {
            return Ok(TransferBound::Asked {});
        };
        let quote = TransferQuote {
            payee: *payee,
            app_id: destination.app_id,
            endpoint_id,
            payload_hash: pubky_dispatch_core::enc::hash(payload.as_str().as_bytes()),
            amount: amount.clone(),
            transfer,
        };
        if confirmed.is_some_and(|confirmed| confirms(confirmed, &quote))
            && (price.is_none() || quote.transfer.amount.as_ref() == Some(amount))
        {
            return Ok(TransferBound::Confirmed {
                amount: quote.transfer.amount.as_ref().map(KeptAmount::of),
            });
        }
        Err(Refusal::Transfer {
            reason: reason.into(),
            quote: Box::new(quote),
        }
        .into())
    }

    /// The transfer check again, at the final payment check just before the call, a
    /// repeat's included (Paykit spec 7.2 step 1): the method's transfer now of the amount
    /// paid, the one its host authorized for a payment priced by a rate, must still be
    /// within the bound the attempt was journaled with, so an amount that changed since the
    /// attempt was planned is never paid. A transfer that is what the user asked for
    /// passes; a confirmed one passes
    /// also when it is the one confirmed. For a payment permitted only by hand,
    /// [`Paykit::amount_holds`] requires the original selection and the transfer must
    /// match its confirmation. `Err` inside holds the refusal.
    fn transfer_holds(
        &self,
        entry: &JournalEntry,
        payee: &PeerIdentity,
        automatic_first: bool,
    ) -> Result<std::result::Result<(), Refusal>> {
        let by_hand = match self.amount_holds(entry, payee, automatic_first)? {
            Ok(by_hand) => by_hand,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let endpoint_id = entry.destination.endpoint_id()?;
        let payload = entry.destination.payload()?;
        let amount = entry.call_amount()?;
        let transfer = self.rail.transfer(&endpoint_id, &payload, &amount);
        let confirmed = match &entry.transfer_bound {
            Some(TransferBound::Confirmed { amount }) => Some(amount),
            Some(TransferBound::Asked {}) | None => None,
        };
        let reason = transfer_refused(&transfer, &amount)
            .or_else(|| by_hand.then_some(conversion::BY_HAND_ONLY_RULE));
        // Amounts compare as values, whatever their spelling (Paykit wire 1.2).
        let as_confirmed = match confirmed {
            Some(kept_amount) => {
                let kept_amount = kept_amount.as_ref().map(KeptAmount::amount).transpose()?;
                (entry.price.is_none() || transfer.amount.as_ref() == Some(&amount))
                    && transfer.amount == kept_amount
            }
            None => false,
        };
        let amount_changed = transfer.amount != entry.paid_amount()?;
        let reason = if amount_changed {
            Some("the transfer amount differs from the selected payment")
        } else {
            reason.filter(|_| !as_confirmed)
        };
        let Some(reason) = reason else {
            return Ok(Ok(()));
        };
        Ok(Err(Refusal::Transfer {
            reason: format!("{reason}, since the attempt was planned"),
            quote: Box::new(TransferQuote {
                payee: entry.payee,
                app_id: entry.destination.app_id,
                endpoint_id,
                payload_hash: pubky_dispatch_core::enc::hash(payload.as_str().as_bytes()),
                amount,
                transfer,
            }),
        }))
    }

    /// The call amount computed again, at the final payment check just before each call, a
    /// repeat's included (Paykit spec 7.2 step 1, 8.2): the amount the entry keeps must be
    /// the one the same rule gives now, with the payment method's unit now, so a kept amount
    /// that no rule gives, or one the method's unit no longer gives, is never paid. For a
    /// payment priced by a rate, the authorized rate must still be usable
    /// ([`rates_usable`]) and give exactly the originally authorized amount; for another payment of a request, the amount the selection gives without
    /// a rate must be the kept one, and one made only by hand ([`Priced::ByHand`]) is never
    /// a first handoff of an automatic payment; a payment without a request pays its own
    /// amount, which [`JournalEntry::check`] holds. `Ok` inside says whether the payment is
    /// made only by hand, which [`Paykit::transfer_holds`] then holds to its user's
    /// confirmation; `Err` inside holds the refusal, with what the payment would be now.
    fn amount_holds(
        &self,
        entry: &JournalEntry,
        payee: &PeerIdentity,
        automatic_first: bool,
    ) -> Result<std::result::Result<bool, Refusal>> {
        if entry.request_hash()?.is_none() {
            return Ok(Ok(false));
        }
        entry.selected_period_details(&self.identity())?;
        let endpoint_id = entry.destination.endpoint_id()?;
        let requested = entry.amount.amount()?;
        let paid = entry.call_amount()?;
        let Some(price) = &entry.price else {
            // The journal check holds a payment no rate prices to the requested amount, or,
            // to an endpoint of the requested asset, that amount rounded up: the selection
            // without rates gives it again.
            let priced = conversion::price(&*self.rail, &requested, None, &endpoint_id);
            let (now, by_hand) = match unpriced_now(priced, automatic_first)? {
                Ok(now) => now,
                Err(refusal) => return Ok(Err(refusal)),
            };
            if now == paid {
                return Ok(Ok(by_hand));
            }
            let payload = entry.destination.payload()?;
            return Ok(Err(Refusal::Transfer {
                reason: "the amount the endpoint's smallest unit gives changed since the attempt \
                         was planned"
                    .into(),
                quote: Box::new({
                    let transfer = self.rail.transfer(&endpoint_id, &payload, &now);
                    TransferQuote {
                        payee: entry.payee,
                        app_id: entry.destination.app_id,
                        transfer,
                        endpoint_id,
                        payload_hash: pubky_dispatch_core::enc::hash(payload.as_str().as_bytes()),
                        amount: now,
                    }
                }),
            }));
        };
        let selected = match self.current_rate_details(entry, payee)? {
            Ok(details) => details,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let mut shown = entry
            .priced_payment(selected.as_ref())?
            .ok_or_else(PaykitError::corrupt)?;
        let rate = price.rate()?;
        let priced = conversion::price(
            &*self.rail,
            &requested,
            Some(std::slice::from_ref(&rate)),
            &endpoint_id,
        );
        let holds = match priced {
            Priced::ByRate { amount, .. } if amount == paid => true,
            Priced::ByRate { amount, .. } => {
                shown.amount = amount;
                false
            }
            Priced::Plain(_)
            | Priced::ByHand(_)
            | Priced::Unusable(_)
            | Priced::AwaitsPeriodRates => false,
        };
        if holds
            && shown.may_authorize_rate(entry.user_started)
            && rates_usable(
                &shown.source,
                selected.as_ref(),
                self.now(),
                self.service_time(),
            )
        {
            return Ok(Ok(false));
        }
        Ok(Err(Refusal::PricedByRate {
            payment: Box::new(shown),
        }))
    }

    /// The condition on the request record at `target` as held now, for a plan that has just
    /// read it ([`Plan::on_record`]).
    pub(crate) async fn judged_record(&self, target: &ActivityTarget) -> Result<Condition> {
        Ok(self
            .app
            .record_condition(&self.activity_key(target)?)
            .await?)
    }

    /// Steps 1 to 4 of the paying order with an optional staged provider commit callback
    /// between verified attempt creation and funding handoff (Paykit spec 7.2).
    pub(crate) async fn execute_with_commit(
        &mut self,
        plan: Plan,
        commit: Option<StagedCommit<'_>>,
    ) -> Result<PayOutcome> {
        let Plan {
            mut entry,
            record,
            carrier,
            step,
            reserve,
            mut create,
            on_record,
            allowance,
            by,
            unconfirmed,
            blocked_confirmed,
            doubt_confirmed,
            end_hold,
            subscription_confirmed,
            conditions: plan_conditions,
            record_writes,
            orphan_after_s: plan_orphan_after_s,
        } = plan;
        let attempt_id = entry.attempt()?;
        let selected_request = entry.request_hash()?.map(|request_hash| RequestRef {
            payee: entry.payee,
            request_hash,
        });
        let selected_period = entry.period()?;
        let selected = entry.paid_amount()?.map(|amount| BlockedPayment {
            payee: entry.payee,
            request: selected_request,
            period: selected_period,
            amount,
        });
        let blocked_confirmed = selected
            .as_ref()
            .is_some_and(|selected| blocked_confirmed.as_ref() == Some(selected));
        // The attempt's `orphan_after` covers the rail's longest time and the pre-handoff
        // budget, as the rail declares it now (Dispatch spec 10.2).
        crate::paykit::check_orphan_window_override(
            plan_orphan_after_s,
            &self.config,
            self.rail.as_ref(),
        )?;
        let orphan_after_s = plan_orphan_after_s
            .unwrap_or_else(|| self.config.orphan_after_s_for(&self.rail.declaration()));
        // The carrier is journaled with the entry, for the checks before any repeat.
        entry.keep_carrier(&carrier);
        entry.selected_period_details(&self.identity())?;
        let identity = self
            .payee_checks_before_write(&mut entry, &carrier, by, unconfirmed)
            .await?;
        self.end_look_up()?;
        self.activity_write_base(&self.activity_key(&record)?)
            .await?;
        let op = ClaimOp::attempt(
            entry.obligation,
            step,
            attempt_id.to_bytes(),
            orphan_after_s,
            entry.deadline,
        );
        let mut conditions = plan_conditions;
        if selected_period.is_some() && self.lost_a_provider() {
            on_heap(|| self.read_period_before_attempt(&entry, &record_writes, by)).await?;
        }
        if let Some(judged) = on_record {
            // The record moved on since the plan judged it: another own app may have rejected
            // or cancelled the request, or a write of this app's kept from before went
            // (Paykit spec 8.1, 8.2). The payment is planned again on what it holds now.
            if self.judged_record(&record).await? != judged {
                return Err(PaykitError::Conflict(
                    "the request changed while planning its payment".into(),
                ));
            }
            conditions.push(judged);
        }
        // A list endpoint's attempt is conditioned on the version of the `payment_lists`
        // write it was selected from: another own app's single-use payment since consumes the
        // whole version (Paykit spec 8.4; wire 5.4), also when this app saw that write and
        // refused it, which leaves the selected content but moves the record on.
        let from_list = reserve
            .as_ref()
            .map(|(list, _)| list_target(&list.payee, &list.app_id));
        let reserve = match reserve {
            Some((list, version)) => {
                let key = self
                    .app
                    .record_key(&list_target(&list.payee, &list.app_id))?;
                if entry.destination.single_use && self.lost_a_provider() {
                    on_heap(|| self.read_list_before_attempt(key, &list, version, by)).await?;
                }
                conditions.push(self.list_condition(key, &list, version).await?);
                entry.destination.single_use.then_some(list)
            }
            None => None,
        };
        if let Some(original) = &mut create {
            if on_record.is_some() {
                // The attempt's condition on the version judged stands for a read (Paykit spec
                // 7.2 step 1; 14, "Payment checks"), but only where the value held is that
                // version's.
                let mut current = Fresh::Unreadable;
                if !self.lost_a_provider() {
                    current = self.request_as_held(&record).await?;
                }
                if !matches!(current, Fresh::Held(_)) {
                    let read = on_heap(|| self.fresh_request(&record)).await;
                    // The batch would write over a divergence this read is the first to show.
                    let written_over = [self.activity_key(&record)?];
                    on_heap(|| self.refuse_payment_over(&written_over, by)).await?;
                    current = read?;
                }
                let unchanged = match current {
                    Fresh::Held(now) => now.to_json()? == original.to_json()?,
                    // Planned on a copy over a delete (`manual_only` for that): the attempt
                    // writes it back (Paykit spec 6.1, "A copy over a delete"). A record gone
                    // only since is planned again, over that doubt.
                    Fresh::Missing => {
                        original.manual_only && self.kept_over_a_delete(&record).await?
                    }
                    Fresh::Unreadable => false,
                };
                if !unchanged {
                    return Err(PaykitError::Conflict(
                        "the request changed while planning its payment".into(),
                    ));
                }
                if let Some(under) = &allowance {
                    original.allowance_id = Some(under.id.clone());
                } else {
                    original.manual_only = true;
                }
            }
        }
        // No attempt without an own identity.json revalidated in the last 60 s (Paykit spec 4,
        // Dispatch spec 12.6). The plan read it beside the claim, so it is read again only once
        // that is 60 s ago. After the reads above and before any write: what follows builds
        // the batch from this app's own store.
        self.own_identity_confirmed(false).await??;
        // Either read may have shown this app removed, renewed its certificate, or closed the
        // one it holds. Every attempt passes here, before its batch is built.
        self.refresh_own()?;
        self.own_certificate_current()?;
        if let Some(under) = &allowance {
            conditions.push(under.grant());
        }
        let mut batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME)
            .op_if(op.kind(), conditions)
            .obligation_deadline(entry.obligation, own_deadline(entry.deadline));
        for write in record_writes {
            batch = batch.entry(write);
        }
        if let Some(end) = end_hold {
            // The user saw the payee may have cancelled it (Paykit spec 7.2): the hold ends
            // with the attempt, and stays when the attempt isn't made. A batch kept to send
            // again may be applied after a newer hold, which this confirmation doesn't end.
            batch = batch.local(state::local_put(&end.confirmation(), &true)?);
        }
        if subscription_confirmed {
            batch = batch.local(self.subscription_confirmed(&entry)?);
        }
        if let Some(under) = allowance {
            batch = Box::pin(under.reserve(self, &mut entry, batch)).await?;
        }
        if let Some(mut list) = reserve {
            // A single-use endpoint is marked used in the attempt's batch (Paykit spec 7.2
            // step 1, 8.4).
            list.used.push(UsedEndpoint {
                version: entry
                    .destination
                    .list_version
                    .ok_or_else(PaykitError::corrupt)?,
                endpoint: entry.destination.endpoint_id()?,
                attempt_id,
                origin: paykit_lib::records::Origin::default(),
            });
            let value = list.to_json()?;
            batch = batch.entry(
                self.app
                    .record_op(
                        &list_target(&list.payee, &list.app_id),
                        Some(&value),
                        Vec::new(),
                    )
                    .await?,
            );
        }
        if let Some(created) = &create {
            // A payment without a request: its activity record (Paykit spec 8.4).
            let value = created.to_json()?;
            batch = batch.entry(
                self.app
                    .record_op(&record.record_target(), Some(&value), Vec::new())
                    .await?,
            );
        }
        // The journal moves to `Attempted` with the batch's answer, never before.
        let mut attempted = entry.clone();
        attempted.enter_stage(Stage::Attempted);
        batch = batch.locals(self.journal_write(&attempted)?);
        // A payment by hand over the doubt goes: the plan checked the user's consent to it.
        if by == Initiator::Automatic && on_heap(|| self.period_recovery_held(&entry)).await? {
            return Err(Refusal::MayBePaid {
                reason: crate::loss::LOSS_DOUBT.into(),
                doubt: None,
            }
            .into());
        }
        // The attempt ID is journaled before the write (Paykit spec 7.2), once the batch is
        // built: a batch that can't be built leaves no open entry behind it. From here on the
        // host can't end the call: money may move, and the attempt runs to its outcome.
        self.begin_write()?;
        self.save(&entry).await?;
        // The attempt's age before its handoff (the pre-handoff budget,
        // [`crate::PRE_HANDOFF_BUDGET_MS`]) counts from before it is sent, on both device
        // clocks: the request, the answer and the answer's local commit are all in it, so
        // the age is never less than the time since the service accepted the attempt.
        let (answered_wall_ms, answered_at) = (self.now(), web_time::Instant::now());
        // The client checks the attempt's proof: only one that shows this app's own open
        // attempt lets money move (Paykit spec 7.2; Dispatch wire 6.5 "Binding").
        let submitted = self.submit(batch).await;
        let submitted = match submitted {
            Ok(submitted) => submitted,
            Err(error) if error.code() == Some(ErrorCode::Conflict) => {
                self.set_stage(&mut entry, Stage::Abandoned).await?;
                // What the answer carries decides first: the claim it shows, with the open
                // attempt of another wallet, or the payment made (Paykit spec 7.1). Then the
                // request record the Dispatch holds, read again, which another own app may
                // have rejected or cancelled meanwhile, or the payee cancelled; a read that
                // fails is the error, never taken as the record unchanged. Only then the
                // deadline, at the answer's service time.
                if let Some(view) = claim_conflict(error.unkept()) {
                    self.refuse_claim(&view)?;
                }
                // A batch on a Billing Period writes its period record at the version read,
                // marking it `manual_only` when paid by hand, or is conditioned on it (Paykit spec 8.3, "Manual
                // only"): one another own app wrote since fails it, and is read again, so the
                // next attempt builds on that write, not on the same stale copy. So is the
                // request's record, which the batch names too: the app may know only that it is
                // gone, while the Dispatch still has its delete.
                if entry.period()?.is_some() {
                    let period = ActivityTarget::payer(entry.natural_key.clone());
                    for target in [&period, &record] {
                        self.app.read_record(&target.record_target()).await?;
                    }
                }
                // So does a batch that pays from a Private Payment List, reserving its
                // single-use endpoint or not: the list is read again, so the next attempt goes
                // to the next usable endpoint, or a newer list is asked for (Paykit spec 7.2
                // step 1).
                if let Some(list) = &from_list {
                    self.app.read_record(list).await?;
                }
                let changed = PaykitError::Conflict(
                    "Paykit spec 7.2: the request or list record changed meanwhile".into(),
                );
                if self.deadline_passed(entry.deadline) {
                    if on_record.is_some() {
                        return Err(on_heap(|| self.past_deadline(&record, Some(changed))).await?);
                    }
                    return Err(Refusal::DeadlinePassed.into());
                }
                // A one-time request was not read before the batch. It is read now: the refusal
                // names what stopped it, and the next try judges the copy it leaves. A Billing
                // Period's records are read for a handoff, after a batch that succeeded
                // (Paykit spec 14, "Payment checks"); this one has none.
                if on_record.is_some() && pays_one_time_request(&entry) {
                    return Err(on_heap(|| self.changed_request(&record, changed)).await?);
                }
                return Err(changed);
            }
            // These two are matched bare: a refusal or a proof that showed another state left
            // nothing kept. The same wrapped in `Kept` keeps the batch, the attempt in it, so
            // it goes to the last arm, as a lost answer does.
            Err(AppError::InvalidData(why)) => {
                // The attempt's proof showed another state: the client wrote it `failed`.
                self.set_stage(&mut entry, Stage::Finished).await?;
                return Err(Refusal::AttemptFailed(Box::new(Refusal::Destination(why))).into());
            }
            Err(AppError::Refused(refusal)) => {
                self.set_stage(&mut entry, Stage::Abandoned).await?;
                return Err(attempt_refused(refusal, self.app.may_attempt(false)));
            }
            // The answer may have been lost: the batch is kept and the journal says no money
            // moved, so a resume reads the claim and writes `failed` if the attempt is ours.
            // While the client still keeps the batch, the claim can't show the attempt, and a
            // resume leaves the entry as it is ([`Paykit::attempt_still_kept`]).
            Err(error) => return Err(error.into()),
        };
        let proof = submitted.proofs.first();
        entry.step = proof.and_then(|proof| proof.body().step);
        entry.attempt_proof = proof.map(|proof| proof.signed().clone());
        // The view the attempt's checked proof shows (Dispatch wire 6.5 "Binding").
        let claim = proof
            .map(|proof| ClaimView::from_value(&proof.body().state))
            .transpose()?;
        self.set_stage(&mut entry, Stage::Attempted).await?;
        if !on_heap(|| self.keep_executor_reply(&entry, &submitted.proofs)).await? {
            return on_heap(|| {
                self.fail_attempt(
                    &mut entry,
                    Refusal::HeldForUser(crate::HeldForUserReason::AttemptCheck(
                        "the applied Allowance reservation could not be established",
                    )),
                )
            })
            .await;
        }
        // Before any money moves, the gate every handoff passes (Paykit spec 4, 7.2 step 1).
        // The copies checked before the write are still fresh: this reads no network unless
        // they aged meanwhile (Dispatch spec 4.3). A failure writes `failed` instead of paying,
        // but for an attempt at a service the identity no longer names, which the move rules
        // resolve (Dispatch spec 12.5, 12.6): nothing is written there.
        let Some(claim) = claim else {
            return on_heap(|| {
                self.fail_attempt(
                    &mut entry,
                    Refusal::HeldForUser(crate::HeldForUserReason::AttemptCheck(
                        "no attempt proof",
                    )),
                )
            })
            .await;
        };
        let Some(opened_at_ms) = claim
            .attempt(&attempt_id.to_bytes())
            .map(|attempt| attempt.opened_at)
        else {
            return on_heap(|| {
                self.fail_attempt(
                    &mut entry,
                    Refusal::HeldForUser(crate::HeldForUserReason::AttemptCheck(
                        "no attempt in its proof",
                    )),
                )
            })
            .await;
        };
        let answered = Answered {
            opened_at_ms,
            wall_ms: answered_wall_ms,
            at: answered_at,
        };
        // The user's confirmation over an unconfirmed Dispatch lookup covers the payee version
        // the check before the write judged, and no other, from here on (Paykit spec 7.2
        // step 1).
        let unconfirmed = unconfirmed.map(|user| Confirmation::of(user, identity.doc.hash()));
        let doc =
            match on_heap(|| self.pay_gate(&mut entry, &carrier, &claim, by, unconfirmed, false))
                .await?
            {
                Ok(doc) => doc,
                Err(held) => {
                    return match first_handoff_hold(held) {
                        FirstHold::Return(error) => Err(error),
                        FirstHold::Fail(refusal) => {
                            on_heap(|| self.fail_attempt(&mut entry, refusal)).await
                        }
                    }
                }
            };
        // The user's confirmation over an unconfirmed Dispatch lookup covers the payee version
        // the checks before the write judged, and no other (Paykit spec 7.2 step 1).
        let confirmed_for = unconfirmed.map(|_| identity.doc.hash());
        // The doubt the user confirmed goes with the attempt, staged or not, so a repeat of
        // its handoff pays over that doubt only (Paykit spec 7.1).
        entry.staged_doubt_confirmed = doubt_confirmed
            .into_iter()
            .map(AttemptId::to_text)
            .collect();
        if let Some(commit) = commit {
            // The attempt waits before its handoff: journaled before the agreement is asked
            // for, so a crash, a hold or a transient error leaves it open and waiting, never
            // taken as unsubmitted and written `failed` by a resume, and never sending the
            // acceptance (Paykit spec 7.2 step 1, "Waiting before the handoff").
            entry.commit_pending = true;
            entry.staged_blocked_confirmed = blocked_confirmed;
            entry.staged_unconfirmed_identity =
                confirmed_for.map(|hash| pubky_dispatch_core::enc::b64(&hash));
            self.save(&entry).await?;
            let staged = StagedAttempt {
                attempt_id,
                obligation: entry.obligation,
                payee: entry.payee,
                payee_app_id: entry.destination.app_id,
                endpoint_id: entry.destination.endpoint_id()?,
                payload: entry.destination.payload()?,
                amount: entry.call_amount()?,
                paid: entry.paid_amount()?,
                payment_reference: entry.payment_reference.clone(),
                orphan_after_s,
            };
            return match commit(staged).await {
                CommitOutcome::Pending => Ok(PayOutcome::Pending { attempt_id }),
                CommitOutcome::Refused(why) => {
                    self.end_wait_unfunded(&mut entry).await?;
                    self.report(&mut entry, by)
                        .await
                        .map(|outcome| match outcome {
                            PayOutcome::Failed { attempt_id, .. } => PayOutcome::Failed {
                                attempt_id,
                                reason: reason_or_kept(why),
                            },
                            other => other,
                        })
                }
                // The agreement came: the wait ends with a handoff on a view renewed after it,
                // whatever the view taken at the attempt showed.
                CommitOutcome::Proceed => on_heap(|| self.end_wait(entry)).await,
            };
        }
        // The entry stays `Attempted`, known unsubmitted, through the acceptance's journaling
        // and the final payment check: either can stop the payment, and a resume then writes
        // the attempt `failed` rather than taking it as possibly handed off. `Paying` is
        // journaled just before the payment method's call ([`Paykit::handoff`]). The
        // acceptance is signed and journaled now, and sendable only once that call is made.
        let acceptance = on_heap(|| self.journal_acceptance(&mut entry)).await?;
        on_heap(|| {
            self.handoff(
                entry,
                doc,
                by,
                unconfirmed,
                Handoff::First {
                    answered,
                    blocked_confirmed,
                    renewed: None,
                    confirmed_for,
                },
                acceptance,
                Some(&claim),
            )
        })
        .await
    }

    /// Go on with an attempt that waits before its handoff, left so by
    /// [`CommitOutcome::Pending`] or a crash during the commit stage (Paykit spec 7.2 step 1,
    /// "Waiting before the handoff"): the host calls it once the third party has agreed.
    ///
    /// The view of the attempt is renewed first: the claim and the
    /// request record, or the payment's own record, are read again and every check before a
    /// handoff is made anew. An attempt that can no longer end in a handoff, such as one
    /// whose request was cancelled or rejected, whose payment deadline has passed, whose
    /// Private Payment List the payee withdrew since, whose Allowance has ended, or that no
    /// longer fits before its orphan age, is written `failed` and refused as
    /// [`Refusal::AttemptFailed`]; nothing is paid and no acceptance is sent.
    /// A request held after a restore or a `missed` item since the attempt is refused as
    /// [`Refusal::HeldAfterRestore`], the attempt left waiting, until the user confirms it
    /// ([`Paykit::confirm_possibly_cancelled`]).
    ///
    /// An attempt whose wait already ended before its handoff, by an earlier call or a
    /// resume, finished, abandoned or still writing its `failed`, is answered
    /// [`PayOutcome::Resolved`], whatever its claim shows: nothing was funded. An entry
    /// restored from a backup, or one that went on to its handoff, is refused as
    /// [`Refusal::Usage`].
    pub async fn fund_staged_attempt(&mut self, attempt_id: AttemptId) -> Result<PayOutcome> {
        let _delivery = self.delivery_operation();
        self.refuse_held_back()?;
        self.refresh_own()?;
        on_heap(|| self.first_read_before_writing()).await?;
        self.refresh_own()?;
        self.records_known().await?;
        self.require_pay()?;
        self.refuse_while_payer_pass_owed().await?;
        let Some(entry) = self.journal_entry(&attempt_id).await? else {
            return Err(Refusal::NotFound.into());
        };
        if let Some(answer) = staged_answer(&entry)? {
            return Ok(answer);
        }
        let outcome = on_heap(|| self.end_wait(entry)).await?;
        // Kept for `payment_outcomes`, as [`Paykit::finish_pay_result`] keeps the outcome of
        // every other payment call.
        let _ = self.record_payment_outcome(&outcome).await;
        Ok(outcome)
    }

    /// End the wait of `entry`, journaled waiting, with a handoff on a renewed view (Paykit
    /// spec 7.2 step 1): the renewal starts before its first read, and the allowance before
    /// the handoff counts from there. The claim is read again and must show the attempt open
    /// and this app's, and what this app knows already must not end the wait
    /// ([`Paykit::wait_over`]). Then the pay gate, whose own `identity.json` says which own
    /// apps' writes still count; the payment method's answers about earlier attempts; and the
    /// handoff, whose final check reads the records once ([`Paykit::wait_ended`]) and whose
    /// fence judges them again. A claim that shows the attempt `unknown` is answered `failed`
    /// by its owner, as nothing was handed off.
    ///
    /// While the own `identity.json` can't be confirmed, or the method doesn't answer, no
    /// record is read and the attempt goes on waiting, for the next call or resume to end.
    ///
    /// Before that view, a payment of a request or a Billing Period the user started judges
    /// what waits of the payee's, which may be their cancellation (Paykit spec 8.1, "Messages
    /// not judged yet").
    pub(crate) async fn end_wait(&mut self, mut entry: JournalEntry) -> Result<PayOutcome> {
        let attempt_id = entry.attempt()?;
        let by = entry.started_by();
        self.app
            .may_attempt(by == Initiator::Automatic)
            .map_err(may_not_attempt)?;
        // Lives until the pay gate has judged the payee, which then doesn't look them up twice.
        let mut judging = None;
        if self.judges_before_ending(&entry).await? {
            let carrier = entry.kept_carrier(&self.identity())?;
            let confirmed = entry
                .staged_identity_confirmed()?
                .map(|version| Confirmation::of(UserConfirmed::new(), version));
            while let Some(judged) =
                on_heap(|| self.judges_before_handoff(&entry.payee, &carrier, confirmed)).await?
            {
                judging = Some(judged);
                on_heap(|| self.judge_before_payment()).await?;
            }
            if judging.is_some() {
                // What the read applied may have ended this attempt.
                entry = self
                    .journal_entry(&attempt_id)
                    .await?
                    .ok_or(Refusal::NotFound)?;
                if let Some(answer) = staged_answer(&entry)? {
                    return Ok(answer);
                }
            }
        }
        let read_wall_ms = self.now();
        let read_instant = web_time::Instant::now();
        let Some(claim_read) = self.read_claim(&entry.obligation).await? else {
            return Err(Refusal::MayBePaid {
                reason: "Paykit spec 7.2: the staged attempt's claim is no longer present".into(),
                doubt: None,
            }
            .into());
        };
        let claim = claim_read.view;
        let Some(read_service_ms) = self.service_time() else {
            return Err(Refusal::NotNow(crate::NotNowReason::NoServiceTime(
                "Dispatch spec 10.1: no service time verified",
            ))
            .into());
        };
        let Some(attempt) = claim.attempt(&attempt_id.to_bytes()) else {
            return Err(Refusal::MayBePaid {
                reason: "Paykit spec 7.2: the claim doesn't list this staged attempt".into(),
                doubt: None,
            }
            .into());
        };
        entry.step = Some(claim.step);
        match attempt.outcome {
            Outcome::Open => {}
            // Another own app resolved it `unknown`: its owner, which never handed it off,
            // reports it `failed` (Paykit spec 7.3, the owner's later report).
            Outcome::Unknown => {
                return on_heap(|| {
                    self.fail_attempt(
                        &mut entry,
                        Refusal::HeldForUser(crate::HeldForUserReason::AttemptCheck(
                            "Paykit spec 7.3: the claim shows the waiting attempt unknown",
                        )),
                    )
                })
                .await
            }
            outcome => {
                entry.end_unfunded();
                entry.clear_staged_commit();
                on_heap(|| self.finish_resolved(&mut entry, ShownEnded::OnClaim(outcome))).await?;
                return Ok(PayOutcome::Resolved { attempt_id });
            }
        }
        let opened_at_ms = attempt.opened_at;
        let orphan_after_s = attempt.orphan_after;
        let earlier = self.journal_for_obligation(&entry.obligation).await?;
        let judged = WaitClaim {
            read: Some((&claim, &earlier)),
            opened_at_ms,
            orphan_after_s,
            read_at: (read_service_ms, read_instant),
        };
        if let Some(refusal) = on_heap(|| self.wait_over(&entry, &judged, None)).await? {
            return on_heap(|| self.fail_attempt(&mut entry, refusal)).await;
        }
        let carrier = entry.kept_carrier(&self.identity())?;
        let blocked_confirmed = entry.staged_blocked_confirmed;
        let confirmed_for = entry.staged_identity_confirmed()?;
        // The confirmation stands for the version it was given for alone: another version
        // the Dispatch hasn't confirmed holds the attempt waiting (Paykit spec 7.2 step 1).
        let unconfirmed =
            confirmed_for.map(|version| Confirmation::of(UserConfirmed::new(), version));
        // `commit_pending` and the staged confirmations stay on disk through the pay gate and
        // the checks before the handoff, so a cancellation, a transient error or a hold leaves
        // the attempt waiting; [`Paykit::handoff`] clears them on `Paying` or on `failed`.
        let doc =
            match on_heap(|| self.pay_gate(&mut entry, &carrier, &claim, by, unconfirmed, true))
                .await?
            {
                Ok(doc) => doc,
                // A version of the payee's identity.json other than the one the user confirmed,
                // that the Dispatch hasn't confirmed yet: the attempt stays waiting, for a
                // later funding once the Dispatch answers (Paykit spec 7.2 step 1).
                Err(Held::Check(Refusal::IdentityUnconfirmed)) if confirmed_for.is_some() => {
                    return Ok(PayOutcome::Pending { attempt_id })
                }
                // Nothing says yet which own apps' writes count, and the wait may still end
                // in a handoff (Paykit spec 4, 7.2 step 1).
                Err(Held::OwnIdentity(refusal)) => return Err(refusal.into()),
                Err(held) => {
                    return match first_handoff_hold(held) {
                        FirstHold::Return(error) => Err(error),
                        FirstHold::Fail(refusal) => {
                            on_heap(|| self.fail_attempt(&mut entry, refusal)).await
                        }
                    }
                }
            };
        drop(judging);
        match on_heap(|| self.method_answers_wait(&entry, &claim, earlier)).await? {
            Some(WaitStop::Ended(refusal)) => {
                return on_heap(|| self.fail_attempt(&mut entry, refusal)).await
            }
            Some(WaitStop::Held(refusal)) => return Err(refusal.into()),
            None => {}
        }
        let acceptance = on_heap(|| self.journal_acceptance(&mut entry)).await?;
        let answered = Answered {
            opened_at_ms,
            wall_ms: read_wall_ms,
            at: read_instant,
        };
        on_heap(|| {
            self.handoff(
                entry,
                doc,
                by,
                unconfirmed,
                Handoff::First {
                    answered,
                    blocked_confirmed,
                    renewed: Some((orphan_after_s, (read_service_ms, read_instant))),
                    confirmed_for,
                },
                acceptance,
                None,
            )
        })
        .await
    }

    /// Close a staged attempt previously left pending by [`CommitOutcome::Pending`] (or a
    /// crash mid-commit) as `failed` without releasing acceptance, once the provider adapter
    /// proves no swap or order exists (Paykit spec 7.2).
    ///
    /// As [`Paykit::fund_staged_attempt`], an attempt whose wait already ended before its
    /// handoff is answered [`PayOutcome::Resolved`], a second call included, and a restored
    /// entry or one that went on to its handoff is refused as [`Refusal::Usage`].
    pub async fn fail_staged_attempt(
        &mut self,
        attempt_id: AttemptId,
        reason: String,
    ) -> Result<PayOutcome> {
        let _delivery = self.delivery_operation();
        self.refuse_held_back()?;
        self.refresh_own()?;
        on_heap(|| self.first_read_before_writing()).await?;
        self.refresh_own()?;
        self.records_known().await?;
        self.require_pay()?;
        self.refuse_while_payer_pass_owed().await?;
        let Some(mut entry) = self.journal_entry(&attempt_id).await? else {
            return Err(Refusal::NotFound.into());
        };
        if let Some(answer) = staged_answer(&entry)? {
            return Ok(answer);
        }
        let reason = reason_or_kept(reason);
        entry.end_unfunded();
        let by = entry.started_by();
        match self.attempt_state(&entry).await? {
            Some((step, Outcome::Open | Outcome::Unknown)) => {
                entry.step = Some(step);
                self.end_wait_unfunded(&mut entry).await?;
                self.report(&mut entry, by)
                    .await
                    .map(|outcome| match outcome {
                        PayOutcome::Failed { attempt_id, .. } => {
                            PayOutcome::Failed { attempt_id, reason }
                        }
                        other => other,
                    })
            }
            Some((_, outcome)) => {
                entry.clear_staged_commit();
                on_heap(|| self.finish_resolved(&mut entry, ShownEnded::OnClaim(outcome))).await?;
                Ok(PayOutcome::Resolved { attempt_id })
            }
            None => {
                entry.end_before_the_call();
                entry.enter_stage(Stage::Abandoned);
                let outcome = PayOutcome::Failed { attempt_id, reason };
                let mut tx = state::Tx::default();
                tx.extend(self.journal_write(&entry)?);
                if let Some(write) = self.outcome_write_for(&outcome).await? {
                    tx.extend(vec![write]);
                }
                self.local_commit(tx).await?;
                Ok(outcome)
            }
        }
    }

    /// The payee's `identity.json`, before any write of an attempt (Paykit spec 7.2 step 1,
    /// Dispatch spec 4.3): a payment the user started whose payee's Dispatch couldn't confirm
    /// it needs the user's confirmation first, and an automatic one isn't made; the
    /// destination is still its current app's ([`Paykit::check_destination`]), and a rate it
    /// is priced by still that app's ([`Paykit::current_rate_details`]). A record it reads
    /// again tightens the entry's read limits, journaled with the entry.
    pub(crate) async fn payee_checks_before_write(
        &mut self,
        entry: &mut JournalEntry,
        carrier: &Carrier,
        by: Initiator,
        unconfirmed: Option<UserConfirmed>,
    ) -> Result<PeerIdentity> {
        let identity = on_heap(|| {
            self.check_destination(entry, carrier, by, unconfirmed.map(Confirmation::any), true)
        })
        .await??;
        self.current_rate_details(entry, &identity)??;
        Ok(identity)
    }

    /// Confirm the own `identity.json` by a read of the Homeserver less than 60 seconds old, for
    /// a protocol beside Paykit that is about to write a claim's `attempt` through
    /// [`Paykit::app_mut`] (Dispatch spec 4.3, "Before acting on a claim"). It reads only when
    /// the last confirmation is older.
    ///
    /// # Errors
    ///
    /// [`Refusal::IdentityUnavailable`] when it can't be confirmed now; [`Refusal::AppRemoved`]
    /// when it removes this app; [`Refusal::NotCurrent`] when the identity moved to another
    /// generation or closed the certificate this app holds, either of which a
    /// [`Paykit::receive`] follows first, or when that certificate expired; the alarm a copy raises; a store failure.
    pub async fn confirm_own_identity(&mut self) -> Result<()> {
        self.own_identity_confirmed(false).await??;
        self.refresh_own()?;
        let doc = self.app.own_identity();
        let now = self.now().max(self.service_time().unwrap_or(0));
        let why = if doc.generation() != self.app.cursor().generation {
            "Dispatch spec 12.5: the identity moved to another generation"
        } else if self.app.cert().expired_at(now) {
            "Dispatch spec 3.2: the app's certificate expired"
        } else if !doc.current_now(&self.app_id(), &self.app.cert().hash()) {
            "Dispatch spec 3.2: the app's certificate is closed"
        } else {
            return Ok(());
        };
        Err(Refusal::NotCurrent(why.into()).into())
    }

    /// The own `identity.json` revalidated in the last [`REVALIDATION_MS`] (Paykit spec 4,
    /// "Fresh before paying"; Dispatch spec 12.6 "Residual risk"): with `refresh`, it is read
    /// again first, and without it only once its last confirmation is that old. A read that
    /// confirms the copy held, or a confirmation under 60 s old, lets the payment go on;
    /// `Missing`, `Older` and `Unavailable` confirm nothing, and an error refuses.
    pub(crate) async fn own_identity_confirmed(
        &mut self,
        refresh: bool,
    ) -> Result<std::result::Result<(), Refusal>> {
        if refresh || !self.own_identity_fresh() {
            // A Homeserver that can't be read now confirms nothing (`Unavailable`), and the
            // confirmation held still counts if it is fresh once the read is over.
            if let Err(refusal) = Box::pin(self.read_own_identity()).await? {
                return Ok(Err(refusal));
            }
        }
        // Freshness is judged on the clock after the read, never on a time read before it: a
        // slow read that fails can't stretch the 60 s (Paykit spec 4).
        Ok(self.own_identity_confirmed_lately())
    }

    /// Refused where the own `identity.json` isn't fresh now ([`Self::own_identity_fresh`]).
    fn own_identity_confirmed_lately(&self) -> std::result::Result<(), Refusal> {
        if self.own_identity_fresh() {
            return Ok(());
        }
        Err(Refusal::IdentityUnavailable(
            "Paykit spec 4: the own identity.json wasn't confirmed in the last 60 s".into(),
        ))
    }

    /// The own `identity.json` read afresh now, and confirmed by this read: unlike
    /// [`Self::own_identity_confirmed`], an earlier confirmation, however recent, doesn't
    /// stand in for a read that confirms nothing, so a Homeserver that can't be read now
    /// refuses, to be tried again (Paykit spec 8.3, Resuming on confirmation: "read fresh";
    /// also before a hold's bound is set, [`Paykit::bound_holds`]).
    pub(crate) async fn own_identity_read_now(
        &mut self,
    ) -> Result<std::result::Result<(), Refusal>> {
        match Box::pin(self.read_own_identity()).await? {
            Err(refusal) => Ok(Err(refusal)),
            Ok(true) if self.own_identity_fresh() => Ok(Ok(())),
            Ok(_) => Ok(Err(Refusal::IdentityUnavailable(
                "Paykit spec 8.3: the own identity.json can't be confirmed afresh now".into(),
            ))),
        }
    }

    /// The own `identity.json` read again once, as [`own_identity_confirms`] judges it.
    async fn read_own_identity(&mut self) -> Result<std::result::Result<bool, Refusal>> {
        // The refresh notes a renewal it takes into the own record, and tells the continuity
        // copy of a loss it names ([`Paykit::refresh_own_identity`]).
        own_identity_confirms(self.refresh_own_identity().await)
    }

    /// Whether the own `identity.json` was confirmed less than [`REVALIDATION_MS`] before the
    /// device clock now. A confirmation the clock puts in the future is no evidence of a
    /// recent one: the clock went back.
    pub(crate) fn own_identity_fresh(&self) -> bool {
        self.app
            .identity_confirmation_age_ms()
            .is_some_and(|age| age < REVALIDATION_MS)
    }

    /// The latest service time the app has seen (Dispatch spec 10.1), for the deadline of a
    /// payment without a request (Paykit spec 8.4): the highest it verified when that is
    /// recent on the device clock, else the one a read of the payment's own claim, which a
    /// new attempt ID leaves empty, answers with. Deadlines run on the service's clock,
    /// never the device's: an old time would set a deadline that has passed already, and the
    /// device's could be off by the clock tolerance.
    ///
    /// # Errors
    ///
    /// The client's errors when the Dispatch can't be read now: no attempt could be written
    /// then either.
    async fn recent_service_time(&mut self, obligation: &[u8; 32]) -> Result<u64> {
        let recent = |seen: Option<u64>, now: u64| {
            seen.filter(|t| {
                now.checked_sub(*t)
                    .is_none_or(|age| age < SERVICE_TIME_RECENT_MS)
            })
        };
        if let Some(seen) = recent(self.service_time(), self.now()) {
            return Ok(seen);
        }
        self.read_claim(obligation).await?;
        self.service_time().ok_or_else(|| {
            Refusal::NotNow(crate::NotNowReason::NoServiceTime(
                "Dispatch spec 10.1: no service time verified",
            ))
            .into()
        })
    }

    /// Whether `deadline` is at or before the highest service time the app verified: no
    /// attempt is made then (Paykit spec 7.1).
    pub(crate) fn deadline_passed(&self, deadline: Option<u64>) -> bool {
        deadline.is_some_and(|d| self.service_time().is_some_and(|t| d <= t))
    }

    /// A check failed after the attempt and before any money moved: `failed` instead of
    /// paying (Paykit spec 7.2 step 1).
    async fn fail_attempt(&mut self, entry: &mut JournalEntry, why: Refusal) -> Result<PayOutcome> {
        on_heap(|| self.write_outcome(entry, false, false, None)).await?;
        Err(Refusal::AttemptFailed(Box::new(why)).into())
    }

    /// The acceptance owed with the payment, signed and journaled, not queued: nothing can
    /// send it yet (Paykit spec 7.2 step 2). `None` when none is owed or it went out already.
    async fn journal_acceptance(
        &mut self,
        entry: &mut JournalEntry,
    ) -> Result<Option<SignedMessage>> {
        if !entry.acceptance_owed || entry.acceptance_released {
            return Ok(None);
        }
        let Some(signed) = self.sign_acceptance(entry)? else {
            return Ok(None);
        };
        self.save(entry).await?;
        Ok(Some(signed))
    }

    /// Withdrawing a held payment acceptance removes its outbox and batch entries. The
    /// give-up mark prevents replay of that ID and is not a delivery (Dispatch spec 11).
    /// Resume signs again only while the payer record still lacks the acceptance (Paykit
    /// spec 7.2).
    async fn restored_acceptance_lost(&self, entry: &JournalEntry) -> Result<bool> {
        // One a restore held and withdrew was told as unknown: it is never replaced.
        if !entry.restored || entry.acceptance_withdrawn {
            return Ok(false);
        }
        if let Some(msg_id) = &entry.acceptance_msg_id {
            if self.app.delivery(msg_id).await?.is_some() {
                return Ok(false);
            }
        }
        let target = ActivityTarget::payer(entry.natural_key.clone());
        let held = self.app.shared_record(&self.activity_key(&target)?).await?;
        Ok(match held.as_ref().map(|r| &r.content) {
            Some(RecordContent::Value(value)) => {
                activity::read(Some(value), &self.identity(), ActivitySide::Payer)
                    .is_some_and(|record| record.response.is_none())
            }
            // A delete is never taken: it says nothing of the record (Paykit spec 6).
            Some(RecordContent::Deleted | RecordContent::Unreadable(_)) => false,
            None => true,
        })
    }

    /// Mark each restored payment whose released acceptance `msg_id` a restore holds: a
    /// held acceptance is withdrawn or given up, told as unknown, and never replaced
    /// (Paykit spec 7.2; conformance, "Restored delivery origin"). Written before anything
    /// can end it, so no crash between them leaves a resume that signs another.
    pub(crate) async fn acceptance_withdrawn_at_restore(&mut self, msg_id: &str) -> Result<()> {
        for mut entry in self.journal().await? {
            // Released or not as the journal last saw it: a crash between queueing it and
            // marking it released leaves it queued all the same, and held now.
            if entry.restored
                && !entry.acceptance_withdrawn
                && entry.acceptance_msg_id.as_deref() == Some(msg_id)
            {
                entry.acceptance_released = true;
                entry.acceptance_withdrawn = true;
                self.save(&entry).await?;
            }
        }
        Ok(())
    }

    /// A new acceptance of `entry`'s request, set in the entry, not saved.
    fn sign_acceptance(&self, entry: &mut JournalEntry) -> Result<Option<SignedMessage>> {
        let Some(request_hash) = entry.request_hash()? else {
            return Ok(None);
        };
        // A new acceptance goes only under a certificate that may send one: after a renewal
        // that dropped `paykit_pay`, none is signed (Paykit spec 3.3); one signed before keeps its
        // own certificate ([`JournalEntry::acceptance_cert`]).
        self.require_pay()?;
        let label = entry.label()?;
        let signed = self.sign(
            entry.payee,
            Kind::PaymentRequestAcceptance,
            vec![request_hash],
            PaymentRequestAcceptance { label }.to_body()?,
        )?;
        entry.acceptance_msg_id = Some(signed.msg_id().to_owned());
        entry.acceptance_plaintext = Some(signed.plaintext().encode());
        entry.acceptance_cert = Some(self.app.cert().signed().clone());
        Ok(Some(signed))
    }

    /// Step 2 (Paykit spec 7.2): the acceptance goes into the outbox, sendable, and out
    /// while the payment runs. Called only once the payment method's call was made, or once
    /// a resume finds the payment in the method's history, never before: a payee never sees
    /// an acceptance of a payment the payer knows never ran. `signed` is the acceptance
    /// journaled for this handoff; without it (a resume, a repeat) the journaled one is
    /// used if the outbox holds it already, and otherwise a new one is signed, the journaled
    /// one never having left this app.
    pub(crate) async fn release_acceptance(
        &mut self,
        entry: &mut JournalEntry,
        signed: Option<SignedMessage>,
    ) -> Result<()> {
        self.release_acceptance_inner(entry, signed, true).await
    }

    async fn release_acceptance_checked(
        &mut self,
        entry: &mut JournalEntry,
        signed: Option<SignedMessage>,
    ) -> Result<()> {
        self.release_acceptance_inner(entry, signed, false).await
    }

    async fn release_acceptance_inner(
        &mut self,
        entry: &mut JournalEntry,
        mut signed: Option<SignedMessage>,
        check_pause: bool,
    ) -> Result<()> {
        if !entry.acceptance_owed {
            return Ok(());
        }
        let target = ActivityTarget::payer(entry.natural_key.clone());
        let key = self.activity_key(&target)?;
        self.activity_write_base(&key).await?;
        if entry.acceptance_released {
            if !self.restored_acceptance_lost(entry).await? {
                return Ok(());
            }
            // Lost with the restore: a new acceptance is signed, journaled in place of the
            // old one, queued, then marked, as a first release is below, so only it is ever
            // queued; a payee that got the old one before the backup keeps that one and notes
            // this `msg_id` in its record (Paykit spec 7.2 step 2).
            entry.acceptance_released = false;
            entry.acceptance_msg_id = None;
            entry.acceptance_plaintext = None;
            entry.acceptance_cert = None;
            signed = None;
        }
        // Never release acceptance over a paused payer record (Paykit spec 6, 7.2): keep the
        // entry owing acceptance until the user confirms divergence.
        if check_pause && on_heap(|| self.handed_off_write_waits(&key)).await? {
            return Err(self.divergent_refusal(key).await?);
        }
        let queued = match &entry.acceptance_msg_id {
            Some(msg_id) if signed.is_none() => self.app.delivery(msg_id).await?.is_some(),
            _ => false,
        };
        if !queued {
            let signed = match signed {
                Some(signed) => signed,
                None => match self.sign_acceptance(entry)? {
                    Some(signed) => signed,
                    None => return Ok(()),
                },
            };
            // Journaled, queued, then marked: a crash before the mark leaves it journaled and
            // queued, and the outbox shows it at the next release, so it is never signed
            // twice once it can be sent. It reports a handed off payment, so it goes while
            // sends to the payee are held; that evidence is kept with the journal entry,
            // before the message can be queued (Paykit spec 8.1).
            entry.check()?;
            let mut tx = state::Tx::default();
            tx.journal(entry)?.put(
                &key::send_exemption(signed.msg_id()),
                &crate::send_holds::SendExemption::handed_off(signed.msg_id()),
            )?;
            self.local_commit(tx).await?;
            self.app.queue_signed(signed).await?;
        }
        entry.acceptance_released = true;
        self.save(entry).await?;
        if let Some(msg_id) = entry.acceptance_msg_id.clone() {
            // Not awaited for paying: a delivery failure leaves it queued.
            if let Err(error) = self.send_message(&msg_id, Initiator::Automatic).await {
                unless_stop(error)?;
            }
        }
        Ok(())
    }

    /// An outcome written while its acceptance couldn't be queued ([`Stage::AcceptanceOwed`]):
    /// the acceptance is queued now, placed in the payer's activity record, and the entry
    /// finished in the batch of that update. Nothing else is written again: `done` and the
    /// proof went with the outcome. A record whose value doesn't read keeps the entry owed,
    /// as one that changed meanwhile does, for the next resume; one that is gone has nothing
    /// to place the acceptance in, and the entry finishes. `paid_off_claim` goes with the
    /// finish ([`JournalEntry::finish`]).
    ///
    /// # Errors
    ///
    /// The acceptance's queueing, or the store: the entry stays owed.
    pub(crate) async fn finish_owed_acceptance(
        &mut self,
        entry: &mut JournalEntry,
        paid_off_claim: bool,
    ) -> Result<()> {
        let target = ActivityTarget::payer(entry.natural_key.clone());
        let own = self.identity();
        let key = self.activity_key(&target)?;
        // The acceptance of a payment already made records that payment: none goes, nor is
        // placed, while the request record is paused, by the one gate of the outcome
        // (Paykit spec 6); the entry stays owed, for a resume after the user's confirmation,
        // which sends it also over a view still divergent.
        if on_heap(|| self.handed_off_write_waits(&key)).await? {
            return Ok(());
        }
        self.release_acceptance_checked(entry, None).await?;
        let held = self.app.shared_record(&key).await?;
        // A copy over a delete is one that is gone (Paykit spec 6.1, "Joining").
        let here = held
            .as_ref()
            .filter(|held| !crate::history::is_over_a_delete(held));
        let write = match here.map(|r| &r.content) {
            Some(RecordContent::Value(value)) => {
                let Some(mut record) = activity::read(Some(value), &own, ActivitySide::Payer)
                else {
                    return Ok(());
                };
                if self.place_acceptance(&mut record, entry)? {
                    let value = record.to_json()?;
                    Some(
                        self.app
                            .record_op(&target.record_target(), Some(&value), Vec::new())
                            .await?,
                    )
                } else {
                    None
                }
            }
            Some(RecordContent::Unreadable(_)) => return Ok(()),
            None | Some(RecordContent::Deleted) => None,
        };
        let mut finished = entry.clone();
        let ask = entry.may_have_handed_off()
            && finished.rail_proof.is_none()
            && !finished.failed_by_method
            && !finished.failed_before_call
            && !finished.never_dispatched;
        finished.ask_method = ask;
        finished.finish(paid_off_claim);
        let outcome_write = if finished.rail_proof.is_none() {
            self.outcome_write_for(&PayOutcome::Resolved {
                attempt_id: finished.attempt()?,
            })
            .await?
        } else {
            None
        };
        match write {
            Some(write) => {
                // The facts ask before the batch that journals the entry finished can apply,
                // so no crash leaves it finished with nothing asking
                // ([`Paykit::keep_asking_method`]).
                if ask {
                    self.keep_asking_method(&finished.attempt()?).await?;
                }
                let mut batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME)
                    .entry(write)
                    .locals(self.journal_write(&finished)?);
                if let Some(outcome) = outcome_write {
                    batch = batch.local(outcome);
                }
                match self.submit(batch).await {
                    Ok(_) => {}
                    Err(error) if error.code() == Some(ErrorCode::Conflict) => {
                        self.app.read_record(&target.record_target()).await?;
                        return Ok(());
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            None if ask => {
                self.learn_with(&mut finished, outcome_write, |facts| {
                    if facts.proof.is_none() && !facts.method_failed {
                        facts.ask_again = true;
                    }
                })
                .await?;
            }
            None => {
                let mut writes = self.journal_write(&finished)?;
                if let Some(outcome) = outcome_write {
                    writes.push(outcome);
                }
                self.app
                    .protocol_commit(crate::protocol::BACKUP_NAME, &writes)
                    .await?;
            }
        }
        *entry = finished;
        Ok(())
    }

    /// Step 2: pay through the rail with the attempt ID as the idempotency key.
    ///
    /// `claim` is the view a first handoff's pay gate judged its attempt on, `None` for a
    /// repeat. A first handoff that the final payment check or the fence holds only because
    /// a copy passed its 10 minutes during the pay ([`FinalCheck::AgedCopy`]), the payee's
    /// `identity.json` for a destination a verified message carries or, by hand, the deny list,
    /// is run again once, from `Attempted`: the pay gate on `claim`, which reads the payee's
    /// copy again, then the final payment check, which reads the deny list again, `Paying` and
    /// the fence, all within the pre-handoff budget (Paykit spec 7.2, 8.1). A staged attempt
    /// whose commit stage has run isn't: held, it stays pending with its commit kept, for
    /// [`Paykit::fund_staged_attempt`] to read the copy again.
    #[allow(clippy::too_many_arguments)] // `claim` is the pay gate's, for that one retry.
    async fn handoff(
        &mut self,
        mut entry: JournalEntry,
        mut payee: PeerIdentity,
        by: Initiator,
        confirmed: Option<Confirmation>,
        kind: Handoff,
        acceptance: Option<SignedMessage>,
        claim: Option<&ClaimView>,
    ) -> Result<PayOutcome> {
        let attempt_id = entry.attempt()?;
        // A manual payment may resume in the background on a request that names an Allowance.
        // Use the original attempt's reservation, never the current initiator (Paykit spec 7.2).
        let allowance_record_key = match &entry.allowance {
            Some(under) => Some(self.app.record_key(&crate::allowances::allowance_target(
                &entry.payee,
                &under.id()?,
            ))?),
            None => None,
        };
        let payment = RailPayment {
            payer: self.identity(),
            payee: entry.payee,
            endpoint_id: entry.destination.endpoint_id()?,
            payload: entry.destination.payload()?,
            amount: entry.call_amount()?,
            idempotency_key: attempt_id,
            payment_reference: entry.payment_reference.clone(),
            user_started: entry.user_started,
            allowance_record_key,
            first_handoff: matches!(kind, Handoff::First { .. }),
        };
        // The one retry this call may still make, with the claim view its pay gate judges;
        // none for a staged attempt whose commit stage has run, which a hold leaves staged.
        let mut retry = claim.filter(|_| !entry.commit_pending);
        loop {
            // Nothing is submitted unless the final payment check passes. Held, the attempt
            // stays open for a resume to decide: a first handoff is still `Attempted` then,
            // known unsubmitted, and the resume writes it `failed`.
            let checked =
                on_heap(|| self.final_payment_check(&mut entry, payee, by, confirmed, kind)).await;
            // Remember any staged commit marker so a stop or a transient error before
            // `rail.pay` can restore it when rolling back to `Attempted`.
            let staged_flags = (
                entry.commit_pending,
                entry.staged_blocked_confirmed,
                entry.staged_unconfirmed_identity.clone(),
                entry.staged_doubt_confirmed.clone(),
            );
            let (check, judged) = match checked {
                Ok(checked) => checked,
                // By hand, a Billing Period's records are read before `Paying` alone: a read
                // that fails ends the attempt as one at the fence does, so the user may pay
                // again at once.
                Err(error) if reads_period_by_hand(&entry, by, kind) => {
                    return on_heap(|| self.unread_at_the_fence(entry, kind, error, staged_flags))
                        .await
                }
                Err(error) => return Err(error),
            };
            let claim = match check {
                FinalCheck::Pay => {
                    // Starting to pay is journaled just before the payment begins (Paykit spec
                    // 7.2): from here on it may be paid. A repeat's entry is `Paying` already.
                    if matches!(kind, Handoff::First { .. }) {
                        self.set_stage(&mut entry, Stage::Paying).await?;
                    }
                    match on_heap(|| self.payment_fence(&entry, judged, by, confirmed, kind)).await
                    {
                        Ok(FinalCheck::Pay) => break,
                        Ok(stopped) => match retry.take() {
                            Some(claim) if stopped == FinalCheck::AgedCopy => {
                                // Back to `Attempted`, as a stop at the fence leaves it, a
                                // refused kept answer writing the attempt `failed`.
                                let refused = on_heap(|| {
                                    self.back_to_attempted(&mut entry, stopped, staged_flags)
                                })
                                .await?;
                                if let Some(refusal) = refused {
                                    return on_heap(|| self.fail_attempt(&mut entry, refusal))
                                        .await;
                                }
                                claim
                            }
                            _ => {
                                return on_heap(|| {
                                    self.stopped_before_the_call(entry, kind, stopped, staged_flags)
                                })
                                .await
                            }
                        },
                        Err(error) => {
                            return on_heap(|| {
                                self.unread_at_the_fence(entry, kind, error, staged_flags)
                            })
                            .await
                        }
                    }
                }
                FinalCheck::Hold => return Ok(PayOutcome::Pending { attempt_id }),
                FinalCheck::Held(refusal) => return Err(refusal.into()),
                FinalCheck::AgedCopy => match retry.take() {
                    Some(claim) => claim,
                    None => return Ok(PayOutcome::Pending { attempt_id }),
                },
                // The method may have forgotten the key, the repeat may not complete in time,
                // its Allowance has expired, or its records withhold it: the repeat isn't
                // made, and the attempt stays "may be paid" (Paykit spec 7.2, 8.1, 8.3).
                FinalCheck::Lapsed => return Ok(PayOutcome::Uncertain { attempt_id }),
                // A refused answer stops the payment. A first handoff submitted nothing, so it
                // is written `failed` and refused with the answer's refusal; a repeat may
                // follow a handoff that paid, so it stays "may be paid", for a receipt or the
                // user.
                FinalCheck::Refused(refusal) => {
                    return match kind {
                        Handoff::First { .. } => {
                            on_heap(|| self.fail_attempt(&mut entry, refusal)).await
                        }
                        Handoff::Repeat { .. } => Ok(PayOutcome::Uncertain { attempt_id }),
                    }
                }
            };
            // The one retry, for a payee or deny copy that aged during the pay (Paykit spec 7.2
            // step 1, 8.1). It rests on these:
            // - the entry is `Attempted`, known unsubmitted: no call of the method was made,
            //   and the acceptance isn't journaled nor the host's commit called again;
            // - every check of step 1 runs again: the pay gate, which reads an aged payee copy
            //   again, then the final payment check, which reads an aged deny copy again,
            //   `Paying` and the fence, none skipped;
            // - the pre-handoff budget bounds it: a first handoff goes only while its attempt
            //   is under 5 minutes old (the budget less the clock tolerance), so a copy read
            //   again now stays under its 10 minutes until then, and one retry is enough.
            // A refusal at the gate is taken as on the first pass.
            let carrier = entry.kept_carrier(&self.identity())?;
            payee =
                match on_heap(|| self.pay_gate(&mut entry, &carrier, claim, by, confirmed, false))
                    .await?
                {
                    Ok(doc) => doc,
                    Err(held) => {
                        return match first_handoff_hold(held) {
                            FirstHold::Return(error) => Err(error),
                            FirstHold::Fail(refusal) => {
                                on_heap(|| self.fail_attempt(&mut entry, refusal)).await
                            }
                        }
                    }
                };
        }
        let outcome = self.rail.pay(payment).await;
        let told =
            on_heap(|| self.take_call_answer(&mut entry, by, kind, outcome, acceptance)).await;
        match kind {
            Handoff::First { .. } => self.told_after_the_call(&entry, told).await,
            // A resume's repeat: a wallet-wide stop ends the resume, which returns it.
            Handoff::Repeat { .. } => told,
        }
    }

    /// The answer of a payment call that called the payment method for `entry`: `told`, or by
    /// the journal for an error ([`told_of_a_failed_call`]). A resume doesn't come here: it
    /// returns a wallet-wide stop ([`stops_resume`]) as it is.
    pub(super) async fn told_after_the_call(
        &self,
        entry: &JournalEntry,
        told: Result<PayOutcome>,
    ) -> Result<PayOutcome> {
        let error = match told {
            Ok(outcome) => return Ok(outcome),
            Err(error) => error,
        };
        let attempt_id = entry.attempt()?;
        // Recorded paid, and a step after that commit failed: paid it is.
        let recorded = self
            .local_get::<crate::outcomes::KeptPaymentOutcome>(&key::payment_outcome(&attempt_id))
            .await;
        if let Ok(Some(kept)) = recorded {
            if matches!(kept.outcome, crate::outcomes::StoredOutcome::Paid { .. }) {
                return Ok(kept.outcome.into_pay_outcome(attempt_id));
            }
        }
        let held = self.journal_entry(&attempt_id).await.ok().flatten();
        let doubted = self.failure_in_doubt(&attempt_id, &error).await;
        told_of_a_failed_call(entry, held.as_ref(), doubted, error)
    }

    /// Whether the method's failure of `attempt` may not be its last word, for a call that
    /// ended with `error`: this installation saw the payment made or running, such as in the
    /// history an Allowance's reconciliation reads, or the store failed, which may have kept
    /// it from noting such a sighting.
    async fn failure_in_doubt(&self, attempt: &AttemptId, error: &PaykitError) -> bool {
        let store_failed = matches!(
            error,
            PaykitError::Client(client)
                if matches!(client.unkept(), AppError::Store(_) | AppError::Protocol(_))
        );
        store_failed
            || !matches!(self.paid_seen(attempt).await, Ok(None))
            || match self.attempt_facts(attempt).await {
                Ok(facts) => facts.is_some_and(|facts| facts.running_seen.is_some()),
                Err(_) => true,
            }
    }

    /// What the payment method answered to the call [`Paykit::handoff`] made for `entry`,
    /// journaled and reported. `by` started this handoff ([`Paykit::report`]), and `acceptance`
    /// is the one signed for it.
    async fn take_call_answer(
        &mut self,
        entry: &mut JournalEntry,
        by: Initiator,
        kind: Handoff,
        outcome: std::result::Result<RailOutcome, RailError>,
        acceptance: Option<SignedMessage>,
    ) -> Result<PayOutcome> {
        let attempt_id = entry.attempt()?;
        // The call was made and the payment may be running, its outcome not known yet: only
        // now may the payee hear it was accepted (Paykit spec 7.2 step 2). A payment the
        // method reports made is journaled with its proof first, and its report releases the
        // acceptance, so nothing sent ever runs ahead of the proof; a refused or failed one
        // releases none. A failure to queue it decides nothing about paying: the outcome or
        // a resume releases it once the payment shows.
        let acceptance = if matches!(
            outcome,
            Ok(RailOutcome::Pending) | Err(RailError::Unavailable(_))
        ) {
            if let Err(error) = on_heap(|| self.release_acceptance(entry, acceptance)).await {
                unless_stop(error)?;
            }
            None
        } else {
            acceptance
        };
        match outcome {
            Ok(outcome) => on_heap(|| self.take_outcome(entry, by, outcome, acceptance)).await,
            // A refusal is authoritative: nothing was and nothing will be submitted, so a
            // first handoff is definitively not paid, written `failed`, and may be replaced
            // (Paykit spec 7.2). A repeat's refusal says nothing of the handoff before it,
            // which may have paid: the attempt stays open.
            Err(RailError::Refused(why)) if matches!(kind, Handoff::First { .. }) => {
                self.report_refused(entry, by, &why).await
            }
            // Any other error, once a payment may have been submitted, is nothing yet: the
            // attempt stays open (Paykit spec 7.2).
            Err(_) => Ok(PayOutcome::Pending { attempt_id }),
        }
    }

    /// Journal that the payment method refused the first call for `entry`, at once or late. No
    /// payment started, kept with the stage: a restart before the outcome is written reports it
    /// failed. Not the method's failure, whose history the recheck would ask again: nothing was
    /// submitted to ask about (Paykit spec 7.2).
    pub(crate) async fn learn_refused(&mut self, entry: &mut JournalEntry) -> Result<()> {
        entry.failed_before_call = true;
        self.set_stage(entry, Stage::RailFailed).await
    }

    /// Report the first call for `entry` refused by the payment method
    /// ([`Paykit::learn_refused`]).
    pub(super) async fn report_refused(
        &mut self,
        entry: &mut JournalEntry,
        by: Initiator,
        why: &str,
    ) -> Result<PayOutcome> {
        self.learn_refused(entry).await?;
        self.begin_report();
        self.report(entry, by).await.map(|outcome| match outcome {
            PayOutcome::Failed { attempt_id, .. } => PayOutcome::Failed {
                attempt_id,
                reason: format!("the payment method refused the call: {why}"),
            },
            other => other,
        })
    }

    /// A handoff stopped after its final payment check, before the payment method's call:
    /// a first handoff as [`Paykit::stopped_at_the_fence`] leaves it; a repeat stays open,
    /// as the final payment check leaves it: [`PayOutcome::Pending`] for a hold, and
    /// "may be paid" otherwise, as the handoff before it may have paid.
    async fn stopped_before_the_call(
        &mut self,
        entry: JournalEntry,
        kind: Handoff,
        stopped: FinalCheck,
        staged_flags: StagedFlags,
    ) -> Result<PayOutcome> {
        let attempt_id = entry.attempt()?;
        match (kind, stopped) {
            (Handoff::First { .. }, stopped) => {
                on_heap(|| self.stopped_at_the_fence(entry, stopped, staged_flags)).await
            }
            (Handoff::Repeat { .. }, FinalCheck::Hold | FinalCheck::AgedCopy) => {
                Ok(PayOutcome::Pending { attempt_id })
            }
            (Handoff::Repeat { .. }, _) => Ok(PayOutcome::Uncertain { attempt_id }),
        }
    }

    /// A handoff whose fence failed, before the payment method's call: the store, the client or
    /// a read of the Dispatch failed, so nothing shows whether the payment may go now. So is
    /// the final payment check of a Billing Period paid by hand, before `Paying`, whose reads
    /// of the subscription and period records no fence makes again. The
    /// failure is the caller's to see, never a pending payment. A repeat's entry stays
    /// `Paying`, as the handoff before it may have paid, and the error is returned.
    ///
    /// A first handoff submitted nothing: it is written back to `Attempted`, known
    /// unsubmitted, then written `failed`, as a refusal at the fence writes it (Paykit spec
    /// 7.2 step 1), so a new payment may be made at once. A refusal is returned as the
    /// failed attempt's cause; any other error as it is. The failed write needs the Dispatch too: when it
    /// can't be made, the entry stays `Attempted` and the fence's error is returned; a
    /// resume writes the attempt `failed` later, and until then a new payment of the same
    /// obligation is refused as in progress.
    ///
    /// For a staged commit (`staged_flags.0`), a transient fence error restores
    /// `commit_pending` on `Attempted` and returns the error without writing `failed`, so the
    /// host can retry [`Paykit::fund_staged_attempt`] or resolve the provider's state.
    async fn unread_at_the_fence(
        &mut self,
        mut entry: JournalEntry,
        kind: Handoff,
        error: PaykitError,
        staged_flags: StagedFlags,
    ) -> Result<PayOutcome> {
        // A wallet-wide stop is returned as it is: nothing more is written.
        if !matches!(kind, Handoff::First { .. }) || stops_resume(&error) {
            return Err(error);
        }
        entry.commit_pending = staged_flags.0;
        entry.staged_blocked_confirmed = staged_flags.1;
        entry.staged_unconfirmed_identity = staged_flags.2;
        entry.staged_doubt_confirmed = staged_flags.3;
        self.set_stage(&mut entry, Stage::Attempted).await?;
        if staged_flags.0 {
            return Err(error);
        }
        match on_heap(|| self.write_outcome(&mut entry, false, false, None)).await {
            // Written failed: a refusal is the failed attempt's cause; any other error, such
            // as the Dispatch's own answer with its code and retry time, or a store failure, is
            // returned as it is.
            Ok(_) => match error.refusal() {
                Some(why) => Err(Refusal::AttemptFailed(Box::new(why.clone())).into()),
                None => Err(error),
            },
            // The failed write didn't go: the entry is `Attempted` still.
            Err(write) => {
                unless_stop(write)?;
                Err(error)
            }
        }
    }

    /// A first handoff the fence stopped after `Paying` was journaled: nothing was
    /// submitted, so the entry is written back to `Attempted`, known unsubmitted, as a held
    /// final check leaves it. Then, with nothing paying, a lookup answer the fence saw come
    /// is taken: one the client refuses, such as an equivocation (Dispatch wire 3.3), writes
    /// the attempt `failed`, as a refused answer before `Paying` does. `Attempted` rather
    /// than `failed` at once: it is one local commit, the state a held check leaves, and a
    /// resume writes the open attempt `failed` from it ("no payment started").
    ///
    /// The write-back can be lost, to a crash or a store failure: the entry then stays
    /// `Paying`, which a restart reads as possibly handed off, resolved by the method's
    /// history or else "may be paid". That is the safe direction: a payment not made can be
    /// taken for one that may have been, never the other way.
    async fn stopped_at_the_fence(
        &mut self,
        mut entry: JournalEntry,
        stopped: FinalCheck,
        staged_flags: StagedFlags,
    ) -> Result<PayOutcome> {
        let attempt_id = entry.attempt()?;
        match on_heap(|| self.back_to_attempted(&mut entry, stopped, staged_flags)).await? {
            Some(refusal) => on_heap(|| self.fail_attempt(&mut entry, refusal)).await,
            None => Ok(PayOutcome::Pending { attempt_id }),
        }
    }

    /// The write-back of [`Paykit::stopped_at_the_fence`]: `entry`, journaled `Paying`, is
    /// written back to `Attempted` with its staged flags, then a lookup answer the fence saw
    /// come is taken. The refusal that stops the payment, if any: `stopped`'s own, or the
    /// client's refusal of that answer.
    async fn back_to_attempted(
        &mut self,
        entry: &mut JournalEntry,
        stopped: FinalCheck,
        staged_flags: StagedFlags,
    ) -> Result<Option<Refusal>> {
        entry.commit_pending = staged_flags.0;
        entry.staged_blocked_confirmed = staged_flags.1;
        entry.staged_unconfirmed_identity = staged_flags.2;
        entry.staged_doubt_confirmed = staged_flags.3;
        self.set_stage(entry, Stage::Attempted).await?;
        Ok(match stopped {
            FinalCheck::Refused(refusal) => Some(refusal),
            _ => self.take_kept_lookup(&entry.payee).await?.err(),
        })
    }

    /// The method's outcome of `entry`'s handoff, journaled and reported. `acceptance` is
    /// the one this handoff signed, released once a payment made is journaled. A caller that
    /// read the outcome from the method's history passes only one that may finish the entry
    /// ([`Paykit::verdict`]).
    async fn take_outcome(
        &mut self,
        entry: &mut JournalEntry,
        by: Initiator,
        outcome: RailOutcome,
        acceptance: Option<SignedMessage>,
    ) -> Result<PayOutcome> {
        let attempt_id = entry.attempt()?;
        match outcome {
            RailOutcome::Paid(RailPaid {
                proof, paid_at_ms, ..
            }) => {
                // The proof is kept first: nothing after it can lose the payment. Then
                // the report checks that the payer record isn't paused before releasing
                // `acceptance` (Paykit spec 6, 7.2 step 2).
                on_heap(|| self.learn_paid(entry, proof, paid_at_ms)).await?;
                self.begin_report();
                return on_heap(|| self.report_as(entry, by, false, acceptance)).await;
            }
            RailOutcome::Failed => {
                self.learn_failed(entry, true).await?;
                self.begin_report();
            }
            RailOutcome::Pending => {
                // The method shows the payment running, so its acceptance may go (Paykit spec
                // 7.2 step 2); one the handoff couldn't queue is queued now, best effort, at
                // every resume that finds it still pending.
                if let Err(error) = on_heap(|| self.release_acceptance(entry, acceptance)).await {
                    unless_stop(error)?;
                }
                return Ok(PayOutcome::Pending { attempt_id });
            }
        }
        self.report(entry, by).await
    }

    /// Steps 3 and 4: the outcome, the activity record and the proof, in one batch, then
    /// the proof is sent. A failure to write a payment made is reported as
    /// [`PayOutcome::PaidOutcomeUnwritten`], never as the payment's error (Paykit spec 7.2),
    /// unless it stops the wallet, which a payment call tells as
    /// [`PayOutcome::PaidUnreported`] ([`Paykit::told_after_the_call`]).
    ///
    /// `by` started the call that reports, not the payment: a resume or a reconciliation that
    /// finds a payment of the user made sends its proof by itself.
    pub(crate) async fn report(
        &mut self,
        entry: &mut JournalEntry,
        by: Initiator,
    ) -> Result<PayOutcome> {
        on_heap(|| self.report_as(entry, by, false, None)).await
    }

    /// [`Paykit::report`] for a resume: a failure of the Dispatch client to write a payment made
    /// is returned ([`judged_at_resume`]), so the resume reports the entry
    /// [`PayOutcome::PaidOutcomeUnwritten`] and decides whether the failure is left for the
    /// next resume or returned to the host ([`left_for_next_resume`]).
    async fn resume_report(&mut self, entry: &mut JournalEntry) -> Result<PayOutcome> {
        on_heap(|| self.report_as(entry, Initiator::Automatic, true, None)).await
    }

    async fn report_as(
        &mut self,
        entry: &mut JournalEntry,
        by: Initiator,
        strict: bool,
        acceptance: Option<SignedMessage>,
    ) -> Result<PayOutcome> {
        let attempt_id = entry.attempt()?;
        let paid = entry.rail_proof.is_some()
            || entry.offline.is_some() && self.answered_paid(entry).await?;
        if entry.offline.is_some() {
            if !paid {
                let failed = PayOutcome::Failed {
                    attempt_id,
                    reason: METHOD_FAILED.into(),
                };
                entry.enter_stage(Stage::Finished);
                let mut writes = self.journal_write(entry)?;
                if let Some(write) = self.outcome_write_for(&failed).await? {
                    writes.push(write);
                }
                self.app
                    .protocol_commit(crate::protocol::BACKUP_NAME, &writes)
                    .await?;
                return Ok(failed);
            }
            match on_heap(|| self.record_offline_attempt(entry)).await {
                Ok(true) => {}
                Ok(false) => return Ok(PayOutcome::PaidOutcomeUnwritten { attempt_id }),
                Err(error) if strict && judged_at_resume(&error) => return Err(error),
                Err(error) => {
                    unless_stop(error)?;
                    return Ok(PayOutcome::PaidOutcomeUnwritten { attempt_id });
                }
            }
        }
        // Recording an Allowance outcome also authenticates the current ledger. Keep
        // that future off the wallet stack when resuming an interrupted handoff.
        match on_heap(|| self.write_outcome(entry, paid, false, acceptance)).await {
            Ok(Written::Done) => {}
            Ok(Written::Held) => return Ok(PayOutcome::RecordHeld { attempt_id }),
            Ok(Written::Divergent(record)) => {
                return Ok(PayOutcome::RecordDivergent { attempt_id, record })
            }
            // The method's failure over a payment this installation saw made, by a strong
            // source: it may have been paid, and stays open for the history or the user to
            // settle.
            Ok(Written::PaidSeen) => return Ok(PayOutcome::Uncertain { attempt_id }),
            // A failure over a claim that shows the attempt `unknown`, while the method's
            // history shows it running or can't vouch for a payment made: it stays in doubt.
            Ok(Written::Unsettled) => return Ok(PayOutcome::Uncertain { attempt_id }),
            // A batch the client kept, refused about the caller before it was sent, still goes
            // once the app is current again: the entry stays, as for any outcome unwritten,
            // so a refusal of that batch later leaves it for a resume to write again.
            Err(error)
                if error.kept_batch().is_none() && error.code() == Some(ErrorCode::NotCurrent) =>
            {
                // An app that isn't current can write nothing (Paykit spec 7.3), and the
                // Dispatch's answer stops the wallet as a whole ([`stops_resume`]): it is
                // returned, the entry left as it is, with the payment made in the journal. A
                // payment call tells it as one ([`Paykit::told_after_the_call`]).
                return Err(error);
            }
            // Money moved: a failure to write it is never the payment's error (Paykit spec
            // 7.2), unless it stops the wallet; the journal keeps the proof for a resume. As
            // the entry holds it now: a failure written over `unknown` may have found the
            // payment made, journaled its proof and failed writing that.
            Err(error) if strict && judged_at_resume(&error) => return Err(error),
            Err(error) if entry.rail_proof.is_some() => {
                unless_stop(error)?;
                return Ok(PayOutcome::PaidOutcomeUnwritten { attempt_id });
            }
            Err(error) => return Err(error),
        }
        // As the entry holds it once written: a batch kept from before may have finished it
        // as a payment made while this step was writing a failure.
        if entry.rail_proof.is_none() {
            return Ok(PayOutcome::Failed {
                attempt_id,
                reason: METHOD_FAILED.into(),
            });
        }
        if let Some(msg_id) = entry.proof_msg_id.clone() {
            // After the payment and its outcome's batch, which finished the entry: the payment
            // is reported `Paid`, as nothing later reports a finished entry, and a delivery
            // failure, a stop included, leaves the proof queued for the outbox to meet again.
            let _ = self.send_message(&msg_id, by).await;
        }
        Ok(PayOutcome::Paid {
            attempt_id,
            proof_msg_id: entry.proof_msg_id.clone(),
        })
    }

    /// Step 3 (Paykit spec 7.2): `done` (basis `owner`) or `failed` on the attempt, and the
    /// payer's activity record with the acceptance sent with the payment and the proof, in
    /// one batch, which queues the proof (step 4) and moves the journal to `Finished` once
    /// applied. An attempt already resolved, by a receipt or another app, needs no claim
    /// entry. After `409 conflict` the claim and the record are read again and the batch is
    /// built again on them, unless the journal shows an earlier batch applied meanwhile.
    ///
    /// `done` never goes without the record's update: an absent record is rebuilt from the
    /// journal ([`Paykit::outcome_record`]), and one whose value doesn't read holds the outcome
    /// ([`Written::Held`]) unless `overwrite`, the user's repair. Only a record that was moved,
    /// or may have been, is left as it is.
    pub(crate) async fn write_outcome(
        &mut self,
        entry: &mut JournalEntry,
        paid: bool,
        overwrite: bool,
        acceptance: Option<SignedMessage>,
    ) -> Result<Written> {
        if !paid && self.paid_seen(&entry.attempt()?).await?.is_some() {
            return Ok(Written::PaidSeen);
        }
        // Every way out of a wait before the handoff that writes `failed` comes here: the
        // wait ends in the journal before the batch is built (Paykit spec 7.2). A restored
        // entry is left on the history path ([`Paykit::end_wait_unfunded`]).
        if !paid {
            self.end_wait_unfunded(entry).await?;
        }
        if paid && !self.payment_base_changed(entry).await? {
            // A payment made waits for the user's confirmation of a paused payer record,
            // before its acceptance is released: nothing of it goes over that record until
            // then, and then also over a view still divergent (Paykit spec 6).
            let record = self.activity_key(&ActivityTarget::payer(entry.natural_key.clone()))?;
            if on_heap(|| self.handed_off_write_waits(&record)).await? {
                return Ok(Written::Divergent(record));
            }
            // Every path that writes a payment made goes through here: its acceptance is
            // sendable, if it isn't yet, before the batch places it in the record (Paykit
            // spec 7.2 steps 2, 3). It never holds back the outcome, nor is it dropped: one
            // that can't be queued now leaves the entry at `AcceptanceOwed` below, which a
            // resume finishes ([`Paykit::finish_owed_acceptance`]).
            if let Err(error) = self.release_acceptance_checked(entry, acceptance).await {
                if !entry.owes_acceptance()? {
                    return Err(error);
                }
                unless_stop(error)?;
            }
        }
        let attempt_id = entry.attempt()?;
        let attempt = attempt_id.to_bytes();
        let target = ActivityTarget::payer(entry.natural_key.clone());
        for tried in 0..OUTCOME_TRIES {
            // A batch kept from before may have been applied since: it finished the entry.
            // Read bound to its key and to the entry's claim: a value of another attempt or
            // claim at its key is a corrupt store, never this payment finished.
            if let Some(kept) = self
                .journal_entry_on(&attempt_id, &entry.obligation)
                .await?
            {
                // Read through the method's word: an entry an older write finished without
                // the proof this outcome carries reads paid and open again, so only an
                // outcome that holds what this one writes is taken as done.
                if matches!(kept.stage, Stage::Finished | Stage::AcceptanceOwed) {
                    *entry = kept;
                    return Ok(Written::Done);
                }
            }
            // The record's update is settled first: without it nothing is written, `done`
            // included (Paykit spec 7.2 step 3).
            let proof = if paid {
                on_heap(|| self.outcome_proof(entry, &target)).await?
            } else {
                None
            };
            // A failure never builds on a step kept from before: the entry's step may be one
            // read while the claim showed the attempt `unknown`, and a `failed` at that step
            // would go over that doubt with no `409 conflict` to stop it. Its claim is read
            // here, and the check below and the step come from that read.
            let known_step = entry
                .step
                .filter(|_| paid && !matches!(proof, Some(PaidProof::Original(_))));
            // A payment made whose step isn't known reads its claim before the record's
            // update: an attempt the claim shows `failed`, by this app, the user, or the
            // user's `failed` after `unknown`, which changes the claim alone, is a payment
            // made after `failed`, which the record and the journal keep (Paykit spec 7.2,
            // 7.3). Read with every try, so a stop or a failed read before it costs nothing.
            let shown = match known_step {
                None if !paid || proof.is_some() => Some(self.attempt_state(entry).await?),
                _ => None,
            };
            // Every `failed` on the claim goes through here: over an attempt the claim shows
            // `unknown`, a doubt the user or another own app left, it goes only once the
            // method, asked whether the payment was made after all, shows it neither made nor
            // running. A kept `Failed` of the method alone never ends that doubt, releases a
            // reservation or lets a second payment go (Paykit spec 7.1, 7.2, 7.3).
            if !paid && matches!(shown, Some(Some((_, Outcome::Unknown)))) {
                match on_heap(|| self.failed_over_unknown(entry)).await? {
                    OverUnknown::Fail => {}
                    OverUnknown::Paid => {
                        return on_heap(|| self.write_outcome(entry, true, overwrite, None)).await
                    }
                    OverUnknown::Hold => return Ok(Written::Unsettled),
                }
            }
            if paid && matches!(shown, Some(Some((_, Outcome::Failed)))) {
                entry.failed_on_claim = true;
                // Kept with the proof in the attempt's facts, in a local commit before the
                // outcome's batch: an outcome whose batch doesn't go keeps it once the claim
                // is gone, and a copy of the entry from before the proof takes it from there
                // ([`AttemptFacts::failed_on_claim`]). Facts without the proof keep nothing,
                // so the flag stays in the entry alone and the outcome goes on.
                let attempt = entry.attempt()?;
                let held = self.attempt_facts(&attempt).await?;
                if !held.is_some_and(|facts| facts.failed_on_claim) {
                    self.learn(entry, |facts| {
                        if facts.proof.is_some() {
                            facts.failed_on_claim = true;
                        }
                    })
                    .await?;
                }
            }
            let decision = if paid && proof.is_none() {
                OutcomeRecord::Held
            } else {
                on_heap(|| self.outcome_record(entry, &target, paid, proof.as_ref(), overwrite))
                    .await?
            };
            let not_here = matches!(decision, OutcomeRecord::NotHere);
            let mut compare = None;
            let record_write = match decision {
                OutcomeRecord::Write(write) => Some(*write),
                OutcomeRecord::Compared(condition) => {
                    compare = Some(condition);
                    None
                }
                OutcomeRecord::Unchanged | OutcomeRecord::NotHere => None,
                OutcomeRecord::Held => {
                    if !entry.record_held {
                        entry.record_held = true;
                        self.save(entry).await?;
                    }
                    return Ok(Written::Held);
                }
                OutcomeRecord::Divergent(record) => return Ok(Written::Divergent(record)),
            };
            let step = match known_step {
                Some(step) => Some(step),
                None => {
                    let state = match shown {
                        Some(state) => state,
                        None => self.attempt_state(entry).await?,
                    };
                    match state {
                        Some((step, Outcome::Open | Outcome::Unknown)) => Some(step),
                        _ => None,
                    }
                }
            };
            let mut batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME);
            if let Some(step) = step {
                let op = if paid {
                    ClaimOp::done(entry.obligation, step, attempt, Basis::Owner, None)?
                } else {
                    ClaimOp::failed(entry.obligation, step, attempt)
                };
                batch = batch
                    .op(op.kind())
                    .obligation_deadline(entry.obligation, own_deadline(entry.deadline));
            }
            if let Some(condition) = compare {
                batch = batch.when(condition);
            }
            if let Some(write) = record_write {
                batch = batch.entry(write);
            }
            // The `done` settles the claim: the obligation's SETTLED mark is committed with
            // it, once the Dispatch applies the batch, so no stop after the answer loses it
            // (Paykit spec 7.2, Kept proofs).
            if paid && step.is_some() {
                batch = batch.local(
                    self.settled_mark_with_done(&entry.obligation, entry.deadline)
                        .await?,
                );
            }
            if step.is_some() {
                // The Allowance and its ledger as held at the first try, read again after a
                // `409 conflict`. A repair has one try only, so it reads them.
                let held = tried == 0 && !overwrite;
                batch = on_heap(|| self.executor_outcome(entry, paid, held, batch)).await?;
                // The ledger's read may have seen the payment made: no failure goes over it.
                if !paid && self.paid_seen(&entry.attempt()?).await?.is_some() {
                    return Ok(Written::PaidSeen);
                }
            }
            let mut finished = entry.clone();
            if paid {
                finished.never_dispatched = false;
            } else {
                finished.end_unfunded();
                finished.end_before_the_call();
                // This app's own `failed` on the claim, for an attempt of this installation
                // still before the method's call, or a first call the method refused: no
                // payment started for it.
                finished.failed_before_call = entry.failed_before_call
                    || step.is_some()
                        && !entry.failed_by_method
                        && !entry.restored
                        && matches!(entry.stage, Stage::Recorded | Stage::Attempted);
            }
            // An acceptance still owed keeps the entry where a resume visits it: the outcome
            // is written, the acceptance not yet sent or placed.
            finished.enter_stage(if paid && entry.owes_acceptance()? {
                Stage::AcceptanceOwed
            } else {
                Stage::Finished
            });
            finished.record_held = false;
            finished.record_not_here = not_here;
            finished.proof_msg_id = proof.as_ref().map(|p| p.msg_id().to_owned());
            let written_outcome = if paid {
                Some(PayOutcome::Paid {
                    attempt_id: finished.attempt()?,
                    proof_msg_id: finished.proof_msg_id.clone(),
                })
            } else if finished.failed_by_method {
                Some(PayOutcome::Failed {
                    attempt_id: finished.attempt()?,
                    reason: METHOD_FAILED.into(),
                })
            } else if finished.failed_before_call {
                Some(PayOutcome::Failed {
                    attempt_id: finished.attempt()?,
                    reason: NO_PAYMENT_STARTED.into(),
                })
            } else {
                Some(PayOutcome::Resolved {
                    attempt_id: finished.attempt()?,
                })
            };
            let outcome_write = match written_outcome.as_ref() {
                Some(outcome) => self.outcome_write_for(outcome).await?,
                None => None,
            };
            batch = batch.locals(self.journal_write(&finished)?);
            if let Some(write) = outcome_write.clone() {
                batch = batch.local(write);
            }
            // The last look before a `failed` goes, after every read above.
            if !paid && self.answered_paid(entry).await? {
                return on_heap(|| self.write_outcome(entry, true, overwrite, None)).await;
            }
            if batch.is_empty() {
                if let Some(PaidProof::New(proof)) = proof {
                    self.app.queue_signed(*proof).await?;
                }
                let mut writes = self.journal_write(&finished)?;
                if let Some(write) = outcome_write {
                    writes.push(write);
                }
                self.app
                    .protocol_commit(crate::protocol::BACKUP_NAME, &writes)
                    .await?;
                *entry = finished;
                self.learn_sent(entry).await?;
                return Ok(Written::Done);
            }
            if let Some(PaidProof::New(proof)) = proof {
                batch = batch.queue(*proof);
            }
            match self.submit(batch).await {
                Ok(result) => {
                    on_heap(|| self.keep_executor_reply(entry, &result.proofs)).await?;
                    *entry = finished;
                    self.learn_sent(entry).await?;
                    return Ok(Written::Done);
                }
                // A repair builds on the version the user saw: one changed since is read
                // again and decided again, never overwritten.
                Err(error) if overwrite && error.code() == Some(ErrorCode::Conflict) => {
                    self.app.read_record(&target.record_target()).await?;
                    return Err(PaykitError::Conflict(
                        "the activity record changed since it was seen".into(),
                    ));
                }
                Err(error) if error.code() == Some(ErrorCode::Conflict) => {
                    entry.step = None;
                    self.app.read_record(&target.record_target()).await?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        Err(PaykitError::Conflict(
            "the claim or the activity record kept changing".into(),
        ))
    }

    /// Whether the method has since answered, itself, that the payment of `entry` was made,
    /// though its history lacked it or showed it failed: the entry is then journaled paid, with
    /// that proof. Asked right before a failure is written, since a [`crate::Rail::pay`] that
    /// outlived the wallet's wait may answer at any time, and the history read before says
    /// nothing of that answer (Paykit spec 7.1, No new attempt once paid; 7.2). Nothing is
    /// looked up. An attempt known never handed to the method has no such answer.
    async fn answered_paid(&mut self, entry: &mut JournalEntry) -> Result<bool> {
        if entry.never_started() {
            return Ok(false);
        }
        let (_, Some(Ok(RailOutcome::Paid(paid)))) =
            self.own_answer(entry.attempt()?, self.app_id())
        else {
            return Ok(false);
        };
        self.learn_paid(entry, paid.proof, paid.paid_at_ms).await?;
        Ok(true)
    }

    /// Whether a failure may go over `entry`'s attempt, which the claim shows `unknown`
    /// ([`Paykit::write_outcome`]). An attempt known never handed to the method, of which
    /// nothing was submitted, fails as it is: no answer about it can exist. Otherwise the
    /// method's answer is judged ([`Paykit::verdict`]): `failed` goes only on `NotMade` or
    /// `Refused`; a payment made goes the paid way, journaled with its proof; anything else
    /// holds, and a lookup that fails is returned, nothing written (Paykit spec 7.2, 7.3).
    async fn failed_over_unknown(&mut self, entry: &mut JournalEntry) -> Result<OverUnknown> {
        // Known never handed to the method: refused before the call, never dispatched, ended
        // in its wait before the handoff ([`JournalEntry::ended_unfunded`]), or an entry no
        // restore left in doubt that never reached its call.
        let unsubmitted = entry.failed_before_call
            || entry.never_dispatched
            || entry.ended_unfunded
            || (!entry.restored && matches!(entry.stage, Stage::Recorded | Stage::Attempted));
        if unsubmitted {
            return Ok(OverUnknown::Fail);
        }
        let attempt = entry.attempt()?;
        // Asked afresh, since the answer decides the write, and kept for no other step: the
        // recheck of finished failures doesn't ask again in this resume (Paykit spec 7.2, at
        // most once per entry per resume), and no other reader takes this answer.
        self.resume_lookups.check(attempt);
        let verdict = self
            .verdict_by(
                attempt,
                self.app_id(),
                &entry.obligation,
                entry.restored_for_history(),
                entry.handoff_journaled_at(),
                Lookup::Fresh,
            )
            .await;
        if !matches!(verdict, Ok(Verdict::NotMade | Verdict::Refused(_))) {
            // The failure no longer stands by itself, also where the answer or its proof can't
            // be kept: a call that fails from here on is never told "not paid"
            // ([`Paykit::told_after_the_call`]).
            entry.enter_stage(Stage::Paying);
        }
        match verdict? {
            Verdict::Paid(paid) => {
                self.learn_paid(entry, paid.proof, paid.paid_at_ms).await?;
                Ok(OverUnknown::Paid)
            }
            Verdict::NotMade | Verdict::Refused(_) => Ok(OverUnknown::Fail),
            Verdict::Running | Verdict::Doubt | Verdict::NoWord => Ok(OverUnknown::Hold),
        }
    }

    /// The payer's activity record after the payment (Paykit spec 7.2 step 3): the
    /// acceptance sent with it and the proof, each in its role; a payment without a request
    /// that failed is marked so.
    ///
    /// For a payment made, `done` goes only with this update, since for an obligation
    /// without a deadline the record is what stops a second payment once the claim's
    /// tombstone has gone:
    ///
    /// - **deleted, or absent and maybe moved** ([`Paykit::payment_record_moved`]):
    ///   [`OutcomeRecord::NotHere`]. Its file may hold more than this app does, so nothing is
    ///   written.
    /// - **absent otherwise:** the record is rebuilt from the journal, the request kept with the
    ///   entry, or a payment without a request's own members, with the acceptance and the
    ///   proof, and written as a create (`{0, 0}`, which the Dispatch refuses if a record is
    ///   there by then).
    /// - **a value that doesn't read,** such as one a faulty own app wrote, or one sealed at
    ///   an epoch whose key the app lacks: [`OutcomeRecord::Held`]. Overwriting it unasked
    ///   could drop a role another own app wrote that this one can't see, and every reader
    ///   that saw it would ignore the write (Paykit wire 5.3, "Seen roles"), so the user
    ///   decides ([`Paykit::repair_activity_record`], `overwrite`): the rebuilt record then
    ///   replaces it, built on the version seen.
    ///
    /// A failure moves no money, and its `failed` is what lets a payment be made again: it
    /// goes with the record's update when the record reads, and alone otherwise.
    async fn outcome_record(
        &mut self,
        entry: &JournalEntry,
        target: &ActivityTarget,
        paid: bool,
        proof: Option<&PaidProof>,
        overwrite: bool,
    ) -> Result<OutcomeRecord> {
        let key = self.activity_key(target)?;
        let held = self.app.shared_record(&key).await?;
        if self
            .payment_record_moved(Some(entry), target, held.as_ref())
            .await?
        {
            return Ok(if paid {
                OutcomeRecord::NotHere
            } else {
                OutcomeRecord::Unchanged
            });
        }
        if crate::records::activity_base_changed(held.as_ref()) {
            return Ok(if paid {
                OutcomeRecord::Held
            } else {
                OutcomeRecord::Unchanged
            });
        }
        // A value only waiting for its scope key opens once the key comes: the outcome waits
        // for it, never offered as a repair over a value that only isn't open yet.
        if held
            .as_ref()
            .is_some_and(|r| crate::hold::awaits_key(&r.content))
        {
            return Err(crate::hold::value_awaits_key());
        }
        // A payment made waits while the record is paused, by the one gate of the outcome
        // ([`crate::divergent::Pause::handed_off_write_waits`]), `done` never going without
        // the record's update; a divergent record the user hasn't confirmed, or one whose
        // kept messages wait to be written, takes no other own write but a stop
        // ([`crate::divergent::Pause::adds_no_stop_waits`]), so a failure's `failed` goes
        // alone, its record left as it is (Paykit spec 6).
        if let Some(current) = &held {
            let pause = on_heap(|| self.pause_of(current)).await?;
            if paid && pause.handed_off_write_waits() {
                return Ok(OutcomeRecord::Divergent(key));
            }
            if !paid && pause.adds_no_stop_waits() {
                return Ok(OutcomeRecord::Unchanged);
            }
        }
        let read = match held.as_ref() {
            None => None,
            Some(_) => match self.read_activity(target, held.as_ref()) {
                Some(record) => Some(record),
                None if paid && overwrite => None,
                None if paid => return Ok(OutcomeRecord::Held),
                None => return Ok(OutcomeRecord::Unchanged),
            },
        };
        // A rebuilt record is written whatever the outcome places in it.
        let (mut record, mut changed) = match read {
            Some(record) => (record, false),
            None if !paid => return Ok(OutcomeRecord::Unchanged),
            None => (self.rebuilt_record(entry)?, true),
        };
        changed |= self.place_acceptance(&mut record, entry)?;
        if let Some(proof) = proof {
            if let PaidProof::New(proof) = proof {
                let proof = self.own_copy(proof)?;
                // Only a proof the record stores needs its details there.
                if activity::names_details_not_held(&record, &proof) {
                    let details = entry
                        .selected_period_details(&self.identity())?
                        .ok_or_else(PaykitError::corrupt)?;
                    changed |= activity::place(&mut record, Role::PeriodDetails, details);
                    if activity::names_details_not_held(&record, &proof) {
                        return Ok(OutcomeRecord::Held);
                    }
                }
                changed |= activity::place(&mut record, Role::Proof, proof);
            }
            if entry.billing_period.is_some() {
                // The claim can expire. The payer must then be able to bind the
                // period at this key and find the proof of the payment just recorded, or
                // the one of another payment of the period, which stays in its place.
                let value = record.to_json()?;
                let bound = crate::records::bind_activity(
                    &value,
                    &self.identity(),
                    ActivitySide::Payer,
                    None,
                    &key,
                    |target| self.app.record_key(target).ok(),
                );
                let attempt = entry.attempt()?;
                if !bound.as_ref().is_some_and(|bound| {
                    let stored = bound.proof.as_ref().map(StoredMessage::hash);
                    stored == Some(proof.hash())
                        || activity::holds_proof_of_another_attempt(bound, attempt)
                }) {
                    return Ok(OutcomeRecord::Held);
                }
                if !changed && matches!(proof, PaidProof::Original(_)) {
                    return Ok(OutcomeRecord::Compared(
                        self.app.record_condition(&key).await?,
                    ));
                }
            }
        }
        // A payment made after `failed` was written on its claim: the record's informational
        // `status` shows it for display; no reader decides by it (Paykit wire 5.3).
        let after_failed = Some(crate::receive::PAID_AFTER_FAILED);
        if paid && entry.failed_on_claim && record.status.as_deref() != after_failed {
            record.status = after_failed.map(str::to_owned);
            changed = true;
        }
        if !paid && record.unrequested.is_some() && record.status.as_deref() != Some("failed") {
            record.status = Some("failed".into());
            changed = true;
        }
        if !changed {
            return Ok(OutcomeRecord::Unchanged);
        }
        let value = record.to_json()?;
        Ok(OutcomeRecord::Write(Box::new(
            self.app
                .record_op(&target.record_target(), Some(&value), Vec::new())
                .await?,
        )))
    }

    /// Place the acceptance `entry` journaled, sent with its payment, in `record`'s
    /// response role (Paykit spec 7.2 step 3). Whether the record changed.
    pub(crate) fn place_acceptance(
        &self,
        record: &mut ActivityRecord,
        entry: &JournalEntry,
    ) -> Result<bool> {
        // Only an acceptance that went out: one journaled for a payment that never ran
        // isn't the payer's (Paykit spec 7.2 step 2). It is placed under the certificate it
        // was signed under, not a later renewal's.
        if !entry.acceptance_released {
            return Ok(false);
        }
        let Some(stored) = entry.acceptance_message(&self.identity(), self.app.cert())? else {
            return Ok(false);
        };
        Ok(activity::place(record, Role::Response, stored))
    }

    /// The payer's activity record of `entry`'s payment, rebuilt from the journal without
    /// its acceptance and proof, which the outcome places: the request kept with the entry,
    /// a Billing Period's request and period, or a payment without a request's own members
    /// (Paykit wire 5.3), with which that payment's record is also first written, with its
    /// `attempt`. A payment of a request that keeps no request is a corrupt store
    /// ([`JournalEntry::check`] refuses it).
    pub(crate) fn rebuilt_record(&self, entry: &JournalEntry) -> Result<ActivityRecord> {
        let own = self.identity();
        let mut record = activity::empty(ActivitySide::Payer, entry.payee);
        match entry.request_hash()? {
            // A period record holds no request: it names its request and Billing Period
            // (Paykit wire 5.3).
            Some(hash) if entry.billing_period.is_some() => {
                record.request_hash = Some(hash);
                record.billing_period = entry.period()?;
            }
            Some(hash) => {
                let Some(kept) = &entry.request else {
                    return Err(PaykitError::corrupt());
                };
                let request = kept.stored(&own)?;
                if request.hash() != hash || request.sender() != entry.payee {
                    return Err(PaykitError::corrupt());
                }
                record.manual_only = entry.user_started;
                record.allowance_id = entry
                    .allowance
                    .as_ref()
                    .map(crate::executor::JournalAllowance::id)
                    .transpose()?;
                activity::place(&mut record, Role::Request, request);
            }
            None => {
                record.attempt_id = Some(entry.attempt()?);
                record.unrequested = Some(crate::receive::unrequested_of(
                    &entry.destination,
                    &entry.stated_amount()?,
                )?);
                record.status = Some("paying".into());
            }
        }
        Ok(record)
    }

    /// The claim's step and this attempt's outcome, read from the Dispatch; `None` when the
    /// claim doesn't hold the attempt.
    async fn attempt_state(&mut self, entry: &JournalEntry) -> Result<Option<(u64, Outcome)>> {
        let attempt = entry.attempt()?.to_bytes();
        let Some(read) = self.read_claim(&entry.obligation).await? else {
            return Ok(None);
        };
        Ok(read
            .view
            .attempt(&attempt)
            .filter(|a| a.owner == self.app_id())
            .map(|a| (read.view.step, a.outcome)))
    }

    /// Whether the client still keeps the batch that carries `entry`'s attempt, to send
    /// again: its claim can't show the attempt until the batch is answered, so the entry is
    /// left as it is. Anything else reads the claim: a batch applied or dropped, and an
    /// attempt the client knows no batch of, which never says it was never written. A batch
    /// ended past the client's retention, kept before a restore, or written another way is
    /// unknown to the client, and only the claim tells whether the attempt is on it.
    async fn attempt_still_kept(&self, entry: &JournalEntry) -> Result<bool> {
        let attempt = ClaimAttempt {
            claim_key: entry.obligation,
            attempt_id: entry.attempt()?.to_bytes(),
        };
        Ok(matches!(
            self.app.kept_attempt(attempt).await?,
            Some(KeptBatch {
                status: KeptBatchStatus::Kept { .. },
                ..
            })
        ))
    }

    /// Fields and references of the original payer proof (Paykit wire 4.10).
    fn payment_proof_fields(&self, entry: &JournalEntry) -> Result<(PaymentProof, Vec<[u8; 32]>)> {
        let request_hash = entry.request_hash()?;
        let proof = PaymentProof {
            attempt_id: entry.attempt()?,
            billing_period: entry.period()?,
            payment_endpoint_identifier: entry.destination.endpoint_id()?,
            payment_app_id: entry.destination.app_id,
            list_version: entry.destination.list_version,
            amount: request_hash
                .is_none()
                .then(|| entry.stated_amount())
                .transpose()?,
            allowance_id: entry
                .allowance
                .as_ref()
                .map(crate::executor::JournalAllowance::id)
                .transpose()?,
            label: entry.label()?,
            payment_reference: None,
            proof: entry.rail_proof.clone().ok_or_else(PaykitError::corrupt)?,
        };
        let mut refs: Vec<[u8; 32]> = request_hash.into_iter().collect();
        refs.extend(
            entry
                .selected_period_details(&self.identity())?
                .map(|signed| signed.hash()),
        );
        Ok((proof, refs))
    }

    /// Match the signed payer proof of a finished attempt to its protected journal.
    pub(crate) fn journal_matches_paid_proof(
        &self,
        entry: &JournalEntry,
        original: &StoredMessage,
    ) -> Result<bool> {
        if entry.rail_proof.is_none()
            || entry.proof_msg_id.as_ref() != Some(&original.message().msg_id)
        {
            return Ok(false);
        }
        let (proof, refs) = self.payment_proof_fields(entry)?;
        Ok(matches_paid_proof(
            original,
            self.identity(),
            self.app_id(),
            entry.payee,
            &refs,
            &proof,
        ))
    }

    /// The proof (Paykit spec 7.2 step 4, Paykit wire 4.10), signed for the outcome's batch. A
    /// Billing Period's record that holds a proof of this attempt already supplies it, or, where
    /// that proof says otherwise than the journal, `None`: the outcome waits. A proof of another
    /// attempt there is another payment's, and this one's is signed and sent as well, as for a
    /// one-time request (Paykit spec 6, "One message per role").
    async fn outcome_proof(
        &self,
        entry: &JournalEntry,
        target: &ActivityTarget,
    ) -> Result<Option<PaidProof>> {
        let (proof, refs) = self.payment_proof_fields(entry)?;
        if entry.billing_period.is_some() {
            let held = self.held_activity(target).await?;
            let own = held.filter(|record| {
                !activity::holds_proof_of_another_attempt(record, proof.attempt_id)
            });
            if let Some(original) = own.and_then(|record| record.proof) {
                let matches = matches_paid_proof(
                    &original,
                    self.identity(),
                    self.app_id(),
                    entry.payee,
                    &refs,
                    &proof,
                );
                return Ok(matches.then(|| PaidProof::Original(Box::new(original))));
            }
        }
        let body = proof.to_body(refs.len())?;
        Ok(Some(PaidProof::New(Box::new(self.sign(
            entry.payee,
            Kind::PaymentProof,
            refs,
            body,
        )?))))
    }

    /// Finish the payments a crash, a lost answer or a pending payment method left in the
    /// journal (Paykit spec 7.2). Before money could move, an own attempt still open is
    /// written `failed`; once paying, the method's history decides, and a handoff is never
    /// carried out again unless the method is idempotent on the attempt ID; a restored entry
    /// is resolved only from a history that survives a restore. A repeat on an idempotent
    /// method passes every check a first handoff does.
    ///
    /// **Messages.** What was queued before the call waits for the next [`Paykit::flush`]. The
    /// acceptances and proofs of these payments go right after the call, with the steps the
    /// host makes ([`Paykit::work_due`]). The call waits for no counterparty but the payee of an
    /// open payment it repeats, whose `identity.json` and endpoints are read again.
    ///
    /// **Journal pruning** (Paykit spec 7.1, 7.2; Dispatch spec 6.3). After every payment's own
    /// work, a resume drops the `Finished` and `Abandoned` entries past their claim's window:
    /// one with a deadline from that deadline plus 30 days ([`RECONCILIATION_MS`]), the time
    /// the Dispatch keeps the claim's tombstone, and one without from 400 days after it was
    /// journaled ([`MAX_CLAIM_AGE_MS`]). A bound passes only once it lies before the earlier
    /// of the highest service time verified and the device clock plus 24 hours, so no
    /// far-future signed time passes one early, and without a verified service time nothing
    /// is dropped. What a later reconcile, a restore's included, needs is never dropped: an
    /// entry still open or [`Stage::AcceptanceOwed`], one whose handoff the payment method
    /// reported failed while its history may still show it paid, and one paid after `failed`
    /// was written, waiting for its receipt. A dropped payment leaves [`Paykit::payments`],
    /// and its acknowledged notices go with it; the payer's activity record, not the
    /// journal, shows it and stops a second one (Paykit spec 6, 7.2, "The record shows it
    /// paid").
    ///
    /// **Every entry with work left is visited.** A payment that is over with nothing left to
    /// ask about it is not read again: a resume that found it so takes its entry off the list
    /// it goes by. Before any entry's step, the method's history is asked
    /// about every payment this app left at [`Stage::Paying`] that is neither restored nor
    /// offline, which needs no Dispatch, and one it reports made is journaled with its proof; a
    /// restored or offline entry does any lookup in its own step. Then each entry's work goes on its own: a failure of one entry's step short of
    /// a wallet-wide stop leaves that entry for the next resume, reported as its outcome,
    /// [`PayOutcome::PaidOutcomeUnwritten`] when the method reported it paid and
    /// [`PayOutcome::Pending`] otherwise, and the next entry goes on. Such a failure that is
    /// a wait, which may pass by itself, such as the network, the Dispatch's answer that a
    /// retry may pass, a `NotNow` of this SDK, a method that can't tell now, or
    /// [`Refusal::IdentityUnavailable`] when a repeat is due and the own `identity.json`
    /// isn't confirmed in the last 60 s, says nothing more, and every outcome reached is in
    /// the result.
    ///
    /// # Errors
    ///
    /// A wallet-wide stop, at which the resume ends at once: an alarm, a store failure, the
    /// Dispatch client's word that the app stopped, left, is gone or paused, or holds a
    /// recovery notice, or the Dispatch's answer that the app is no longer
    /// current, that its certificate expired, or that the account awaits a recovery. Once
    /// every entry is visited and the kept batches are sent again, the first failure of an
    /// entry's step that is no wait, which a later resume would meet again until the user or the host
    /// acts, or that is the Dispatch client's `NotNow`, whose reason may last, as it is, while
    /// its entry is still open or still owes its acceptance; nothing is pruned then. The result
    /// is computed once, when the call ends, from the journal as the call found it and as it
    /// leaves it: every entry still open is reported in its open form, and every entry the call
    /// found open and leaves over is reported exactly once, whichever step or kept batch ended
    /// it. That one is [`PayOutcome::Paid`] with the method's proof, [`PayOutcome::Failed`] only
    /// where the journal holds that no payment was made (the method's word, this app's own
    /// failure written before the method's call, the method's refusal of a first call, or the
    /// user's), and [`PayOutcome::Resolved`] otherwise. An entry already over before the call is
    /// reported only when its payment was found made after all (Paykit spec 7.2 steps 3 and 4).
    /// Each recheck lookup is judged as an entry's step is: one that isn't a wait is returned
    /// while the recheck still asks about its attempt. The client's and the rail's errors from
    /// the work before and after the entries (the first read, the kept batches, the ledger and
    /// pruning), as they are. A call that returns an error carries no outcome:
    /// [`Paykit::payments`] lists every payment with [`crate::PaymentView::paid_by_method`].
    pub async fn resume_payments(&mut self) -> Result<Vec<PayOutcome>> {
        match self.resume_each_entry().await? {
            Some(failure) => Err(failure),
            None => self.payment_outcomes().await,
        }
    }

    /// The work of [`Paykit::resume_payments`], for a call that goes on past the failure of one
    /// entry's step: every entry is visited and every outcome kept. Answers the first such
    /// failure that a later resume would meet again, which `resume_payments` returns and which
    /// holds that entry alone (Paykit spec 7.2, 7.3).
    ///
    /// # Errors
    ///
    /// A wallet-wide stop, and a failure of the work before and after the entries.
    pub(crate) async fn resume_each_entry(&mut self) -> Result<Option<PaykitError>> {
        let _delivery = self.delivery_operation();
        // Each attempt's method lookup is made once per resume (Paykit spec 7.2): the answers
        // are kept for this call only, whatever it returns.
        let _lookups = self.resume_lookups.start();
        // The call's future goes on the heap, as `receive`'s does: it nests deep.
        on_heap(|| self.resume_payments_inner()).await
    }

    async fn resume_payments_inner(&mut self) -> Result<Option<PaykitError>> {
        // The journal as the call finds it, before any read or kept batch can move an entry:
        // what the call returns is computed against it ([`resume_outcomes`]).
        let before = EntryFacts::all(&self.listed_journal().await?);
        self.refresh_own()?;
        on_heap(|| self.first_read_before_writing()).await?;
        self.refresh_own()?;
        // While a wider certificate's scope keys are missing, the resume goes on only on the
        // payer's side it can read: with the `paykit_pay` key held and the payer's records and
        // claims read as before, its writes are built on versions it holds. Otherwise it
        // asks the method's history only, journals what it says, and writes nothing to the
        // Dispatch, as without `paykit_pay`, until the keys come.
        // A restore's copy not listed yet lacks every record: while keys wait, which leaves it
        // unlisted, the payer's side waits too.
        let keys = self.scope_keys_awaited().await?;
        let payer_waits = self.payer_waits(keys).await?;
        if keys.is_none() {
            self.records_known().await?;
        }
        // Batches kept from before go first, so the claim read below shows those sent and
        // the journal holds what their answers settled. One the client still can't send
        // stays kept: its attempt isn't on the claim yet, so its entry is left `Recorded`
        // below, until the batch is sent or the client drops it. This sends only bytes signed
        // earlier, to the own Dispatch, and builds nothing on the copy, so it goes while the
        // payer's side waits too. No message goes here, so no payment waits for a counterparty.
        // The held messages' windows are judged on the service time verified so far (Paykit
        // spec 8.1).
        on_heap(|| self.note_service_time()).await?;
        self.send_kept_batches().await?;
        // Cancellations kept and not yet placed go into their records (Paykit spec 8.1),
        // which they build on: not while the payer's side waits.
        if !payer_waits {
            on_heap(|| self.place_kept_cancellations()).await?;
        }
        // The user's ends of Allowances not recorded yet are written again (Paykit spec 8.3).
        on_heap(|| self.finish_users_ends()).await?;
        // The method's history before any entry, which needs no dispatch: a payment it reports
        // made is journaled with its proof before anything an entry's step meets can end the
        // resume. It comes after the kept batches, so a kept batch's journal writes are in place.
        let mut asked = HashSet::new();
        let mut journal = self.listed_journal().await?;
        let answered =
            on_heap(|| self.journal_method_answers(&journal, payer_waits, &mut asked)).await?;
        if answered {
            journal = self.listed_journal().await?;
        }
        // Each entry's work stands alone. A wallet-wide stop ([`stops_resume`]) ends the
        // resume and is returned. Any other failure of one entry's step leaves that entry for
        // the next resume, told for it, and the next entry goes on, so a payment the method
        // reports made behind it is still resolved. Each failure that isn't left for it
        // ([`left_for_next_resume`]) is kept with its claim, and judged once every
        // entry is visited.
        //
        // An entry with work left is read from the journal again at its turn, in full. One of a
        // payment that is over is only looked at, and again at its turn once an earlier entry
        // was worked on ([`Paykit::at_its_turn`]): that one's write may have sent a batch kept
        // for this one, whose journal write replaced what was listed. What the method said of
        // it is laid over it at that read ([`JournalEntry::with_facts`]), so no such write
        // takes the method's word back.
        let mut turns = Turns::default();
        let mut failures = Vec::new();
        let mut worked = false;
        for listed in &journal {
            let Some(turn) = on_heap(|| self.at_its_turn(listed, worked)).await? else {
                continue;
            };
            if matches!(turn, Turn::Open(_)) {
                worked = true;
            }
            let attempt = Some((*listed.attempt(), *listed.obligation()));
            match turn {
                // An outcome written whose acceptance is still owed: queued and placed now.
                // One that can't be placed now stays owed for the next resume.
                Turn::Open(mut entry) if entry.stage == Stage::AcceptanceOwed => {
                    if !payer_waits {
                        if let Err(error) =
                            on_heap(|| self.finish_owed_acceptance(&mut entry, false)).await
                        {
                            if stops_resume(&error) {
                                return Err(error);
                            }
                            if judged_at_resume(&error) && !left_for_next_resume(&error) {
                                failures.push(Pending {
                                    error,
                                    attempt,
                                    work: Work::Acceptance,
                                });
                            }
                        }
                    }
                }
                // Nothing is left to do for the payment.
                Turn::Over(_) => {}
                Turn::Open(entry) => {
                    let mut told = Vec::new();
                    let step =
                        on_heap(|| self.resume_entry(*entry, payer_waits, &mut told, &mut asked))
                            .await;
                    told.into_iter().for_each(|outcome| turns.tell(outcome));
                    if let Err(error) = step {
                        if stops_resume(&error) {
                            return Err(error);
                        }
                        if !left_for_next_resume(&error) {
                            failures.push(Pending {
                                error,
                                attempt,
                                work: Work::Step,
                            });
                        }
                    }
                }
            }
            // A step can leave the client holding a stop while it returns an error of its
            // own, such as a recovery notice a signed answer to a claim read committed: the
            // resume ends there too, before the next entry is looked up.
            if let Some(stop) = self.held_stop() {
                return Err(stop);
            }
        }
        if !self.pays_nothing(payer_waits) {
            self.over_held_no_more().await?;
            if worked {
                journal = self.listed_journal().await?;
            }
            let (rechecked, lookups) =
                on_heap(|| self.recheck_failed(&journal, &mut asked)).await?;
            rechecked
                .into_iter()
                .for_each(|outcome| turns.tell(outcome));
            failures.extend(lookups);
            on_heap(|| self.record_ledger_outcomes()).await?;
        }
        // An outcome whose batch got no answer is kept: it is sent once more, so the payment can
        // still end in this call. No queued message is tried, so the resume waits for none of
        // their recipients. A wallet-wide stop met here is returned. Pruning comes last, so
        // after a stop every entry this call finished is still listed by `payments`.
        if let Err(error) = self.send_kept_batches().await {
            if stops_resume(&error) {
                return Err(error);
            }
        }
        // What the call computed for this pass: one function of the journal before and after it.
        // Record every outcome durably before any failure return so finished attempts are never
        // lost to a later error, cancelled call, background settle, or restart (Paykit spec 7.2).
        let (journal, bounds) = self.listed_and_bounds().await?;
        let after = EntryFacts::all(&journal);
        let out = resume_outcomes(&before, &after, &turns);
        self.record_payment_outcomes(&out).await?;
        // Before anything a failure returns, so one that stays doesn't keep the payments that
        // are over on the list.
        self.take_settled_off(&journal).await?;
        // A payment that a kept batch ended never came to its own step, which sends the proof.
        for outcome in &out {
            if let PayOutcome::Paid {
                proof_msg_id: Some(proof),
                ..
            } = outcome
            {
                self.app.flush_message_apart(proof).await?;
            }
        }
        on_heap(|| self.leave_to_the_sends()).await?;
        // A failure stands only while what it failed at is still to do: a step's while its
        // entry is open, an owed acceptance's while the entry still owes it, a recheck's
        // lookup while the recheck still asks. A later resume meets it again. One whose work
        // is done by now is past, and one whose entry can't be read back stands. A call that
        // returns an error carries no outcome, and nothing is pruned then: `payments` lists
        // every entry the call ended.
        for failure in failures {
            let entry = failure
                .attempt
                .and_then(|(attempt_id, _)| after.iter().find(|now| now.attempt_id == attempt_id));
            if !entry.is_some_and(|entry| failure_past(failure.work, entry)) {
                return Ok(Some(failure.error));
            }
        }
        // Test builds check the result against the journals it was computed from, in every
        // test that resumes, on the way to `Ok`.
        #[cfg(feature = "test-support")]
        {
            let disagreement = resume_disagreement(&before, &after, &out);
            assert!(
                disagreement.is_none(),
                "resume_payments: {}",
                disagreement.unwrap_or_default()
            );
        }
        // Nothing since `after` was read wrote the journal: the outcomes are records of their
        // own, and a proof to send later is only noted.
        self.prune_journal(&journal, &bounds).await?;
        Ok(None)
    }

    /// What the entry `listed` stands at as the journal holds it now, through the method's word
    /// ([`JournalEntry::with_facts`]), `None` once it is gone. `worked` says whether the step
    /// wrote anything since it listed the journal: no step of a resume acts on an entry read
    /// before the call's last write. An entry with work left is always read here, in full.
    async fn at_its_turn(&self, listed: &state::ListedEntry, worked: bool) -> Result<Option<Turn>> {
        let (attempt, obligation) = (listed.attempt(), listed.obligation());
        if listed.over() {
            if !worked {
                return Ok(Some(Turn::Over(listed.standing())));
            }
            let Some(now) = self.looked_at(attempt).await? else {
                return Ok(None);
            };
            if now.obligation() != obligation {
                return Err(PaykitError::corrupt());
            }
            if now.over() {
                return Ok(Some(Turn::Over(now.standing())));
            }
        }
        let entry = self.journal_entry_on(attempt, obligation).await?;
        Ok(entry.map(|entry| Turn::Open(Box::new(entry))))
    }

    /// Ask the payment method's history about every entry this app left `Paying`, and journal
    /// what it says ([`Paykit::journal_method_answer`]). It needs no Dispatch and writes only
    /// the journal, so a payment the method reports made is journaled with its proof whatever
    /// the Dispatch answers later in the resume (Paykit spec 7.2). It is the first thing such an
    /// entry's own step does ([`Paykit::resolve_handed_off`], [`Paykit::take_outcome`]), the
    /// acceptance of a payment made released with it, unless the payer's side waits for its
    /// keys (`payer_waits`), when the report releases it later; a restored entry, which reads
    /// its claim first, and an offline one wait for their own step. A lookup the method
    /// can't answer leaves that entry as it is, and its own step takes that same answer, kept
    /// for the rest of the resume, without asking again (Paykit spec 7.2); a wallet-wide
    /// stop, such as a store failure, is returned. What it learns is kept beside the entry
    /// ([`Paykit::learn`]), where no batch kept from before can take it back.
    ///
    /// Answers whether it asked about any entry of `journal`, which then no longer stands as
    /// it was listed.
    async fn journal_method_answers(
        &mut self,
        journal: &[state::ListedEntry],
        payer_waits: bool,
        asked: &mut HashSet<AttemptId>,
    ) -> Result<bool> {
        let mut answered = false;
        for listed in journal {
            // As the journal holds it now: an acceptance released for an earlier entry may
            // have sent a batch kept for this one. A payment that is over is never `Paying`.
            let turn = on_heap(|| self.at_its_turn(listed, answered)).await?;
            let Some(Turn::Open(mut entry)) = turn else {
                continue;
            };
            if entry.stage != Stage::Paying || entry.restored || entry.offline.is_some() {
                continue;
            }
            // A stop the client holds, such as a recovery notice a read installed meanwhile:
            // nothing more is looked up or written.
            if let Some(stop) = self.held_stop() {
                return Err(stop);
            }
            asked.insert(entry.attempt()?);
            answered = true;
            if let Err(error) = self.journal_method_answer(&mut entry).await {
                if stops_resume(&error) {
                    return Err(error);
                }
                continue;
            }
            // As the entry's own step does once the proof is journaled: its acceptance goes
            // (Paykit spec 7.2 step 2); one that can't be queued now is left to the report.
            // Not while the payer's side waits for its keys: the resume writes nothing to the
            // Dispatch then, and a new acceptance goes once that wait ends ([`KeysAwaited`]).
            if entry.stage == Stage::RailPaid && !payer_waits {
                if let Err(error) = self.release_acceptance(&mut entry, None).await {
                    unless_stop(error)?;
                }
            }
        }
        Ok(answered)
    }

    /// The wallet-wide stop the Dispatch client holds now, if any: a recovery notice, an alarm,
    /// an app that left, or one paused for another copy of it (Dispatch spec 3.6, 12.3).
    pub(crate) fn held_stop(&self) -> Option<PaykitError> {
        if let Some(notice) = self.app.recovery_required() {
            return Some(held_back(ClientRefusal::RecoveryRequired {
                generation: notice.generation,
            }));
        }
        self.app
            .may_attempt(false)
            .err()
            .map(held_back)
            .filter(stops_resume)
    }

    /// Whether a resume makes and writes no payment now: this app doesn't hold `paykit_pay`,
    /// or the payer's side waits for its keys (`payer_waits`).
    fn pays_nothing(&self, payer_waits: bool) -> bool {
        !self.holds("paykit_pay") || payer_waits
    }

    /// Under `paykit_pay` again, the payment of `attempt` is held without it no more: that
    /// notice goes, so a later certificate without `paykit_pay` tells the host again.
    async fn held_no_more(&mut self, attempt: &AttemptId, payer_waits: bool) -> Result<()> {
        if self.pays_nothing(payer_waits) {
            return Ok(());
        }
        self.drop_notice(NoticeKind::HeldWithoutPay, attempt).await
    }

    /// [`Paykit::held_no_more`] for the payments that are over, whose entries a resume doesn't
    /// go over: it starts from the notices kept, read once, and looks only at the entry of
    /// each. An open payment's notice goes at its own step. One whose entry is gone stays for
    /// the host.
    async fn over_held_no_more(&mut self) -> Result<()> {
        for attempt in self.held_without_pay_notices().await? {
            let listed = self.looked_at(&attempt).await?;
            if listed.is_some_and(|listed| listed.over()) {
                self.drop_notice(NoticeKind::HeldWithoutPay, &attempt)
                    .await?;
            }
        }
        Ok(())
    }

    /// The payee's receipt of `entry`'s attempt, where the payment's record holds one.
    async fn receipt_of(&self, entry: &JournalEntry) -> Result<Option<crate::ReceivedReceipt>> {
        let attempt = entry.attempt()?;
        self.receipt_on(entry.natural_key.clone(), &attempt).await
    }

    /// The payee's receipt of `attempt` the payer's activity record at `natural_key` holds.
    async fn receipt_on(
        &self,
        natural_key: Vec<u8>,
        attempt: &AttemptId,
    ) -> Result<Option<crate::ReceivedReceipt>> {
        let target = ActivityTarget::payer(natural_key);
        let Some(record) = self.held_activity(&target).await? else {
            return Ok(None);
        };
        let key = self.activity_key(&target)?;
        let receipt = self.recorded_receipt_of(key, &record).await?;
        Ok(receipt.filter(|receipt| receipt.attempt_id == *attempt))
    }

    /// Put the rows of the payments of `journal` that are over with nothing left to ask as
    /// such ([`state::JournalRow::of`]), in one local commit, so the next resume doesn't read
    /// their entries. `journal` is what the store holds now: nothing wrote an entry since it
    /// was listed. A crash before the commit leaves them listed, for the next resume.
    async fn take_settled_off(&mut self, journal: &[state::ListedEntry]) -> Result<()> {
        let mut tx = state::Tx::default();
        for listed in journal {
            let row = state::JournalRow::of(listed);
            if row != state::JournalRow::Open {
                tx.put(
                    &key::journal_row(listed.obligation(), listed.attempt()),
                    &row,
                )?;
            }
        }
        self.local_commit(tx).await
    }

    /// One open journal entry's resume (Paykit spec 7.2, 7.3). What its steps tell goes to
    /// `out`, of which the resume keeps only what the journal can't hold ([`Turns::tell`]).
    async fn resume_entry(
        &mut self,
        mut entry: JournalEntry,
        payer_waits: bool,
        out: &mut Vec<PayOutcome>,
        asked: &mut HashSet<AttemptId>,
    ) -> Result<()> {
        let attempt_id = entry.attempt()?;
        self.held_no_more(&attempt_id, payer_waits).await?;
        if !entry.open() {
            return Ok(());
        }
        // Without `paykit_pay` the app reads and writes no claim and no payer record (the
        // service refuses both, `403 permission_missing`), and makes no payment
        // ([`Paykit::final_payment_check`]): every open entry waits for an app holding
        // it, its proof kept if it has one, and the other entries go on.
        if self.pays_nothing(payer_waits) {
            out.push(self.held_without_pay(&mut entry, asked).await?);
            return Ok(());
        }
        match entry.stage {
            Stage::Recorded | Stage::Paying if entry.offline.is_some() => {
                if entry.stage == Stage::Recorded && !entry.restored {
                    self.set_stage(&mut entry, Stage::Abandoned).await?;
                } else {
                    asked.insert(attempt_id);
                    out.push(self.offline_method_outcome(&mut entry).await?);
                }
            }
            Stage::Recorded | Stage::Attempted | Stage::Paying if entry.restored => {
                // Restored, it may have been handed off (Paykit spec 7.2): the backup
                // can't tell.
                match self.attempt_state(&entry).await? {
                    Some((step, Outcome::Open | Outcome::Unknown)) => {
                        entry.step = Some(step);
                        entry.enter_stage(Stage::Paying);
                        out.extend(on_heap(|| self.resolve_handed_off(entry, asked)).await?);
                    }
                    Some((_, outcome)) => {
                        entry.clear_staged_commit();
                        on_heap(|| self.finish_resolved(&mut entry, ShownEnded::OnClaim(outcome)))
                            .await?
                    }
                    // A claim without the attempt, or no claim at all, proves nothing
                    // either: after a provider loss, once the claim is gone past its
                    // window, or when the backup was taken before its batch reached the
                    // Dispatch, "absence remains insufficient" (Paykit spec 8.4, Late
                    // recording). The attempt is open, its outcome unknown, and the
                    // method's history decides; without it, "the handoff stays open as
                    // potentially paid. Only a receipt or the user can resolve it"
                    // (Paykit spec 7.2). The payee's receipt of it in the payment's record
                    // finishes it as paid, which the entry keeps, as nothing else may show it;
                    // until then it stays in the doubt the user sees, and the user resolves it
                    // ([`Paykit::resolve_attempt`]).
                    None if self.receipt_of(&entry).await?.is_some() => {
                        entry.clear_staged_commit();
                        on_heap(|| self.finish_resolved(&mut entry, ShownEnded::ByReceipt)).await?
                    }
                    None => {
                        entry.step = None;
                        entry.enter_stage(Stage::Paying);
                        out.extend(on_heap(|| self.resolve_handed_off(entry, asked)).await?);
                    }
                }
            }
            Stage::Recorded if self.attempt_still_kept(&entry).await? => {}
            // Waiting before its handoff (Paykit spec 7.2 step 1): open while it may still end
            // in one, for the host's [`Paykit::fund_staged_attempt`], which tells why it can't
            // go now; written `failed` once it can't, freeing its Allowance reservation. An
            // attempt the claim shows `unknown` was never handed off: its owner reports it
            // `failed` (Paykit spec 7.3).
            Stage::Attempted if entry.commit_pending => {
                // The wait is judged on the claim read now, as a renewed view would be
                // (Paykit spec 7.2 step 1, "Waiting before the handoff").
                let read_instant = web_time::Instant::now();
                let claim = self.read_claim(&entry.obligation).await?;
                let attempt = entry.attempt()?.to_bytes();
                let shown = claim.as_ref().and_then(|read| {
                    read.view
                        .attempt(&attempt)
                        .filter(|a| a.owner == self.app_id())
                        .map(|a| (read.view.step, a.outcome, a.opened_at, a.orphan_after))
                });
                match (claim.as_ref(), shown) {
                    (_, Some((_, outcome @ (Outcome::Done | Outcome::Failed), ..))) => {
                        entry.end_unfunded();
                        entry.clear_staged_commit();
                        on_heap(|| self.finish_resolved(&mut entry, ShownEnded::OnClaim(outcome)))
                            .await?;
                    }
                    (Some(read), Some((step, outcome, opened_at_ms, orphan_after_s))) => {
                        let ended = match (outcome, self.service_time()) {
                            (Outcome::Unknown, _) => Some(NO_PAYMENT_STARTED.to_owned()),
                            (_, None) => None,
                            (_, Some(read_service_ms)) => {
                                let ended = self.wait_ended_at_resume(
                                    &entry,
                                    &read.view,
                                    (opened_at_ms, orphan_after_s),
                                    (read_service_ms, read_instant),
                                );
                                // A read that fails leaves the attempt waiting for the next
                                // resume, which asks the method about each failed attempt
                                // once, in its recheck (Paykit spec 7.2).
                                match ended.await {
                                    Ok(Some(WaitStop::Ended(refusal))) => Some(refusal.to_string()),
                                    Ok(_) => None,
                                    Err(error) => {
                                        unless_stop(error)?;
                                        None
                                    }
                                }
                            }
                        };
                        match ended {
                            Some(reason) => {
                                entry.step = Some(step);
                                on_heap(|| self.write_outcome(&mut entry, false, false, None))
                                    .await?;
                                out.push(PayOutcome::Failed { attempt_id, reason });
                            }
                            None => out.push(PayOutcome::Pending { attempt_id }),
                        }
                    }
                    _ => out.push(PayOutcome::Pending { attempt_id }),
                }
            }
            Stage::Recorded | Stage::Attempted => match self.attempt_state(&entry).await? {
                // No payment started: the open attempt is written `failed`.
                Some((step, Outcome::Open | Outcome::Unknown)) => {
                    entry.step = Some(step);
                    on_heap(|| self.write_outcome(&mut entry, false, false, None)).await?;
                    out.push(PayOutcome::Failed {
                        attempt_id,
                        reason: NO_PAYMENT_STARTED.into(),
                    });
                }
                // Known unsubmitted: this app never called the method.
                Some((_, outcome)) => {
                    on_heap(|| self.finish_resolved(&mut entry, ShownEnded::OnClaim(outcome)))
                        .await?
                }
                None => self.set_stage(&mut entry, Stage::Abandoned).await?,
            },
            Stage::Paying => {
                out.extend(on_heap(|| self.resolve_handed_off(entry, asked)).await?);
            }
            Stage::RailPaid | Stage::RailFailed => {
                out.push(self.resume_report(&mut entry).await?);
            }
            Stage::AcceptanceOwed | Stage::Finished | Stage::Abandoned => {}
        }
        Ok(())
    }

    /// End this app's own attempts on the Billing Periods of `request` that wait before their
    /// handoff, once the payer's own cancellation is recorded: no payment of theirs started,
    /// and none may any more (Paykit spec 8.1, "Messages that cross"; 8.2, "Ending"). Each is
    /// resumed, which writes it `failed` and frees its Allowance reservation. An entry a
    /// restore brought back is left to a resume: the original installation may have handed it
    /// off since the backup. So is one handed off, and one whose batch the client still keeps,
    /// which fails on the request record's version when it goes.
    ///
    /// # Errors
    ///
    /// A store failure or a wallet-wide stop. An attempt that can't be ended now is left to a
    /// resume.
    pub(crate) async fn end_attempts_before_handoff(&mut self, request: &RequestRef) -> Result<()> {
        let mut worked = false;
        for listed in self.listed_journal().await? {
            let turn = on_heap(|| self.at_its_turn(&listed, worked)).await?;
            // A payment that is over waits for nothing.
            let Some(Turn::Open(entry)) = turn else {
                continue;
            };
            let waits = matches!(entry.stage, Stage::Recorded | Stage::Attempted)
                && !entry.restored
                && entry.billing_period.is_some()
                && entry.payee == request.payee
                && entry.request_hash()? == Some(request.request_hash);
            if !waits {
                continue;
            }
            worked = true;
            // The outcome is kept with the entry, for [`Paykit::payment_outcomes`].
            let (mut told, mut asked) = (Vec::new(), HashSet::new());
            if let Err(error) =
                on_heap(|| self.resume_entry(*entry, false, &mut told, &mut asked)).await
            {
                unless_stop(error)?;
            }
        }
        Ok(())
    }

    /// An own attempt shown to have ended already: on its claim, by the user in another app or
    /// by evidence, or by the payee's receipt where no claim shows it. One the receipt shows
    /// paid keeps that in the commit that finishes it ([`JournalEntry::finish`]). The
    /// acceptance goes only for a payment this app may have handed off
    /// ([`JournalEntry::may_have_handed_off`]): `done` then says it was made, the user's word
    /// standing where the method's history would, so an acceptance owed is queued and placed
    /// ([`Paykit::finish_owed_acceptance`], Paykit spec 7.2 step 2), one queued earlier and
    /// not yet placed included; one that can't be now leaves the entry for the next resume.
    /// An entry known unsubmitted, or `failed`, finishes with none: a payee never sees an
    /// acceptance of a payment that never ran.
    ///
    /// When an entry that may have been handed off finishes without a proof or a failure from
    /// the payment method, it records that the method's history is still to be asked
    /// ([`JournalEntry::ask_method`], Paykit spec 7.2, "What a payment method declares").
    async fn finish_resolved(&mut self, entry: &mut JournalEntry, shown: ShownEnded) -> Result<()> {
        let paid_off_claim = shown == ShownEnded::ByReceipt;
        let paid = paid_off_claim || shown == ShownEnded::OnClaim(Outcome::Done);
        entry.end_unfunded();
        let ask = entry.may_have_handed_off()
            && entry.rail_proof.is_none()
            && !entry.failed_by_method
            && !entry.failed_before_call
            && !entry.never_dispatched;
        if entry.may_have_handed_off() && paid && entry.may_place_acceptance()? {
            let finished = on_heap(|| self.finish_owed_acceptance(entry, paid_off_claim));
            if let Err(error) = finished.await {
                // The resume's loop ends at a stop; anything else leaves the acceptance owed
                // for the next resume, best effort.
                if stops_resume(&error) {
                    return Err(error);
                }
            }
            return Ok(());
        }
        let resolved = PayOutcome::Resolved {
            attempt_id: entry.attempt()?,
        };
        entry.end_before_the_call();
        entry.ask_method = ask;
        entry.finish(paid_off_claim);
        let outcome_write = self.outcome_write_for(&resolved).await?;
        if ask {
            self.learn_with(entry, outcome_write, |facts| {
                if facts.proof.is_none() && !facts.method_failed {
                    facts.ask_again = true;
                }
            })
            .await
        } else {
            let mut writes = self.journal_write(entry)?;
            if let Some(write) = outcome_write {
                writes.push(write);
            }
            self.app
                .protocol_commit(crate::protocol::BACKUP_NAME, &writes)
                .await?;
            Ok(())
        }
    }

    /// An open entry under a certificate without `paykit_pay`, which reads and writes no claim and
    /// no payer record: a handoff that may have been made asks the method's history alone,
    /// so a payment made is journaled with its proof (`RailPaid`) and an authoritative failure
    /// as such (`RailFailed`), each for an app holding `paykit_pay` to report; nothing else is
    /// touched. The host is told why the payment waits ([`NoticeKind::HeldWithoutPay`]).
    async fn held_without_pay(
        &mut self,
        entry: &mut JournalEntry,
        asked: &mut HashSet<AttemptId>,
    ) -> Result<PayOutcome> {
        let attempt_id = entry.attempt()?;
        self.raise_notice(NoticeKind::HeldWithoutPay, entry).await?;
        if entry.stage == Stage::Paying || entry.restored && entry.may_have_handed_off() {
            asked.insert(attempt_id);
            self.journal_method_answer(entry).await?;
        }
        Ok(if entry.rail_proof.is_some() {
            PayOutcome::PaidOutcomeUnwritten { attempt_id }
        } else {
            PayOutcome::Pending { attempt_id }
        })
    }

    /// Ask the method about `entry`'s handoff and journal what its verdict says
    /// ([`Paykit::verdict`]), writing nothing else: a payment made with its proof (`RailPaid`),
    /// and one not made or never started as such (`RailFailed`), each for the entry's report to
    /// write; any other verdict leaves the entry as it is. `RailPaid` is the state the proof's journal
    /// write leaves before anything else of the outcome, which a crash may leave too (Paykit
    /// spec 7.2). The answer is judged with the entry's journaling time and this step's own
    /// time, as every step judges it, so a vouching history silent within its retention
    /// journals the failure here, and the entry's own step makes no repeat of it. The entry
    /// may be one whose claim
    /// another own app or the user left `unknown`, which this step doesn't read: a
    /// `RailFailed` entry's write is judged again at the writer ([`Paykit::write_outcome`]).
    async fn journal_method_answer(&mut self, entry: &mut JournalEntry) -> Result<()> {
        let verdict = self
            .verdict_once(
                entry.attempt()?,
                self.app_id(),
                &entry.obligation,
                entry.restored_for_history(),
                entry.handoff_journaled_at(),
            )
            .await?;
        match verdict {
            Verdict::Paid(paid) => self.learn_paid(entry, paid.proof, paid.paid_at_ms).await,
            Verdict::NotMade => self.learn_failed(entry, true).await,
            Verdict::Refused(_) => self.learn_refused(entry).await,
            Verdict::Running | Verdict::Doubt | Verdict::NoWord => Ok(()),
        }
    }

    /// Whether the call of the handoff of `attempt_id`, which the own app `maker` made, still
    /// runs, and the method's own answer to it. Asked in that order, so a call that ends in
    /// between shows either running or with its answer, never as over with none. An error that
    /// is no refusal is no answer ([`crate::Rail::handoff_answer`]).
    pub(crate) fn own_answer(&self, attempt_id: AttemptId, maker: [u8; 16]) -> OwnAnswer {
        let runs = self.rail.handoff_running(attempt_id);
        let answer = self.rail.handoff_answer(attempt_id, maker);
        let answer = answer.filter(|own| matches!(own, Ok(_) | Err(RailError::Refused(_))));
        (runs, answer)
    }

    /// Why the method refused the first handoff of `attempt_id`, where `own`, its own answer,
    /// says so and it stands: as with the method's `Failed`, not once this installation saw the
    /// payment made ([`Paykit::paid_seen`]) or running ([`AttemptFacts::running_doubt`]), such
    /// as in the history an Allowance's reconciliation reads. The refusal is then judged as a
    /// `Failed` ([`Paykit::method_answer`]), beside the history (Paykit spec 7.2).
    async fn refusal_stands(
        &self,
        attempt_id: &AttemptId,
        own: &OwnAnswer,
    ) -> Result<Option<String>> {
        let (_, Some(Err(RailError::Refused(why)))) = own else {
            return Ok(None);
        };
        let running = self
            .attempt_facts(attempt_id)
            .await?
            .is_some_and(|facts| facts.running_doubt().is_some());
        if running || self.paid_seen(attempt_id).await?.is_some() {
            return Ok(None);
        }
        Ok(Some(why.clone()))
    }

    /// The method's answer about the handoff of `attempt_id`, which the own app `maker` made,
    /// and whether it is the method's own answer to that handoff, for [`Paykit::verdict`]
    /// alone: every lookup of a handoff's outcome goes through there, whatever it is for. The method's
    /// own answer (`own`, [`Paykit::own_answer`]) comes first, with no lookup, a refusal that
    /// doesn't stand ([`Paykit::refusal_stands`]) as `Failed`; its history
    /// ([`crate::Rail::payment_by`]) is read where the method declares one, unless the own
    /// answer is `Paid` ([`reads_history`]). The answer is
    /// the stronger of the two, `Paid` over `Pending` over `Failed` over none, the own answer
    /// on a tie ([`combined`]); a history to be read that can't be is no answer, and its error
    /// is returned. The answer of [`crate::Rail::payment_by`] is history, even when
    /// the method's own answer came in between, so a restored attempt is left in doubt until
    /// the next lookup, never finished on a stale record.
    ///
    /// # Errors
    ///
    /// The method's error from [`crate::Rail::payment_by`].
    async fn method_answer(
        &self,
        attempt_id: AttemptId,
        maker: [u8; 16],
        (call_runs, own): OwnAnswer,
        lookup: Lookup,
    ) -> std::result::Result<MethodAnswer, RailError> {
        let own = own.map(|own| own.unwrap_or(RailOutcome::Failed));
        let history = if !reads_history(own.as_ref(), self.rail.declaration().history) {
            History::Unread
        } else if call_runs {
            // The call still running is the handoff being made: its history isn't asked, and
            // nothing is kept for the resume, so a later step asks it once the call is done.
            History::NotAsked
        } else {
            // The follow-up of this app's attempt asks the history at most once per resume:
            // asked already in this resume, by a step of the follow-up or the Allowance
            // ledger's own lookups, it takes that
            // answer, a failed lookup's error included, and is asked again at the next resume
            // (Paykit spec 7.2). A check that decides a write asks afresh, and its answer is
            // kept for no other step ([`Lookup`]).
            let own_app = maker == self.app_id();
            let cached = if own_app && lookup == Lookup::Once {
                self.resume_lookups.get(&attempt_id)
            } else {
                None
            };
            let read = match cached {
                Some(read) => read,
                None => {
                    let read = self.rail.payment_by(attempt_id, maker).await;
                    if own_app && lookup == Lookup::Once {
                        self.resume_lookups.note(attempt_id, read.clone());
                    }
                    read
                }
            };
            match read {
                Ok(read) => History::Read(read),
                Err(error) => History::Unreadable(error),
            }
        };
        combined(own, history)
    }

    /// The [`Verdict`] on the handoff of `attempt_id`, which the own app `maker` made on the
    /// claim `obligation`: [`Verdict::Refused`] where the method's refusal of it stands
    /// ([`Paykit::refusal_stands`]), with nothing looked up; otherwise the method is asked
    /// ([`Paykit::method_answer`]) and its answer judged ([`Paykit::verdict_on`]), for an attempt a restore left in doubt for the method's
    /// history or not (`restored`: [`JournalEntry::restored_for_history`] where an entry is
    /// held), journaled at `journaled_at_ms` (`None` for one this installation never
    /// journaled). The time it is judged at is read after the lookup returns
    /// ([`Paykit::verdict_on`]), never before it.
    ///
    /// # Errors
    ///
    /// The method's error when its history was to be read and couldn't be: no verdict, and the
    /// payment stays open. A store failure.
    pub(crate) async fn verdict(
        &mut self,
        attempt_id: AttemptId,
        maker: [u8; 16],
        obligation: &[u8; 32],
        restored: bool,
        journaled_at_ms: Option<u64>,
    ) -> Result<Verdict> {
        self.verdict_by(
            attempt_id,
            maker,
            obligation,
            restored,
            journaled_at_ms,
            Lookup::Fresh,
        )
        .await
    }

    /// [`Paykit::verdict`], with the history looked up as `lookup` says.
    async fn verdict_by(
        &mut self,
        attempt_id: AttemptId,
        maker: [u8; 16],
        obligation: &[u8; 32],
        restored: bool,
        journaled_at_ms: Option<u64>,
        lookup: Lookup,
    ) -> Result<Verdict> {
        let own = self.own_answer(attempt_id, maker);
        if let Some(why) = self.refusal_stands(&attempt_id, &own).await? {
            return Ok(Verdict::Refused(why));
        }
        let answer = self.method_answer(attempt_id, maker, own, lookup).await;
        let own = maker == self.app_id();
        self.verdict_on(
            attempt_id,
            answer,
            own.then_some(obligation),
            restored,
            journaled_at_ms,
        )
        .await
    }

    /// [`Paykit::verdict`] for a step of the follow-up of this app's own attempt in a resume
    /// (its journal step, its own step and the recheck): the history is asked at most once per
    /// attempt per resume, and an answer already got in the resume, a failed lookup's
    /// included, is taken as it is (Paykit spec 7.2). The checks that decide a write, before a
    /// `failed` over `unknown` and before a new payment, read the history afresh.
    ///
    /// # Errors
    ///
    /// As [`Paykit::verdict`].
    async fn verdict_once(
        &mut self,
        attempt_id: AttemptId,
        maker: [u8; 16],
        obligation: &[u8; 32],
        restored: bool,
        journaled_at_ms: Option<u64>,
    ) -> Result<Verdict> {
        self.verdict_by(
            attempt_id,
            maker,
            obligation,
            restored,
            journaled_at_ms,
            Lookup::Once,
        )
        .await
    }

    /// The [`Verdict`] on this app's attempt `attempt_id` on the claim `obligation`, for a
    /// reader with no journal step of its own, the Allowance executor's own lookups and the
    /// moving of finished payments ([`Paykit::verdict`]), and the outcome the method gave
    /// beside it: judged by its entry's restore and journaling marks where this installation
    /// journaled it, none otherwise. `lost` says that the caller holds the attempt for one a
    /// restore may have lost from the journal: it is judged as one a restore left in doubt.
    /// `Err` inside is the method's error, when its history was to be read and couldn't be.
    ///
    /// # Errors
    ///
    /// A store failure.
    pub(crate) async fn own_verdict(
        &mut self,
        attempt_id: AttemptId,
        obligation: &[u8; 32],
        lost: bool,
    ) -> Result<std::result::Result<(Verdict, Option<RailOutcome>), RailError>> {
        let entry = self.journal_entry_on(&attempt_id, obligation).await?;
        let restored = lost
            || entry
                .as_ref()
                .is_some_and(JournalEntry::restored_for_history);
        let journaled_at = entry.as_ref().and_then(JournalEntry::handoff_journaled_at);
        let own = self.own_answer(attempt_id, self.app_id());
        if let Some(why) = self.refusal_stands(&attempt_id, &own).await? {
            return Ok(Ok((Verdict::Refused(why), Some(RailOutcome::Failed))));
        }
        let answer = match self
            .method_answer(attempt_id, self.app_id(), own, Lookup::Once)
            .await
        {
            Ok(answer) => answer,
            Err(error) => return Ok(Err(error)),
        };
        let shown = answer.outcome.clone();
        let verdict = self
            .verdict_on(
                attempt_id,
                Ok(answer),
                Some(obligation),
                restored,
                journaled_at,
            )
            .await?;
        Ok(Ok((verdict, shown)))
    }

    /// The [`Verdict`] on `answer`, the method's answer about the handoff of `attempt_id` or
    /// the error of a history that was to be read and couldn't be, however it was obtained: a
    /// lookup made now, or one kept from earlier, which takes this as it is. Only the answer
    /// (or its error) is ever kept between uses, never the verdict: each use judges it at its
    /// own time, read here once every await of the judging is done, so a lookup that returns
    /// after the history's retention ended is judged past it ([`judge`], [`retained`]). The
    /// doubt kept beside the attempt is read ([`AttemptFacts::running_seen`]), and an answer
    /// whose history itself showed the payment running, or made on a record that can't vouch
    /// for it, keeps it ([`Judged::doubt`]) with the claim it is on (`own`, this app's
    /// attempt on that claim), so every reader, with a journal entry or without one, meets it
    /// later. Another own app's attempt (`own` is `None`) keeps none: no reader here consults
    /// it, since only its maker's history answers for it ([`AttemptFacts::running_seen`]).
    ///
    /// # Errors
    ///
    /// The answer's error, with no verdict: the payment stays open. A store failure.
    async fn verdict_on(
        &mut self,
        attempt_id: AttemptId,
        answer: std::result::Result<MethodAnswer, RailError>,
        own: Option<&[u8; 32]>,
        restored: bool,
        journaled_at_ms: Option<u64>,
    ) -> Result<Verdict> {
        let answer = answer?;
        let listed = matches!(answer.history, Shown::Failed | Shown::Pending | Shown::Paid);
        let declaration = self.rail.declaration();
        let held = self.attempt_facts(&attempt_id).await?;
        let running_seen = held
            .as_ref()
            .is_some_and(|facts| facts.running_doubt().is_some());
        // After every await above: the time the answer is judged at.
        let now_ms = self.now();
        let judged = judge(
            answer,
            &declaration,
            restored,
            running_seen,
            journaled_at_ms,
            now_ms,
        );
        if let Some(obligation) = own.filter(|_| judged.doubt.is_some() || listed) {
            let paid = matches!(judged.verdict, Verdict::Paid(_));
            self.keep_attempt_seen(&attempt_id, obligation, held, judged.doubt, listed, paid)
                .await?;
        }
        Ok(judged.verdict)
    }

    /// Keep that the method's history listed `attempt`, an attempt of this app's Allowance
    /// ledger on the claim `obligation`, for one the journal holds on that claim
    /// ([`AttemptFacts::history_listed`]): read from a complete history rather than a verdict
    /// ([`Paykit::keep_attempt_seen`]). A listing that shows the payment made (`paid`) is kept
    /// as [`Paykit::keep_attempt_seen`] keeps one, so the sighting the caller keeps comes
    /// first. A listing that shows the payment running (`pending`) also keeps the doubt it leaves
    /// ([`AttemptFacts::running_seen`]), as the verdict on the same answer would, for an
    /// entry on that claim past its wait before the handoff, and for an attempt the journal
    /// doesn't hold, such as one made after the backup a restore took ([`shown_running`]):
    /// a `failed` it gets later releases nothing while the money may still move (Paykit spec
    /// 7.2; 8.3, Pending holds a failure).
    ///
    /// # Errors
    ///
    /// A store failure.
    pub(crate) async fn keep_history_listed(
        &mut self,
        attempt: &AttemptId,
        obligation: &[u8; 32],
        pending: bool,
        paid: bool,
    ) -> Result<()> {
        let held = self.attempt_facts(attempt).await?;
        let running = pending && {
            let entry = self
                .local_get::<state::StoredEntry>(&key::journal(attempt))
                .await?;
            shown_running(entry.as_ref(), obligation)
        };
        let doubt = running.then_some(true);
        self.keep_attempt_seen(attempt, obligation, held, doubt, true, paid)
            .await
    }

    /// Keep beside this app's attempt what the method's answer showed of it: the doubt a
    /// running payment leaves, on the claim `obligation`, or that it is settled (`doubt`,
    /// [`Judged::doubt`]), and that its history listed it (`listed`,
    /// [`AttemptFacts::history_listed`]), only for an attempt the journal holds, the only one
    /// ever repeated, so no facts are left that nothing ends. A listing that showed the
    /// payment made (`paid`) is kept only for an entry whose handoff a resume may repeat
    /// ([`state::StoredEntry::repeatable`]): for any other, the caller keeps the proof, and
    /// no commit comes between the answer and the proof, so no crash leaves the payment
    /// shown made and its proof nowhere (Paykit spec 7.2, Kept proofs). Nothing is written
    /// where the facts hold them already; the doubt isn't kept beside a proof.
    async fn keep_attempt_seen(
        &mut self,
        attempt: &AttemptId,
        obligation: &[u8; 32],
        held: Option<AttemptFacts>,
        doubt: Option<bool>,
        listed: bool,
        paid: bool,
    ) -> Result<()> {
        let held = held.unwrap_or_else(|| AttemptFacts::of(attempt));
        let mut next = held.clone();
        if let Some(running) = doubt {
            next.see_running(obligation, running)?;
        }
        // Kept only for an entry on this claim: a listing of the same attempt ID on another
        // claim, as an account-wide history could give, is no word of this entry's handoff.
        if listed
            && !held.history_listed
            && self
                .local_get::<state::StoredEntry>(&key::journal(attempt))
                .await?
                .is_some_and(|entry| {
                    entry.obligation() == *obligation && (!paid || entry.repeatable())
                })
        {
            next.history_listed = true;
        }
        if next == held {
            return Ok(());
        }
        next.check()?;
        if !held.grows_to(&next) {
            return Err(PaykitError::corrupt());
        }
        let mut tx = state::Tx::default();
        tx.put(&key::attempt_facts(attempt), &next)?;
        self.local_commit(tx).await
    }

    /// Keep the `msg_id` the outcome sent `entry`'s proof under, beside the proof
    /// ([`AttemptFacts::proof_msg_id`]), so an older copy of the entry is read finished and
    /// its proof is never signed again; and whether its record wasn't here
    /// ([`AttemptFacts::record_not_here`]).
    async fn learn_sent(&mut self, entry: &mut JournalEntry) -> Result<()> {
        let Some(sent) = entry.proof_msg_id.clone() else {
            return Ok(());
        };
        let not_here = entry.record_not_here;
        self.learn(entry, |facts| {
            if facts.proof.is_some() && facts.proof_msg_id.is_none() {
                facts.proof_msg_id = Some(sent);
                facts.record_not_here = not_here;
            }
        })
        .await
    }

    /// Keep the method's word that `entry`'s payment was made, with its proof, and the entry
    /// paid with its outcome to write (`RailPaid`, Paykit spec 7.2) ([`Paykit::learn`]).
    pub(crate) async fn learn_paid(
        &mut self,
        entry: &mut JournalEntry,
        proof: serde_json::Map<String, serde_json::Value>,
        paid_at_ms: Option<u64>,
    ) -> Result<()> {
        let mut updated = entry.clone();
        updated.rail_proof = Some(proof.clone());
        updated.paid_at_ms = paid_at_ms;
        updated.failed_by_method = false;
        updated.ask_method = false;
        // The method's word that it was paid: never an attempt that ended before its call.
        updated.ended_unfunded = false;
        updated.enter_stage(Stage::RailPaid);
        // The claim's failure the caller read goes with the proof, so a copy of the entry
        // from before it, which a kept batch may write back, still has it.
        let failed_on_claim = updated.failed_on_claim;
        self.learn(&mut updated, |facts| {
            // A proof the facts hold already is this attempt's, and stays as it is; a
            // missing payment time for the same proof may still be learned.
            if facts.proof.is_none() {
                facts.proof = Some(proof);
                facts.paid_at_ms = paid_at_ms;
            } else if facts.proof.as_ref() == Some(&proof) && facts.paid_at_ms.is_none() {
                facts.paid_at_ms = paid_at_ms;
            }
            facts.ask_again = false;
            facts.failed_on_claim |= failed_on_claim;
        })
        .await?;
        *entry = updated;
        Ok(())
    }

    /// Keep the method's word that `entry`'s payment failed, and the entry with that failure
    /// to write (`RailFailed`) ([`Paykit::learn`]). `ask_again` where the recheck asks its
    /// history again (Paykit spec 7.2). A proof the facts hold already stands over it.
    pub(crate) async fn learn_failed(
        &mut self,
        entry: &mut JournalEntry,
        ask_again: bool,
    ) -> Result<()> {
        if entry.rail_proof.is_none() {
            entry.enter_stage(Stage::RailFailed);
        }
        entry.ask_method = false;
        // The method's word that the attempt reached it, as the facts read back say.
        entry.ended_unfunded = false;
        self.learn(entry, |facts| {
            facts.method_failed = true;
            facts.ask_again = ask_again && facts.proof.is_none();
        })
        .await
    }

    /// Drop the journal entries past their claim's reconciliation window (Paykit spec 7.1,
    /// 7.2; Dispatch spec 6.3): `Finished` and `Abandoned` ones, from their deadline plus the
    /// 30 days the Dispatch keeps the claim's tombstone after it ([`RECONCILIATION_MS`]),
    /// or, without a deadline, from 400 days after they were journaled
    /// ([`MAX_CLAIM_AGE_MS`]). A claim pinned to none is kept 400 days after its last entry,
    /// which comes after the journaling, so it may outlive the entry: a finished entry
    /// decides nothing then, since the payer's activity record, not the journal, shows the
    /// payment and stops a second one (Paykit spec 6, 7.2, "The record shows it paid").
    ///
    /// What a later reconcile, a restore's included, needs stays: every entry still open
    /// or owing its acceptance, one whose handoff the payment method reported failed while
    /// its history may still show it paid, one paid after `failed` was written, whose
    /// receipt the user is told about, one paid whose record isn't here
    /// ([`JournalEntry::record_not_here`]), and one that ended unpaid under an Allowance
    /// ([`JournalEntry::unpaid_under_allowance`]). A bound passes as [`bound_passed`] says. An
    /// entry's acknowledged notices go with it.
    ///
    /// Five of those have no bound of their own: a payment made after `failed` was written
    /// waits for its receipt for as long as no receipt comes, a payment in no record is shown
    /// by its entry alone, a handoff the method
    /// reported failed is asked about for as long as the method's history keeps it, without
    /// end for a method whose history is kept for good, a handoff the user
    /// resolved as paid with no claim to settle, whose obligation has no deadline, is the
    /// only thing that stops it being paid again, and an attempt that ended unpaid under an
    /// Allowance may stay in its ledger as not `done` for good (Paykit spec 7.2, 8.3, 8.4).
    /// Each is one small entry.
    ///
    /// `journal` is the entries the resume went over, as they stand now, and `bounds` those of
    /// the others, by their rows ([`Paykit::listed_and_bounds`]). Of these only an entry whose
    /// bound passed is read; what that entry says decides, and one its own bound keeps is put
    /// on the resume's list again.
    /// An entry past its window is read in full before it goes, as its deadline is one its
    /// request sets.
    async fn prune_journal(
        &mut self,
        journal: &[state::ListedEntry],
        bounds: &[([u8; 32], AttemptId, u64)],
    ) -> Result<()> {
        let service = self.service_time();
        let now = self.now();
        let mut tx = state::Tx::default();
        let mut pruned = Vec::new();
        // The record of an obligation seen paid goes from its claim's deadline plus the 30
        // days the Dispatch keeps the claim, past which the obligation can't be paid; without
        // a deadline it stays. The facts it names stay while it does. Once it goes, they go
        // only where neither a journal entry nor the Allowance ledger still holds the attempt
        // ([`AttemptFacts::keeps_sighting`]).
        let mut named = std::collections::HashSet::new();
        for (rest, record) in self
            .local_scan::<state::ObligationPaidSeen>(key::OBLIGATION_PAID_SEEN)
            .await?
        {
            let gone = record.deadline.is_some_and(|deadline| {
                bound_passed(deadline.saturating_add(RECONCILIATION_MS), service, now)
            });
            if gone {
                tx.delete(&format!("{}{rest}", key::OBLIGATION_PAID_SEEN));
                // Facts it named that no journal entry holds go with it in this commit,
                // unless they still guard the attempt as any other does; a journaled
                // attempt's go with its entry below.
                for attempt in record.attempt_ids()? {
                    let held = self.attempt_facts(&attempt).await?;
                    let journaled = self
                        .local_get::<state::StoredEntry>(&key::journal(&attempt))
                        .await?
                        .is_some();
                    if !journaled && held.is_some_and(|facts| !facts.guards_without_entry()) {
                        tx.delete(&key::attempt_facts(&attempt));
                    }
                }
            } else {
                named.extend(record.attempt_ids()?);
            }
        }
        let mut due = Vec::new();
        for (obligation, attempt, bound) in bounds {
            if bound_passed(*bound, service, now) {
                due.push(self.listed_entry(attempt, obligation).await?);
            }
        }
        for (listed, by_row) in journal
            .iter()
            .map(|listed| (listed, false))
            .chain(due.iter().map(|listed| (listed, true)))
        {
            let attempt = *listed.attempt();
            let row = key::journal_row(listed.obligation(), &attempt);
            if listed
                .prune_from()
                .is_some_and(|bound| bound_passed(bound, service, now))
            {
                let entry = self
                    .journal_entry_on(&attempt, listed.obligation())
                    .await?
                    .ok_or_else(PaykitError::corrupt)?;
                tx.delete(&key::journal(&attempt))
                    .delete(&row)
                    .delete(&key::offline_batch(&attempt));
                pruned.push(attempt);
                // The facts go with the entry, unless they outlive it or a `ps/` record names
                // them.
                if !listed.facts_outlive_it() && !named.contains(&attempt) {
                    tx.delete(&key::attempt_facts(&attempt));
                }
                // Its acknowledged notices and payment outcome go with it; one not
                // acknowledged stays for the host, and goes when acknowledged. If a kept
                // user-resolution batch finished this entry while `p/po/` still holds an
                // earlier open outcome, persist the derived terminal outcome unacknowledged
                // in the same commit before the journal entry disappears (Paykit spec 7.2).
                for kind in [NoticeKind::PaidAfterFailed, NoticeKind::HeldWithoutPay] {
                    let notice = key::notice(&attempt, kind);
                    if self
                        .kept_notice(&notice)
                        .await?
                        .is_some_and(|kept| kept.acknowledged)
                    {
                        tx.delete(&notice);
                    }
                }
                let outcome = key::payment_outcome(&attempt);
                if let Some(kept) = self
                    .local_get::<crate::outcomes::KeptPaymentOutcome>(&outcome)
                    .await?
                {
                    if let Some(resolved) =
                        Self::resolved_open_outcome_from_entry(attempt, &entry, &kept)
                    {
                        if let Some(write) = self.outcome_write_for(&resolved).await? {
                            tx.extend(vec![write]);
                        }
                    } else if kept.acknowledged {
                        tx.delete(&outcome);
                    }
                }
            } else if by_row {
                tx.put(&row, &state::JournalRow::Open)?;
            }
        }
        self.local_commit(tx).await?;
        self.shown_entries
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .forget(&pruned);
        Ok(())
    }

    /// Whether the recheck has anything to ask or take for the payment `over`, which is over:
    /// it finished with the method's history still to be asked, or without a proof while the
    /// method's own answer to the handoff now says it was paid ([`Paykit::recheck_failed`]).
    fn still_asked_about(&self, over: &EntryFacts) -> bool {
        over.stage == Stage::Finished
            && (over.ask_again
                || !over.proof
                    && matches!(
                        self.own_answer(over.attempt_id, self.app_id()),
                        (_, Some(Ok(RailOutcome::Paid(_))))
                    ))
    }

    /// Ask the payment method's history about finished handoffs without a proof while that
    /// history still covers them: both handoffs the method reported failed and handoffs that
    /// finished without a method answer (Paykit spec 7.2, "What a payment method declares").
    /// Each entry is asked at most once per resume (`asked`), within the method's history
    /// retention from when it was journaled, and for a restored entry only when the method
    /// declares its history survives a restore. A payment found made is reported with its
    /// proof; asking continues after a failed or empty answer while the history window is
    /// open, and stops only on a proof or when the history window closes.
    async fn recheck_failed(
        &mut self,
        journal: &[state::ListedEntry],
        asked: &mut HashSet<AttemptId>,
    ) -> Result<(Vec<PayOutcome>, Vec<Pending>)> {
        let declaration = self.rail.declaration();
        let mut out = Vec::new();
        let mut failures = Vec::new();
        let mut worked = false;
        for listed in journal {
            // As the journal holds it now: an earlier entry's report may have sent a batch
            // kept for this one.
            let Some(turn) = on_heap(|| self.at_its_turn(listed, worked)).await? else {
                continue;
            };
            let entry = match turn {
                Turn::Open(entry) => Some(*entry),
                // Read in full before the method's answer is taken for it.
                Turn::Over(over) if self.still_asked_about(&over) => {
                    self.journal_entry_on(listed.attempt(), listed.obligation())
                        .await?
                }
                Turn::Over(_) => None,
            };
            let Some(mut entry) = entry else {
                continue;
            };
            // An entry the ledger's own lookups learned paid in this resume has its proof
            // journaled: its outcome is written and the proof sent here (Paykit spec 7.2).
            let attempt_id = entry.attempt()?;
            if self.resume_lookups.learned_paid(&attempt_id) {
                if entry.stage == Stage::RailPaid && asked.insert(attempt_id) {
                    worked = true;
                    out.push(self.report(&mut entry, Initiator::Automatic).await?);
                }
                continue;
            }
            let asks = entry.failed_by_method || entry.ask_method;
            if entry.stage != Stage::Finished || (!asks && entry.rail_proof.is_some()) {
                continue;
            }
            let (call_runs, own) = self.own_answer(attempt_id, self.app_id());
            let own_paid = matches!(own, Some(Ok(RailOutcome::Paid(_))));
            // Not asked about any more, and without a proof: only the method's own `Paid` is
            // still taken, which needs no history, whenever it comes.
            if !asks && !own_paid {
                continue;
            }
            worked = true;
            let kept = history_covers(&declaration, &entry, self.now());
            // The method's own answer to the handoff, such as a late `pay` answer a binding
            // keeps, needs no history: a `Paid` one is taken past the window too, so the
            // payment is journaled with its proof before the question is let go (Paykit spec
            // 7.2, "An owner that finds a payment it reported failed completed after all
            // sends its proof"). The question also stays while the call itself is still
            // running, whose answer may yet be `Paid`. Any other own answer lets it go, as the
            // window does.
            let running = call_runs || matches!(own, Some(Ok(RailOutcome::Pending)));
            if !kept && !own_paid && !running {
                // The recheck's own flag, which only it clears; the method's word stays.
                entry.failed_by_method = false;
                entry.ask_method = false;
                self.learn(&mut entry, |facts| facts.ask_again = false)
                    .await?;
                continue;
            }
            if !asked.insert(attempt_id) || self.resume_lookups.checked_in_resume(&attempt_id) {
                continue;
            }
            // Each entry's lookup is judged as the entries' steps are: a wait leaves it for
            // the next recheck, any other failure is kept and judged at the end, and only a
            // wallet-wide stop ends the call; the entries after it are asked all the same.
            let verdict = match self
                .verdict_once(
                    attempt_id,
                    self.app_id(),
                    &entry.obligation,
                    entry.restored_for_history(),
                    entry.handoff_journaled_at(),
                )
                .await
            {
                Ok(verdict) => verdict,
                Err(error) => {
                    if stops_resume(&error) {
                        return Err(error);
                    }
                    if !left_for_next_resume(&error) {
                        failures.push(Pending {
                            error,
                            attempt: Some((attempt_id, entry.obligation)),
                            work: Work::Recheck,
                        });
                    }
                    continue;
                }
            };
            match verdict {
                Verdict::Paid(RailPaid {
                    proof, paid_at_ms, ..
                }) => {
                    entry.failed_on_claim = failed_on_claim_when_paid(&entry);
                    entry.step = None;
                    // Opened again, so the outcome's batch is built afresh rather than taken
                    // as done.
                    // Where neither says it, the claim the outcome reads tells whether the
                    // attempt was written `failed` ([`Paykit::write_outcome`]).
                    self.learn_paid(&mut entry, proof, paid_at_ms).await?;
                    out.push(self.report(&mut entry, Initiator::Automatic).await?);
                }
                // Asking continues after a pending, failed or empty answer while the history
                // window is open (Paykit spec 7.2, "What a payment method declares"); leaving
                // an `ask_method` entry unconverted ensures a later proof still checks the
                // claim's actual resolution before setting `failed_on_claim`.
                Verdict::Running
                | Verdict::Doubt
                | Verdict::NotMade
                | Verdict::Refused(_)
                | Verdict::NoWord => {}
            }
        }
        Ok((out, failures))
    }

    /// Resolve an attempt whose payment may have been handed off (Paykit spec 7.2, "What a
    /// payment method declares"), on the method's verdict ([`Paykit::verdict`]): a payment
    /// made, not made or never started resolves it, and one still running is reported so.
    /// Otherwise the claim resolves it where it shows the attempt resolved already, by the user
    /// or by evidence: the entry is finished, with no outcome of its own, and this is `None`.
    /// Only with no word and no doubt is an idempotent method asked again, within its retention,
    /// for an entry no restore left in doubt, while the claim still shows this app's attempt
    /// open; anything else stays "may be paid" (Paykit spec 7.2, No second execution; 7.3).
    pub(crate) async fn resolve_handed_off(
        &mut self,
        mut entry: JournalEntry,
        asked: &mut HashSet<AttemptId>,
    ) -> Result<Option<PayOutcome>> {
        let attempt_id = entry.attempt()?;
        asked.insert(attempt_id);
        let declaration = self.rail.declaration();
        let verdict = self
            .verdict_once(
                attempt_id,
                self.app_id(),
                &entry.obligation,
                entry.restored_for_history(),
                entry.handoff_journaled_at(),
            )
            .await?;
        let outcome = match verdict {
            Verdict::Paid(paid) => RailOutcome::Paid(paid),
            Verdict::Running => RailOutcome::Pending,
            Verdict::NotMade => {
                entry.enter_stage(Stage::Paying);
                RailOutcome::Failed
            }
            // As the same answer to the call itself is recorded.
            Verdict::Refused(why) => {
                let reported = self.report_refused(&mut entry, Initiator::Automatic, &why);
                return reported.await.map(Some);
            }
            // No second execution of a payment that may have been made (Paykit spec 7.2).
            Verdict::Doubt => return self.end_repeat_or_wait(entry, &declaration, false).await,
            Verdict::NoWord => return self.end_repeat_or_wait(entry, &declaration, true).await,
        };
        self.take_outcome(&mut entry, Initiator::Automatic, outcome, None)
            .await
            .map(Some)
    }

    /// An attempt the method's word doesn't resolve ([`Verdict::Doubt`], [`Verdict::NoWord`]).
    /// The claim is read, and ends it where it shows the attempt resolved already. Where it
    /// still shows this app's attempt open, and the method gave no word and left no doubt
    /// (`may_repeat`), an idempotent method is asked again within its retention, for a handoff
    /// its history never listed ([`AttemptFacts::history_listed`]). Anything else stays "may be
    /// paid" (Paykit spec 7.2, No second execution; 7.3).
    async fn end_repeat_or_wait(
        &mut self,
        mut entry: JournalEntry,
        declaration: &RailDeclaration,
        may_repeat: bool,
    ) -> Result<Option<PayOutcome>> {
        let attempt_id = entry.attempt()?;
        // The claim of an entry a restore left in doubt was read just before
        // ([`Paykit::resume_entry`]), and its handoff is never repeated.
        if entry.restored {
            return Ok(Some(PayOutcome::Uncertain { attempt_id }));
        }
        let listed = self
            .attempt_facts(&attempt_id)
            .await?
            .is_some_and(|facts| facts.history_listed);
        let repeats = may_repeat
            && !listed
            && declaration.idempotent
            && retained(
                declaration.idempotency_retention_ms,
                entry.journaled_at_ms,
                self.now(),
            );
        // The monotonic clock before the read, with the service time verified once it is
        // answered: their sum later never falls short of service time, the read's own time
        // included.
        let read_started = web_time::Instant::now();
        let claim = match self.read_claim(&entry.obligation).await {
            Ok(Some(claim)) => claim,
            Ok(None) => return Ok(Some(PayOutcome::Uncertain { attempt_id })),
            // Nothing but the read was to be done: the doubt stands, for a later resume.
            Err(error) if !repeats => {
                unless_stop(error)?;
                return Ok(Some(PayOutcome::Uncertain { attempt_id }));
            }
            Err(error) => return Err(error),
        };
        let read_at = (self.service_time().unwrap_or(0), read_started);
        let claim = claim.view;
        let me = self.app_id();
        let held = claim
            .attempt(&attempt_id.to_bytes())
            .filter(|a| a.owner == me);
        // The attempt's age and orphan window, for the bound on a repeat (Dispatch spec 10.2);
        // unused unless the attempt is open.
        let (opened_at_ms, orphan_after_s) = held.map_or((0, 0), |a| (a.opened_at, a.orphan_after));
        // A repeat may execute money: only while the claim still shows this app's own attempt
        // open. One resolved meanwhile is never carried out again, and one in doubt (`unknown`,
        // or gone from the claim) stays so (Paykit spec 7.2, 7.3).
        match held.map(|a| a.outcome) {
            Some(Outcome::Open) if repeats => entry.step = Some(claim.step),
            Some(outcome @ (Outcome::Done | Outcome::Failed)) => {
                on_heap(|| self.finish_resolved(&mut entry, ShownEnded::OnClaim(outcome))).await?;
                return Ok(None);
            }
            Some(Outcome::Open | Outcome::Unknown) | None => {
                return Ok(Some(PayOutcome::Uncertain { attempt_id }))
            }
        }
        // The user decided to pay at the first handoff: a request the payee cancelled since,
        // or one this app keeps a stop for, isn't paid again. The repeat is withheld and
        // nothing is written: the first handoff may have paid, so the attempt stays open and
        // "may be paid", never `failed`, until the method's history or a receipt tells (Paykit
        // spec 7.2, 8.1). What this app knows already withholds it before anything more is read.
        let earlier = self.journal_for_obligation(&entry.obligation).await?;
        let records = self.records_that_pause(&entry)?;
        on_heap(|| self.pauses_at(&records)).await?;
        if paid_beside(&earlier, &entry)
            || self.unjudged_message(&entry.payee).await?.is_some()
            || self.repeat_withheld(&entry, None).await?
        {
            return Ok(Some(PayOutcome::Uncertain { attempt_id }));
        }
        // The own identity.json first: it says which own apps' writes the records read after
        // it may hold (Paykit spec 4).
        let doc = match self.repeat_held(&mut entry, &claim).await? {
            Ok(doc) => doc,
            Err(held) => return Ok(Some(held)),
        };
        if self
            .earlier_attempts_withhold(&entry, &claim, earlier)
            .await?
        {
            return Ok(Some(PayOutcome::Uncertain { attempt_id }));
        }
        // The retention is judged again by the final payment check and the fence, after the
        // last await and just before the call: the checks awaited the network meanwhile.
        let repeat = Handoff::Repeat {
            idempotency_retention_ms: declaration.idempotency_retention_ms,
            opened_at_ms,
            orphan_after_s,
            longest_completion_ms: declaration.longest_completion_ms,
            read_at,
        };
        on_heap(|| self.handoff(entry, doc, Initiator::Automatic, None, repeat, None, None))
            .await
            .map(Some)
    }

    /// Whether a provider loss leaves `entry`'s one-time request, or its Billing Period
    /// ([`Paykit::period_recovery_held`]), in doubt for an automatic payment
    /// ([`Paykit::loss_doubt`], for which only the confirmation of a subscription counts; Paykit
    /// spec 7.3). A payment without a request has none.
    async fn automatic_loss_held(&self, entry: &JournalEntry) -> Result<bool> {
        if entry.period()?.is_some() {
            return on_heap(|| self.period_recovery_held(entry)).await;
        }
        let Some(request) = entry.request.as_ref() else {
            return Ok(false);
        };
        let stored = request.stored(&self.identity())?;
        Ok(self
            .loss_doubt(&entry.obligation, Some(&stored), None, Initiator::Automatic)
            .await?
            .is_doubtful())
    }

    /// Whether a repeat of `entry`'s handoff is withheld by what the payment method says of
    /// the obligation's earlier attempts, asked before the repeat, since a payment one of them
    /// made may have come since the attempt was opened (Paykit spec 7.1, No new attempt once
    /// paid; 7.2, No second execution), as the check before a new attempt asks them
    /// ([`Paykit::pending_at_method`]). A `Paid` answer withholds it, kept so the earlier
    /// attempt is reported paid and its proof sent ([`Paykit::keep_paid_answer`]); so does a
    /// lookup that fails, for this resume. A doubt, an earlier attempt `claim` shows `unknown`
    /// included, withholds it unless the user confirmed that doubt when the attempt was opened
    /// ([`JournalEntry::staged_doubt_confirmed`]). `earlier` is as [`Paykit::pending_beside`]
    /// takes it.
    async fn earlier_attempts_withhold(
        &mut self,
        entry: &JournalEntry,
        claim: &ClaimView,
        earlier: Vec<JournalEntry>,
    ) -> Result<bool> {
        let mut doubtful = match self.pending_beside(entry, claim, earlier).await {
            Ok((pending, other_apps)) => [pending, other_apps].concat(),
            Err(PaykitError::Refused(Refusal::AlreadyPaid)) => return Ok(true),
            Err(error) => {
                unless_stop(error)?;
                return Ok(true);
            }
        };
        doubtful.extend(
            claim
                .attempts
                .iter()
                .filter(|earlier| earlier.outcome == Outcome::Unknown)
                .map(|earlier| AttemptId::from_bytes(earlier.attempt_id)),
        );
        // A doubt the user confirmed when the attempt was opened doesn't stop its repeat,
        // which finishes that same payment; one found since was never shown to the user, and
        // an automatic payment confirms none (Paykit spec 7.1, No automatic payment of
        // doubtful claims).
        let confirmed = &entry.staged_doubt_confirmed;
        Ok(doubtful
            .iter()
            .any(|attempt| !confirmed.contains(&attempt.to_text())))
    }

    /// Whether what this app knows, with no read, withholds a repeat of `entry`'s handoff,
    /// asked before the reads of its pass and at each judgment after them
    /// ([`Paykit::judge_handoff`]): the obligation was seen paid; the handoff was made before a
    /// provider loss (Paykit spec 7.3); a record the payment goes by is divergent, or paused
    /// since it was seen so, as a repeat is an automatic payment whoever started the attempt
    /// (Paykit spec 6); or the request has ended, by a stop this app keeps for it or by its
    /// record as held (Paykit spec 8.1, 8.2); or the payee withdrew the Private Payment List it
    /// pays ([`Paykit::list_withdrawn`], which says what `payee_generation` is). An end never
    /// comes undone, so it needs no fresher copy, and a withdrawal counts once this app holds
    /// it. A payment without a request has nothing else a payee cancels.
    async fn repeat_withheld(
        &self,
        entry: &JournalEntry,
        payee_generation: Option<u64>,
    ) -> Result<bool> {
        if self.obligation_seen_paid(&entry.obligation).await?
            || self.handed_off_before_loss(entry).await?
            || self.divergent_withholds(entry).await?
            || self.list_withdrawn(entry, payee_generation).await?
        {
            return Ok(true);
        }
        let Some(target) = entry.request_record()?.map(ActivityTarget::payer) else {
            return Ok(false);
        };
        if self.kept_stop(&target).await? {
            return Ok(true);
        }
        Ok(match self.request_as_read(&target).await? {
            Fresh::Held(record) => payment_ended(&record, None) || notes_period_of(entry, &record)?,
            Fresh::Missing | Fresh::Unreadable => false,
        })
    }

    /// Whether `fresh`, `entry`'s request record as last read ([`Paykit::fresh_request`]),
    /// withholds an automatic payment of it, in the judgment of any automatic handoff
    /// ([`Paykit::judge_handoff`]): the record shows the request paid,
    /// cancelled or rejected, or, for an attempt the user did not start, the user stopped the
    /// request and no record shows it yet ([`Paykit::user_stopped`]), or it holds `manual_only`
    /// or may be an old request come again after a restore or a `missed` item
    /// ([`Paykit::left_to_the_user`]); the request is held after either until the user
    /// confirms it (Paykit spec 7.2); or the record, or the list's record, is divergent or
    /// paused since it was seen so (Paykit spec 6, 8.1, 8.3).
    async fn fresh_record_withholds(
        &self,
        entry: &JournalEntry,
        target: &ActivityTarget,
        fresh: &ActivityRecord,
    ) -> Result<bool> {
        let mut reads = crate::hold::HoldReads::default();
        let key = self.activity_key(target)?;
        Ok(fresh.shows_paid()
            || cancelled(fresh)
            || rejected(fresh)
            || (!entry.user_started
                && (fresh.manual_only
                    || self.user_stopped(target, Some(fresh)).await?
                    || self.left_to_the_user_with(&mut reads, fresh).await?))
            || self.held_with(&mut reads, &key, fresh).await?
            || self.divergent_withholds(entry).await?)
    }

    /// Whether `entry`'s request record, a Billing Period's period record, or the
    /// `payment_lists` record of the list its destination came from, blocks an automatic
    /// payment ([`crate::divergent::Pause`]): a divergent request record pauses every period
    /// of the request, and a period record its own (Paykit spec 6, 8.2). A doubtful list record
    /// blocks an attempt the user did not start, as at its selection (Dispatch spec 10.3
    /// check 2, 12.2).
    async fn divergent_withholds(&self, entry: &JournalEntry) -> Result<bool> {
        if !entry.user_started {
            if let Some(list) = self.destination_list(entry)? {
                let held = self.app.shared_record(&list).await?;
                if held.is_some_and(|held| held.doubtful) {
                    return Ok(true);
                }
            }
        }
        self.divergent_pauses(entry, crate::divergent::Pause::blocks_automatic)
            .await
    }

    /// The key of the `payment_lists` record of the list `entry`'s destination came from.
    fn destination_list(&self, entry: &JournalEntry) -> Result<Option<[u8; 32]>> {
        if entry.destination.source()? != DestinationSource::List {
            return Ok(None);
        }
        let target = list_target(&entry.payee, &entry.destination.app_id);
        Ok(Some(self.app.record_key(&target)?))
    }

    /// The keys of the records whose divergence pauses `entry`'s payment: its request's, a
    /// Billing Period's own, and that of the list its destination came from.
    fn records_that_pause(&self, entry: &JournalEntry) -> Result<Vec<[u8; 32]>> {
        let mut records = Vec::new();
        if let Some(natural) = entry.request_record()? {
            records.push(self.activity_key(&ActivityTarget::payer(natural))?);
        }
        if entry.period()?.is_some() {
            records.push(self.activity_key(&ActivityTarget::payer(entry.natural_key.clone()))?);
        }
        records.extend(self.destination_list(entry)?);
        Ok(records)
    }

    async fn divergent_pauses(
        &self,
        entry: &JournalEntry,
        rule: fn(crate::divergent::Pause) -> bool,
    ) -> Result<bool> {
        for record in self.records_that_pause(entry)? {
            if rule(self.pause_seen(&record).await?) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the subscription's record at `parent` or `entry`'s own period record withholds
    /// an automatic payment of `period`, judged on the copies held, with no read (Paykit spec
    /// 8.2, 8.3).
    async fn period_withheld(
        &self,
        entry: &JournalEntry,
        parent: &ActivityTarget,
        period: PeriodRef,
        crossing_payee: Option<[u8; 32]>,
    ) -> Result<bool> {
        let own = ActivityTarget::payer(entry.natural_key.clone());
        let funding = entry
            .allowance
            .as_ref()
            .map(crate::executor::JournalAllowance::id)
            .transpose()?;
        Ok(self
            .automatic_period_withheld(parent, period, true, funding.as_ref(), crossing_payee)
            .await?
            || self
                .automatic_period_withheld(&own, period, false, funding.as_ref(), None)
                .await?
            || self.divergent_withholds(entry).await?)
    }

    /// The final payment check, on every path that reaches the payment method's call, a first
    /// handoff and a repeat at a resume or a recovery, judged again by the fence just before
    /// the call (Paykit spec 4, 7.2). In order:
    ///
    /// 1. a Dispatch lookup kept for the payee whose answer has come is taken, so a late
    ///    answer that removes the destination's app is acted on (Dispatch spec 4.3), and one
    ///    the client refuses, such as an equivocation, stops the payment
    ///    ([`FinalCheck::Refused`], Dispatch wire 3.3); a public endpoint's records are read
    ///    again when they are due;
    /// 2. the one pass of the payer's own records ([`Paykit::read_for_handoff`]), after every
    ///    wait on another server, and their judgment on what it left held
    ///    ([`Paykit::judge_handoff`]; Paykit spec 8.1, 8.3, 14): a record that withholds the
    ///    payment, can't be read or isn't there holds it ([`FinalCheck::Hold`]);
    /// 3. the destination, against the payee's `identity.json` that 1 gives: its carrier
    ///    carries it and hasn't expired, and its app is current, not removed, with the
    ///    certificate the carrier came with;
    /// 4. the payee's copy may still be acted on: read in the last 10 minutes for a
    ///    request's or a list's endpoint, by the Dispatch's rules for a public endpoint;
    /// 5. the own `identity.json` is confirmed in the last 60 s, and lists this app at the
    ///    attempt's service and generation;
    /// 6. the obligation's payment deadline hasn't passed by the device clock or the highest
    ///    service time verified; for a repeat, the method's idempotency retention hasn't
    ///    ended, the Allowance it was reserved under hasn't expired, and the repeat can
    ///    complete before its attempt is orphaned ([`FinalCheck::Lapsed`]); for a first
    ///    handoff, the attempt is within its pre-handoff budget, counted from the attempt's
    ///    answer or from the renewal of its view after a wait, and the Allowance it was
    ///    reserved under hasn't expired;
    /// 7. the app may still make the attempt: no alarm or pause raised meanwhile,
    ///    for an automatic payment the clocks within the tolerance, and its certificate
    ///    holds `paykit_pay`, so an app a renewal reduced moves no money on any path, a repeat at a
    ///    resume or a recovery included ([`FinalCheck::Hold`]: nothing is paid, the attempt
    ///    stays open for an app that holds it).
    ///
    /// Checks 3 to 7 run on the clock with no await ([`Paykit::final_gates`]). A first
    /// handoff's call follows the journal write of `Paying`; after it, and for a repeat after
    /// this check, the fence ([`Paykit::payment_fence`]) makes the judgment of 2 and the
    /// checks 3 to 7 again, with no request, and no await after the last of them before the
    /// call. Anything but [`FinalCheck::Pay`]: nothing is paid. A first handoff held only
    /// because a copy passed its 10 minutes during the pay ([`FinalCheck::AgedCopy`]) runs the
    /// pay gate and these checks once more, which read it again ([`Paykit::handoff`]); any
    /// other hold stays for a resume.
    /// Returns the payee's copy the checks judged, for the fence.
    pub(crate) async fn final_payment_check(
        &mut self,
        entry: &mut JournalEntry,
        payee: PeerIdentity,
        by: Initiator,
        confirmed: Option<Confirmation>,
        kind: Handoff,
    ) -> Result<(FinalCheck, PeerIdentity)> {
        let answered = match self.take_kept_lookup(&entry.payee).await? {
            Ok(answered) => answered,
            Err(refusal) => return Ok((FinalCheck::Refused(refusal), payee)),
        };
        let public = entry.destination.source()? == DestinationSource::Public;
        let now = self.now();
        // Paid only while the payee app records kept still use the record selected, judged
        // at this check (Paykit spec 4): otherwise the record is read again.
        let still_used = match entry.kept_carrier(&self.identity())? {
            Carrier::Record(record) => self.seen_still_uses(&entry.payee, &record).await?,
            _ => true,
        };
        let recheck_records = public
            && (answered.is_some()
                || !still_used
                || !self
                    .last_public_read
                    .as_ref()
                    .is_some_and(|read| read.current(&payee, now))
                || !payee_copy_usable(now, &payee, Need::DispatchCopy, by, confirmed));
        let mut payee = answered.unwrap_or(payee);
        if recheck_records {
            // A record it reads again tightens the entry's read limits, committed with the
            // records seen that the read keeps.
            let carrier = entry.kept_carrier(&self.identity())?;
            let checked =
                Box::pin(self.check_destination(entry, &carrier, by, confirmed, false)).await?;
            match checked {
                Ok(checked) => payee = checked,
                // A selected endpoint the record no longer carries, or one expired, refuses a
                // first handoff, which submitted nothing: its attempt is written `failed`
                // (Paykit spec 7.2, 8.4). A wait on the payee's identity, and a repeat, hold.
                Err(refusal @ Refusal::Destination(_)) if matches!(kind, Handoff::First { .. }) => {
                    return Ok((FinalCheck::Refused(refusal), payee))
                }
                Err(_) => return Ok((FinalCheck::Hold, payee)),
            }
        }
        // Nothing the pass answers is kept between two checks: each makes its own pass, so a
        // handoff that stopped, or an app closed before `Paying` was saved, reads it all again.
        if let Some(stop) = on_heap(|| self.read_for_handoff(entry, by, kind)).await? {
            return Ok((stop, payee));
        }
        if let Some(stop) = on_heap(|| self.judge_handoff(entry, &payee, by, kind)).await? {
            return Ok((stop, payee));
        }
        let check = self.final_gates(entry, &payee, by, confirmed, kind)?;
        Ok((check, payee))
    }

    /// Whether the identity has lost a provider: an upload can then conflict with a record and
    /// leave its version as it is, so only a read shows it divergent (Paykit spec 6, Divergent
    /// records; Dispatch spec 12.6).
    pub(crate) fn lost_a_provider(&self) -> bool {
        self.app.own_identity().body().recovery_from.is_some()
    }

    /// Read each record of `entry`'s Billing Period that `writes`, its attempt's batch, writes
    /// over, for an identity that has lost a provider ([`Paykit::lost_a_provider`]). The
    /// attempt's write ends a divergence at the Dispatch, and no condition of the batch finds
    /// one, so an attempt over one this read is the first to show is refused before it is
    /// written, and the record stays paused for the user (Paykit spec 6, Divergent records).
    ///
    /// # Errors
    ///
    /// [`Refusal::Divergent`], and a read that fails: nothing of the attempt is written.
    async fn read_period_before_attempt(
        &mut self,
        entry: &JournalEntry,
        writes: &[(Vec<Condition>, OpKind)],
        by: Initiator,
    ) -> Result<()> {
        let subscription = entry.request_record()?.ok_or_else(PaykitError::corrupt)?;
        for natural in [subscription, entry.natural_key.clone()] {
            let target = ActivityTarget::payer(natural);
            let record = [self.activity_key(&target)?];
            let written_over = |(_, op): &(Vec<Condition>, OpKind)| {
                matches!(op, OpKind::RecordPut(put)
                    if [put.key] == record && !put.expected_version.is_none())
            };
            if !writes.iter().any(written_over) {
                continue;
            }
            let read = on_heap(|| self.current_period_activity(&target, None)).await;
            on_heap(|| self.refuse_payment_over(&record, by)).await?;
            read?;
        }
        Ok(())
    }

    /// Read the `payment_lists` record at `key` that an attempt to a single-use endpoint of
    /// `list`, selected at `version`, writes over to mark the endpoint used, for an identity
    /// that has lost a provider: as [`Paykit::read_period_before_attempt`] does a Billing
    /// Period's records. An endpoint of a list the Dispatch no longer holds as selected, such
    /// as one used or withdrawn since, isn't paid (Paykit spec 8.4).
    ///
    /// # Errors
    ///
    /// [`Refusal::Divergent`]; [`PaykitError::Conflict`] for another list, or none, there now;
    /// a read that fails. Nothing of the attempt is written.
    async fn read_list_before_attempt(
        &mut self,
        key: [u8; 32],
        list: &PaymentListRecord,
        version: RecordVersion,
        by: Initiator,
    ) -> Result<()> {
        let target = list_target(&list.payee, &list.app_id);
        let read = on_heap(|| self.app.read_record_fresh(&target)).await?;
        let records = [key];
        on_heap(|| self.refuse_payment_over(&records, by)).await?;
        match read {
            RecordRead::Fresh(_) if self.holds_list_as_read(&key, list, version).await? => {
                return Ok(())
            }
            RecordRead::Kept { reason, .. } => {
                if let Some(error) = crate::requests::unread(&reason) {
                    return Err(error);
                }
            }
            _ => {}
        }
        Err(PaykitError::Conflict(
            "Paykit spec 7.2: the payee's list changed while planning its payment".into(),
        ))
    }

    /// The one pass of the payer's own records before a handoff of `entry` (Paykit spec 14,
    /// "Payment checks"): each that applies is read from the Dispatch once, freshly, all of them
    /// at the same time ([`pubky_dispatch_client::app::App::read_at_once`]), after the
    /// attempt's batch and any wait have ended and, for a first handoff, before `Paying` is
    /// journaled, so a handoff the pass holds is known not started. `None` once the copies
    /// this app holds are what the Dispatch holds, for [`Paykit::judge_handoff`];
    /// [`FinalCheck::Hold`] when a record can't be read, isn't there, was deleted, or shows
    /// anything but the Dispatch's current write, but [`FinalCheck::Lapsed`] for a repeat whose
    /// request's records are so ([`withheld`]); [`FinalCheck::Refused`] for a wait that ended,
    /// and [`FinalCheck::Held`] for one a record holds.
    ///
    /// - An automatic handoff, a repeat included, reads the Allowance it was reserved under
    ///   ([`Paykit::judge_allowance_read`]), the deny list, and the request record and the
    ///   block floor of a one-time request, whose answer is at no earlier position than the
    ///   deny list's ([`Paykit::floor_read_since`]), or a Billing Period's subscription and
    ///   period records.
    /// - A payment by hand reads a Billing Period's two records, and the deny list when its
    ///   copy is too old (Paykit spec 8.1, "How fresh the deny list is"). A one-time request's
    ///   record is the one its attempt's batch was conditioned on, and is read only for an
    ///   identity that has lost a provider ([`Paykit::lost_a_provider`]).
    /// - A first handoff that ends a wait reads its records with the rest of the wait's
    ///   judgment ([`Paykit::wait_ended`]).
    ///
    /// An automatic handoff to a payee whose message waits to be judged is held before those
    /// reads ([`Paykit::unjudged_message`]): none of them judges such a message.
    ///
    /// Every answer is taken, and any one of them that fails or withholds the payment holds it,
    /// whatever the others show: the first of them in the order above says how. By hand the deny
    /// list is judged last.
    ///
    /// A block, a cancellation, a rejection, an end or a raise of the floor that another own
    /// app applies after its read is too late for this payment (Paykit spec 14).
    ///
    /// A divergence of a record it goes by, the Allowance's and its ledger's included, is kept
    /// before the reads and after them, however they end: no newer view clears one seen before
    /// the user confirms it (Paykit spec 6, Divergent records).
    ///
    /// # Errors
    ///
    /// By hand, a read that fails; a wallet-wide stop; a store failure.
    async fn read_for_handoff(
        &mut self,
        entry: &JournalEntry,
        by: Initiator,
        kind: Handoff,
    ) -> Result<Option<FinalCheck>> {
        let reads_records = by == Initiator::Automatic
            || WaitClaim::renewed(kind).is_some()
            || entry.billing_period.is_some()
            || self.lost_a_provider();
        let mut records = self.allowance_records(entry)?;
        if reads_records {
            records.extend(self.records_that_pause(entry)?);
        }
        on_heap(|| self.pauses_at(&records)).await?;
        // Behind `dyn`: the reads nest deep, and the compiler limits how deep a future it
        // checks for `Send` may be.
        let read: BoxFuture<'_, Result<Option<FinalCheck>>> =
            on_heap(|| self.records_read_for_handoff(entry, by, kind, reads_records));
        let read = read.await;
        let kept = on_heap(|| self.pauses_at(&records)).await;
        let stop = read?;
        kept?;
        Ok(stop)
    }

    /// The reads of [`Paykit::read_for_handoff`], which keeps what they show divergent.
    /// `reads_records` where the payment's own records are read.
    async fn records_read_for_handoff(
        &mut self,
        entry: &JournalEntry,
        by: Initiator,
        kind: Handoff,
        reads_records: bool,
    ) -> Result<Option<FinalCheck>> {
        const HOLD: Option<FinalCheck> = Some(FinalCheck::Hold);
        let automatic = by == Initiator::Automatic;
        let renewed = WaitClaim::renewed(kind);
        if let Some(claim) = &renewed {
            // The payee's copy verified for the handoff judges the wait again after the reads
            // ([`Paykit::judge_handoff`]).
            match on_heap(|| self.wait_ended(entry, claim, None)).await? {
                Some(WaitStop::Ended(refusal)) => return Ok(Some(FinalCheck::Refused(refusal))),
                Some(WaitStop::Held(refusal)) => return Ok(Some(FinalCheck::Held(refusal))),
                None => {}
            }
        }
        let mut targets = Vec::new();
        let mut reads_allowance = false;
        if automatic {
            if self.unjudged_message(&entry.payee).await?.is_some() {
                return Ok(Some(withheld(kind)));
            }
            if let Some(allowance) = self.allowance_to_read(entry, kind)? {
                targets.push(allowance);
                reads_allowance = true;
            } else {
                let held = on_heap(|| self.judge_allowance_read(entry, kind, None)).await;
                if let Some(stop) = allowance_stop(kind, held)? {
                    return Ok(Some(stop));
                }
            }
        }
        // What is known of each before it is asked for: a period's record whose copy ends the
        // payment, or can't be judged, isn't read.
        let mut periods = Vec::new();
        let mut request = None;
        match entry.request_record()?.map(ActivityTarget::payer) {
            Some(parent) if renewed.is_none() && entry.billing_period.is_some() => {
                let own = ActivityTarget::payer(entry.natural_key.clone());
                for (record, crossing) in [(parent, crossing_payee(entry, kind)), (own, None)] {
                    let held = self.period_ended_as_held(&record, crossing).await;
                    // A wallet-wide stop is told at once, with nothing asked for, and before the
                    // copy of the lists is marked as behind: nothing would read them then.
                    if let Some(stop) = held.as_ref().err().filter(|error| stops_resume(error)) {
                        return Err(stop.clone());
                    }
                    if matches!(held, Ok(None)) {
                        targets.push(record.record_target());
                    }
                    periods.push((record, held));
                }
            }
            Some(record) if renewed.is_none() && reads_records => {
                targets.push(record.record_target());
                request = Some(record);
            }
            _ => {}
        }
        let reads_floor = automatic && pays_one_time_request(entry);
        if reads_floor {
            targets.push(on_heap(|| self.before_floor_read()).await?);
        }
        let reads_lists = automatic || self.deny_copy_for_user(&entry.payee).await?.is_none();
        let lists_refused = match reads_lists {
            // A stop the floor's answer tells of drops the deny list that came beside it, which
            // may show a new block.
            true => self.before_deny_list(reads_floor).await.err(),
            false => None,
        };
        if let Some(stop) = lists_refused.as_ref().filter(|error| stops_resume(error)) {
            return Err(stop.clone());
        }

        // A read that fails holds an automatic payment, and is told to the user of any other.
        let unread = |error: PaykitError| match automatic {
            true => unless_stop(error).map(|()| HOLD),
            false => Err(error),
        };
        let asks_lists = reads_lists && lists_refused.is_none();
        let answers = match targets.is_empty() && !asks_lists {
            true => Ok(Default::default()),
            false => on_heap(|| self.app.read_at_once(&targets, asks_lists)).await,
        };
        let (mut reads, lists) = match answers {
            Ok(answers) => answers,
            Err(error) => return unread(error.into()),
        };

        // The floor's answer is kept before the lists' is: an unblock those show has this app
        // raise the floor itself. Its only errors are wallet-wide stops, told before anything of
        // the other answers is kept.
        let floor = match reads_floor {
            true => {
                let read = reads.pop().ok_or_else(PaykitError::corrupt)?;
                on_heap(|| self.take_floor_read(read.map_err(Into::into))).await?
            }
            false => None,
        };
        let mut reads = reads
            .into_iter()
            .map(|read| read.map(|(read, _)| read).map_err(PaykitError::from));
        let mut next = || reads.next().unwrap_or_else(|| Err(PaykitError::corrupt()));
        let by_allowance = if reads_allowance {
            let read = Some(next());
            let held = on_heap(|| self.judge_allowance_read(entry, kind, read)).await;
            allowance_stop(kind, held)
        } else {
            Ok(None)
        };
        let mut deny_list_at = None;
        let by_lists = match (lists_refused, lists) {
            (Some(error), _) => Err(error),
            (None, Some(answer)) => {
                let taken = on_heap(|| self.take_deny_list(answer)).await;
                taken.map(|(_, head)| {
                    deny_list_at = head;
                    None
                })
            }
            (None, None) => Ok(None),
        };
        // Whether each record is there and can be judged.
        let mut shown = Vec::new();
        for (record, held) in periods {
            shown.push(match held {
                Ok(None) => self.period_shown_for_handoff(&record, next()),
                Ok(Some(_)) => Ok(true),
                Err(PaykitError::Refused(_)) => Ok(false),
                Err(error) => Err(error),
            });
        }
        if let Some(record) = request {
            shown.push(match next() {
                Ok(read) => self
                    .request_shown(&record, read)
                    .await
                    .map(|shown| matches!(shown, Fresh::Held(_))),
                Err(error) => Err(error),
            });
        }
        let mut judged: Vec<_> = shown
            .into_iter()
            .map(|shown| shown.map(|shown| (!shown).then(|| withheld(kind))))
            .collect();
        judged.insert(if automatic { 0 } else { judged.len() }, by_lists);
        let mut judged: Vec<_> = std::iter::once(by_allowance)
            .chain(judged.into_iter().map(|judged| judged.or_else(unread)))
            .collect();
        // A wallet-wide stop in any of them goes before what holds this payment in another.
        let stops = |judged: &Result<_>| matches!(judged, Err(error) if stops_resume(error));
        if let Some(at) = judged.iter().position(stops) {
            return judged.swap_remove(at);
        }
        for judged in judged {
            if let Some(stop) = judged? {
                return Ok(Some(stop));
            }
        }
        // By hand: the copy may have got too old while the records were read.
        let copy_waited = !reads_lists && !targets.is_empty();
        if copy_waited && self.deny_copy_for_user(&entry.payee).await?.is_none() {
            self.deny_list_now().await?;
        }
        if !reads_floor {
            return Ok(None);
        }
        let current = on_heap(|| self.floor_read_since(floor, deny_list_at)).await?;
        Ok(if current { None } else { HOLD })
    }

    /// Judge a handoff of `entry` by its initiator's rules on what this app holds, `payee`, the
    /// copy of the payee's `identity.json` verified for it, included, with no request (Paykit
    /// spec 6, 7.2 step 1, 8.1, 8.3): right after the pass of reads
    /// ([`Paykit::read_for_handoff`]), and again once `Paying` is journaled. User consent
    /// authorizes only the selected first handoff. `None` lets it go; [`FinalCheck::Hold`]
    /// holds it, and [`FinalCheck::Lapsed`] a repeat that its request withholds
    /// ([`Paykit::repeat_withheld`], [`withheld`]); [`FinalCheck::AgedCopy`] holds a payment by
    /// hand whose deny copy is too old by now; [`FinalCheck::Refused`] stops a handoff that ends
    /// a wait for good.
    async fn judge_handoff(
        &self,
        entry: &JournalEntry,
        payee: &PeerIdentity,
        by: Initiator,
        kind: Handoff,
    ) -> Result<Option<FinalCheck>> {
        const HOLD: Option<FinalCheck> = Some(FinalCheck::Hold);
        let payee_generation = Some(payee.doc.generation());
        // A handoff that ends a wait goes on a renewed view: a rejection or cancellation the
        // record holds or the app keeps stops it, and no payee stop crosses it (Paykit spec
        // 7.2 step 1, 8.1 "Messages that cross"). Its records are judged with the wait.
        let renewed = WaitClaim::renewed(kind);
        if let Some(claim) = &renewed {
            match self
                .wait_ended_as_read(entry, claim, payee_generation)
                .await?
            {
                Some(WaitStop::Ended(refusal)) => return Ok(Some(FinalCheck::Refused(refusal))),
                Some(WaitStop::Held(_)) => return Ok(HOLD),
                None => {}
            }
        }
        if matches!(kind, Handoff::Repeat { .. })
            && self.repeat_withheld(entry, payee_generation).await?
        {
            return Ok(Some(withheld(kind)));
        }
        if self.payment_base_changed(entry).await? {
            return Ok(HOLD);
        }
        if entry.billing_period.is_some() && renewed.is_none() {
            let parent =
                ActivityTarget::payer(entry.request_record()?.ok_or_else(PaykitError::corrupt)?);
            let own = ActivityTarget::payer(entry.natural_key.clone());
            for (record, crossing) in [(&parent, crossing_payee(entry, kind)), (&own, None)] {
                match self.held_period_activity(record).await {
                    // The request's record may note the period as paid (Paykit spec 6.1).
                    Ok(Some(record))
                        if !payment_ended(&record, crossing)
                            && !notes_period_of(entry, &record)? => {}
                    Ok(_) | Err(PaykitError::Refused(_)) => return Ok(Some(withheld(kind))),
                    Err(error) => return Err(error),
                }
            }
        }
        if by == Initiator::Automatic {
            return self.judge_automatic_handoff(entry, kind).await;
        }
        // An already accepted first attempt may finish across the seller's cancellation.
        // An unreadable or missing request record still holds it (Paykit spec 6, 8.1).
        // What the record holds stops it as for a Billing Period: paid, rejected, or
        // cancelled by anyone but the payee whose stop crosses a first handoff.
        if pays_one_time_request(entry) && renewed.is_none() {
            let target = ActivityTarget::payer(entry.natural_key.clone());
            match self.request_as_read(&target).await? {
                Fresh::Held(record) if !payment_ended(&record, crossing_payee(entry, kind)) => {}
                _ => return Ok(HOLD),
            }
        }
        if self
            .divergent_pauses(entry, crate::divergent::Pause::blocks_by_hand)
            .await?
        {
            return Ok(HOLD);
        }
        // A copy that turned too old since the pass is read again from `Attempted` (Paykit
        // spec 8.1; 14, "Payment checks").
        let Some(denied) = self.deny_copy_for_user(&entry.payee).await? else {
            return Ok(Some(FinalCheck::AgedCopy));
        };
        let confirmed = matches!(
            kind,
            Handoff::First {
                blocked_confirmed: true,
                ..
            }
        );
        Ok((denied && !confirmed).then_some(FinalCheck::Hold))
    }

    /// The part of [`Paykit::judge_handoff`] for an automatic handoff, a repeat included
    /// whoever started its attempt. It is held for a payment a confirmed resume counted
    /// spent, for an Allowance that withholds it, for a blocked payee, this app's own block or
    /// unblock counting at once (Paykit spec 8.1), for an obligation a provider loss left in
    /// doubt, whatever the user stated, but for a later period of a subscription confirmed
    /// after the loss (Paykit spec 7.3, Consent to one attempt), and for what the request's
    /// records and the block floor withhold (Paykit spec 8.1, 8.2, 8.3; `crate::floor`).
    async fn judge_automatic_handoff(
        &self,
        entry: &JournalEntry,
        kind: Handoff,
    ) -> Result<Option<FinalCheck>> {
        const HOLD: Option<FinalCheck> = Some(FinalCheck::Hold);
        let records_withhold = match entry.request_record()?.map(ActivityTarget::payer) {
            None => false,
            Some(target) => match entry.period()?.filter(|_| !entry.user_started) {
                Some(period) => {
                    self.period_withheld(entry, &target, period, crossing_payee(entry, kind))
                        .await?
                }
                None => self.request_withheld(entry, &target, kind).await?,
            },
        };
        // A repeat they withhold may have paid, whatever else holds it too.
        if records_withhold && matches!(kind, Handoff::Repeat { .. }) {
            return Ok(Some(withheld(kind)));
        }
        if self.counted_by_a_resume(entry).await? {
            return Ok(HOLD);
        }
        if let Some(stop) = allowance_stop(kind, self.allowance_withholds(entry, kind).await)? {
            return Ok(Some(stop));
        }
        if self.denied_as_last_read(&entry.payee).await? || self.automatic_loss_held(entry).await? {
            return Ok(HOLD);
        }
        Ok(records_withhold.then_some(FinalCheck::Hold))
    }

    /// Whether the request record at `target`, as this app holds it, or the block floor
    /// withholds an automatic handoff of `entry`: the record isn't there or doesn't read as
    /// the request, names another Allowance than the one the attempt was reserved under, or
    /// withholds it ([`Paykit::fresh_record_withholds`]); or the floor holds the request
    /// ([`Paykit::floor_holds`]).
    async fn request_withheld(
        &self,
        entry: &JournalEntry,
        target: &ActivityTarget,
        kind: Handoff,
    ) -> Result<bool> {
        let Fresh::Held(record) = self.request_as_read(target).await? else {
            return Ok(true);
        };
        let allowance = entry
            .allowance
            .as_ref()
            .map(crate::executor::JournalAllowance::id)
            .transpose()?;
        let hand_repeat =
            entry.user_started && allowance.is_none() && matches!(kind, Handoff::Repeat { .. });
        if !hand_repeat && record.allowance_id != allowance
            || self.fresh_record_withholds(entry, target, &record).await?
        {
            return Ok(true);
        }
        match crate::requests::request_of(&record) {
            Some((stored, _)) => self.floor_holds(stored).await,
            None => Ok(true),
        }
    }

    /// Whether `entry`'s attempt, which waits before its handoff, can no longer end in one
    /// (Paykit spec 7.2 step 1, "Waiting before the handoff"), judged on what is read again
    /// now, never on a copy held. [`WaitStop::Ended`] once the obligation is known paid, by
    /// this app's journal or a payment it saw made, or the claim shows another attempt `done`
    /// (Paykit spec 7.1), the
    /// method's longest time no longer fits before the attempt's orphan age, its payment
    /// deadline has passed by the device clock or the highest service time verified, the
    /// payee withdrew the Private Payment List it pays ([`Paykit::list_withdrawn`]), its
    /// Allowance has ended or expired, an automatic Billing Period's automatic window has
    /// passed, or the request record or the payment's own record, read again, holds a
    /// payment, a rejection, a cancellation or, for an attempt the user did not start,
    /// `manual_only`, or the app keeps a cancellation of the request or, for an attempt the
    /// user did not start, the user's answer to it not recorded yet (Paykit spec 8.1, 8.2,
    /// 8.3). Every stop that ends the wait is judged before a hold is returned.
    /// [`WaitStop::Held`] while a record isn't there or doesn't read, or a hold placed after a
    /// restore or a `missed` item holds the request and the user hasn't confirmed it since:
    /// nothing is paid, and the attempt may stay open for that.
    ///
    /// Each record is read once here, and the round's other checks take this judgment for
    /// it ([`Paykit::read_for_handoff`]), so that nothing read is left unjudged.
    /// `payee_generation` is as [`Paykit::list_withdrawn`] takes it.
    pub(crate) async fn wait_ended(
        &mut self,
        entry: &JournalEntry,
        claim: &WaitClaim<'_>,
        payee_generation: Option<u64>,
    ) -> Result<Option<WaitStop>> {
        if let Some(refusal) = self.wait_over(entry, claim, payee_generation).await? {
            return Ok(Some(WaitStop::Ended(refusal)));
        }
        let mut judged = self.wait_records(entry).await?;
        for target in wait_targets(entry)? {
            // A Billing Period's records are read as its payments check them, bound to the
            // subscription and its period (Paykit spec 8.2).
            let read = if entry.billing_period.is_some() {
                on_heap(|| self.current_period_activity(&target, None)).await
            } else {
                on_heap(|| self.fresh_request(&target))
                    .await
                    .map(Fresh::held)
            };
            let stop = self.judge_wait_record(entry, &target, read, &mut judged);
            if let Some(refusal) = stop.await? {
                return Ok(Some(WaitStop::Ended(refusal)));
            }
        }
        Ok(judged.held.map(WaitStop::Held))
    }

    /// [`Paykit::wait_ended`] at a resume, on the claim's `view` just read at `read_at`, for the
    /// attempt opened at `opened`, with its `orphan_after`. A divergence the copies held show is
    /// kept before the reads and after them, as at a handoff ([`Paykit::read_for_handoff`]).
    async fn wait_ended_at_resume(
        &mut self,
        entry: &JournalEntry,
        view: &ClaimView,
        opened: (u64, u64),
        read_at: (u64, web_time::Instant),
    ) -> Result<Option<WaitStop>> {
        let earlier = self.journal_for_obligation(&entry.obligation).await?;
        let judged = WaitClaim {
            read: Some((view, &earlier)),
            opened_at_ms: opened.0,
            orphan_after_s: opened.1,
            read_at,
        };
        let records = self.records_that_pause(entry)?;
        on_heap(|| self.pauses_at(&records)).await?;
        let generation = self.payee_generation_held(entry).await?;
        let ended = on_heap(|| self.wait_ended(entry, &judged, generation)).await;
        on_heap(|| self.pauses_at(&records)).await?;
        ended
    }

    /// [`Paykit::wait_ended`], judged on the records as its reads left them held, with no
    /// request.
    async fn wait_ended_as_read(
        &self,
        entry: &JournalEntry,
        claim: &WaitClaim<'_>,
        payee_generation: Option<u64>,
    ) -> Result<Option<WaitStop>> {
        if let Some(refusal) = self.wait_over(entry, claim, payee_generation).await? {
            return Ok(Some(WaitStop::Ended(refusal)));
        }
        let mut judged = self.wait_records(entry).await?;
        for target in wait_targets(entry)? {
            let read = if entry.billing_period.is_some() {
                self.held_period_activity(&target).await
            } else {
                self.request_as_read(&target).await.map(Fresh::held)
            };
            let stop = self.judge_wait_record(entry, &target, read, &mut judged);
            if let Some(refusal) = stop.await? {
                return Ok(Some(WaitStop::Ended(refusal)));
            }
        }
        Ok(judged.held.map(WaitStop::Held))
    }

    /// What ends the wait of `entry`'s attempt before its records are looked at
    /// ([`Paykit::wait_ended`]), judged with no request. `payee_generation` is as
    /// [`Paykit::list_withdrawn`] takes it.
    async fn wait_over(
        &self,
        entry: &JournalEntry,
        claim: &WaitClaim<'_>,
        payee_generation: Option<u64>,
    ) -> Result<Option<Refusal>> {
        let ended = |refusal| Ok(Some(refusal));
        let paid = claim.read.is_some_and(|(view, earlier)| {
            view.attempts.iter().any(|a| a.outcome == Outcome::Done) || paid_beside(earlier, entry)
        });
        if paid || self.obligation_seen_paid(&entry.obligation).await? {
            return ended(Refusal::AlreadyPaid);
        }
        let now = self.now();
        let longest_completion_ms = self.rail.declaration().longest_completion_ms;
        if !self.repeat_completes_before_orphaned(
            now,
            claim.read_at,
            claim.opened_at_ms,
            claim.orphan_after_s,
            longest_completion_ms,
        ) {
            return ended(Refusal::HeldForUser(
                crate::HeldForUserReason::AttemptCheck(PAST_HANDOFF_WINDOW),
            ));
        }
        self.wait_over_here(entry, payee_generation).await
    }

    /// [`Paykit::wait_over`] without the claim: what this app holds alone.
    async fn wait_over_here(
        &self,
        entry: &JournalEntry,
        payee_generation: Option<u64>,
    ) -> Result<Option<Refusal>> {
        let ended = |refusal| Ok(Some(refusal));
        let now = self.now();
        if self.payment_deadline_passed(self.payment_deadline(entry)?, now) {
            return ended(Refusal::DeadlinePassed);
        }
        // The signed destination kept with the attempt, judged with no read by both clocks,
        // as the handoff judges it: one past its expiry is never paid (Paykit spec 7.2).
        let clocks = crate::destination::Clocks {
            device: now,
            service: self.service_time(),
        };
        if let Err(why) = crate::destination::carries_under(
            &entry.payee,
            &entry.destination,
            &entry.kept_carrier(&self.identity())?,
            entry.read_limits,
            entry.request_hash()?.as_ref(),
            None,
            clocks,
        ) {
            return ended(Refusal::Destination(why));
        }
        if self.list_withdrawn(entry, payee_generation).await? {
            return ended(Refusal::Destination(
                "Paykit spec 8.4: the payee withdrew its Private Payment List".into(),
            ));
        }
        if allowance_expired(entry, now, self.service_time()) {
            return ended(Refusal::NotAutomatic(
                "the Allowance expired before handoff".into(),
            ));
        }
        if let Some(under) = &entry.allowance {
            let record = self.app.record_key(&crate::allowances::allowance_target(
                &entry.payee,
                &under.id()?,
            ))?;
            if self.allowance_stopped(&record).await? {
                return ended(Refusal::AllowanceEnded);
            }
            // Ended, conflicted, rejected or expired by its record as this app holds it: a
            // stop no later read lifts (Paykit spec 8.3, "Executor"). One another own app
            // ended that hasn't reached this app yet is found by the executor's fresh read
            // in the pass ([`Paykit::read_for_handoff`]).
            match self.allowance(&record).await {
                Ok(view) => {
                    let consent = Box::pin(self.consent_state(&record)).await?;
                    if let crate::executor::Standing::Final(refusal) =
                        crate::executor::standing(self, &view, consent)
                    {
                        return ended(refusal);
                    }
                }
                Err(error) => unless_stop(error)?,
            }
        }
        let automatic_period = entry.period()?.filter(|_| !entry.user_started);
        if automatic_period.is_some_and(|period| {
            crate::periods::automatic_window_ended(&period, entry.deadline, self.service_time())
        }) {
            return ended(Refusal::NotAutomatic(
                "the Billing Period's automatic window ended before handoff".into(),
            ));
        }
        // A cancellation this app keeps ends the wait whatever the record shows.
        if let Some(natural) = entry.request_record()? {
            if self.kept_stop(&ActivityTarget::payer(natural)).await? {
                return ended(Refusal::Cancelled);
            }
        }
        Ok(None)
    }

    /// Whether what waits of the payee's is judged before the wait of `entry` ends: for an
    /// attempt the user started on a request, a Billing Period or a destination of the payee's
    /// Private Payment List (Paykit spec 8.1, "Messages not judged yet").
    ///
    /// Not where the attempt is over by what this app holds, which is no reason to look the
    /// payee up. Nor, on neither a request nor a Billing Period, while this app holds a
    /// withdrawal of the list: only a withdrawal could stop the attempt, and the one held must
    /// not give way to a newer list before the handoff's checks, which know the generation the
    /// payee has reached, say whether it counts. None that waits could count where it doesn't:
    /// a newer one names no earlier generation.
    async fn judges_before_ending(&mut self, entry: &JournalEntry) -> Result<bool> {
        let of_a_request = entry.request_hash.is_some();
        let from_a_list = entry.destination.list_version.is_some();
        if !entry.user_started
            || !(of_a_request || from_a_list)
            || !self.has_message_holding_payments(&entry.payee).await?
            || (!of_a_request && !self.withdrawals_held(entry).await?.is_empty())
        {
            return Ok(false);
        }
        let generation = self.payee_generation_held(entry).await?;
        let over = on_heap(|| self.wait_over_here(entry, generation)).await?;
        Ok(over.is_none())
    }

    /// Whether the payee withdrew the Private Payment List `entry` pays, as far as this app
    /// holds it: an empty newer list of the same payee app ([`Paykit::withdrawals_held`]). It
    /// stops payments to endpoints the payee no longer wants paid (Paykit spec 7.2, 8.4). A
    /// newer list with other endpoints stops none already started: renewals and answers offer
    /// new payloads too. Judged with no request.
    ///
    /// A withdrawal counts once the payee's `identity.json` has reached its generation
    /// ([`generation_reached`]). `payee_generation` is that of the copy at hand: the one
    /// verified for a handoff, by which it is judged before money moves, or the one held at a
    /// resume. Without one it is the generation of the list paid, which the copy verified for
    /// the attempt had reached.
    async fn list_withdrawn(
        &self,
        entry: &JournalEntry,
        payee_generation: Option<u64>,
    ) -> Result<bool> {
        let Some(paid) = entry.destination.list_version else {
            return Ok(false);
        };
        let verified = payee_generation.unwrap_or(paid.generation());
        let held = self.withdrawals_held(entry).await?;
        Ok(held.iter().any(|list| generation_reached(*list, verified)))
    }

    /// The versions of the empty lists this app holds of the payee app whose list `entry`
    /// pays, newer than that one: in its `payment_lists` record, or held over it. One kept over
    /// a divergent record needs no look here: that record's pause withholds the payment.
    async fn withdrawals_held(&self, entry: &JournalEntry) -> Result<Vec<ListVersion>> {
        let (Some(paid), Some(record)) = (
            entry.destination.list_version,
            self.destination_list(entry)?,
        ) else {
            return Ok(Vec::new());
        };
        let own = self.identity();
        let installed = self.app.shared_record(&record).await?;
        let installed = installed
            .as_ref()
            .and_then(|held| held.content.value())
            .and_then(|value| bind_list(value, &own, &record, |t| self.app.record_key(t).ok()))
            .map(|installed| installed.list);
        // Read bound to its key, which names the payee app. One that doesn't read stops
        // nothing: placing it reports it (Paykit wire 5.4).
        let over = self
            .local_get_or_damaged::<KeptMessage>(&key::held_list(&record))
            .await?
            .flatten()
            .and_then(|kept| kept.stored(&own).ok());
        Ok([installed, over]
            .iter()
            .flatten()
            .filter_map(|list| match list.body() {
                Body::PrivatePaymentList(list)
                    if list.version > paid && list.payment_endpoints.is_empty() =>
                {
                    Some(list.version)
                }
                _ => None,
            })
            .collect())
    }

    /// The generation of the payee's `identity.json` a resume judges a withdrawal by
    /// ([`Paykit::list_withdrawn`]), with no request: that of a fresh copy held, looked at only
    /// where the withdrawal names a later one than the list `entry` pays. Without a fresh copy
    /// the attempt waits on, and its handoff verifies one.
    async fn payee_generation_held(&mut self, entry: &JournalEntry) -> Result<Option<u64>> {
        let Some(paid) = entry.destination.list_version else {
            return Ok(None);
        };
        let held = self.withdrawals_held(entry).await?;
        if held
            .iter()
            .all(|list| generation_reached(*list, paid.generation()))
        {
            return Ok(None);
        }
        match self.app.begin_identity_lookup(&entry.payee, false).await {
            Ok(lookup) => Ok(lookup.identity.map(|copy| copy.doc.generation())),
            Err(error) => {
                unless_local_stop(error)?;
                Ok(None)
            }
        }
    }

    /// What the records of `entry`'s waiting attempt are judged with.
    async fn wait_records(&self, entry: &JournalEntry) -> Result<WaitRecords> {
        // A block floor this app keeps past the request's creation never comes down: an
        // automatic payment of it is held for the user for good. It is judged on the signed
        // request kept with the attempt, as the deadline is, so a record that is missing or
        // doesn't read can't hide it (Paykit spec 7.2; wire 5.6). A recurring request, the
        // one a Billing Period's attempt keeps, has no floor ([`crate::floor::floor_applies`]).
        // So is one an own write of the floor settled as dated before it
        // ([`Paykit::floor_settled`]).
        let floor_holds = match (&entry.request, entry.user_started) {
            (Some(kept), false) => {
                let stored = kept.stored(&self.identity())?;
                let floor = self.floor_kept().await?.seen_ms;
                (floor.is_some()
                    && crate::floor::dated_before(
                        &stored,
                        crate::floor::SharedFloor::Known(floor),
                        None,
                    ))
                    || self.floor_settled(&stored).await?
            }
            _ => false,
        };
        Ok(WaitRecords {
            floor_holds,
            reads: crate::hold::HoldReads::default(),
            held: None,
        })
    }

    /// What the record at `target`, one of [`wait_targets`], says of `entry`'s wait, `read`
    /// being what a read of it gave or what this app holds: the refusal that ends the wait, or
    /// `None`, with a hold kept in `judged`.
    async fn judge_wait_record(
        &self,
        entry: &JournalEntry,
        target: &ActivityTarget,
        read: Result<Option<ActivityRecord>>,
        judged: &mut WaitRecords,
    ) -> Result<Option<Refusal>> {
        let ended = |refusal| Ok(Some(refusal));
        let of_request = entry.request_record()?.as_ref() == Some(&target.natural_key);
        let held_from_automatic =
            || Refusal::HeldForUser(crate::HeldForUserReason::HeldFromAutomatic);
        // What this app keeps that leaves the request to the user for good: the floor past it,
        // or the user's stop that no record settles.
        let mut left_to_user = judged.floor_holds && of_request;
        if of_request && !entry.user_started && !left_to_user {
            let record = read.as_ref().ok().and_then(Option::as_ref);
            left_to_user = self.user_stopped(target, record).await?;
        }
        let read = match read {
            // A read that fails can't lift it: only a wallet-wide stop is returned (Paykit
            // spec 7.2). Nothing was handed off, so the attempt may end.
            Err(error) if left_to_user => {
                unless_stop(error)?;
                return ended(held_from_automatic());
            }
            Err(PaykitError::Refused(refusal)) if entry.billing_period.is_some() => {
                judged.held.get_or_insert(refusal);
                return Ok(None);
            }
            read => read?,
        };
        let Some(record) = read else {
            if left_to_user {
                return ended(held_from_automatic());
            }
            judged
                .held
                .get_or_insert(Refusal::NotNow(crate::NotNowReason::ReadAgain(
                    "Paykit spec 7.2: the payment's record isn't there or doesn't read",
                )));
            return Ok(None);
        };
        if record.shows_paid() || notes_period_of(entry, &record)? {
            return ended(Refusal::AlreadyPaid);
        } else if rejected(&record) {
            return ended(Refusal::Rejected);
        } else if cancelled(&record) {
            return ended(Refusal::Cancelled);
        } else if record.manual_only && !entry.user_started {
            return ended(Refusal::NotAutomatic(
                "Paykit spec 8.3: the payment is marked manual only".into(),
            ));
        }
        if !of_request {
            return Ok(None);
        }
        if left_to_user {
            return ended(held_from_automatic());
        }
        let key = self.activity_key(target)?;
        let reads = &mut judged.reads;
        if judged.held.is_none() && self.held_with(reads, &key, &record).await? {
            judged.held = Some(Refusal::HeldAfterRestore {
                held: Box::new(self.held_request_with(reads, &key).await?),
            });
        } else if !entry.user_started && self.left_to_the_user_with(reads, &record).await? {
            return ended(crate::hold::may_be_sent_again());
        }
        Ok(None)
    }

    /// What the payment method answers of `entry`'s obligation when its wait ends, asked
    /// before the handoff's records are read, so none of them ages behind it: an earlier
    /// attempt's payment found made ends the wait as paid; one still pending at the method or
    /// another own app's failure holds an automatic payment, which is never made over a doubt,
    /// and ends a user's payment unless the user confirmed that doubt when the attempt was
    /// opened (Paykit spec 7.1, No new attempt once paid). A lookup that fails holds the
    /// attempt and decides nothing. An executor's account inventory is read at its handoff.
    /// `earlier` is as [`Paykit::pending_beside`] takes it.
    async fn method_answers_wait(
        &mut self,
        entry: &JournalEntry,
        view: &ClaimView,
        earlier: Vec<JournalEntry>,
    ) -> Result<Option<WaitStop>> {
        let unanswered = || {
            WaitStop::Held(Refusal::NotNow(crate::NotNowReason::ReadAgain(
                "Paykit spec 7.1: the payment method's history couldn't be read",
            )))
        };
        let answer = |result: Result<()>| -> Result<Option<WaitStop>> {
            match result {
                Ok(()) => Ok(None),
                Err(PaykitError::Refused(Refusal::AlreadyPaid)) => {
                    Ok(Some(WaitStop::Ended(Refusal::AlreadyPaid)))
                }
                Err(PaykitError::Refused(refusal)) => Ok(Some(WaitStop::Held(refusal))),
                Err(error) => {
                    unless_stop(error)?;
                    Ok(Some(unanswered()))
                }
            }
        };
        let doubtful = match self.pending_beside(entry, view, earlier).await {
            Ok((pending, other_apps)) => [pending, other_apps].concat(),
            Err(error) => return answer(Err(error)),
        };
        if doubtful.is_empty() {
            return Ok(None);
        }
        if !entry.user_started {
            return Ok(Some(WaitStop::Held(Refusal::MayBePaid {
                reason: "Paykit spec 7.1: an earlier attempt's payment remains doubtful".into(),
                doubt: None,
            })));
        }
        // The user pays over only the doubt confirmed when the attempt was opened. One found
        // since ends the unsubmitted attempt, so the user's next payment shows it for
        // confirmation (Paykit spec 7.1, 7.2 step 1).
        let confirmed = &entry.staged_doubt_confirmed;
        Ok(doubtful
            .iter()
            .any(|attempt| !confirmed.contains(&attempt.to_text()))
            .then_some(WaitStop::Ended(Refusal::HeldForUser(
                crate::HeldForUserReason::AttemptCheck(
                    "Paykit spec 7.1: an earlier attempt's payment became doubtful while the payment waited",
                ),
            ))))
    }

    /// The obligation's payment deadline, the last verified payment time its payee credits,
    /// inclusive (Paykit spec 7.1, Paykit wire 4.5): a one-time request's `timestamp`, or a
    /// Billing Period's start plus its `seconds`, from the request kept with the entry. A
    /// proposal expiry isn't one: it bounds only when an attempt may start. `None` for a
    /// request with none and for a payment without a request.
    fn payment_deadline(&self, entry: &JournalEntry) -> Result<Option<u64>> {
        let Some(kept) = &entry.request else {
            return Ok(None);
        };
        let request = kept.stored(&self.identity())?;
        let Body::PaymentRequest(body) = request.body() else {
            return Err(PaykitError::corrupt());
        };
        Ok(match entry.period()? {
            Some(period) => body.period_payment_deadline(&period)?,
            None => body.payment_deadline_ms(),
        })
    }

    /// Whether the payment `deadline` has passed by the device clock `now` or by the highest
    /// service time verified: no attempt is made and no handoff, first or repeated, goes
    /// then, since the payee would not credit the payment (Paykit spec 7.2 step 1, "Handoff
    /// window").
    pub(crate) fn payment_deadline_passed(&self, deadline: Option<u64>, now: u64) -> bool {
        let latest = now.max(self.service_time().unwrap_or(0));
        deadline.is_some_and(|deadline| deadline < latest)
    }

    /// A journal entry binds its payment to this one payer record (Paykit spec 7.2).
    async fn payment_base_changed(&self, entry: &JournalEntry) -> Result<bool> {
        let target = ActivityTarget::payer(entry.natural_key.clone());
        self.activity_base_changed(&self.activity_key(&target)?)
            .await
    }

    /// The refusal of every automatic payment to `payee`, a repeat included, and of an
    /// acceptance under an Allowance, while a message that names them as its sender waits before
    /// this app has judged it (Paykit spec 8.1, "Messages not judged yet"; 8.2): on its feed, for
    /// whatever reason; stored because its sender couldn't be checked, or not readable; or their
    /// cancellation or `allowance_end`, stored for whatever reason before this app keeps its
    /// stop ([`Paykit::stores_unkept_stop`]). `None` when none waits. What the user starts
    /// is never refused for it: a payment for a request or a Billing Period judges the message
    /// first ([`Paykit::judges_first`]), any other payment goes on as if nothing waited.
    ///
    /// Each of them also waits, whoever its payee, until a read of this load got to the end of
    /// the feed: a read that failed, stopped or left more may have left a stop there, and
    /// nothing tells whose.
    ///
    /// Answered from this app's own state, asking no service. The refusal is temporary: it ends
    /// once the message is judged or no longer stored. A sender not verified yet may be named
    /// falsely, which delays what is automatic to the payee until then, and does no more.
    pub(crate) async fn unjudged_message(&mut self, payee: &[u8; 32]) -> Result<Option<Refusal>> {
        let why = if self.has_message_holding_payments(payee).await? {
            "Paykit spec 8.1: a message from the payee waits to be judged"
        } else if !self.feed_reads().all_read {
            "Paykit spec 8.1: the feed isn't read to its end, and a cancellation may wait there"
        } else {
            return Ok(None);
        };
        Ok(Some(Refusal::NotNow(crate::NotNowReason::ReadAgain(why))))
    }

    /// Whether a message that names `payee` as its sender waits before this app has judged it
    /// and holds back every automatic payment to them (Paykit spec 8.1, "Messages not judged
    /// yet"). Their stored Payment Request holds none: it can stop no payment.
    pub(crate) async fn has_message_holding_payments(&mut self, payee: &[u8; 32]) -> Result<bool> {
        Ok(self.app.has_undecided_from(payee).await? || self.stores_unkept_stop(payee).await?)
    }

    /// Whether a message that names `counterparty` as its sender waits before this app has
    /// judged it, which holds back every automatic payment to them (Paykit spec 8.1, "Messages
    /// not judged yet"), or a Payment Request of theirs is stored that this app still means to
    /// record, whatever it waits for, which holds back none. A host asks it before it starts an
    /// Allowance for them: a request that waits, sent before the Allowance, would be paid under
    /// it once recorded. A request given up doesn't count: it is never recorded.
    ///
    /// It asks no service and knows only the messages already read: call
    /// [`Paykit::receive`] first.
    ///
    /// # Errors
    ///
    /// A failure of the store.
    pub async fn has_unjudged_message_from(&mut self, counterparty: &[u8; 32]) -> Result<bool> {
        Ok(self.has_message_holding_payments(counterparty).await?
            || self.stores_request_to_record(counterparty).await?)
    }

    /// The last checks before the payment method's call, after a first handoff's `Paying` is
    /// journaled (Paykit spec 7.2 step 1, "Handoff window"): the judgment of the payer's
    /// records as the pass left them held ([`Paykit::judge_handoff`]), for an automatic handoff
    /// whether a message of the payee waits to be judged ([`Paykit::unjudged_message`]), and
    /// [`Paykit::final_gates`], with no request. A first payment to a message-carried
    /// destination can use a late Dispatch confirmation of the exact signed seller identity
    /// already checked. Taking it awaits storage, so both are judged again. A public endpoint
    /// needs its app record checked too, and a repeat may already have paid.
    async fn payment_fence(
        &mut self,
        entry: &JournalEntry,
        mut payee: PeerIdentity,
        by: Initiator,
        confirmed: Option<Confirmation>,
        kind: Handoff,
    ) -> Result<FinalCheck> {
        let mut may_take_answer = matches!(kind, Handoff::First { .. });
        loop {
            // A check that fails here is the caller's error, not a hold
            // ([`Paykit::unread_at_the_fence`]): it asks only the store.
            let aged = match on_heap(|| self.judge_handoff(entry, &payee, by, kind)).await? {
                None => false,
                // Read again only when the checks below let the handoff go.
                Some(FinalCheck::AgedCopy) => true,
                Some(stop) => return Ok(stop),
            };
            // Asked from the app's own state at this last check too, whatever the pass found
            // (Paykit spec 8.1, "Messages not judged yet").
            if by == Initiator::Automatic && self.unjudged_message(&entry.payee).await?.is_some() {
                return Ok(withheld(kind));
            }
            if !self.kept_lookup_answered(&entry.payee) {
                // No await from these checks through to the call of the payment method.
                let check = self.final_gates(entry, &payee, by, confirmed, kind)?;
                return Ok(match check {
                    FinalCheck::Pay if aged => FinalCheck::AgedCopy,
                    check => check,
                });
            }
            if !may_take_answer || entry.destination.source()? == DestinationSource::Public {
                return Ok(FinalCheck::Hold);
            }
            // Whether an answer confirms the document checked, and whether they learned
            // anything at all: once finished, they carry the status of the newest lookup,
            // which can hide a copy one of them read, and a lookup that failed can still
            // carry a copy or a freeze (Pubky Dispatch spec, Section 4.3).
            match self.take_kept_answers(&entry.payee).await? {
                Ok((Some(answer), taken)) => match fence_news(
                    answer.doc.signed() == payee.doc.signed(),
                    payee.dispatch_copy,
                    Answer {
                        copy: answer.dispatch_copy,
                        learned_nothing: taken.iter().all(DispatchAnswer::learned_nothing),
                        confirmed: taken.iter().any(|taken| taken.confirms(&payee.doc)),
                    },
                    by,
                ) {
                    FenceNews::Confirms => {
                        payee = answer;
                        may_take_answer = false;
                    }
                    FenceNews::None => may_take_answer = false,
                    FenceNews::Holds => return Ok(FinalCheck::Hold),
                },
                Ok((None, _)) => return Ok(FinalCheck::Hold),
                Err(refusal) => return Ok(FinalCheck::Refused(refusal)),
            }
        }
    }

    /// Whether a repeat made now completes, at the method's longest, before its attempt is
    /// orphaned (Dispatch spec 10.2): `now + longest_completion_ms < opened_at + orphan_after`,
    /// on the service clock ([`Paykit::service_time_at_handoff`]). Past it another
    /// own app may soon resolve the attempt, `unknown` or `failed` with the user's
    /// confirmation (rows 5 and 6), while the repeat's payment could still run, so it isn't
    /// made, and the attempt stays "may be paid" as past the idempotency retention.
    ///
    /// The fence judges it again after a repeat's last await ([`Paykit::payment_fence`]): this
    /// check, with the others, is the last before the call, and nothing awaits between them.
    fn repeat_completes_before_orphaned(
        &self,
        now: u64,
        read_at: (u64, web_time::Instant),
        opened_at_ms: u64,
        orphan_after_s: u64,
        longest_completion_ms: u64,
    ) -> bool {
        let service_now = self.service_time_at_handoff(now, Some(read_at));
        let orphaned_at = opened_at_ms.saturating_add(orphan_after_s.saturating_mul(1000));
        service_now.saturating_add(longest_completion_ms) < orphaned_at
    }

    /// The service time a handoff goes at now, taken late: the highest of the service time
    /// verified, the device clock `now` plus the clock tolerance, and, on a claim read at
    /// `read_at`, that read's service time plus the monotonic time since, which a device clock
    /// set back meanwhile can't shorten. A handoff without the Dispatch has no such read
    /// (Paykit spec 8.4, "Without the dispatch").
    fn service_time_at_handoff(&self, now: u64, read_at: Option<(u64, web_time::Instant)>) -> u64 {
        let read_ms = read_at.map_or(0, |(service_ms, read)| {
            let since_read = u64::try_from(read.elapsed().as_millis()).unwrap_or(u64::MAX);
            service_ms.saturating_add(since_read)
        });
        self.service_time()
            .unwrap_or(0)
            .max(now.saturating_add(CLOCK_TOLERANCE_MS))
            .max(read_ms)
    }

    /// Whether the app's own certificate has expired by the service time a handoff goes at
    /// now ([`Paykit::service_time_at_handoff`]), with the clock tolerance (Paykit spec 7.2
    /// step 1, "Handoff window"; Dispatch spec 3.2).
    fn cert_expires_at_handoff(&self, now: u64, read_at: Option<(u64, web_time::Instant)>) -> bool {
        self.app.cert().expired_at(
            self.service_time_at_handoff(now, read_at)
                .saturating_add(CLOCK_TOLERANCE_MS),
        )
    }

    /// A first handoff's attempt is still within the pre-handoff budget
    /// ([`crate::PRE_HANDOFF_BUDGET_MS`]): its age since just before it was sent, by the
    /// device's wall and monotonic clocks, with the clock tolerance added, is under the
    /// budget, and the
    /// own certificate hasn't expired by the service time that makes. `orphan_after` is at
    /// least the rail's longest time plus the budget ([`crate::orphan_floor_s`]), so within
    /// it no other own app can resolve the attempt as orphaned before its payment has run
    /// (Dispatch spec 10.2 rows 5 and 6). Past it nothing is submitted: the attempt is written
    /// `failed`, and a payment made after is a new decision.
    ///
    /// Residual: without a read, nothing here can see the owner's own revocation within the
    /// budget. An open attempt whose owner isn't current is orphaned at once, but rows 5 and
    /// 6 need the user's confirmation and flag the next attempt `possibly_duplicate`, which
    /// is never paid automatically (Paykit spec 7.3), and the signer warns before revoking
    /// an app that owns open attempts.
    fn within_budget(
        &self,
        answered: &Answered,
        now: u64,
        renewed_service_ms: Option<u64>,
    ) -> std::result::Result<(), Refusal> {
        let service_base = renewed_service_ms.unwrap_or(answered.opened_at_ms);
        let service_age = self
            .service_time()
            .map_or(0, |service| service.saturating_sub(service_base));
        let age = answered
            .age_ms(now)
            .max(service_age)
            .saturating_add(CLOCK_TOLERANCE_MS);
        if age >= crate::PRE_HANDOFF_BUDGET_MS {
            return Err(Refusal::HeldForUser(
                crate::HeldForUserReason::AttemptCheck(
                    "Dispatch spec 10.2: the attempt is past its pre-handoff budget",
                ),
            ));
        }
        if self
            .app
            .cert()
            .expired_at(answered.opened_at_ms.saturating_add(age))
        {
            return Err(Refusal::HeldForUser(
                crate::HeldForUserReason::AttemptCheck(
                    "Dispatch spec 3.2: the app's certificate expires within the pre-handoff budget",
                ),
            ));
        }
        Ok(())
    }

    /// The last clock sample before calling the rail, and whether that sample
    /// still authorizes the currently held own identity (Paykit spec 4).
    fn handoff_time(&self) -> (u64, bool) {
        self.app
            .identity_confirmed_at()
            .zip(self.app.identity_confirmation_age_ms())
            .map_or_else(
                || (self.now(), false),
                |(start, age)| (start + age, age < REVALIDATION_MS),
            )
    }

    fn payee_source_current(
        &self,
        carrier: &Carrier,
        payee: &PeerIdentity,
        by: Initiator,
        confirmed: Option<Confirmation>,
        now: u64,
    ) -> bool {
        (!matches!(carrier, Carrier::Record(_))
            || self
                .last_public_read
                .as_ref()
                .is_some_and(|read| read.current(payee, now)))
            && payee_copy_usable(now, payee, Need::of(carrier), by, confirmed)
    }

    /// Check the independent rate signer's certificate against the destination's current
    /// payee identity. The journal retains the signed message and its certificate.
    fn current_rate_details(
        &self,
        entry: &JournalEntry,
        payee: &PeerIdentity,
    ) -> Result<std::result::Result<Option<StoredMessage>, Refusal>> {
        let selected = entry.selected_rate_details(&self.identity())?;
        if let Some(details) = &selected {
            if let Err(reason) =
                crate::destination::current_rate_source(&payee.doc, details, self.now())
            {
                return Ok(Err(Refusal::Destination(reason)));
            }
        }
        Ok(Ok(selected))
    }

    /// Checks 2 to 6 of the final payment check, with no await, on the clock now and the
    /// payee's copy `payee`, and for a first handoff the pre-handoff budget
    /// ([`Paykit::within_budget`]). A first handoff that only check 3 holds, for a
    /// destination a verified message carries, is [`FinalCheck::AgedCopy`].
    fn final_gates(
        &self,
        entry: &JournalEntry,
        payee: &PeerIdentity,
        by: Initiator,
        confirmed: Option<Confirmation>,
        kind: Handoff,
    ) -> Result<FinalCheck> {
        if !self.holds("paykit_pay")
            || entry.allowance.is_some() && !self.holds("paykit_allowance_execute")
        {
            return Ok(FinalCheck::Hold);
        }
        // The user's confirmation over an unconfirmed lookup covers the payee version it was
        // given for: another version needs the Dispatch's answer (Paykit spec 7.2 step 1).
        let confirmed = match kind {
            Handoff::First {
                confirmed_for: Some(version),
                ..
            } if version != payee.doc.hash() => None,
            _ => confirmed,
        };
        let automatic_first = by == Initiator::Automatic && matches!(kind, Handoff::First { .. });
        if let Err(refusal) = self.transfer_holds(entry, payee, automatic_first)? {
            return Ok(FinalCheck::Refused(refusal));
        }
        // A stop of the app as a whole raised during an await is returned, the entry still
        // `Attempted`, known unsubmitted; a wait holds the payment back.
        let may_attempt = match self.app.may_attempt(by == Initiator::Automatic) {
            Ok(()) => true,
            Err(refusal) => {
                unless_stop(held_back(refusal))?;
                false
            }
        };
        let (now, own_fresh) = self.handoff_time();
        // The payee credits no payment made past the obligation's payment deadline: no
        // handoff goes then, a repeat included, whose call may be the first to reach the
        // payment method (Paykit spec 7.2 step 1, "Handoff window").
        let deadline_passed = self.payment_deadline_passed(self.payment_deadline(entry)?, now);
        match kind {
            Handoff::Repeat {
                idempotency_retention_ms,
                opened_at_ms,
                orphan_after_s,
                longest_completion_ms,
                read_at,
            } => {
                if deadline_passed
                    || !retained(idempotency_retention_ms, entry.journaled_at_ms, now)
                {
                    return Ok(FinalCheck::Lapsed);
                }
                // An expired Allowance pays nothing more (Paykit spec 8.3): no repeat of a
                // handoff that may have gone, and the attempt stays open as possibly paid,
                // for the method's history or a receipt to settle, never written failed.
                if allowance_expired(entry, now, self.service_time()) {
                    return Ok(FinalCheck::Lapsed);
                }
                // The own certificate is judged by the service time, as for a first handoff
                // (Paykit spec 7.2 step 1): past it nothing is repeated.
                if !self.repeat_completes_before_orphaned(
                    now,
                    read_at,
                    opened_at_ms,
                    orphan_after_s,
                    longest_completion_ms,
                ) || self.cert_expires_at_handoff(now, Some(read_at))
                {
                    return Ok(FinalCheck::Lapsed);
                }
            }
            Handoff::First {
                answered, renewed, ..
            } => {
                if deadline_passed {
                    return Ok(FinalCheck::Refused(Refusal::DeadlinePassed));
                }
                if let Some((orphan_after_s, read_at)) = renewed {
                    let longest_completion_ms = self.rail.declaration().longest_completion_ms;
                    if !self.repeat_completes_before_orphaned(
                        now,
                        read_at,
                        answered.opened_at_ms,
                        orphan_after_s,
                        longest_completion_ms,
                    ) {
                        return Ok(FinalCheck::Refused(Refusal::HeldForUser(
                            crate::HeldForUserReason::AttemptCheck(PAST_HANDOFF_WINDOW),
                        )));
                    }
                    if self.cert_expires_at_handoff(now, Some(read_at)) {
                        return Ok(FinalCheck::Refused(Refusal::HeldForUser(
                            crate::HeldForUserReason::AttemptCheck(CERT_EXPIRES_BEFORE_HANDOFF),
                        )));
                    }
                }
                if let Err(refusal) = self.within_budget(
                    &answered,
                    now,
                    renewed.map(|(_, (read_service_ms, _))| read_service_ms),
                ) {
                    return Ok(FinalCheck::Refused(refusal));
                }
                // An expired Allowance pays nothing more (Paykit spec 8.3): the reservation's
                // window bounds when the attempt was written, this when its first handoff
                // goes. Nothing was submitted, so the attempt is written `failed`; a repeat is
                // stopped above instead, as `Lapsed`, since the first call may have paid.
                if allowance_expired(entry, now, self.service_time()) {
                    return Ok(FinalCheck::Refused(Refusal::NotAutomatic(
                        "the Allowance expired before handoff".into(),
                    )));
                }
                if automatic_first
                    && entry.period()?.is_some_and(|period| {
                        crate::periods::automatic_window_ended(
                            &period,
                            entry.deadline,
                            self.service_time(),
                        )
                    })
                {
                    return Ok(FinalCheck::Refused(Refusal::NotAutomatic(
                        "the Billing Period's automatic window ended before handoff".into(),
                    )));
                }
            }
        }
        let carrier = entry.kept_carrier(&self.identity())?;
        let destination = match self.destination_valid(
            &entry.payee,
            &entry.destination,
            &carrier,
            entry.read_limits,
            entry.request_hash()?.as_ref(),
            &payee.doc,
            now,
        ) {
            Ok(()) => true,
            // A public endpoint whose record expired since the pay gate, judged on the clocks
            // now, refuses a first handoff, which submitted nothing: its attempt is written
            // `failed` (Paykit spec 4, 7.2). A repeat, whose first call may have paid, and a
            // request's own destination hold as before.
            Err(refusal @ Refusal::Destination(_))
                if matches!(kind, Handoff::First { .. })
                    && entry.destination.source()? == DestinationSource::Public =>
            {
                return Ok(FinalCheck::Refused(refusal));
            }
            Err(_) => false,
        };
        // An alarm or a pause raised during any await holds the payment back (Dispatch spec
        // 3.6, 10.1).
        let authorized = match self.own_identity_authorizes(entry) {
            Ok(()) => true,
            // A first handoff submitted nothing: its attempt ends, as at the pay gate.
            Err(Held::Check(refusal)) if matches!(kind, Handoff::First { .. }) => {
                return Ok(FinalCheck::Refused(refusal));
            }
            Err(_) => false,
        };
        let clear_but_the_copy = may_attempt && destination && own_fresh && authorized;
        Ok(if !clear_but_the_copy {
            FinalCheck::Hold
        } else if self.payee_source_current(&carrier, payee, by, confirmed, now) {
            FinalCheck::Pay
        } else if matches!(kind, Handoff::First { .. }) && Need::of(&carrier) == Need::FreshCopy {
            // Held only for the copy's age: the copy this check judged passed its 10 minutes
            // (Paykit spec 7.2), and a read of it again may let the payment go.
            FinalCheck::AgedCopy
        } else {
            FinalCheck::Hold
        })
    }

    /// The checks before a repeat, the same as before a first handoff (Paykit spec 7.2 step
    /// 1): a repeat may execute money, so an idempotency guarantee alone doesn't let it go.
    /// The app may make an automatic attempt now (no alarm, not in reconcile mode, the clocks
    /// within the tolerance), its own `identity.json` is confirmed within the last 60 s, and
    /// the destination passes its checks, for an automatic payment. `None` lets the repeat
    /// go; otherwise the attempt stays open, as nothing may be written `failed` once a
    /// payment may have been submitted: [`PayOutcome::Pending`] for what may pass later,
    /// [`PayOutcome::Uncertain`] for a destination refused, or one this entry can't check.
    ///
    /// # Errors
    ///
    /// [`Refusal::IdentityUnavailable`] when the own `identity.json` isn't confirmed: no
    /// payment of this app goes on then.
    async fn repeat_held(
        &mut self,
        entry: &mut JournalEntry,
        claim: &ClaimView,
    ) -> Result<std::result::Result<PeerIdentity, PayOutcome>> {
        let attempt_id = entry.attempt()?;
        let carrier = entry.kept_carrier(&self.identity())?;
        let gate = self
            .pay_gate(entry, &carrier, claim, Initiator::Automatic, None, true)
            .await?;
        match gate {
            Ok(doc) => Ok(Ok(doc)),
            Err(held) => repeat_hold(held, attempt_id).map(Err),
        }
    }

    /// The gate before money moves, the same for a first handoff and a repeat (Paykit spec
    /// 4, 7.2 step 1). In order:
    ///
    /// 1. the app may make an attempt now: no alarm, not left, not paused, not in
    ///    reconcile mode, no payer pass owed since a restore ([`Paykit::payer_pass_owed`])
    ///    and, for an automatic payment, the clocks within the tolerance (Dispatch spec 3.6,
    ///    10.1, 12.4; Paykit spec 7.3);
    /// 2. `claim`, the view of a checked proof or of a claim read, shows the attempt open,
    ///    this app's and current (Paykit spec 7.2, "Only a verified answer lets money move");
    /// 3. the destination passes its checks against its carrier and the payee's
    ///    `identity.json`, for the initiator (Paykit spec 4, 7.2; Dispatch spec 4.3);
    /// 4. the own `identity.json` is confirmed in the last 60 s, read again first with
    ///    `refresh`, judged on the clock after the read (Paykit spec 4);
    /// 5. that copy lists this app, not removed, and the certificate it holds is current now
    ///    ([`Paykit::own_certificate_current`]);
    /// 6. that copy names the generation the attempt was written at, and the service whose
    ///    key signed the attempt's transition proof (Paykit spec 4, "Fresh before paying";
    ///    Dispatch spec 12.5, 12.6).
    ///
    /// `Err` inside holds the first refusal, as [`Held::Client`] for 1, [`Held::OwnIdentity`]
    /// for 4, and [`Refusal::NotCurrent`] for 5 and 6, as [`Held::NoWrite`] for 6 and for a
    /// removed app.
    pub(crate) async fn pay_gate(
        &mut self,
        entry: &mut JournalEntry,
        carrier: &Carrier,
        claim: &ClaimView,
        by: Initiator,
        unconfirmed: Option<Confirmation>,
        refresh: bool,
    ) -> Result<std::result::Result<PeerIdentity, Held>> {
        if let Err(refusal) = self.app.may_attempt(by == Initiator::Automatic) {
            return Ok(Err(Held::Client(refusal)));
        }
        if self.payer_pass_owed().await? {
            return Ok(Err(Held::Check(crate::hold::payer_pass_refusal())));
        }
        let attempt = entry.attempt()?.to_bytes();
        let me = self.app_id();
        let open = claim.status == ClaimStatus::Attempting
            && claim.owner == Some(me)
            && claim.attempt_id == Some(attempt)
            && claim
                .attempt(&attempt)
                .is_some_and(|a| a.owner == me && a.outcome == Outcome::Open);
        if !open {
            return Ok(Err(Held::Check(Refusal::MayBePaid {
                reason: "Paykit spec 7.2: the claim doesn't show this app's attempt open".into(),
                doubt: None,
            })));
        }
        let request_hash = entry.request_hash()?;
        // What the check reads binds this entry's payment before anything can hold or stop
        // it, the own identity read, a refusal, a hold or a cancellation included: its read
        // limits are committed with the records seen the read keeps (Paykit spec 4, 7.2).
        let checked = self
            .check_destination(entry, carrier, by, unconfirmed, false)
            .await?;
        let doc = match checked {
            Ok(doc) => doc,
            Err(refusal) => return Ok(Err(Held::Check(refusal))),
        };
        if let Err(refusal) = self.own_identity_confirmed(refresh).await? {
            return Ok(Err(Held::OwnIdentity(refusal)));
        }
        // Nothing time-bound is judged before an await and trusted after it: the own
        // identity.json's read may have taken the destination past its expiry.
        if let Err(refusal) = self.destination_valid(
            &entry.payee,
            &entry.destination,
            carrier,
            entry.read_limits,
            request_hash.as_ref(),
            &doc.doc,
            self.now(),
        ) {
            return Ok(Err(Held::Check(refusal)));
        }
        if let Err(refusal) = self.current_rate_details(entry, &doc)? {
            return Ok(Err(Held::Check(refusal)));
        }
        if let Err(held) = self.own_identity_authorizes(entry) {
            return Ok(Err(held));
        }
        Ok(Ok(doc))
    }

    /// The certificate this app holds makes it current now by the own `identity.json` held:
    /// listed there, or in a renewal still open (Paykit spec 4; Dispatch wire 3.8, "Current
    /// now"). No clock is asked: one its signer closed, as a reduction does at once, is
    /// current nowhere, and its `until` dates only the messages accepted before (Dispatch spec
    /// 3.2). An app holds such a certificate while it leaves the renewal that closed it, whose
    /// certificate fails Paykit's checks (Paykit spec 3.2).
    fn own_certificate_current(&self) -> std::result::Result<(), Refusal> {
        let doc = self.app.own_identity();
        if doc.current_now(&self.app_id(), &self.app.cert().hash()) {
            return Ok(());
        }
        Err(Refusal::NotCurrent(
            "Paykit spec 4: the own identity.json doesn't list this app with its certificate"
                .into(),
        ))
    }

    /// Checks 5 and 6 of [`Paykit::pay_gate`], on the own `identity.json` held.
    fn own_identity_authorizes(&self, entry: &JournalEntry) -> std::result::Result<(), Held> {
        // Check 6 first: an attempt of another generation or service is left alone whatever
        // became of the certificate.
        self.attempt_served_here(entry)
            .map_err(|why| Held::NoWrite(Refusal::NotCurrent(why)))?;
        self.own_certificate_current().map_err(|refusal| {
            if self.app_removed() {
                Held::NoWrite(refusal)
            } else {
                Held::Check(refusal)
            }
        })
    }

    /// Check 6 of [`Paykit::pay_gate`], on the own `identity.json` held.
    fn attempt_served_here(&self, entry: &JournalEntry) -> std::result::Result<(), String> {
        let doc = self.app.own_identity();
        let Some(signed) = &entry.attempt_proof else {
            return Err("Paykit spec 4: the attempt's proof isn't kept".into());
        };
        let generation = TransitionProof::peek(signed)
            .map_err(|_| "Paykit spec 4: the attempt's proof doesn't read".to_owned())?
            .envelope()
            .generation;
        if generation != doc.generation() {
            return Err(
                "Dispatch spec 12.5: the identity names another generation than the attempt's"
                    .into(),
            );
        }
        let verified = doc
            .service_key_of(generation)
            .is_some_and(|key| TransitionProof::verify(signed, &key, &self.identity()).is_ok());
        if !verified {
            return Err(
                "Paykit spec 4: the identity names another service than the one that signed the \
                 attempt"
                    .into(),
            );
        }
        Ok(())
    }
}

/// Whether `error` says the own Dispatch doesn't answer now: the request or its answer was
/// lost, the Dispatch answered `503` (`unavailable`, or `staged` while its account is set
/// up) or with a code the pinned client doesn't know under a status that asks for a later try
/// but a `429` (Dispatch wire 7.6), or an answer with a `5xx` status came without the service's
/// signature, as from a proxy in front of it; or the account may have been erased, and the app's wait before it
/// takes it as gone goes on (Dispatch spec 12.7).
pub(crate) fn dispatch_unavailable(error: &AppError) -> bool {
    match error.unkept() {
        AppError::Transport(_) | AppError::NotAnsweringAsAccount { .. } => true,
        AppError::Dispatch(pubky_dispatch_client::error::ClientError::Transport(_)) => true,
        AppError::Dispatch(pubky_dispatch_client::error::ClientError::BadServiceSignature {
            status,
        }) => *status >= 500,
        AppError::Dispatch(
            answer @ pubky_dispatch_client::error::ClientError::UnknownCode { status, .. },
        ) => *status != 429 && answer.retry().is_some(),
        other => matches!(
            other.code(),
            Some(ErrorCode::Unavailable | ErrorCode::Staged)
        ),
    }
}

/// From when a journal entry at `stage` may be pruned ([`Paykit::prune_journal`]): a
/// `Finished` or `Abandoned` one from its `deadline` plus [`RECONCILIATION_MS`], or, without
/// one, from [`MAX_CLAIM_AGE_MS`] after it was journaled. `None` for one a later reconcile
/// needs: every other stage, and one whose payment method may still show it paid, that waits
/// for a late receipt, that alone shows its payment or that ended unpaid under an Allowance
/// (`asked_about`).
pub(crate) fn prune_bound(
    stage: Stage,
    asked_about: bool,
    deadline: Option<u64>,
    journaled_at_ms: u64,
) -> Option<u64> {
    if !matches!(stage, Stage::Finished | Stage::Abandoned) || asked_about {
        return None;
    }
    Some(match deadline {
        Some(deadline) => deadline.saturating_add(RECONCILIATION_MS),
        None => journaled_at_ms.saturating_add(MAX_CLAIM_AGE_MS),
    })
}

/// What [`Paykit::fund_staged_attempt`] and [`Paykit::fail_staged_attempt`] answer for
/// `entry` before they act: `None` for an entry still waiting before its handoff, which the
/// call goes on with; [`PayOutcome::Resolved`] for one that ended there, finished,
/// abandoned or still writing its `failed`, whatever the claim shows, so a host that
/// committed its own evidence before the call still learns nothing was funded. Any other
/// entry, one restored from a backup, one that went on to its handoff, or one whose journal
/// can't show it never did, is refused as a usage error: it is never read as unpaid (Paykit
/// spec 7.2, "Waiting before the handoff").
fn staged_answer(entry: &JournalEntry) -> Result<Option<PayOutcome>> {
    if entry.restored {
        return Err(not_staged());
    }
    if entry.stage == Stage::Attempted && entry.commit_pending {
        return Ok(None);
    }
    let unfunded = entry.ended_unfunded
        && entry.rail_proof.is_none()
        && !entry.failed_by_method
        && matches!(
            entry.stage,
            Stage::RailFailed | Stage::Finished | Stage::Abandoned
        );
    if !unfunded {
        return Err(not_staged());
    }
    Ok(Some(PayOutcome::Resolved {
        attempt_id: entry.attempt()?,
    }))
}

/// The refusal of a staged call for an attempt that isn't waiting before its handoff.
fn not_staged() -> PaykitError {
    Refusal::Usage("Paykit spec 7.2: attempt is not awaiting staged commit resolution".into())
        .into()
}

/// Whether a finished entry the method now reports paid is `failed` on its claim: no claim
/// entry is written, and the payee's receipt settles it by evidence (Dispatch spec 10.2 row
/// 3), or, once the claim is gone, tells the user it was paid. Unless the user's `done` or
/// `unknown` resolved the claim instead, which no receipt finds failed.
pub(crate) fn failed_on_claim_when_paid(entry: &JournalEntry) -> bool {
    let written = entry.offline.is_none() || entry.step.is_some();
    if entry.failed_by_method {
        written
            && !matches!(
                entry.user_resolved,
                Some(
                    crate::journal::UserResolution::Done | crate::journal::UserResolution::Unknown
                )
            )
    } else {
        entry.user_resolved == Some(crate::journal::UserResolution::Failed) && written
    }
}

#[cfg(test)]
mod tests {
    use pubky_dispatch_client::error::{ClientError, StoreError, TransportError};

    use super::*;

    #[test]
    fn test_payment_doubt_another_apps_failed_attempt_is_doubtful() {
        // Another own app's failed attempt alone makes the payment doubtful (Paykit spec
        // 7.1); an empty doubt doesn't.
        let mut doubt = PaymentDoubt::default();
        assert!(!doubt.doubtful());
        doubt.other_app_failed = vec![AttemptId::from_bytes([1; 16])];
        assert!(doubt.doubtful());
    }

    /// A refusal of each kind a user confirms, but for a hold, which only a wallet makes, with the
    /// choices that confirm it. Two of different `n` are of other payments.
    fn confirmable(n: u8) -> Vec<(Refusal, PayOptions)> {
        let endpoint_id = PaymentEndpointIdentifier::new("btc-lightning-bolt11").unwrap();
        let amount = PaymentAmount {
            asset: crate::Asset::new("btc").unwrap(),
            value: Decimal::new(&n.to_string()).unwrap(),
        };
        let request = RequestRef {
            payee: [n; 32],
            request_hash: [n; 32],
        };
        let doubt = PaymentDoubt {
            obligation: [n; 32],
            ..PaymentDoubt::default()
        };
        let blocked = BlockedPayment {
            payee: [n; 32],
            request: Some(request),
            period: None,
            amount: amount.clone(),
        };
        let quote = TransferQuote {
            payee: [n; 32],
            app_id: [n; 16],
            endpoint_id: endpoint_id.clone(),
            payload_hash: [n; 32],
            amount: amount.clone(),
            transfer: Transfer::new(None),
        };
        let priced = PricedPayment {
            request,
            billing_period: None,
            rate_source_hash: [n; 32],
            app_id: [n; 16],
            endpoint_id,
            payload_hash: [n; 32],
            requested: amount.clone(),
            source: RateSource::Request,
            rate: Rate::new(amount.asset.clone(), amount.value.clone()).unwrap(),
            amount,
        };
        let reason = String::new;
        let none = PayOptions::default;
        vec![
            (
                Refusal::MayBePaid {
                    reason: reason(),
                    doubt: Some(Box::new(doubt.clone())),
                },
                none().with_may_be_paid_confirmed(doubt),
            ),
            (
                Refusal::Blocked {
                    payment: Box::new(blocked.clone()),
                },
                none().with_blocked_confirmed(blocked),
            ),
            (
                Refusal::Transfer {
                    reason: reason(),
                    quote: Box::new(quote.clone()),
                },
                none().with_transfer_confirmed(quote),
            ),
            (
                Refusal::PricedByRate {
                    payment: Box::new(priced.clone()),
                },
                none().with_rate_authorized(priced),
            ),
        ]
    }

    #[test]
    fn test_pay_options_take_a_confirmed_refusal_and_nothing_else() {
        for ((refusal, expected), (later, replaced)) in
            confirmable(1).into_iter().zip(confirmable(2))
        {
            let mut options = PayOptions::default();
            assert!(options.confirm_refusal(&refusal), "{refusal:?}");
            assert_eq!(options, expected);
            // Of two of the same kind the later one counts.
            assert!(options.confirm_refusal(&later), "{later:?}");
            assert_eq!(options, replaced);
        }
    }

    #[test]
    fn test_pay_options_take_no_refusal_that_cannot_be_confirmed() {
        let (doubt, _) = confirmable(1).remove(0);
        for refusal in [
            Refusal::MayBePaid {
                reason: String::new(),
                doubt: None,
            },
            // Its cause is what the user confirms.
            Refusal::AttemptFailed(Box::new(doubt)),
            Refusal::AlreadyPaid,
            Refusal::IdentityUnconfirmed,
            Refusal::PeriodNotStarted,
            Refusal::LossChanged { decisive: None },
            Refusal::Divergent { records: vec![] },
        ] {
            let mut options = PayOptions::default();
            assert!(!options.confirm_refusal(&refusal), "{refusal:?}");
            assert_eq!(options, PayOptions::default());
        }
    }

    #[test]
    fn test_pay_options_of_a_preview_confirm_one_rate_and_one_transfer() {
        for ((refusal, confirmed), (later, _)) in confirmable(1).into_iter().zip(confirmable(2)) {
            let asked = matches!(
                refusal,
                Refusal::PricedByRate { .. } | Refusal::Transfer { .. }
            );
            let expected = if asked {
                confirmed
            } else {
                PayOptions::default()
            };
            let mut options = PayOptions::default();
            assert_eq!(options.confirm_for_preview(&refusal), asked, "{refusal:?}");
            assert_eq!(options, expected);
            // A second of its kind isn't taken, so a preview that is asked again ends.
            assert!(!options.confirm_for_preview(&later), "{later:?}");
            assert_eq!(options, expected);
        }
    }

    #[test]
    fn test_pay_options_decide_a_destination_by_naming_it_or_confirming_something_of_it() {
        let none = PayOptions::default;
        let confirmed = UserConfirmed::new;
        let amount = PaymentAmount {
            asset: crate::Asset::new("btc").unwrap(),
            value: Decimal::new("1").unwrap(),
        };
        for options in [
            none().with_endpoint(PaymentEndpointIdentifier::new("btc-lightning-bolt11").unwrap()),
            none().with_list_app([1; 16]),
            none().with_expected_payload_hash([1; 32]),
            none().with_expected_amount(amount),
        ] {
            assert!(options.decides_destination(), "{options:?}");
        }
        for (refusal, options) in confirmable(1) {
            let of_one = !matches!(refusal, Refusal::MayBePaid { .. });
            assert_eq!(options.decides_destination(), of_one, "{refusal:?}");
        }
        for options in [
            none(),
            none().with_mode(PaymentMode::Public(confirmed())),
            none().with_unconfirmed_identity_confirmed(confirmed()),
            none().with_early_payment_confirmed(confirmed()),
            none().with_period_details("details"),
            none().with_orphan_after_s(1),
        ] {
            assert!(!options.decides_destination(), "{options:?}");
        }
    }

    #[test]
    fn test_claim_deleted_by_age_counts_from_the_first_attempt_there_could_be() {
        // On a request the earlier of its date and its acceptance, whichever clock was ahead, and
        // any time where its acceptance isn't known, since the payee alone chose its date.
        // On a Billing Period whose record isn't marked for payments by hand its start, if
        // later (Paykit spec 7.2, A claim deleted by age).
        use crate::testkit::{Party, NOW};
        use paykit_lib::periods::{AnchoredRule, Recurrence, Unit};
        const YEAR_MS: u64 = 365 * 24 * 60 * 60 * 1_000;
        let alice = Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let bob = Party::new("bob", "shop", &["paykit_request", "paykit_contacts"]);
        let now = NOW / 1_000 * 1_000;
        let period = |starts_at| {
            let rule = AnchoredRule::new(starts_at, 1, Unit::Month).unwrap();
            let schedule = Recurrence::new(rule, starts_at, None).unwrap();
            PeriodRef::from(schedule.periods(1).unwrap()[0])
        };
        let (earlier, later) = (Some(period(now - YEAR_MS)), Some(period(now + YEAR_MS)));
        for (created, accepted, period, by_hand, first) in [
            (now, Some(now + 5), None, true, now),
            (now + YEAR_MS, Some(now), None, true, now),
            (now, None, None, true, 0),
            (now + YEAR_MS, None, None, true, 0),
            (now, None, later, false, now + YEAR_MS),
            (now, None, later, true, 0),
            (now, None, earlier, false, now - YEAR_MS),
            (now, Some(now), later, false, now + YEAR_MS),
            (now, Some(now), later, true, now),
            (now, Some(now), earlier, false, now),
        ] {
            let case = format!("{created} {accepted:?} {period:?} {by_hand}");
            let body = serde_json::json!({
                "amount": { "asset": "btc", "value": "1" },
                "payment_reference": "order-1",
                "proposal_expires_at": null,
            });
            let body = body.as_object().cloned().unwrap();
            let kind = "paykit.payment_request";
            let request = bob.message_accepted(&alice, kind, body, created, accepted);
            let side = paykit_lib::records::ActivitySide::Payer;
            let mut record = crate::activity::empty(side, bob.id());
            record.manual_only = by_hand;
            let aged = |deadline, at| {
                claim_deleted_by_age(Some(&record), &request, period, deadline, None, at)
            };
            let age = first + MAX_CLAIM_AGE_MS;
            assert!(!aged(None, Some(age - 1)), "{case}");
            assert!(aged(None, Some(age)), "{case}");
            // One with a deadline is pinned to it, and without a verified time nothing is old.
            assert!(!aged(Some(now + YEAR_MS), Some(age)), "{case}");
            assert!(!aged(None, None), "{case}");
        }
    }

    /// Every state the journal can hold for an entry, as a resume's result reads it: a stage
    /// that needs the method's proof only with it (`RailPaid`, `AcceptanceOwed`), a proof
    /// with and without its message, no payment started only for an entry finished, or
    /// failed by a refused call, that the method never answered, and the recheck asking only
    /// about the method's failure.
    fn every_entry(attempt_id: AttemptId) -> Vec<EntryFacts> {
        use crate::journal::UserResolution;
        let mut all = Vec::new();
        for stage in [
            Stage::Recorded,
            Stage::Attempted,
            Stage::Paying,
            Stage::RailPaid,
            Stage::RailFailed,
            Stage::AcceptanceOwed,
            Stage::Finished,
            Stage::Abandoned,
        ] {
            for proof_msg_id in [None, Some(None), Some(Some("m"))] {
                let proof = proof_msg_id.is_some();
                for method_failed in [false, true] {
                    for ask_again in [false, true] {
                        for failed_before_call in [false, true] {
                            for user_resolved in [
                                None,
                                Some(UserResolution::Done),
                                Some(UserResolution::Unknown),
                                Some(UserResolution::Failed),
                            ] {
                                // The states the journal refuses to hold, the entry's own
                                // failure mark being the recheck's flag
                                // ([`crate::journal::members_hold`]); facts no write leaves
                                // ([`AttemptFacts::check`]); and no payment started beside
                                // the method's word, which the overlay clears.
                                if !crate::journal::members_hold(&crate::journal::EntryMembers {
                                    stage: Some(stage),
                                    proof,
                                    proof_sent: proof_msg_id.flatten().is_some(),
                                    failed_by_method: ask_again && method_failed,
                                    ask_method: ask_again && !method_failed,
                                    failed_before_call,
                                    user_resolved,
                                    ..Default::default()
                                }) || ask_again && proof
                                    || failed_before_call && method_failed
                                {
                                    continue;
                                }
                                all.push(EntryFacts {
                                    attempt_id,
                                    stage,
                                    proof,
                                    proof_msg_id: proof_msg_id.flatten().map(Into::into),
                                    method_failed,
                                    ask_again,
                                    failed_before_call,
                                    user_resolved,
                                });
                            }
                        }
                    }
                }
            }
        }
        all
    }

    #[test]
    fn test_resume_outcomes_agree_with_the_journals_for_every_pair_of_states() {
        let attempt_id = AttemptId::from_bytes([7; 16]);
        let states = every_entry(attempt_id);
        let told = [
            None,
            Some(PayOutcome::Uncertain { attempt_id }),
            Some(PayOutcome::PaidUnreported { attempt_id }),
            Some(PayOutcome::RecordHeld { attempt_id }),
            Some(PayOutcome::RecordDivergent {
                attempt_id,
                record: [1; 32],
            }),
            // What a step tells and the result never returns as told.
            Some(PayOutcome::Pending { attempt_id }),
            Some(PayOutcome::Failed {
                attempt_id,
                reason: METHOD_FAILED.into(),
            }),
        ];
        let mut checked = 0;
        let mut lost = 0;
        for was in states.iter().map(Some).chain([None]) {
            for now in &states {
                // No call takes the method's failure back ([`AttemptFacts::grows_to`]).
                if was.is_some_and(|was| was.method_failed && !now.method_failed) {
                    continue;
                }
                // Nor a proof: a journal that lost one disagrees with whatever is returned.
                let proof_lost = was.is_some_and(|was| was.proof && !now.proof);
                for told in &told {
                    let mut turns = Turns::default();
                    told.iter().for_each(|outcome| turns.tell(outcome.clone()));
                    let before: Vec<_> = was.cloned().into_iter().collect();
                    let after = [now.clone()];
                    let out = resume_outcomes(&before, &after, &turns);
                    let disagreement = resume_disagreement(&before, &after, &out);
                    if proof_lost {
                        assert!(disagreement.is_some(), "{was:?} -> {now:?}: {out:?}");
                        lost += 1;
                    } else {
                        assert_eq!(
                            disagreement, None,
                            "{was:?} -> {now:?}, told {told:?}: {out:?}"
                        );
                        checked += 1;
                    }
                }
            }
        }
        assert!(checked > 10_000 && lost > 100, "{checked} {lost}");
    }

    #[test]
    fn test_resume_outcomes_keep_what_a_step_told_of_an_open_entry() {
        let attempt_id = AttemptId::from_bytes([7; 16]);
        let open = |proof: bool| EntryFacts {
            attempt_id,
            stage: if proof {
                Stage::RailPaid
            } else {
                Stage::Paying
            },
            proof,
            proof_msg_id: None,
            method_failed: false,
            ask_again: false,
            failed_before_call: false,
            user_resolved: None,
        };
        for (proof, told) in [
            (false, PayOutcome::Uncertain { attempt_id }),
            (true, PayOutcome::PaidUnreported { attempt_id }),
            (true, PayOutcome::RecordHeld { attempt_id }),
            (
                true,
                PayOutcome::RecordDivergent {
                    attempt_id,
                    record: [1; 32],
                },
            ),
        ] {
            let mut turns = Turns::default();
            turns.tell(told.clone());
            let entry = [open(proof)];
            assert_eq!(resume_outcomes(&entry, &entry, &turns), vec![told]);
        }
    }

    #[test]
    fn test_resume_outcomes_report_a_failure_only_on_evidence() {
        use crate::journal::UserResolution;
        let attempt_id = AttemptId::from_bytes([7; 16]);
        let entry = |stage| EntryFacts {
            attempt_id,
            stage,
            proof: false,
            proof_msg_id: None,
            method_failed: false,
            ask_again: false,
            failed_before_call: false,
            user_resolved: None,
        };
        let one = |was: &EntryFacts, now: &EntryFacts| {
            let out = resume_outcomes(
                std::slice::from_ref(was),
                std::slice::from_ref(now),
                &Turns::default(),
            );
            assert!(out.len() <= 1, "{out:?}");
            out.into_iter().next()
        };
        let resolved = Some(PayOutcome::Resolved { attempt_id });
        let failed = |reason: &str| {
            Some(PayOutcome::Failed {
                attempt_id,
                reason: reason.into(),
            })
        };
        // The user's `done` or `unknown` on the claim, applied by a batch sent at another
        // entry's turn: over without a proof, and never a failure.
        for resolution in [UserResolution::Done, UserResolution::Unknown] {
            let now = EntryFacts {
                user_resolved: Some(resolution),
                ..entry(Stage::Finished)
            };
            assert_eq!(one(&entry(Stage::Attempted), &now), resolved);
        }
        // The user's `failed` is the user's.
        let now = EntryFacts {
            user_resolved: Some(UserResolution::Failed),
            ..entry(Stage::Finished)
        };
        assert_eq!(one(&entry(Stage::Paying), &now), failed(USER_FAILED));
        // Another own app resolved it on the claim: this journal holds no mark, so nothing
        // says no payment was made.
        for was in [Stage::Recorded, Stage::Attempted, Stage::Paying] {
            assert_eq!(one(&entry(was), &entry(Stage::Finished)), resolved);
        }
        // This app's own `failed` before the method's call, once its write applied.
        let now = EntryFacts {
            failed_before_call: true,
            ..entry(Stage::Finished)
        };
        assert_eq!(
            one(&entry(Stage::Attempted), &now),
            failed(NO_PAYMENT_STARTED)
        );
        // That write not through yet: the entry is open, and pending.
        assert_eq!(
            one(&entry(Stage::Attempted), &entry(Stage::Attempted)),
            Some(PayOutcome::Pending { attempt_id })
        );
        // The method's failure, whatever the recheck has done with its own flag since.
        let now = EntryFacts {
            method_failed: true,
            ..entry(Stage::Finished)
        };
        assert_eq!(one(&entry(Stage::Paying), &now), failed(METHOD_FAILED));
        // The user's `done` outlasts the method's failure.
        let now = EntryFacts {
            user_resolved: Some(UserResolution::Done),
            method_failed: true,
            ..entry(Stage::Finished)
        };
        assert_eq!(one(&entry(Stage::RailFailed), &now), resolved);
        // A proof outlasts everything else.
        let now = EntryFacts {
            proof: true,
            user_resolved: Some(UserResolution::Failed),
            method_failed: true,
            ..entry(Stage::Finished)
        };
        assert!(matches!(
            one(&entry(Stage::Paying), &now),
            Some(PayOutcome::Paid { .. })
        ));
        // Abandoned before its attempt reached the claim: no attempt to report.
        assert_eq!(one(&entry(Stage::Recorded), &entry(Stage::Abandoned)), None);
    }

    #[test]
    fn test_resume_outcomes_report_every_entry_ended_in_the_call_once() {
        let first = AttemptId::from_bytes([1; 16]);
        let second = AttemptId::from_bytes([2; 16]);
        let entry = |attempt_id, stage, proof: bool| EntryFacts {
            attempt_id,
            stage,
            proof,
            proof_msg_id: proof.then(|| "m".into()),
            method_failed: false,
            ask_again: false,
            failed_before_call: false,
            user_resolved: None,
        };
        // Both paid and unwritten; the second's outcome applied by a batch sent at the
        // first's turn, so its own turn found it finished: both are reported.
        let before = [
            entry(first, Stage::RailPaid, true),
            entry(second, Stage::RailPaid, true),
        ];
        let after = [
            entry(first, Stage::Finished, true),
            entry(second, Stage::Finished, true),
        ];
        let out = resume_outcomes(&before, &after, &Turns::default());
        assert!(
            matches!(
                out.as_slice(),
                [PayOutcome::Paid { attempt_id: a, .. }, PayOutcome::Paid { attempt_id: b, .. }]
                    if *a == first && *b == second
            ),
            "{out:?}"
        );
        assert_eq!(resume_disagreement(&before, &after, &out), None);
        // Over when the call began: nothing, unless its payment was found made after all.
        let over = [entry(first, Stage::Finished, false)];
        assert!(resume_outcomes(&over, &over, &Turns::default()).is_empty());
        let found = [entry(first, Stage::Finished, true)];
        assert!(matches!(
            resume_outcomes(&over, &found, &Turns::default()).as_slice(),
            [PayOutcome::Paid { .. }]
        ));
        assert!(resume_outcomes(&found, &found, &Turns::default()).is_empty());
        // Opened again by a payment found made after its failure was written: its open form,
        // then paid by the call that finishes it.
        let reopened = [entry(first, Stage::RailPaid, true)];
        assert!(matches!(
            resume_outcomes(&over, &reopened, &Turns::default()).as_slice(),
            [PayOutcome::PaidOutcomeUnwritten { .. }]
        ));
        assert!(matches!(
            resume_outcomes(&reopened, &found, &Turns::default()).as_slice(),
            [PayOutcome::Paid { .. }]
        ));
    }

    #[test]
    fn test_resume_disagreement_refuses_each_broken_rule() {
        let first = AttemptId::from_bytes([1; 16]);
        let second = AttemptId::from_bytes([2; 16]);
        let entry = |attempt_id, stage, proof: bool| EntryFacts {
            attempt_id,
            stage,
            proof,
            proof_msg_id: None,
            method_failed: false,
            ask_again: false,
            failed_before_call: false,
            user_resolved: None,
        };
        let before = [
            entry(first, Stage::RailPaid, true),
            entry(second, Stage::RailPaid, true),
        ];
        let after = [
            entry(first, Stage::Finished, true),
            entry(second, Stage::Finished, true),
        ];
        let out = resume_outcomes(&before, &after, &Turns::default());
        assert_eq!(resume_disagreement(&before, &after, &out), None);
        // An entry ended in the call and left out.
        assert!(resume_disagreement(&before, &after, &out[..1]).is_some());
        // One told twice.
        let twice = [out[0].clone(), out[0].clone(), out[1].clone()];
        assert!(resume_disagreement(&before, &after, &twice).is_some());
        // An entry gone from the journal before the call ends.
        assert!(resume_disagreement(&before, &after[..1], &out[..1]).is_some());
        // A proof lost.
        let lost = [entry(first, Stage::Finished, false), after[1].clone()];
        let told = resume_outcomes(&before, &lost, &Turns::default());
        assert!(resume_disagreement(&before, &lost, &told).is_some());
        // A failure with no evidence that no payment was made.
        let ended = [entry(first, Stage::Finished, false)];
        let unfounded = [PayOutcome::Failed {
            attempt_id: first,
            reason: METHOD_FAILED.into(),
        }];
        assert!(
            resume_disagreement(&[entry(first, Stage::Paying, false)], &ended, &unfounded)
                .is_some()
        );
        // An outcome of no entry.
        let stranger = [PayOutcome::Pending {
            attempt_id: AttemptId::from_bytes([9; 16]),
        }];
        assert!(resume_disagreement(&[], &[], &stranger).is_some());
    }

    #[test]
    fn test_attempt_facts_only_grow_and_survive_every_older_copy() {
        use crate::journal::AttemptFacts;
        let attempt = AttemptId::from_bytes([7; 16]);
        let none = AttemptFacts::of(&attempt);
        let proof: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(r#"{"ref":"a"}"#).unwrap();
        let paid = AttemptFacts {
            proof: Some(proof.clone()),
            paid_at_ms: Some(5),
            method_failed: true,
            ..none.clone()
        };
        let sent = AttemptFacts {
            proof_msg_id: Some("m".into()),
            ..paid.clone()
        };
        // A write that would take the proof, the `msg_id` it was sent under or the method's
        // failure back, or name another attempt, is refused.
        for lost in [
            AttemptFacts {
                proof: None,
                paid_at_ms: None,
                proof_msg_id: None,
                ..sent.clone()
            },
            AttemptFacts {
                proof_msg_id: None,
                ..sent.clone()
            },
            AttemptFacts {
                proof_msg_id: Some("other".into()),
                ..sent.clone()
            },
            AttemptFacts {
                method_failed: false,
                ..sent.clone()
            },
            AttemptFacts {
                attempt_id: AttemptId::from_bytes([8; 16]).to_text(),
                ..sent.clone()
            },
        ] {
            assert!(!sent.grows_to(&lost), "{lost:?}");
        }
        assert!(paid.grows_to(&sent));
        // The claim's failure the proof was learned with is never taken back, a restore
        // keeps it from either copy, and it is held only with a proof.
        let on_failed_claim = AttemptFacts {
            failed_on_claim: true,
            ..sent.clone()
        };
        assert!(sent.grows_to(&on_failed_claim));
        assert!(!on_failed_claim.grows_to(&sent));
        assert!(
            sent.clone()
                .merged(on_failed_claim.clone())
                .unwrap()
                .failed_on_claim
        );
        assert!(
            on_failed_claim
                .clone()
                .merged(none.clone())
                .unwrap()
                .failed_on_claim
        );
        assert!(AttemptFacts {
            failed_on_claim: true,
            ..none.clone()
        }
        .check()
        .is_err());
        // The recheck's own flag may go.
        let asking = AttemptFacts {
            method_failed: true,
            ask_again: true,
            ..none.clone()
        };
        assert!(asking.grows_to(&AttemptFacts {
            ask_again: false,
            ..asking.clone()
        }));
        // A restore keeps what either copy holds, the `msg_id` with its proof.
        let merged = none.clone().merged(sent.clone()).unwrap();
        assert_eq!(merged.proof.as_ref(), Some(&proof));
        assert_eq!(merged.proof_msg_id.as_deref(), Some("m"));
        assert!(merged.method_failed && !merged.ask_again);
        assert!(sent.grows_to(&merged.clone().merged(asking.clone()).unwrap()));
        // One proof in both copies, its time and message in only one: both are kept, either
        // way round, and both operands grow to the merge.
        let no_time_sent = AttemptFacts {
            paid_at_ms: None,
            ..sent.clone()
        };
        for (left, right) in [
            (paid.clone(), sent.clone()),
            (sent.clone(), paid.clone()),
            (no_time_sent.clone(), paid.clone()),
            (paid.clone(), no_time_sent.clone()),
        ] {
            let merged = left.clone().merged(right.clone()).unwrap();
            assert_eq!(merged.proof_msg_id.as_deref(), Some("m"));
            assert_eq!(merged.paid_at_ms, Some(5));
            assert!(left.grows_to(&merged) && right.grows_to(&merged));
        }
        // Unequal present immutable values (different proofs or payment times) never merge in
        // either order.
        let other_proof: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(r#"{"ref":"b"}"#).unwrap();
        for (what, conflicting) in [
            (
                "different proof",
                AttemptFacts {
                    proof: Some(other_proof),
                    ..sent.clone()
                },
            ),
            (
                "different paid_at_ms",
                AttemptFacts {
                    paid_at_ms: Some(9),
                    ..sent.clone()
                },
            ),
        ] {
            assert!(
                sent.clone().merged(conflicting.clone()).is_err(),
                "{what} (sent vs conflicting)"
            );
            assert!(
                conflicting.merged(sent.clone()).is_err(),
                "{what} (conflicting vs sent)"
            );
        }
        // When proofs and payment times agree, differing `proof_msg_id` values (two healthy
        // stores' own send records) merge preferring the second operand (`other`, the
        // installation's record during `backup.merged(kept)`).
        let other_sent = AttemptFacts {
            proof_msg_id: Some("other".into()),
            ..sent.clone()
        };
        assert_eq!(
            sent.clone()
                .merged(other_sent.clone())
                .unwrap()
                .proof_msg_id
                .as_deref(),
            Some("other")
        );
        assert_eq!(
            other_sent
                .merged(sent.clone())
                .unwrap()
                .proof_msg_id
                .as_deref(),
            Some("m")
        );
        // Two attempts' facts never merge.
        assert!(sent
            .clone()
            .merged(AttemptFacts::of(&AttemptId::from_bytes([8; 16])))
            .is_err());
        // Facts no write could leave are refused: of no attempt, a time or a `msg_id`
        // without a proof, or the recheck asking beside a proof.
        for held in [
            AttemptFacts::default(),
            AttemptFacts {
                paid_at_ms: Some(1),
                ..none.clone()
            },
            AttemptFacts {
                proof_msg_id: Some("m".into()),
                ..none.clone()
            },
            AttemptFacts {
                ask_again: true,
                ..paid.clone()
            },
        ] {
            assert!(held.check().is_err(), "{held:?}");
        }
        let asking_without_word = AttemptFacts {
            ask_again: true,
            ..none.clone()
        };
        assert!(
            sent.check().is_ok()
                && asking.check().is_ok()
                && asking_without_word.check().is_ok()
                && none.check().is_ok()
        );
    }

    #[test]
    fn test_attempt_facts_keep_the_first_sighting_of_a_payment() {
        use crate::journal::{AttemptFacts, PaidSeen, PaidSource};
        // Facts of one attempt: a restore merges only facts that could be held.
        let none = AttemptFacts::of(&AttemptId::from_bytes([7; 16]));
        let seen = |source, obligation, first_seen_ms| AttemptFacts {
            paid_seen: Some(PaidSeen {
                source,
                obligation,
                first_seen_ms,
            }),
            ..none.clone()
        };
        let signed = seen(PaidSource::SignedDone, [1; 32], 10);
        // A sighting is never taken back or replaced, and the ledger's drop never undone.
        assert!(!signed.grows_to(&none));
        assert!(!signed.grows_to(&seen(PaidSource::PaidHistory, [1; 32], 5)));
        assert!(none.grows_to(&signed));
        let dropped = AttemptFacts {
            ledger_dropped: true,
            ..signed.clone()
        };
        assert!(signed.grows_to(&dropped) && !dropped.grows_to(&signed));
        // A restore keeps the earlier of two sightings, either way round, and a sighting
        // either copy holds.
        let history = seen(PaidSource::PaidHistory, [1; 32], 5);
        for (a, b) in [(&signed, &history), (&history, &signed)] {
            let merged = a.clone().merged(b.clone()).unwrap();
            assert_eq!(merged.paid_seen, history.paid_seen);
        }
        let merged = none.clone().merged(signed.clone()).unwrap();
        assert_eq!(merged.paid_seen, signed.paid_seen);
        assert!(
            dropped
                .clone()
                .merged(signed.clone())
                .unwrap()
                .ledger_dropped
        );
        // Two sightings of different obligations are a corrupt store.
        assert!(signed
            .merged(seen(PaidSource::PayerProof { dated: true }, [2; 32], 1))
            .is_err());
    }

    #[test]
    fn test_attempt_facts_replace_the_methods_proof_by_an_independent_sighting() {
        use crate::journal::{AttemptFacts, PaidSeen, PaidSource};
        let none = AttemptFacts::of(&AttemptId::from_bytes([7; 16]));
        let seen = |source, obligation, first_seen_ms| AttemptFacts {
            paid_seen: Some(PaidSeen {
                source,
                obligation,
                first_seen_ms,
            }),
            ..none.clone()
        };
        let proof = seen(PaidSource::MethodProof, [1; 32], 5);
        let shown = seen(PaidSource::ClaimShowsDone, [1; 32], 3);
        // The method's proof stands above a weak sighting and below every strong source
        // independent of it, which replaces it and is never replaced by it; it keeps the
        // facts no longer than its entry and record, the independent one while the ledger may
        // list the attempt (Paykit spec 8.3).
        assert!(shown.grows_to(&proof) && !proof.grows_to(&shown));
        assert!(!proof.keeps_sighting());
        for independent in [
            PaidSource::PaidHistory,
            PaidSource::SignedDone,
            PaidSource::PayerProof { dated: true },
        ] {
            let other = seen(independent, [1; 32], 10);
            assert!(proof.grows_to(&other), "{independent:?}");
            assert!(!other.grows_to(&proof), "{independent:?}");
            assert!(
                !proof.grows_to(&seen(independent, [2; 32], 10)),
                "{independent:?}"
            );
            assert!(other.keeps_sighting(), "{independent:?}");
            // A restore keeps the independent one, whichever was seen first.
            for (a, b) in [(&proof, &other), (&other, &proof)] {
                let merged = a.clone().merged(b.clone()).unwrap();
                assert_eq!(merged.paid_seen, other.paid_seen, "{independent:?}");
            }
        }
    }

    #[test]
    fn test_attempt_facts_replace_a_weak_sighting_only_by_a_strong_one() {
        use crate::journal::{AttemptFacts, PaidSeen, PaidSource};
        let none = AttemptFacts::of(&AttemptId::from_bytes([7; 16]));
        let seen = |source, obligation, first_seen_ms| AttemptFacts {
            paid_seen: Some(PaidSeen {
                source,
                obligation,
                first_seen_ms,
            }),
            ..none.clone()
        };
        // Strong and weak sources (Paykit spec 7.2, "Failed means definitively not paid").
        for strong in [
            PaidSource::MethodProof,
            PaidSource::PaidHistory,
            PaidSource::SignedDone,
            PaidSource::PayerProof { dated: true },
        ] {
            assert!(strong.is_strong(), "{strong:?}");
        }
        for weak in [
            PaidSource::ClaimShowsDone,
            PaidSource::PayerProof { dated: false },
        ] {
            assert!(!weak.is_strong(), "{weak:?}");
        }
        let shown = seen(PaidSource::ClaimShowsDone, [1; 32], 5);
        let undated = seen(PaidSource::PayerProof { dated: false }, [1; 32], 3);
        let history = seen(PaidSource::PaidHistory, [1; 32], 10);
        // A weak sighting a record kept from before holds gives way to the first strong one of
        // the same obligation, and to nothing else; a strong one never goes back to weak.
        assert!(shown.grows_to(&history));
        assert!(!shown.grows_to(&undated) && !shown.grows_to(&none));
        assert!(!shown.grows_to(&seen(PaidSource::PaidHistory, [2; 32], 10)));
        assert!(!history.grows_to(&shown));
        // Only a strong sighting outlives its journal entry.
        assert!(history.keeps_sighting() && !shown.keeps_sighting());
        // A restore keeps the strong sighting over a weak one, in either order, and both
        // copies grow to it; of two weak ones, the earlier.
        for (a, b) in [(&shown, &history), (&history, &shown)] {
            let merged = a.clone().merged(b.clone()).unwrap();
            assert_eq!(merged.paid_seen, history.paid_seen);
            assert!(a.grows_to(&merged) && b.grows_to(&merged));
        }
        let merged = shown.clone().merged(undated.clone()).unwrap();
        assert_eq!(merged.paid_seen, undated.paid_seen);
        // A weak sighting of another obligation is a corrupt store too.
        assert!(shown
            .merged(seen(PaidSource::SignedDone, [2; 32], 1))
            .is_err());
    }

    #[test]
    fn test_failure_past_recheck_follows_ask_again() {
        let base = EntryFacts {
            attempt_id: AttemptId::from_bytes([7; 16]),
            stage: Stage::Finished,
            proof: false,
            proof_msg_id: None,
            method_failed: true,
            ask_again: true,
            failed_before_call: false,
            user_resolved: None,
        };
        assert!(!failure_past(Work::Recheck, &base));
        let cleared = EntryFacts {
            ask_again: false,
            ..base
        };
        assert!(failure_past(Work::Recheck, &cleared));
    }

    fn is_client(error: &PaykitError, expected: &ClientRefusal) -> bool {
        matches!(error, PaykitError::Client(AppError::Refused(refusal)) if refusal == expected)
    }

    #[test]
    fn test_pay_gate_client_refusal_is_returned_from_a_first_handoff() {
        for refusal in [
            ClientRefusal::Stopped,
            ClientRefusal::Left,
            ClientRefusal::Paused,
            ClientRefusal::RecoveryRequired { generation: 3 },
        ] {
            let FirstHold::Return(error) = first_handoff_hold(Held::Client(refusal.clone())) else {
                panic!("{refusal:?} wrote the attempt failed");
            };
            assert!(is_client(&error, &refusal), "{error:?}");
        }
        // Writes go on: the attempt is closed, as before the client's refusal was typed.
        let wait = ClientRefusal::NotNow("reconcile mode".into());
        let FirstHold::Fail(Refusal::HeldForUser(crate::HeldForUserReason::DispatchClient(why))) =
            first_handoff_hold(Held::Client(wait.clone()))
        else {
            panic!("reconcile mode left the attempt open");
        };
        assert_eq!(why, wait.to_string());
    }

    #[test]
    fn test_pay_gate_repeat_is_pending_only_for_a_wait() {
        let attempt = AttemptId::from_bytes([4; 16]);
        for refusal in [
            ClientRefusal::Stopped,
            ClientRefusal::Left,
            ClientRefusal::Paused,
            ClientRefusal::RecoveryRequired { generation: 3 },
        ] {
            let held = repeat_hold(Held::Client(refusal.clone()), attempt);
            assert!(
                matches!(&held, Err(error) if is_client(error, &refusal)),
                "{held:?}"
            );
        }
        assert!(matches!(
            repeat_hold(
                Held::Client(ClientRefusal::NotNow("clocks".into())),
                attempt
            ),
            Ok(PayOutcome::Pending { .. })
        ));
        assert!(matches!(
            repeat_hold(
                Held::Check(Refusal::NotNow(crate::NotNowReason::ReadAgain("not yet"))),
                attempt
            ),
            Ok(PayOutcome::Pending { .. })
        ));
        // The payer pass a reconcile owes is waited for, never "may be paid" (Paykit spec 7.3).
        assert!(matches!(
            repeat_hold(Held::Check(crate::hold::payer_pass_refusal()), attempt),
            Ok(PayOutcome::Pending { .. })
        ));

        assert!(matches!(
            repeat_hold(Held::Check(Refusal::Destination("expired".into())), attempt),
            Ok(PayOutcome::Uncertain { .. })
        ));
    }

    #[test]
    fn test_pay_automatic_hold_is_the_users_to_answer() {
        use crate::floor::SharedFloor;
        for hold in [
            AutomaticHold::Blocked,
            AutomaticHold::Floor(SharedFloor::Known(Some(70))),
            AutomaticHold::Restore,
            AutomaticHold::Paused,
        ] {
            assert_eq!(
                hold.refusal(),
                Refusal::HeldForUser(crate::HeldForUserReason::HeldFromAutomatic),
                "{hold:?}"
            );
        }
    }

    #[test]
    fn test_pay_automatic_hold_waits_for_a_floor_not_known() {
        use crate::floor::{FloorUnknown, SharedFloor};
        // A floor not read yet, and one that needs rewriting, are waits a receive clears.
        for wait in [
            SharedFloor::Unknown(FloorUnknown::Unread),
            SharedFloor::Rewrite(Some(5)),
        ] {
            assert!(matches!(
                AutomaticHold::Floor(wait).refusal(),
                Refusal::NotNow(crate::NotNowReason::ReadAgain(why)) if why.contains("block floor")
            ));
        }
        // A floor that is gone is no wait a read clears: paid by hand.
        assert_eq!(
            AutomaticHold::Floor(SharedFloor::Unknown(FloorUnknown::Gone)).refusal(),
            Refusal::HeldForUser(crate::HeldForUserReason::HeldFromAutomatic)
        );
    }

    #[test]
    fn test_pay_no_wallet_wide_stop_is_told_once_the_method_was_called() {
        use pubky_dispatch_client::app::StoreFailure;
        // Every kind of wallet-wide stop a host is told of: a removed app, a recovery, the
        // store, a pause, and a protocol's store failing behind a kept batch.
        let stops = || {
            vec![
                Refusal::AppRemoved.into(),
                PaykitError::Client(AppError::Refused(ClientRefusal::Stopped)),
                PaykitError::Client(AppError::Alarm(
                    pubky_dispatch_client::app::Alarm::Rollback {
                        reason: "seen".into(),
                    },
                )),
                PaykitError::Client(AppError::Store(StoreError::Unavailable)),
                held_back(ClientRefusal::Paused),
                PaykitError::Client(AppError::Kept {
                    batch_id: [1; 16],
                    error: Box::new(AppError::Protocol(StoreFailure::unavailable(
                        StoreError::Unavailable,
                    ))),
                }),
            ]
        };
        let attempt_id = AttemptId::from_bytes([7; 16]);
        let paying = crate::journal::tests::paying([2; 32], [3; 32]);
        let mut paid = paying.clone();
        paid.rail_proof = Some(serde_json::Map::new());
        paid.enter_stage(Stage::RailPaid);
        let mut failed = paying.clone();
        failed.enter_stage(Stage::RailFailed);
        for (which, stop) in stops().into_iter().enumerate() {
            assert!(stops_resume(&stop), "{stop:?}");
            // The method may have paid: pending, as also where the call has the method's
            // failure, or the journal does and the call has learned otherwise.
            for (call, held) in [
                (&paying, Some(&paying)),
                (&failed, Some(&paying)),
                (&failed, None),
                (&paying, Some(&failed)),
            ] {
                let error = stops().remove(which);
                assert_eq!(
                    told_of_a_failed_call(call, held, false, error).unwrap(),
                    PayOutcome::Pending { attempt_id }
                );
            }
            // The method's proof is journaled: paid and unreported, also where the call holds
            // the method's failure, or the journal can't be read any more.
            for (call, held) in [(&paid, Some(&paid)), (&failed, Some(&paid)), (&paid, None)] {
                let error = stops().remove(which);
                assert_eq!(
                    told_of_a_failed_call(call, held, false, error).unwrap(),
                    PayOutcome::PaidUnreported { attempt_id }
                );
            }
            // The method's failure is journaled, and nothing puts it in doubt: nothing was
            // paid, and the stop is told. In doubt, it is pending.
            let error = stops().remove(which);
            assert_eq!(
                told_of_a_failed_call(&failed, Some(&failed), true, error).unwrap(),
                PayOutcome::Pending { attempt_id }
            );
            assert!(told_of_a_failed_call(&failed, Some(&failed), false, stop).is_err());
        }
    }

    #[test]
    fn test_pay_gate_resume_stops_only_at_a_wallet_wide_stop() {
        // A wallet-wide stop ends the resume, kept or not.
        let kept = |refusal| {
            PaykitError::Client(AppError::Kept {
                batch_id: [1; 16],
                error: Box::new(AppError::Refused(refusal)),
            })
        };
        for stop in [
            ClientRefusal::Stopped,
            ClientRefusal::Left,
            ClientRefusal::Gone,
            ClientRefusal::Paused,
            ClientRefusal::RecoveryRequired { generation: 3 },
        ] {
            assert!(stops_resume(&held_back(stop.clone())), "{stop:?}");
            assert!(stops_resume(&kept(stop)));
        }
        let alarm = AppError::Alarm(pubky_dispatch_client::app::Alarm::Rollback {
            reason: "seen".into(),
        });
        assert!(stops_resume(&PaykitError::Client(alarm)));
        assert!(stops_resume(&PaykitError::Client(AppError::Store(
            StoreError::Unavailable
        ))));
        assert!(stops_resume(&Refusal::AppRemoved.into()));
        let answer = |code: pubky_dispatch_core::http::ErrorCode| {
            PaykitError::Client(AppError::Dispatch(ClientError::Dispatch {
                status: code.status(),
                code,
                message: String::new(),
                current: serde_json::Value::Null,
                known_version: None,
                retry_after: None,
                head_present: false,
            }))
        };
        use pubky_dispatch_core::http::ErrorCode as E;
        // So does the Dispatch's answer that the app is no longer current, or that the account
        // awaits a recovery.
        assert!(stops_resume(&answer(E::NotCurrent)));
        assert!(stops_resume(&answer(E::CertExpired)));
        assert!(stops_resume(&answer(E::RecoveryRequired)));
        // A wait leaves its entry for the next resume and says nothing more: the Dispatch
        // client's refusal for now, kept or not, a service answer a retry may pass, the
        // network, the own Dispatch or identity.json for now, a conflict, the method's history
        // unreachable for now.
        // A client failure inside a kept batch, for each row: wrappers are judged by the
        // failure inside them (`AppError::Ahead`, which can't be built here, unwraps the same).
        let kept_of = |error: &PaykitError| match error {
            PaykitError::Client(inner) => Some(PaykitError::Client(AppError::Kept {
                batch_id: [2; 16],
                error: Box::new(inner.clone()),
            })),
            _ => None,
        };
        let unsigned = |status| {
            PaykitError::Client(AppError::Dispatch(ClientError::BadServiceSignature {
                status,
            }))
        };
        let transport = |error| PaykitError::Client(AppError::Transport(error));
        // A code the client doesn't know, read by its status (Dispatch wire 7.6).
        let unknown_code = |status| {
            PaykitError::Client(AppError::Dispatch(ClientError::UnknownCode {
                status,
                code: "a_later_code".into(),
                retry_after: None,
            }))
        };
        for waits in [
            unknown_code(408),
            unknown_code(425),
            unknown_code(429),
            unknown_code(500),
            unknown_code(503),
            answer(E::Conflict),
            answer(E::Unavailable),
            answer(E::RateLimited),
            answer(E::StaleTimestamp),
            PaykitError::Client(AppError::Dispatch(ClientError::BodyUnread {
                status: 429,
                code: E::RateLimited,
                retry_after: None,
            })),
            lost().into(),
            PaykitError::Rail(crate::RailError::Unavailable("busy".into())),
            PaykitError::Refused(Refusal::DispatchUnavailable("down".into())),
            PaykitError::Refused(Refusal::IdentityUnavailable("refresh".into())),
            PaykitError::Conflict("record".into()),
            // The pinned client's own temporary failures, kept or not (Dispatch spec 12.7,
            // Dispatch wire 7.1).
            PaykitError::Client(AppError::NotAnsweringAsAccount { since_ms: 1 }),
            PaykitError::Client(AppError::Kept {
                batch_id: [1; 16],
                error: Box::new(AppError::NotAnsweringAsAccount { since_ms: 1 }),
            }),
            unsigned(503),
            PaykitError::Client(AppError::Kept {
                batch_id: [1; 16],
                error: Box::new(AppError::Dispatch(ClientError::BadServiceSignature {
                    status: 502,
                })),
            }),
            PaykitError::Client(AppError::ExpiredUnsent),
            PaykitError::Client(AppError::Dispatch(ClientError::StaleAnswer {
                server_time_ms: 1,
            })),
            answer(E::Staged),
            transport(TransportError::Timeout),
            transport(TransportError::UnreadableSignedHeader { status: 504 }),
            held_back(ClientRefusal::NotNow("not opened yet".into())),
            kept(ClientRefusal::NotNow("not opened yet".into())),
        ] {
            assert!(!stops_resume(&waits), "{waits:?}");
            assert!(entry_waits(&waits), "{waits:?}");
            // A resume says nothing of a wait, but for the client's refusal for now, whose
            // cause it can't tell.
            let not_now = format!("{waits:?}").contains("NotNow");
            assert_eq!(left_for_next_resume(&waits), !not_now, "{waits:?}");
            // The same failure inside a kept batch is judged the same.
            if let Some(kept) = kept_of(&waits) {
                assert!(!stops_resume(&kept), "{kept:?}");
                assert!(entry_waits(&kept), "{kept:?}");
            }
        }
        // Anything else is no wait: a later resume meets it again until someone acts, so the
        // call returns it once every entry is visited.
        for returned in [
            kept(ClientRefusal::Usage("bound".into())),
            held_back(ClientRefusal::DenyListFull { over: 1 }),
            answer(E::PermissionMissing),
            answer(E::NotFound),
            answer(E::QuotaExceeded),
            unknown_code(400),
            unknown_code(403),
            unknown_code(404),
            unknown_code(409),
            unsigned(404),
            answer(E::Moved),
            PaykitError::Client(AppError::Dispatch(ClientError::InvalidResponse(
                "member".into(),
            ))),
            transport(TransportError::InvalidRequest("header".into())),
            may_not_attempt(ClientRefusal::NotNow("reconcile mode".into())),
            PaykitError::Client(AppError::Kept {
                batch_id: [1; 16],
                error: Box::new(AppError::Dispatch(ClientError::Dispatch {
                    status: 429,
                    code: E::QuotaExceeded,
                    message: String::new(),
                    current: serde_json::Value::Null,
                    known_version: None,
                    retry_after: None,
                    head_present: false,
                })),
            }),
            transport(TransportError::FirstSendUnavailable),
            transport(TransportError::FirstSendExpired),
            PaykitError::Client(AppError::Dispatch(ClientError::BodyUnread {
                status: 413,
                code: E::TooLarge,
                retry_after: None,
            })),
            transport(TransportError::Refused("origin".into())),
            transport(TransportError::TooLarge(1)),
            transport(TransportError::UnreadableSignedHeader { status: 400 }),
            PaykitError::Client(AppError::Dispatch(ClientError::InvalidResponse(
                "member".into(),
            ))),
            PaykitError::Client(AppError::Dispatch(ClientError::Unpinned)),
            PaykitError::Client(AppError::InvalidData("member".into())),
            answer(E::StaleEpoch),
            answer(E::Moved),
            PaykitError::Refused(Refusal::HeldForUser(crate::HeldForUserReason::Unresolved(
                "reconcile",
            ))),
            PaykitError::Client(AppError::Transport(TransportError::Refused(
                "origin".into(),
            ))),
            PaykitError::Rail(crate::RailError::Refused("no".into())),
            PaykitError::Refused(Refusal::NotFound),
            PaykitError::Refused(Refusal::IdentityUnconfirmed),
        ] {
            assert!(!stops_resume(&returned), "{returned:?}");
            assert!(!entry_waits(&returned), "{returned:?}");
            assert!(!left_for_next_resume(&returned), "{returned:?}");
            if let Some(kept) = kept_of(&returned) {
                assert!(!stops_resume(&kept), "{kept:?}");
                assert!(!entry_waits(&kept), "{kept:?}");
            }
        }
        for stop in [answer(E::NotCurrent), held_back(ClientRefusal::Left)] {
            assert!(!entry_waits(&stop), "{stop:?}");
        }
        // This SDK's own wait is one: a later read clears it with no one acting.
        let wait = PaykitError::Refused(Refusal::NotNow(crate::NotNowReason::ReadAgain("read")));
        assert!(entry_waits(&wait) && !stops_resume(&wait));
        assert!(left_for_next_resume(&wait));
    }

    #[test]
    fn test_pay_attempt_refused_at_its_batch_waits_for_the_user_only_while_the_client_holds_it() {
        let not_now = |why: &str| ClientRefusal::NotNow(why.into());
        // A reconcile that began between the gate and the batch holds the attempt for the user.
        let held = attempt_refused(not_now("batch"), Err(not_now("reconcile mode")));
        assert!(
            matches!(
                held,
                PaykitError::Refused(Refusal::HeldForUser(
                    crate::HeldForUserReason::DispatchClient(_)
                ))
            ),
            "{held:?}"
        );
        assert!(!held.is_wait());
        // A stop met meanwhile comes as itself.
        let stopped = attempt_refused(not_now("batch"), Err(ClientRefusal::Stopped));
        assert!(stops_resume(&stopped), "{stopped:?}");
        // With no hold on attempts, or for another refusal, the client's own answer stands.
        let other = attempt_refused(not_now("no key yet"), Ok(()));
        assert!(other.is_wait(), "{other:?}");
        let bound = attempt_refused(
            ClientRefusal::Usage("bound".into()),
            Err(not_now("reconcile mode")),
        );
        assert!(
            matches!(
                bound,
                PaykitError::Client(AppError::Refused(ClientRefusal::Usage(_)))
            ),
            "{bound:?}"
        );
    }

    #[test]
    fn test_pay_gate_payment_refuses_early_only_what_no_read_clears() {
        assert!(refused_for_good(&ClientRefusal::Stopped));
        assert!(refused_for_good(&ClientRefusal::Left));
        assert!(refused_for_good(&ClientRefusal::Paused));
        assert!(!refused_for_good(&ClientRefusal::RecoveryRequired {
            generation: 3
        }));
        assert!(!refused_for_good(&ClientRefusal::NotNow("clocks".into())));
    }

    fn lost() -> AppError {
        AppError::Transport(TransportError::Connect("down".into()))
    }

    const COPIES: [DispatchCopy; 4] = [
        DispatchCopy::Read,
        DispatchCopy::Unavailable,
        DispatchCopy::Stale,
        DispatchCopy::Pending,
    ];

    fn unread_copies() -> impl Iterator<Item = DispatchCopy> {
        COPIES.into_iter().filter(|c| *c != DispatchCopy::Read)
    }

    fn answer(copy: DispatchCopy, learned_nothing: bool, confirmed: bool) -> Answer {
        Answer {
            copy,
            learned_nothing,
            confirmed,
        }
    }

    #[test]
    fn test_fence_news_unread_names_only_the_states_known_to_read_nothing() {
        assert!(!unread(DispatchCopy::Read));
        for copy in [
            DispatchCopy::Unavailable,
            DispatchCopy::Stale,
            DispatchCopy::Pending,
        ] {
            assert!(unread(copy), "{copy:?}");
        }
    }

    #[test]
    fn test_fence_news_confirming_answer_goes_on_for_either_initiator() {
        for by in [Initiator::User, Initiator::Automatic] {
            for basis in COPIES {
                let confirming = answer(DispatchCopy::Read, false, true);
                assert_eq!(fence_news(true, basis, confirming, by), FenceNews::Confirms);
            }
        }
    }

    #[test]
    fn test_fence_news_same_document_unread_on_both_sides_is_none_by_hand() {
        for basis in unread_copies() {
            for copy in unread_copies() {
                for confirmed in [false, true] {
                    let unread = answer(copy, true, confirmed);
                    assert_eq!(
                        fence_news(true, basis, unread, Initiator::User),
                        FenceNews::None,
                        "{basis:?} {copy:?}"
                    );
                    // An automatic payment is no looser than before.
                    assert_eq!(
                        fence_news(true, basis, unread, Initiator::Automatic),
                        FenceNews::Holds,
                        "{basis:?} {copy:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_fence_news_answer_that_learned_anything_behind_an_unread_status_holds() {
        // The lookup learned something for this answer, though the identity it finished
        // with carries a failure: a copy read behind a newer lookup's failure, or a copy or
        // a freeze a service gave before the lookup failed. That is news.
        for by in [Initiator::User, Initiator::Automatic] {
            for basis in unread_copies() {
                for copy in unread_copies() {
                    for confirmed in [false, true] {
                        assert_eq!(
                            fence_news(true, basis, answer(copy, false, confirmed), by),
                            FenceNews::Holds,
                            "{basis:?} {copy:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn test_fence_news_read_basis_with_an_unread_answer_holds() {
        for by in [Initiator::User, Initiator::Automatic] {
            for copy in unread_copies() {
                for (learned_nothing, confirmed) in [(true, false), (true, true), (false, false)] {
                    assert_eq!(
                        fence_news(
                            true,
                            DispatchCopy::Read,
                            answer(copy, learned_nothing, confirmed),
                            by
                        ),
                        FenceNews::Holds,
                        "{copy:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_fence_news_another_document_or_an_unconfirmed_read_holds() {
        for by in [Initiator::User, Initiator::Automatic] {
            for basis in COPIES {
                for copy in COPIES {
                    for learned_nothing in [false, true] {
                        for confirmed in [false, true] {
                            assert_eq!(
                                fence_news(
                                    false,
                                    basis,
                                    answer(copy, learned_nothing, confirmed),
                                    by
                                ),
                                FenceNews::Holds,
                                "{basis:?} {copy:?}"
                            );
                        }
                    }
                }
                // A read Dispatch copy of the same document that doesn't confirm it is news.
                assert_eq!(
                    fence_news(true, basis, answer(DispatchCopy::Read, false, false), by),
                    FenceNews::Holds,
                    "{basis:?}"
                );
            }
        }
    }

    #[test]
    fn test_restored_payment_compares_the_signed_occurrence_and_method_result() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../specs/v0.2/vectors/sealed.json")).unwrap();
        let period = vectors["activity_records"]["accepted"].as_array().unwrap().iter()
            .find(|r| r["name"] == "a period record whose proof names earlier details, with later ones in earlier_details").unwrap();
        let value: serde_json::Value =
            serde_json::from_str(period["value"].as_str().unwrap()).unwrap();
        let payee =
            pubky_dispatch_core::enc::pubky_key(value["counterparty"].as_str().unwrap()).unwrap();
        let signed = StoredMessage::read(&value["proof"], &payee).unwrap();
        let Body::PaymentProof(proof) = signed.body() else {
            panic!("expected a payment proof")
        };
        let payer = signed.sender();
        let app = signed.cert().app_id();
        let refs = &signed.message().refs;
        let matches = |expected: &PaymentProof| {
            matches_paid_proof(&signed, payer, app, payee, refs, expected)
        };
        assert!(matches(proof));
        assert!(!matches_paid_proof(&signed, payee, app, payer, refs, proof));
        assert!(!matches_paid_proof(
            &signed, payer, [0; 16], payee, refs, proof
        ));
        assert!(!matches_paid_proof(
            &signed,
            payer,
            app,
            payee,
            &[[0; 32]],
            proof
        ));
        let mut other = proof.clone();
        other.attempt_id = AttemptId::from_bytes([0; 16]);
        assert!(!matches(&other));
        let mut other = proof.clone();
        other.billing_period.as_mut().unwrap().ends_at += 1;
        assert!(!matches(&other));
        let mut other = proof.clone();
        other.payment_app_id = [0; 16];
        assert!(!matches(&other));
        let mut other = proof.clone();
        other.proof.clear();
        assert!(!matches(&other));
    }

    #[test]
    fn test_pricing_period_without_rates_keeps_the_requested_asset_constraint() {
        let mut body =
            crate::periods::tests::monthly(Some(serde_json::json!({ "type": "per_period" })));
        body.amount.value = paykit_lib::Decimal::new("1.001").unwrap();
        let request = RequestRef {
            payee: [1; 32],
            request_hash: [2; 32],
        };
        let pricing = Pricing::of_request(&body, request, None, Initiator::User);
        let rail = crate::rail::FakeRail::new();
        let own = PaymentEndpointIdentifier::new("usd-ach-account").unwrap();
        let other = PaymentEndpointIdentifier::new("btc-lightning-bolt11").unwrap();
        let Priced::Plain(amount) = pricing.price(&rail, &own, |_| true).0 else {
            panic!("unpriced requested asset")
        };
        assert_eq!(amount.value, paykit_lib::Decimal::new("1.01").unwrap());
        assert!(matches!(
            pricing.price(&rail, &other, |_| true).0,
            Priced::Unusable(_)
        ));
        body.conversion = None;
        let plain = Pricing::of_request(&body, request, None, Initiator::User);
        assert!(matches!(
            plain.price(&rail, &other, |_| true).0,
            Priced::ByHand(_)
        ));
    }

    #[test]
    fn test_unpriced_now_refuses_by_hand_on_an_automatic_first_handoff() {
        let rail = crate::rail::FakeRail::new();
        let usd = PaymentAmount {
            value: paykit_lib::Decimal::new("10").unwrap(),
            asset: paykit_lib::Asset::new("usd").unwrap(),
        };
        let price = |endpoint: &str| {
            let endpoint = PaymentEndpointIdentifier::new(endpoint).unwrap();
            conversion::price(&rail, &usd, None, &endpoint)
        };
        // A payment made only by hand: refused on an automatic first handoff, and held to
        // its user's confirmation otherwise.
        let refused = unpriced_now(price("eur-sepa-iban"), true).unwrap();
        assert!(
            matches!(&refused, Err(Refusal::UnsupportedEndpoint(why)) if why.contains("only by hand")),
            "{refused:?}"
        );
        assert_eq!(
            unpriced_now(price("eur-sepa-iban"), false).unwrap(),
            Ok((usd.clone(), true))
        );
        // An endpoint of the requested asset is paid automatically, as before.
        assert_eq!(
            unpriced_now(price("usd-ach-account"), true).unwrap(),
            Ok((usd.clone(), false))
        );
        // A selection without rates never gives an amount a rate prices.
        let rate = paykit_lib::Rate::new(
            paykit_lib::Asset::new("btc").unwrap(),
            paykit_lib::Decimal::new("1").unwrap(),
        )
        .unwrap();
        let priced = Priced::ByRate {
            rate,
            amount: usd.clone(),
        };
        assert!(unpriced_now(priced, false).is_err());
    }

    #[test]
    fn test_handoff_period_rates_require_the_signed_source() {
        assert!(rates_usable(&RateSource::Request, None, 0, None));
        let details = RateSource::PeriodDetails {
            msg_id: "details".into(),
        };
        assert!(!rates_usable(&details, None, 0, None));
    }

    #[test]
    fn test_prune_bound_passed_before_the_service_time() {
        assert!(super::bound_passed(10, Some(11), 11));
        assert!(!super::bound_passed(10, Some(10), 11));
    }

    #[test]
    fn test_prune_bound_not_passed_by_a_far_service_time_or_without_one() {
        let day = pubky_dispatch_core::records::DAY_MS;
        // A service time far ahead of the device clock passes only up to a day after it.
        assert!(!super::bound_passed(5 * day, Some(100 * day), day));
        assert!(super::bound_passed(5 * day, Some(100 * day), 5 * day));
        assert!(!super::bound_passed(0, None, 100 * day));
    }

    #[test]
    fn test_prune_bound_only_for_a_finished_or_abandoned_entry() {
        let kept = [
            Stage::Recorded,
            Stage::Attempted,
            Stage::Paying,
            Stage::RailPaid,
            Stage::RailFailed,
            Stage::AcceptanceOwed,
        ];
        for stage in kept {
            assert_eq!(prune_bound(stage, false, Some(5), 1), None, "{stage:?}");
            assert_eq!(prune_bound(stage, false, None, 1), None, "{stage:?}");
        }
        for stage in [Stage::Finished, Stage::Abandoned] {
            assert_eq!(
                prune_bound(stage, false, Some(5), 1),
                Some(5 + RECONCILIATION_MS)
            );
            assert_eq!(
                prune_bound(stage, false, None, 1),
                Some(1 + MAX_CLAIM_AGE_MS)
            );
            // Still asked about, or waiting for a late receipt: kept.
            assert_eq!(prune_bound(stage, true, Some(5), 1), None, "{stage:?}");
        }
    }

    #[test]
    fn test_dispatch_unavailable_through_a_kept_batch_and_the_erasure_wait() {
        assert!(dispatch_unavailable(&lost()));
        assert!(dispatch_unavailable(&AppError::Kept {
            batch_id: [1; 16],
            error: Box::new(lost()),
        }));
        assert!(dispatch_unavailable(&AppError::NotAnsweringAsAccount {
            since_ms: 1
        }));
        assert!(dispatch_unavailable(&AppError::Dispatch(
            ClientError::BadServiceSignature { status: 503 }
        )));
    }

    #[test]
    fn test_dispatch_unavailable_for_an_unknown_code_by_its_status() {
        // As `503 unavailable` where the status asks for a later try, but a `429`, a limit as
        // `rate_limited` is; a refusal otherwise (Dispatch wire 7.6).
        for (status, unavailable) in [
            (400, false),
            (403, false),
            (404, false),
            (409, false),
            (429, false),
            (408, true),
            (425, true),
            (500, true),
            (503, true),
        ] {
            for retry_after in [None, Some(1)] {
                let bare = AppError::Dispatch(ClientError::UnknownCode {
                    status,
                    code: "a_later_code".into(),
                    retry_after,
                });
                assert_eq!(dispatch_unavailable(&bare), unavailable, "{status}");
                let kept = AppError::Kept {
                    batch_id: [1; 16],
                    error: Box::new(bare),
                };
                assert_eq!(dispatch_unavailable(&kept), unavailable, "{status} kept");
            }
        }
    }

    #[test]
    fn test_dispatch_unavailable_not_for_an_answer_it_signed() {
        assert!(!dispatch_unavailable(&AppError::Dispatch(
            ClientError::BadServiceSignature { status: 404 }
        )));
        assert!(!dispatch_unavailable(&AppError::Kept {
            batch_id: [1; 16],
            error: Box::new(AppError::Dispatch(ClientError::BadServiceSignature {
                status: 404
            })),
        }));
    }

    fn discovery_ask() -> serde_json::Value {
        serde_json::to_value(ListAsk {
            payee: [3; 32],
            app_id: None,
            held_version: None,
            msg_id: "123e4567-e89b-42d3-a456-426614174000".into(),
            asked_at_ms: 7,
        })
        .unwrap()
    }

    #[test]
    fn test_discovery_state_ask_unknown_member() {
        let mut value = discovery_ask();
        value["extra"] = serde_json::json!(true);
        assert!(serde_json::from_value::<ListAsk>(value).is_err());
    }

    #[test]
    fn test_discovery_state_ask_requires_app_member() {
        let mut value = discovery_ask();
        value.as_object_mut().unwrap().remove("app_id").unwrap();
        assert!(serde_json::from_value::<ListAsk>(value).is_err());
    }

    #[test]
    fn test_discovery_state_ask_requires_version_member() {
        let mut value = discovery_ask();
        value
            .as_object_mut()
            .unwrap()
            .remove("held_version")
            .unwrap();
        assert!(serde_json::from_value::<ListAsk>(value).is_err());
    }

    #[test]
    fn test_discovery_state_ask_current_structure() {
        for (app_id, held_version) in [
            (None, None),
            (Some([4; 16]), None),
            (
                Some([4; 16]),
                Some(paykit_lib::ListVersion::new(1, 9).unwrap()),
            ),
        ] {
            let value = ListAsk {
                payee: [3; 32],
                app_id,
                held_version,
                msg_id: "123e4567-e89b-42d3-a456-426614174000".into(),
                asked_at_ms: 7,
            };
            let bytes = serde_json::to_vec(&value).unwrap();
            assert_eq!(serde_json::from_slice::<ListAsk>(&bytes).unwrap(), value);
            let raw = String::from_utf8(bytes).unwrap();
            for (member, duplicate) in [
                ("app_id", "null"),
                ("held_version", "null"),
                ("msg_id", "\"\""),
                ("asked_at_ms", "7"),
            ] {
                let twice = raw.replacen("{", &format!("{{\"{member}\":{duplicate},"), 1);
                assert!(serde_json::from_str::<ListAsk>(&twice).is_err());
            }
        }
        for (member, bad) in [
            ("app_id", serde_json::json!("not-an-array")),
            ("held_version", serde_json::json!(-1)),
            ("msg_id", serde_json::Value::Null),
            ("asked_at_ms", serde_json::Value::Null),
        ] {
            let mut value = discovery_ask();
            value[member] = bad;
            assert!(serde_json::from_value::<ListAsk>(value).is_err());
        }
        for member in ["payee", "msg_id", "asked_at_ms"] {
            let mut value = discovery_ask();
            value.as_object_mut().unwrap().remove(member).unwrap();
            assert!(serde_json::from_value::<ListAsk>(value).is_err());
        }
    }
}

#[cfg(test)]
mod method_answer_table {
    use super::*;

    fn paid() -> RailOutcome {
        RailOutcome::Paid(RailPaid {
            proof: Map::new(),
            paid_at_ms: None,
        })
    }

    /// One answer by name: "none", "Paid", "Pending" or "Failed".
    fn answer(name: &str) -> Option<RailOutcome> {
        match name {
            "none" => None,
            "Paid" => Some(paid()),
            "Pending" => Some(RailOutcome::Pending),
            "Failed" => Some(RailOutcome::Failed),
            _ => unreachable!(),
        }
    }

    /// Every own answer and history answer, with and without a history declared, and a
    /// history that can't be read, and what [`Paykit::method_answer`] returns: the history is
    /// read where one is declared, unless the own answer is `Paid`; the
    /// stronger answer stands, `Paid` over `Pending` over `Failed` over none, the own one on a
    /// tie; a history to be read that can't be is the read's error; one not asked while the
    /// handoff's call runs stands only beside the own `Pending`. The rows are the table of
    /// [`combined`].
    #[test]
    fn test_method_answer_table_every_own_and_history_answer() {
        let names = ["none", "Failed", "Pending", "Paid"];
        for declared in [true, false] {
            for (own_rank, own_name) in names.iter().enumerate() {
                let reads = declared && *own_name != "Paid";
                assert_eq!(
                    reads_history(answer(own_name).as_ref(), declared),
                    reads,
                    "declared {declared} own {own_name}"
                );
                // The history asked and failed: an error where it is to be read, whatever
                // the own answer. Not asked while the handoff's call runs: beside the own
                // `Pending` the payment runs, else an error.
                if reads {
                    let unreadable = History::Unreadable(RailError::Unavailable("down".into()));
                    assert!(
                        combined(answer(own_name), unreadable).is_err(),
                        "declared {declared} own {own_name} unreadable"
                    );
                    let not_asked = combined(answer(own_name), History::NotAsked);
                    if *own_name == "Pending" {
                        let got = not_asked.unwrap_or_else(|_| {
                            panic!("declared {declared} own Pending not asked")
                        });
                        assert_eq!(got.outcome, Some(RailOutcome::Pending));
                        assert!(got.own);
                        assert_eq!(got.history, Shown::NotRead);
                    } else {
                        assert!(
                            not_asked.is_err(),
                            "declared {declared} own {own_name} not asked"
                        );
                    }
                }
                for (history_rank, history_name) in names.iter().enumerate() {
                    let history = if reads {
                        History::Read(answer(history_name))
                    } else {
                        History::Unread
                    };
                    let got = combined(answer(own_name), history).unwrap();
                    let (outcome, is_own) = if reads && history_rank > own_rank {
                        (*history_name, false)
                    } else {
                        (*own_name, *own_name != "none")
                    };
                    let case = format!("declared {declared} own {own_name} history {history_name}");
                    assert_eq!(got.outcome, answer(outcome), "{case}");
                    assert_eq!(got.own, is_own, "{case}");
                    let shown = match (reads, *history_name) {
                        (false, _) => Shown::NotRead,
                        (true, "none") => Shown::Nothing,
                        (true, "Failed") => Shown::Failed,
                        (true, "Pending") => Shown::Pending,
                        (true, _) => Shown::Paid,
                    };
                    assert_eq!(got.history, shown, "{case}");
                }
            }
        }
    }

    fn named(verdict: &Verdict) -> &'static str {
        match verdict {
            Verdict::Paid(_) => "Paid",
            Verdict::Running => "Running",
            Verdict::Doubt => "Doubt",
            Verdict::NotMade => "NotMade",
            Verdict::Refused(_) => "Refused",
            Verdict::NoWord => "NoWord",
        }
    }

    fn declared(history: bool, survives: bool) -> RailDeclaration {
        RailDeclaration::new(1, 1)
            .with_history(history)
            .with_history_retention_ms(RETENTION)
            .with_history_survives_restore(survives)
    }

    /// The [`Judged`] of one cell: the own answer, the history's (`unread` where it isn't
    /// read), the declaration, and the attempt's state.
    fn judged_of(
        own: &str,
        history: Option<&str>,
        declaration: &RailDeclaration,
        restored: bool,
        running_seen: bool,
        time: Time,
    ) -> Option<Judged> {
        let history = match history {
            None => History::Unread,
            Some("unreadable") => History::Unreadable(RailError::Unavailable("down".into())),
            Some(name) => History::Read(answer(name)),
        };
        let answer = combined(answer(own), history).ok()?;
        let (journaled_at_ms, now_ms) = match time {
            Time::Within => (Some(0), RETENTION - 1),
            Time::Past => (Some(0), RETENTION),
            Time::NotJournaled => (None, 0),
        };
        Some(judge(
            answer,
            declaration,
            restored,
            running_seen,
            journaled_at_ms,
            now_ms,
        ))
    }

    /// What a rail over a host's payment method must answer
    /// ([`crate::rail::handoff_cases`]), judged: the SDK repeats a handoff exactly where the
    /// cases have `pay` called again, and never takes a payment whose call still runs, or
    /// answered `Paid`, for one not made (Paykit spec 7.2, No second execution).
    #[test]
    fn test_method_answer_table_agrees_with_the_handoff_cases_of_a_rail() {
        use crate::rail::handoff_cases::{
            handoff_cases, HistoryAnswer, Listed, PayAgain, PayAnswer, PayCall,
        };
        let declaration = declared(true, true);
        let mut repeated = 0;
        for case in handoff_cases() {
            // An outcome given in time is journaled, and the running call's own `Pending` is
            // the row of `combined` for a history not asked.
            if matches!(case.call, PayCall::AnsweredInTime(_))
                || case.history == HistoryAnswer::NotAsked
            {
                continue;
            }
            let own = match case.own_answer {
                None => "none",
                Some(PayAnswer::Paid) => "Paid",
                // A refusal that doesn't stand alone counts as `Failed`.
                Some(PayAnswer::Failed | PayAnswer::Refused) => "Failed",
                Some(other) => panic!("{other:?} is no own answer once the call is over"),
            };
            let history = match (own, case.history, case.listed) {
                ("Paid", ..) => None,
                (_, HistoryAnswer::DoesNotCount, _) => Some("unreadable"),
                (_, _, Listed::Nothing) => Some("none"),
                (_, _, Listed::Failed) => Some("Failed"),
                (_, _, Listed::Pending) => Some("Pending"),
                (_, _, Listed::Paid) => Some("Paid"),
            };
            let verdict = |time| {
                let judged = judged_of(own, history, &declaration, false, false, time);
                judged.map(|judged| named(&judged.verdict))
            };
            // Past the history's retention, where its silence proves nothing.
            let repeats = verdict(Time::Past) == Some("NoWord");
            let called = case.again == PayAgain::Called && case.history == HistoryAnswer::Counts;
            assert_eq!(repeats, called, "{case:?}");
            repeated += usize::from(repeats);
            let may_be_paid = match case.call {
                // A history that shows the attempt failed is authoritative.
                PayCall::PastFlight => case.listed != Listed::Failed,
                PayCall::AnsweredLate(answer) | PayCall::AnsweredDuringRead(answer) => {
                    answer == PayAnswer::Paid
                }
                PayCall::InFlight | PayCall::AnsweredInTime(_) => unreachable!(),
            };
            if may_be_paid {
                assert_ne!(verdict(Time::Within), Some("NotMade"), "{case:?}");
            }
        }
        assert!(repeated > 0);
    }

    /// The history's retention the table declares.
    const RETENTION: u64 = 10;

    /// When an attempt is judged against its journaling.
    #[derive(Clone, Copy, Debug)]
    enum Time {
        /// Journaled, judged within the history's retention.
        Within,
        /// Journaled, judged at the retention's end.
        Past,
        /// Never journaled here: no journaling time.
        NotJournaled,
    }

    /// Every cell of [`judge`]'s table: the own answer {none, Failed, Pending, Paid} x the
    /// history {unread, none, Failed, Pending, Paid, unreadable} x a history that vouches or
    /// not (declared, surviving a restore) x restored x the doubt kept x within the history's
    /// retention. The expected verdict is the rule in words: `Paid` only on an answer that
    /// settles; `Running` for `Pending`; with the doubt, `NotMade` only on the history's own
    /// `Failed` where it vouches; without it, `NotMade` on a `Failed` that settles or the
    /// silence of a vouching history within its retention; the doubt for a `Paid` that
    /// doesn't settle and for anything else once kept; `NoWord` otherwise; no verdict where
    /// the history was to be read and couldn't be.
    #[test]
    fn test_verdict_table_every_cell() {
        let owns = ["none", "Failed", "Pending", "Paid"];
        let histories = [
            None,
            Some("none"),
            Some("Failed"),
            Some("Pending"),
            Some("Paid"),
            Some("unreadable"),
        ];
        let mut cells = 0;
        for own in owns {
            for history in histories {
                for (declared_history, survives) in
                    [(true, true), (true, false), (false, false), (false, true)]
                {
                    let declaration = declared(declared_history, survives);
                    // The history is read only where declared and the own answer isn't Paid.
                    let reads = declared_history && own != "Paid";
                    if reads != history.is_some() {
                        continue;
                    }
                    for restored in [false, true] {
                        for running_seen in [false, true] {
                            for time in [Time::Within, Time::Past, Time::NotJournaled] {
                                let retained = matches!(time, Time::Within);
                                cells += 1;
                                let judged = judged_of(
                                    own,
                                    history,
                                    &declaration,
                                    restored,
                                    running_seen,
                                    time,
                                );
                                let got = judged.as_ref().map(|judged| named(&judged.verdict));
                                let case = format!(
                                    "own {own} history {history:?} declared {declared_history} \
                                     survives {survives} restored {restored} running_seen \
                                     {running_seen} time {time:?}"
                                );
                                if history == Some("unreadable") {
                                    assert_eq!(got, None, "{case}");
                                    continue;
                                }
                                let rank = |name: &str| owns.iter().position(|n| *n == name);
                                let history_stands = history.is_some_and(|h| rank(h) > rank(own));
                                let stands = if history_stands {
                                    history.unwrap_or("none")
                                } else {
                                    own
                                };
                                let is_own = !history_stands && own != "none";
                                let vouches = !restored || survives;
                                let settles = is_own || vouches;
                                let history_failed = history == Some("Failed");
                                let expected = match stands {
                                    "Paid" if settles => "Paid",
                                    "Paid" => "Doubt",
                                    "Pending" => "Running",
                                    "Failed" if running_seen => {
                                        if declared_history && vouches && history_failed {
                                            "NotMade"
                                        } else {
                                            "Doubt"
                                        }
                                    }
                                    "Failed" if settles => "NotMade",
                                    "Failed" => "NoWord",
                                    _ if running_seen => "Doubt",
                                    _ if declared_history && vouches && retained => "NotMade",
                                    _ => "NoWord",
                                };
                                assert_eq!(got, Some(expected), "{case}");
                                // The doubt is raised only by what the history itself showed:
                                // running, or made on a record that can't vouch for it. It is
                                // settled only by a failure the history shows and vouches for,
                                // with no own answer over it.
                                let doubt = match history {
                                    Some("Pending") => Some(true),
                                    Some("Paid") if !vouches => Some(true),
                                    Some("Failed") if vouches && own != "Pending" => Some(false),
                                    _ => None,
                                };
                                assert_eq!(
                                    judged.map(|judged| judged.doubt),
                                    Some(doubt),
                                    "{case} doubt"
                                );
                            }
                        }
                    }
                }
            }
        }
        // Under the two declarations with a history, the three own answers that read it x
        // the five histories read, and the Paid own answer unread; under the two without,
        // the four own answers unread: (3 x 5 + 1) x 2 + 4 x 2 = 40 combinations, each x 4
        // attempt states x 3 times.
        assert_eq!(cells, 40 * 4 * 3);
    }
}

/// A strong sighting of an attempt, to keep ([`Paykit::stage_kept_reads`]).
#[derive(Clone, Debug)]
pub(crate) struct KeptSighting {
    pub(crate) attempt: AttemptId,
    pub(crate) obligation: [u8; 32],
    pub(crate) source: crate::journal::PaidSource,
    /// The deadline of the obligation's claim, where the read had one.
    pub(crate) deadline: Option<u64>,
}

#[cfg(test)]
mod claim_read_tests {
    /// The crate asks the client for claims in three places, [`super::Paykit::read_claim`],
    /// [`super::Paykit::read_claims`] and [`super::Paykit::claim_and_own_identity`], which keep
    /// the SETTLED mark of what they show: no other read can leave it out (Paykit spec 7.2,
    /// Kept proofs).
    #[test]
    fn test_claim_read_asks_the_client_only_where_the_settled_mark_is_kept() {
        let of_the_client = [
            concat!("app", ".read_claim"),
            concat!("app_mut()", ".read_claim"),
        ];
        let mut found = Vec::new();
        let mut dirs = vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                // Without its white space, so a call over several lines is found too.
                let text = std::fs::read_to_string(&path).unwrap();
                let text: String = text.split_whitespace().collect();
                for read in of_the_client {
                    let name = path.file_name().unwrap().to_string_lossy();
                    found.extend(text.matches(read).map(|_| name.to_string()));
                }
            }
        }
        found.sort();
        assert_eq!(found, ["pay.rs", "pay.rs", "reports.rs"]);
    }
}

/// An attempt is conditioned on the request record as its plan judged it, never on a version
/// read since (Paykit spec 7.2 step 1, 8.1, 8.2 "Ending").
#[cfg(test)]
mod judged_plan_tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use paykit_lib::bodies::RequestDestination;
    use paykit_lib::derive::natural_key;
    use paykit_lib::periods::{AnchoredRule, Recurrence, Unit};
    use paykit_lib::{Asset, Decimal, PaymentReference};
    use pubky_dispatch_client::clock::Clock;
    use pubky_dispatch_client::testing::{Fault, START_MS};
    use pubky_dispatch_core::http::ErrorCode;

    use super::*;
    use crate::periods::PeriodPayer;
    use crate::rail::{Behaviour, FakeRail};
    use crate::requests::{RequestDraft, RequestStatus};
    use crate::testkit::Dispatches;
    use crate::AppScopes;

    /// Alice's wallet and phone, which hold one request of bob's shop for 1 btc.
    struct Requested {
        wallet: Paykit,
        phone: Paykit,
        /// The wallet's payment method.
        rail: Arc<FakeRail>,
        request: RequestRef,
        target: ActivityTarget,
        w: Dispatches,
    }

    /// A request for 1 btc, recurring with a `schedule`.
    fn draft(schedule: Option<Recurrence>) -> RequestDraft {
        let mut endpoints = BTreeMap::new();
        endpoints.insert(
            PaymentEndpointIdentifier::new("btc-lightning-bolt11").unwrap(),
            PaymentEndpointPayload::new("lnbc1invoice").unwrap(),
        );
        let draft = RequestDraft::new(
            PaymentAmount {
                value: Decimal::new("1").unwrap(),
                asset: Asset::new("btc").unwrap(),
            },
            PaymentReference::new("order-1").unwrap(),
            RequestDestination::Endpoints(endpoints),
        );
        let day = pubky_dispatch_core::records::DAY_MS;
        match schedule {
            Some(schedule) => draft.with_recurrence(schedule),
            None => draft.with_proposal_expires_at_ms(START_MS + day),
        }
    }

    async fn requested(schedule: Option<Recurrence>) -> Requested {
        let w = Dispatches::new();
        let pay = || AppScopes::new().pay().build().unwrap();
        let mut wallet = Box::pin(w.join(&w.alice, "wallet", pay())).await;
        let phone = Box::pin(w.join(&w.alice, "phone", pay())).await;
        let scopes = AppScopes::new().request().build().unwrap();
        let mut shop = Box::pin(w.join(&w.bob, "shop", scopes)).await;
        let rail = Arc::new(FakeRail::with_clock(w.clock.clone()));
        wallet.rail = rail.clone();
        wallet.app_mut().invite(&shop.identity()).await.unwrap();
        let sent = Box::pin(shop.send_request(wallet.identity(), draft(schedule)))
            .await
            .unwrap();
        let request = sent.request.unwrap();
        Box::pin(wallet.receive(None)).await.unwrap();
        let natural = natural_key::request_record(&request.payee, &request.request_hash);
        Requested {
            wallet,
            phone,
            rail,
            request,
            target: ActivityTarget::payer(natural),
            w,
        }
    }

    impl Requested {
        /// The attempts the Dispatch holds on the claim of the request's period that starts at
        /// `start`, `0` for a one-time request.
        async fn attempts(&mut self, start: u64) -> usize {
            let (payee, hash) = (self.request.payee, self.request.request_hash);
            let key = self.wallet.obligation(&payee, &hash, start);
            let read = self.wallet.read_claim(&key).await.unwrap();
            read.map_or(0, |read| read.view.attempts.len())
        }
    }

    #[tokio::test]
    async fn test_pay_shown_entry_is_forgotten_with_its_pruned_attempt() {
        // The hash of an entry verified to show it stays while the entry does, and goes when
        // the entry is pruned.
        let mut r = Box::pin(requested(None)).await;
        Box::pin(r.wallet.pay_request(&r.request, PayOptions::default()))
            .await
            .outcome
            .unwrap();
        let shown = |wallet: &Paykit| wallet.shown_entries.lock().unwrap().len();
        assert_eq!(r.wallet.payments().await.unwrap().len(), 1);
        assert_eq!(shown(&r.wallet), 1);
        Box::pin(r.wallet.resume_payments()).await.unwrap();
        assert_eq!(shown(&r.wallet), 1);
        let day = pubky_dispatch_core::records::DAY_MS;
        r.w.clock.advance_ms(day + RECONCILIATION_MS + 1_000);
        Box::pin(r.wallet.receive(None)).await.unwrap();
        Box::pin(r.wallet.resume_payments()).await.unwrap();
        assert_eq!(shown(&r.wallet), 0);
        assert!(r.wallet.payments().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_pay_period_planned_before_a_cancellation_read_since_attempts_nothing() {
        // The wallet reads the phone's cancellation after it planned January's payment and
        // before it sends the attempt: the record the plan judged isn't the one held now. A
        // period the record lists already writes no record of its own that would fail on it.
        let rule = AnchoredRule::new(START_MS, 1, Unit::Month).unwrap();
        let schedule = Recurrence::new(rule, START_MS, None).unwrap();
        let january = PeriodRef::from(schedule.periods(1).unwrap()[0]);
        for listed in [false, true] {
            let mut r = Box::pin(requested(Some(schedule))).await;
            r.wallet.accept_subscription(&r.request).await.unwrap();
            if listed {
                r.rail.next(Behaviour::Fail);
                let failed = Box::pin(r.wallet.pay_period(
                    &r.request,
                    &january,
                    PayOptions::default(),
                ))
                .await
                .outcome
                .unwrap();
                assert!(matches!(failed, PayOutcome::Failed { .. }), "{failed:?}");
            }
            let calls = r.rail.all_pay_calls();
            let planned = Box::pin(r.wallet.plan_period_payment(
                &r.request,
                &january,
                PeriodPayer::User,
                PayOptions::default(),
                None,
                Reads::Writing,
                &mut Vec::new(),
            ))
            .await
            .unwrap();
            let Planned::Pay(plan) = planned else {
                panic!("planned");
            };
            Box::pin(r.phone.receive(None)).await.unwrap();
            Box::pin(r.phone.cancel_request(&r.request, None))
                .await
                .unwrap();
            Box::pin(r.wallet.fresh_request(&r.target)).await.unwrap();
            let status = r.wallet.request(&r.request).await.unwrap().status;
            assert_eq!(status, RequestStatus::Cancelled, "listed {listed}");

            let refused = Box::pin(r.wallet.execute_with_commit(*plan, None)).await;
            assert!(
                matches!(refused, Err(PaykitError::Conflict(_))),
                "listed {listed}: {refused:?}"
            );
            assert_eq!(r.rail.all_pay_calls(), calls, "listed {listed}");
            let attempts = r.attempts(january.start_secs()).await;
            assert_eq!(attempts, usize::from(listed));
        }
    }

    /// An automatic payment of an hour bob asks for, one second before that hour ends, taken
    /// through the pass of reads to its journaled `Paying`.
    struct Paying {
        r: Requested,
        hour: PeriodRef,
        entry: JournalEntry,
        payee: PeerIdentity,
        kind: Handoff,
    }

    impl Paying {
        const BY: Initiator = Initiator::Automatic;

        async fn new() -> Self {
            let rule = AnchoredRule::new(START_MS, 1, Unit::Hour).unwrap();
            let schedule = Recurrence::new(rule, START_MS, None).unwrap();
            let hour = PeriodRef::from(schedule.periods(1).unwrap()[0]);
            let mut r = Box::pin(requested(Some(schedule))).await;
            r.wallet.accept_subscription(&r.request).await.unwrap();
            r.w.clock.set_ms(hour.ends_at - 1_000);
            // Its copy of the deny list is read, and its read before the handoff then fails: the
            // attempt is held before `Paying`.
            r.wallet.deny_list_now().await.unwrap();
            r.w.alice.dispatch().fail_next(Fault::Error {
                path: "/allow".into(),
                code: ErrorCode::Unavailable,
                current: serde_json::Value::Null,
            });
            let price = crate::PeriodPrice::RequestedAmount;
            let held = Box::pin(r.wallet.pay_period_automatically(&r.request, &hour, price)).await;
            let held = held.outcome.unwrap();
            assert!(matches!(held, PayOutcome::Pending { .. }), "{held:?}");
            let entry = r.wallet.journal_entry(&held.attempt_id()).await;
            let mut entry = entry.unwrap().unwrap();
            assert_eq!(entry.stage, Stage::Attempted);

            let by = Self::BY;
            let claim = r.wallet.read_claim(&entry.obligation).await.unwrap();
            let carrier = entry.kept_carrier(&r.wallet.identity()).unwrap();
            let view = claim.unwrap().view;
            let payee = Box::pin(
                r.wallet
                    .pay_gate(&mut entry, &carrier, &view, by, None, false),
            );
            let Ok(payee) = payee.await.unwrap() else {
                panic!("the pay gate holds");
            };
            let now = r.w.clock.now_ms();
            let kind = Handoff::First {
                answered: Answered {
                    opened_at_ms: now,
                    wall_ms: now,
                    at: web_time::Instant::now(),
                },
                blocked_confirmed: false,
                renewed: None,
                confirmed_for: None,
            };
            let checked = Box::pin(
                r.wallet
                    .final_payment_check(&mut entry, payee, by, None, kind),
            );
            let (check, payee) = checked.await.unwrap();
            assert_eq!(check, FinalCheck::Pay);
            r.wallet.set_stage(&mut entry, Stage::Paying).await.unwrap();
            Self {
                r,
                hour,
                entry,
                payee,
                kind,
            }
        }

        async fn fence(&mut self) -> FinalCheck {
            let payee = self.payee.clone();
            let wallet = &mut self.r.wallet;
            let fence = wallet.payment_fence(&self.entry, payee, Self::BY, None, self.kind);
            Box::pin(fence).await.unwrap()
        }

        /// What the payment returns once the last check `stopped` it, and the stage its attempt
        /// is left at. The method was never called.
        async fn end(mut self, stopped: FinalCheck) -> (Result<PayOutcome>, Stage) {
            let flags = (false, false, None, Vec::new());
            let wallet = &mut self.r.wallet;
            let ended = wallet.stopped_before_the_call(self.entry, self.kind, stopped, flags);
            let ended = Box::pin(ended).await;
            assert!(self.r.rail.all_pay_calls().is_empty());
            let payment = self.r.wallet.payments().await.unwrap().remove(0);
            (ended, payment.stage)
        }
    }

    #[tokio::test]
    async fn test_pay_period_window_ended_by_service_time_after_the_reads_fails_the_attempt() {
        // The judgment after `Paying` takes the highest service time verified by then: an
        // answer verified since the reads shows the hour's automatic window ended, and the
        // attempt is written `failed`, the method not called (Paykit spec 8.2). The device
        // clock alone past that end shows nothing.
        let mut p = Box::pin(Paying::new()).await;
        p.r.w.clock.set_ms(p.hour.ends_at + 1_000);
        assert_eq!(p.fence().await, FinalCheck::Pay);
        p.r.wallet.deny_list_now().await.unwrap();
        assert!(p.r.wallet.service_time() >= Some(p.hour.ends_at));
        let stopped = p.fence().await;
        assert!(
            matches!(stopped, FinalCheck::Refused(Refusal::NotAutomatic(_))),
            "{stopped:?}"
        );
        let (ended, stage) = p.end(stopped).await;
        assert!(
            matches!(&ended, Err(PaykitError::Refused(Refusal::AttemptFailed(why)))
                if matches!(**why, Refusal::NotAutomatic(_))),
            "{ended:?}"
        );
        assert_eq!(stage, Stage::Finished);
    }

    /// The payment whose wallet reads, once `Paying` is journaled, a renewal Paykit refuses
    /// that closes the certificate it holds (Dispatch spec 3.2), with the identity `moved` to
    /// the next generation or not.
    async fn closed_while_paying(moved: bool) -> Paying {
        use pubky_dispatch_client::testing::{issue_cert, AppSpec};
        use pubky_dispatch_core::records::{Inbox, ListedApp, RenewedCert, ServiceKeyEntry};
        let mut p = Box::pin(Paying::new()).await;
        assert_eq!(p.fence().await, FinalCheck::Pay);
        let (alice, now) = (&p.r.w.alice, p.r.w.clock.now_ms());
        let (app_id, held) = (p.r.wallet.app_id(), p.r.wallet.app.cert().hash());
        let mut scopes = AppScopes::new().pay().build().unwrap();
        scopes.permissions.pop().unwrap();
        let names: Vec<&str> = scopes.scopes.iter().map(String::as_str).collect();
        let spec = AppSpec::new(&names).with_permissions(&scopes.permissions);
        let keys = alice.identity().app_keys("wallet");
        let renewed = issue_cert(alice.identity().key(), &keys, &spec, now).unwrap();
        let stored = OpKind::CertPut {
            target_app_id: app_id,
            cert: renewed.signed().clone(),
        };
        alice.dispatch().signer_op(stored).unwrap();
        let closing = |body: &mut pubky_dispatch_core::records::IdentityBody| {
            body.apps.retain(|listed| listed.app_id != app_id);
            let cert = renewed.hash();
            body.apps.push(ListedApp { app_id, cert });
            body.renewed.push(RenewedCert {
                app_id,
                cert: held,
                until: Some(now + CLOCK_TOLERANCE_MS),
            });
            if moved {
                body.service_keys.push(ServiceKeyEntry {
                    generation: body.generation,
                    key: body.inbox.service_key,
                });
                body.generation += 1;
                let service = alice.dispatch().change_key_into([74; 32]);
                body.inbox = Inbox::new(alice.origin(), service.service_key());
            }
        };
        alice.sign_next(closing).unwrap();
        p.r.wallet.app.refresh_identity().await.unwrap();
        assert_eq!(p.r.wallet.app.cert().hash(), held);
        p
    }

    #[tokio::test]
    async fn test_pay_period_certificate_closed_at_the_last_check_fails_the_attempt() {
        // The method isn't called, and the attempt is written `failed` (Paykit spec 4, 7.2
        // step 1).
        let mut p = Box::pin(closed_while_paying(false)).await;
        let stopped = p.fence().await;
        assert!(
            matches!(stopped, FinalCheck::Refused(Refusal::NotCurrent(_))),
            "{stopped:?}"
        );
        let (ended, stage) = p.end(stopped).await;
        assert!(
            matches!(&ended, Err(PaykitError::Refused(Refusal::AttemptFailed(why)))
                if matches!(**why, Refusal::NotCurrent(_))),
            "{ended:?}"
        );
        assert_eq!(stage, Stage::Finished);
    }

    #[tokio::test]
    async fn test_pay_period_certificate_closed_as_the_identity_moved_leaves_the_attempt() {
        // The attempt is of the earlier generation, so nothing is written over it, whatever
        // became of the certificate (Paykit spec 4; Dispatch spec 12.5).
        let mut p = Box::pin(closed_while_paying(true)).await;
        assert!(matches!(
            p.r.wallet.own_identity_authorizes(&p.entry),
            Err(Held::NoWrite(Refusal::NotCurrent(_)))
        ));
        let stopped = p.fence().await;
        assert_eq!(stopped, FinalCheck::Hold);
        let (ended, stage) = p.end(stopped).await;
        assert!(
            !matches!(&ended, Err(PaykitError::Refused(Refusal::AttemptFailed(_)))),
            "{ended:?}"
        );
        assert_ne!(stage, Stage::Finished);
    }

    #[tokio::test]
    async fn test_pay_period_message_waiting_at_the_last_check_holds_the_handoff() {
        // A message of bob's new app comes once `Paying` is journaled, and waits as no
        // Homeserver shows that app: the last check holds the handoff, whatever the pass found
        // before (Paykit spec 8.1, "Messages not judged yet").
        let mut p = Box::pin(Paying::new()).await;
        let scopes = AppScopes::new().request().build().unwrap();
        let mut till = Box::pin(p.r.w.join(&p.r.w.bob, "till", scopes)).await;
        assert_eq!(p.fence().await, FinalCheck::Pay);
        let sent = till.send_request(p.r.wallet.identity(), draft(None));
        Box::pin(sent).await.unwrap();
        p.r.w.homeserver.set_down(true);
        Box::pin(p.r.wallet.receive(None)).await.unwrap();
        p.r.w.homeserver.set_down(false);
        let bob = p.r.request.payee;
        assert!(p.r.wallet.app.has_undecided_from(&bob).await.unwrap());

        let stopped = p.fence().await;
        assert_eq!(stopped, FinalCheck::Hold);
        let (held, stage) = p.end(stopped).await;
        assert!(matches!(held, Ok(PayOutcome::Pending { .. })), "{held:?}");
        assert_eq!(stage, Stage::Attempted);
    }

    #[tokio::test]
    async fn test_pay_request_planned_before_a_rejection_read_since_attempts_nothing() {
        // The same for a one-time request the phone rejects. One paid by hand before, its
        // payment failed, writes no record in the attempt's batch.
        for tried in [false, true] {
            let mut r = Box::pin(requested(None)).await;
            if tried {
                r.rail.next(Behaviour::Fail);
                let failed =
                    Box::pin(r.wallet.pay_request(&r.request, PayOptions::default())).await;
                let failed = failed.outcome.unwrap();
                assert!(matches!(failed, PayOutcome::Failed { .. }), "{failed:?}");
            }
            let calls = r.rail.all_pay_calls();
            let planned = Box::pin(r.wallet.plan_request(
                &r.request,
                PayOptions::default(),
                Initiator::User,
                None,
                None,
                Reads::Writing,
                &mut Vec::new(),
            ))
            .await
            .unwrap();
            let Planned::Pay(plan) = planned else {
                panic!("planned");
            };
            Box::pin(r.phone.receive(None)).await.unwrap();
            Box::pin(r.phone.reject_request(&r.request, None))
                .await
                .unwrap();
            Box::pin(r.wallet.fresh_request(&r.target)).await.unwrap();
            let refused = Box::pin(r.wallet.execute_with_commit(*plan, None)).await;
            assert!(
                matches!(refused, Err(PaykitError::Conflict(_))),
                "tried {tried}: {refused:?}"
            );
            assert_eq!(r.rail.all_pay_calls(), calls, "tried {tried}");
            assert_eq!(r.attempts(0).await, usize::from(tried));
        }
    }

    #[tokio::test]
    async fn test_within_budget_uses_verified_service_time() {
        let mut r = Box::pin(requested(None)).await;
        let opened = r.w.clock.now_ms();
        let answered = Answered {
            opened_at_ms: opened,
            wall_ms: opened,
            at: web_time::Instant::now(),
        };
        // Advance the verified service clock past the pre-handoff budget while passing a
        // lagging device `now` equal to `opened`: `within_budget` must judge on verified
        // service-clock elapsed time (`service_time - opened_at_ms`) without mixing clocks.
        r.w.clock.advance_ms(crate::PRE_HANDOFF_BUDGET_MS);
        Box::pin(r.wallet.receive(None)).await.unwrap();
        let refused = r.wallet.within_budget(&answered, opened, None).unwrap_err();
        assert!(
            matches!(
                refused,
                Refusal::HeldForUser(crate::HeldForUserReason::AttemptCheck(_))
            ),
            "{refused:?}"
        );
        // A renewed staged handoff measures service-clock budget from its renewing read rather
        // than the earlier attempt opening time, and still refuses once service time advances
        // past the budget from that renewal.
        let renewed_at = r.wallet.service_time().unwrap();
        assert!(r
            .wallet
            .within_budget(&answered, opened, Some(renewed_at))
            .is_ok());
        r.w.clock.advance_ms(crate::PRE_HANDOFF_BUDGET_MS);
        Box::pin(r.wallet.receive(None)).await.unwrap();
        let refused = r
            .wallet
            .within_budget(&answered, opened, Some(renewed_at))
            .unwrap_err();
        assert!(
            matches!(
                refused,
                Refusal::HeldForUser(crate::HeldForUserReason::AttemptCheck(_))
            ),
            "{refused:?}"
        );
    }
}
