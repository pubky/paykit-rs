//! The payment method's interface ([`Rail`]): Paykit's narrow view of a payment rail
//! (Paykit spec 1, 7.2).
//!
//! Payment rails are outside Paykit. Paykit never interprets a Payment Endpoint Payload: the
//! rail reads it. What Paykit needs of a rail is the least the paying order and the payee's
//! check need:
//!
//! - **what it declares** ([`Rail::declaration`]): whether it is idempotent on the attempt ID
//!   and for how long, whether its history shows a handoff's outcome and for how long, and
//!   whether that history survives a restore of the paying device (Paykit spec 7.2, "What a
//!   payment method declares");
//! - **which endpoints it pays** ([`Rail::select_endpoints`]): of the Payment Endpoints a
//!   payment may take, handed in all at once as candidates with the payment's amount, the
//!   ones it pays, in the order to try them, and the ones it couldn't judge now, each by its
//!   candidate ID, as the v0.1 SDK's payment adapter ordered the payable candidates; the SDK
//!   pays the first payable one whose transfer check passes;
//! - **which identifiers it can pay** ([`Rail::endpoint_identifiers`]), for an app's record
//!   to list as its `capabilities` (Paykit spec 4);
//! - **what it would transfer** to a destination for an amount, before any write
//!   ([`Rail::transfer`], Paykit spec 7.2 step 1);
//! - **pay** an endpoint with the attempt ID as the idempotency key ([`Rail::pay`]);
//! - **read** the outcome of a handoff by its idempotency key, with the proof and the
//!   verified payment time ([`Rail::payment`]), and, for a payee, check a proof it received
//!   by its own method ([`Rail::verify`], Paykit spec 8.1 step 4).
//!
//! An outcome is one of three, as in the v0.1 SDK (Paykit spec 7.2, "Failed means
//! definitively not paid"): verified success, definitive failure, or nothing yet. A call that
//! errs after a payment may have been submitted is nothing yet, never a failure; only
//! [`RailError::Refused`] is authoritative, and a first handoff it answers is written
//! failed.
//!
//! For tests only (feature `test-support`), `FakeRail` is an in-memory rail, and
//! `handoff_cases` lists what a rail over a host's payment method must answer of a handoff.

use paykit_lib::bodies::PaymentProof;
use paykit_lib::identifiers::SettlementId;
use paykit_lib::records::StoredMessage;
use paykit_lib::{AttemptId, PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload};
use pubky_dispatch_client::transport::BoxFuture;
use serde_json::{Map, Value};

#[cfg(feature = "test-support")]
mod fake;
#[cfg(feature = "test-support")]
pub mod handoff_cases;

#[cfg(feature = "test-support")]
pub use fake::{
    fake_settlement_id, Behaviour, FakeRail, FAKE_ENDPOINT_IDENTIFIERS, FAKE_LONGEST_COMPLETION_MS,
    FAKE_PAYMENT_TIME_TOLERANCE_MS, FAKE_SETTLEMENT_PREFIX,
};

/// A failure of the payment method's call (Paykit spec 7.2). [`RailError::Unavailable`] is
/// ambiguous: a payment may have been submitted, so it means nothing yet and the attempt
/// stays open. [`RailError::Refused`] is authoritative: nothing was and nothing will be
/// submitted, so a first handoff it answers is written `failed`, its journal entry is
/// finished, and a replacement payment may follow.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RailError {
    /// The method can't be reached now, or its call timed out, or, from
    /// [`Rail::payment_by`], it can't place the attempt or can't yet answer for it safely: a
    /// payment may have been submitted, and the SDK reads it as nothing yet.
    #[error("the payment method is unavailable: {0}")]
    Unavailable(String),
    /// Authoritative: nothing was and nothing will be submitted for this call. A rail returns
    /// it only when it knows that, such as for a payload it can't pay or funds it doesn't
    /// hold, never for a call whose fate it can't tell: "failed" means definitively not paid
    /// (Paykit spec 7.2). The text names why, never a payload.
    #[error("the payment method refused the call: {0}")]
    Refused(String),
    /// The method's answer to [`Rail::select_endpoints`] breaks that call's rules: an ID it
    /// wasn't handed, or one ID returned twice, or both as payable and undecided. The SDK
    /// returns it, nothing written; the method's own failures come as the two above. The
    /// text names the rule, never a payload.
    #[error("the payment method's choice of endpoints is invalid: {0}")]
    InvalidSelection(String),
}

/// What a payment method declares (Paykit spec 7.2, "What a payment method declares").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RailDeclaration {
    /// A repeat under the same idempotency key returns the payment made, while the method
    /// remembers the key.
    pub idempotent: bool,
    /// How long the method remembers an idempotency key; `None` for good.
    pub idempotency_retention_ms: Option<u64>,
    /// The method's history can show the outcome of a handoff.
    pub history: bool,
    /// How long the history keeps a handoff; `None` for good.
    pub history_retention_ms: Option<u64>,
    /// The history lives with the account, not only on the paying device, so a restored
    /// device sees every handoff made after its backup.
    pub history_survives_restore: bool,
    /// The longest a handoff takes to complete or fail, in milliseconds: a day for an
    /// ordinary Lightning payment (Dispatch spec 10.2). An attempt's `orphan_after` is at
    /// least this plus [`crate::PRE_HANDOFF_BUDGET_MS`], so no other own app can resolve it
    /// while its payment may still run.
    pub longest_completion_ms: u64,
    /// How far, in milliseconds, the method's verified payment time may lie before the
    /// request's signed `created_at` for a payment made after the request (Paykit spec 7.1,
    /// "Not before the request"). A payee credits no evidence dated earlier than `created_at`
    /// less this. It widens only that lower bound, never a deadline, a destination's expiry or
    /// a rate's window, and the SDK adds nothing to it. It must cover:
    ///
    /// - the method's time precision: a time in whole seconds lies up to 999 ms before the
    ///   real time, so at least 1,000 ms for such a method;
    /// - the clock of whatever dates the evidence against the payee's device clock, which
    ///   dated the request: a node's settle time is that node's clock;
    /// - the method's own timestamp rules: a Bitcoin block timestamp can lie well before the
    ///   block was mined, so two hours is a conservative early tolerance for an on-chain
    ///   method. A block timestamp can also lie ahead of real time, which can put a payment
    ///   made in time past a deadline; no tolerance covers that.
    ///
    /// A Lightning method reading its own node's settle time needs its precision and that
    /// node's clock skew: a few minutes. A value reaching before 1970 disables the bound.
    pub payment_time_tolerance_ms: u64,
}

impl RailDeclaration {
    /// A method that takes at most `longest_completion_ms` to complete or fail, whose
    /// verified payment time lies at most `payment_time_tolerance_ms` early
    /// ([`RailDeclaration::payment_time_tolerance_ms`]), and that declares nothing else: not
    /// idempotent, and no history. Each `with_` setter declares one more thing it does.
    pub fn new(longest_completion_ms: u64, payment_time_tolerance_ms: u64) -> Self {
        Self {
            idempotent: false,
            idempotency_retention_ms: None,
            history: false,
            history_retention_ms: None,
            history_survives_restore: false,
            longest_completion_ms,
            payment_time_tolerance_ms,
        }
    }

    /// A repeat under the same idempotency key returns the payment made, while the method
    /// remembers the key.
    #[must_use]
    pub fn with_idempotent(mut self, idempotent: bool) -> Self {
        self.idempotent = idempotent;
        self
    }

    /// How long the method remembers an idempotency key; for good when not set.
    #[must_use]
    pub fn with_idempotency_retention_ms(mut self, retention_ms: u64) -> Self {
        self.idempotency_retention_ms = Some(retention_ms);
        self
    }

    /// The method's history can show the outcome of a handoff.
    #[must_use]
    pub fn with_history(mut self, history: bool) -> Self {
        self.history = history;
        self
    }

    /// How long the history keeps a handoff; for good when not set.
    #[must_use]
    pub fn with_history_retention_ms(mut self, retention_ms: u64) -> Self {
        self.history_retention_ms = Some(retention_ms);
        self
    }

    /// The history lives with the account, not only on the paying device, so a restored
    /// device sees every handoff made after its backup.
    #[must_use]
    pub fn with_history_survives_restore(mut self, survives: bool) -> Self {
        self.history_survives_restore = survives;
        self
    }
}

/// A payment submitted or possibly submitted through the payer's wallet.
/// The wallet includes its manual and automatic paths and reuses the original attempt ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllowanceHandoff {
    /// The original idempotency key used to pay.
    pub attempt_id: AttemptId,
    /// The amount transferred, or durably bound to the handoff, excluding fees.
    pub amount: PaymentAmount,
    /// The method's outcome, including a payment whose result is still unknown.
    pub outcome: RailOutcome,
}

/// What the method would transfer to a destination, reported before any write (Paykit spec
/// 7.2 step 1).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Transfer {
    /// The amount and asset it would transfer; `None` when it can't tell before paying. The
    /// fee is the payment method's, which bounds it: Paykit configures, reports and checks
    /// none (Paykit spec 7.2 step 1).
    pub amount: Option<PaymentAmount>,
}

impl Transfer {
    /// What the method would transfer: `amount`, `None` when it can't tell before paying.
    pub fn new(amount: Option<PaymentAmount>) -> Self {
        Self { amount }
    }
}

/// A candidate's ID in one call of [`Rail::select_endpoints`]: opaque, it only names one of
/// the candidates handed in, and a rail returns it as it was given. The SDK numbers the
/// candidates of a call in the order it hands them, so the same candidates get the same
/// IDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CandidateId(u32);

impl CandidateId {
    /// The ID with the value `value`, for a binding that carries IDs as numbers.
    pub fn new(value: u32) -> Self {
        Self(value)
    }

    /// The ID's value.
    pub fn get(self) -> u32 {
        self.0
    }
}

/// Where a Payment Endpoint a payment may take comes from (Paykit spec 7.2, 8.4). A method
/// can judge the same payload differently by it, such as a public address, which anyone may
/// have paid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EndpointSource {
    /// The Payment Request itself.
    Request,
    /// The period details of the Billing Period paid.
    PeriodDetails,
    /// A Private Payment List of the payee's.
    PrivatePaymentList,
    /// The payee's public endpoints, from an app record.
    Public,
}

/// A Payment Endpoint a payment may take, handed to [`Rail::select_endpoints`]: its
/// candidate ID, its Payment Endpoint Identifier and its payload, where it comes from, and
/// what the payment is for, the same for every candidate of a call.
///
/// The payload is sensitive: it is the payee's destination, such as an invoice or an
/// address, that only the rail interprets. It stays out of `Debug`, and a rail never logs it.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PaymentEndpointCandidate {
    /// The candidate's ID in this call.
    pub id: CandidateId,
    /// The Payment Endpoint Identifier.
    pub endpoint_id: PaymentEndpointIdentifier,
    /// The payload, sensitive, which only the rail interprets.
    pub payload: PaymentEndpointPayload,
    /// Where the endpoint comes from.
    pub source: EndpointSource,
    /// What the payment is for.
    pub paid_for: PaidFor,
}

impl PaymentEndpointCandidate {
    /// The candidate `id`, of the endpoint `endpoint_id` with `payload` from `source`, for a
    /// payment for `paid_for`.
    pub fn new(
        id: CandidateId,
        endpoint_id: PaymentEndpointIdentifier,
        payload: PaymentEndpointPayload,
        source: EndpointSource,
        paid_for: PaidFor,
    ) -> Self {
        Self {
            id,
            endpoint_id,
            payload,
            source,
            paid_for,
        }
    }
}

/// A candidate the method couldn't judge now, in an [`EndpointSelection`]: its ID, as handed
/// in, and why ([`RailError`], whose text names why, never a payload). It isn't "not
/// payable": a candidate the method doesn't pay is left out of the answer instead.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct UndecidedCandidate {
    /// The candidate's ID.
    pub id: CandidateId,
    /// Why the method couldn't judge it.
    pub error: RailError,
}

impl UndecidedCandidate {
    /// The candidate `id` failed with `error`.
    pub fn new(id: CandidateId, error: RailError) -> Self {
        Self { id, error }
    }
}

/// The method's answer to [`Rail::select_endpoints`]: the candidates it pays, in the order to
/// try them, and the ones it couldn't judge now, each by the [`CandidateId`] it was handed. A
/// candidate in neither is one it doesn't pay.
///
/// The order is sensitive, as the payable endpoints it ranks are: `Debug` shows only how many
/// of each there are.
#[derive(Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct EndpointSelection {
    /// The candidates the method pays, best first, each once.
    pub payable: Vec<CandidateId>,
    /// The candidates it couldn't judge now, each once, none of them in `payable`.
    pub undecided: Vec<UndecidedCandidate>,
}

impl EndpointSelection {
    /// The method pays `payable`, best first, and judged every other candidate.
    pub fn new(payable: Vec<CandidateId>) -> Self {
        Self {
            payable,
            undecided: Vec::new(),
        }
    }

    /// The method couldn't judge the candidate `id` now, for `error`.
    #[must_use]
    pub fn with_undecided(mut self, id: CandidateId, error: RailError) -> Self {
        self.undecided.push(UndecidedCandidate::new(id, error));
        self
    }
}

impl std::fmt::Debug for EndpointSelection {
    // The order of the payable endpoints stays out of logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "EndpointSelection({} payable, {} undecided)",
            self.payable.len(),
            self.undecided.len()
        )
    }
}

impl std::fmt::Debug for PaymentEndpointCandidate {
    // The payload stays out of logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "PaymentEndpointCandidate({}, {}, {:?}, {:?})",
            self.id.get(),
            self.endpoint_id,
            self.source,
            self.paid_for
        )
    }
}

/// One payment to make: the endpoint, the amount, and the attempt ID as the idempotency key
/// (Paykit spec 7.2).
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RailPayment {
    /// The payer: this app's own identity.
    pub payer: [u8; 32],
    /// The payee the attempt pays, from its entry in the payment journal, so a resumed or
    /// repeated call names the same one.
    pub payee: [u8; 32],
    /// The Payment Endpoint Identifier paid.
    pub endpoint_id: PaymentEndpointIdentifier,
    /// The payload, which only the rail interprets.
    pub payload: PaymentEndpointPayload,
    /// The amount to pay.
    pub amount: PaymentAmount,
    /// The idempotency key: the attempt ID.
    pub idempotency_key: AttemptId,
    /// The request's payment reference, copied into the payment where the method allows it.
    pub payment_reference: Option<String>,
    /// Whether the user started the original attempt, even when it resumes automatically.
    pub user_started: bool,
    /// The original attempt's Allowance record key, if any. It grants no authority.
    pub allowance_record_key: Option<[u8; 32]>,
    /// Whether this call is the attempt's first handoff, by the payment journal (Paykit spec
    /// 7.2, "No second execution").
    ///
    /// - `true`: no call of [`Rail::pay`] was made for the attempt before. So it is for a new
    ///   attempt, and for one that waited before its handoff and is funded now.
    /// - `false`: a resume repeats the handoff, on an idempotent method, as nothing tells what
    ///   became of the one before. That one may have paid, and may also never have reached the
    ///   rail, where the app ended just before the call.
    ///
    /// It decides what a refusal that comes after the SDK stopped waiting means, so a rail that
    /// keeps late answers keeps this with the call. A refusal of the first handoff says that no
    /// payment started, and [`Rail::handoff_answer`] gives it. A refusal of a repeat says
    /// nothing of the handoff before it, and is never given there. A rail pays a repeat as it
    /// pays a first handoff, under the same idempotency key. This authorizes nothing, and it
    /// isn't evidence that an earlier payment exists.
    pub first_handoff: bool,
}

impl std::fmt::Debug for RailPayment {
    // The payload and reference stay out of logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let handoff = if self.first_handoff {
            "first handoff"
        } else {
            "repeat"
        };
        write!(f, "RailPayment({}, {handoff})", self.endpoint_id)
    }
}

/// The outcome of a handoff, as the method reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RailOutcome {
    /// Verified success.
    Paid(RailPaid),
    /// Definitive failure: no money moved, and none will.
    Failed,
    /// Nothing yet: in flight, or the method can't tell.
    Pending,
}

/// A verified success, as the method reports it ([`RailOutcome::Paid`]). The proof is
/// opaque payment data: `Debug` shows only how many members it has.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RailPaid {
    /// The opaque, method-specific proof (Paykit wire 4.10 `proof`).
    pub proof: Map<String, Value>,
    /// The independently verified payment time, in Unix milliseconds, when the method has
    /// one (Paykit spec 8.2).
    pub paid_at_ms: Option<u64>,
}

impl std::fmt::Debug for RailPaid {
    // The proof stays out of logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RailPaid")
            .field("proof", &format_args!("<{} members>", self.proof.len()))
            .field("paid_at_ms", &self.paid_at_ms)
            .finish()
    }
}

impl RailPaid {
    /// A success with `proof`, and no verified payment time.
    pub fn new(proof: Map<String, Value>) -> Self {
        Self {
            proof,
            paid_at_ms: None,
        }
    }

    /// The independently verified payment time, in Unix milliseconds (Paykit spec 8.2).
    #[must_use]
    pub fn with_paid_at_ms(mut self, paid_at_ms: u64) -> Self {
        self.paid_at_ms = Some(paid_at_ms);
        self
    }
}

/// The proof of a payment, as its payment method gave it (Paykit wire 4.10 `proof`), for a list
/// to show. It is opaque payment data: `Debug` shows only how many members it has.
#[derive(Clone, PartialEq, Eq)]
pub struct ShownProof(Map<String, Value>);

impl ShownProof {
    pub(crate) fn new(proof: Map<String, Value>) -> Self {
        Self(proof)
    }

    pub(crate) fn of(proof: &paykit_lib::bodies::PaymentProof) -> Self {
        Self(proof.proof.clone())
    }

    /// The members of the proof.
    pub fn members(&self) -> &Map<String, Value> {
        &self.0
    }

    /// The members of the proof, taken out of it.
    pub fn into_members(self) -> Map<String, Value> {
        self.0
    }
}

impl std::fmt::Debug for ShownProof {
    // The proof stays out of logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<{} members>", self.0.len())
    }
}

/// What a payment is for: one to make ([`PaymentEndpointCandidate`]), or the one a proof
/// reports, as the proof message says (Paykit wire 4.10). These are all the kinds there are,
/// so a method can match each of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaidFor {
    /// A one-time Payment Request.
    Request,
    /// One Billing Period of a Recurring Payment Request.
    BillingPeriod,
    /// No request: the payer chose the amount, which a proof message states.
    Unrequested,
}

/// A proof a payee checks by its own method (Paykit spec 8.1 step 4).
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProofCheck {
    /// The payer: the verified sender of the proof message, never an identity the proof
    /// states.
    pub payer: [u8; 32],
    /// The payee: this app's own identity.
    pub payee: [u8; 32],
    /// The Payment Endpoint Identifier the proof names.
    pub endpoint_id: PaymentEndpointIdentifier,
    /// The payload the payment must have been made to, when the payee knows it: the one the
    /// request or the period details gave, or the one this app offered the payer at the
    /// Private Payment List version the proof names, kept until 30 days after that list's
    /// expiry (Paykit spec 7.2, 8.4). `None` where this app knows none, as for some proofs of a
    /// request to a required app or to any destination, or of a payment without a request: the
    /// method's own record of what this app offered then decides. Where the proof itself doesn't
    /// show who paid, as for Bitcoin, the record must show that this app gave `payer` that
    /// endpoint in a Private Payment List, and a public one never counts
    /// (`specs/bitcoin-payment-proofs.md`). Where the proof shows it, as for USDT, any endpoint
    /// this app offered for `endpoint_id` counts, public and earlier ones included
    /// (`specs/usdt-payment-proofs.md`).
    pub payload: Option<PaymentEndpointPayload>,
    /// The amount the payee expects: the request's, or the proof's own for a payment
    /// without a request.
    pub amount: PaymentAmount,
    /// What the payment is for.
    pub paid_for: PaidFor,
    /// The attempt the proof reports.
    pub attempt_id: AttemptId,
    /// The opaque proof.
    pub proof: Map<String, Value>,
}

impl ProofCheck {
    /// The check of `proof`, the body of the proof message `stored`, by the app of `payee`,
    /// which expects `amount` at `payload`. What the payment is for comes from the message, so
    /// every check of one proof is told the same.
    pub(crate) fn of(
        stored: &StoredMessage,
        proof: &PaymentProof,
        payee: [u8; 32],
        payload: Option<PaymentEndpointPayload>,
        amount: PaymentAmount,
    ) -> Self {
        // A proof names its request in `refs`, and its Billing Period beside it (Paykit wire
        // 4.10).
        let paid_for = if stored.message().refs.is_empty() {
            PaidFor::Unrequested
        } else if proof.billing_period.is_some() {
            PaidFor::BillingPeriod
        } else {
            PaidFor::Request
        };
        Self {
            payer: stored.sender(),
            payee,
            endpoint_id: proof.payment_endpoint_identifier.clone(),
            payload,
            amount,
            paid_for,
            attempt_id: proof.attempt_id,
            proof: proof.proof.clone(),
        }
    }
}

impl std::fmt::Debug for ProofCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ProofCheck({})", self.endpoint_id)
    }
}

/// What a payment method says of the settlement a proof names ([`Rail::settlement_answer`],
/// Paykit wire 1.5).
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SettlementAnswer {
    /// The settlement ID the method defines for the proof: 1 to
    /// [`paykit_lib::identifiers::MAX_SETTLEMENT_ID_LEN`] bytes. Any other length is taken as
    /// [`SettlementAnswer::NotNow`]; a method whose own names are longer gives their hash.
    Named(Vec<u8>),
    /// The proof names no settlement: a payment without a request isn't credited by it.
    NoSettlement,
    /// The method can't say now: the proof is asked about again later.
    NotNow,
}

/// Without the settlement ID.
impl std::fmt::Debug for SettlementAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Named(_) => "Named(..)",
            Self::NoSettlement => "NoSettlement",
            Self::NotNow => "NotNow",
        })
    }
}

/// What the payment method says of the settlement a proof names, as the SDK reads it
/// ([`settled`]): [`SettlementAnswer`] with an ID that is one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Settled {
    /// The settlement the proof names.
    Named(SettlementId),
    /// The proof names no settlement.
    NoSettlement,
    /// The method can't say now, which never reads as "names none" (Paykit wire 1.5).
    NotNow,
}

impl Settled {
    /// The settlement named, if one is.
    pub(crate) fn id(self) -> Option<SettlementId> {
        match self {
            Self::Named(id) => Some(id),
            Self::NoSettlement | Self::NotNow => None,
        }
    }
}

/// An empty ID, or one longer than a settlement ID may be, is an answer the method can't give
/// now (Paykit wire 1.5): nothing is credited by it.
impl From<SettlementAnswer> for Settled {
    fn from(answer: SettlementAnswer) -> Self {
        match answer {
            SettlementAnswer::Named(id) => SettlementId::new(id).map_or(Self::NotNow, Self::Named),
            SettlementAnswer::NoSettlement => Self::NoSettlement,
            SettlementAnswer::NotNow => Self::NotNow,
        }
    }
}

/// Ask `rail` which settlement `proof`, paid to `endpoint`, names: the one place the SDK
/// asks.
pub(crate) fn settled(
    rail: &dyn Rail,
    endpoint: &PaymentEndpointIdentifier,
    proof: &Map<String, Value>,
) -> Settled {
    rail.settlement_answer(endpoint, proof).into()
}

/// A payment method, as Paykit uses it. Object-safe; the SDK holds an `Arc<dyn Rail>`.
///
/// Implementations live with the wallet: Paykit never interprets payloads or proofs.
pub trait Rail: Send + Sync {
    /// What the method declares (Paykit spec 7.2).
    fn declaration(&self) -> RailDeclaration;

    /// Of `candidates`, the ones the method pays, in the order to try them, and the ones it
    /// couldn't judge now, by their IDs ([`EndpointSelection`]; Paykit spec 7.2). A
    /// candidate it doesn't pay is left out of both.
    ///
    /// `requested_amount` is what the payee asked for, or the user entered for a payment
    /// without a request, when there is one, in its own asset: dollars for a dollar request.
    /// It isn't what a candidate gets, which its rate may price in another asset:
    /// [`Rail::transfer`] is handed that amount. So a candidate isn't left out because its
    /// asset is another one.
    ///
    /// The candidates are every Payment Endpoint the payment may take, across every payee
    /// app it may use, handed in at once, in this order:
    ///
    /// - a request's own endpoints: by Payment Endpoint Identifier;
    /// - the payee's public endpoints: by App ID, then by identifier;
    /// - the payee's Private Payment Lists in use: by list version, the greater pair
    ///   (generation, then counter) first, then by App ID, then by identifier, a single-use
    ///   endpoint already used at its list's version left out. Versions of different
    ///   publishing apps are ordered by number only; the order says nothing of which list
    ///   was published later.
    ///
    /// Only endpoints the payment may use are handed in: those of the request's accepted
    /// identifiers, and the one the caller named, if any. Each says where it comes from and
    /// what the payment is for, so a method can leave out an endpoint it doesn't pay for that,
    /// such as a public one for a request. A payload is sensitive: see
    /// [`PaymentEndpointCandidate`].
    ///
    /// What the SDK does with the answer, before anything is written:
    ///
    /// - It takes the first payable candidate whose transfer check passes ([`Rail::transfer`];
    ///   Paykit spec 7.2 step 1), so a malformed or amount-incompatible payload falls to the
    ///   next. Under a request's conversion terms, the amount checked is the one computed
    ///   for the candidate ([`Rail::fraction_digits`]); a candidate the terms leave unusable
    ///   falls to the next, and one a rate prices is taken only once its user confirmed
    ///   that amount, else it refuses as [`crate::Refusal::PricedByRate`] as a transfer
    ///   refusal does below. The order returned is the whole choice: of two apps offering the same
    ///   identifier, the one returned first is paid. An undecided candidate doesn't stop a
    ///   later payable one from being paid.
    /// - With none taken, an undecided candidate decides: the payment fails with its error, the
    ///   first by the order handed in, as [`crate::PaykitError::Rail`], so the caller may try
    ///   again; it is never refused as unsupported, nor is the payee asked for a newer list.
    /// - Otherwise, a payable candidate that failed the transfer check refuses the payment
    ///   as [`crate::Refusal::Transfer`], the first one's refusal.
    /// - Otherwise, when the conversion terms left a payable candidate unusable, or a payment
    ///   without a request would transfer an asset too long for its proof, the payment is
    ///   refused as [`crate::Refusal::UnsupportedEndpoint`], naming why.
    /// - Otherwise the method pays none: the payment is refused as
    ///   [`crate::Refusal::UnsupportedEndpoint`].
    ///
    /// In the last two cases, for Private Payment Lists, when another list of the payee has
    /// expired or its version is used up, a single-use endpoint of it reserved, a newer list
    /// may serve: the payee is asked for it and the payment is refused as
    /// [`crate::Refusal::WaitingForList`] instead, unless a list of the payee is paused as
    /// divergent, which refuses it as [`crate::Refusal::Divergent`] (Paykit spec 6, 8.4), or no
    /// app of the payee's sends lists any more ([`crate::Refusal::NoPrivateLists`]).
    /// The endpoints of a used-up version are never handed in.
    ///
    /// An error for the whole call (`Err`) fails the payment with it, as
    /// [`crate::PaykitError::Rail`]. An ID that isn't one of the candidates', or one returned
    /// twice, or both as payable and undecided, fails it as [`RailError::InvalidSelection`].
    ///
    /// The call must have no effect the method relies on: the SDK may make it again for the
    /// same payment, and makes it with nothing written. The method must not call into the
    /// [`crate::Paykit`] waiting for it. The choice is journaled with the attempt before the
    /// method pays: a payment resumed later pays the endpoint chosen, whatever the method
    /// would choose then.
    ///
    /// # Errors
    ///
    /// A [`RailError`] when the method can't choose now for any candidate; its text names
    /// why, never a payload.
    fn select_endpoints(
        &self,
        candidates: &[PaymentEndpointCandidate],
        requested_amount: Option<&PaymentAmount>,
    ) -> Result<EndpointSelection, RailError>;

    /// The Payment Endpoint Identifiers the method can pay to: what an app's record lists as
    /// its `capabilities.endpoint_identifiers`, so payees can offer matching destinations
    /// (Paykit spec 4, Paykit wire 3.2), at an app holding `paykit_pay`. The SDK never
    /// chooses a destination by them: [`Rail::select_endpoints`] does.
    fn endpoint_identifiers(&self) -> Vec<PaymentEndpointIdentifier>;

    /// What paying `amount` to `payload` would transfer (Paykit spec 7.2 step 1): a payload
    /// that fixes an amount transfers that one, an amount-less one exactly `amount`.
    fn transfer(
        &self,
        endpoint_id: &PaymentEndpointIdentifier,
        payload: &PaymentEndpointPayload,
        amount: &PaymentAmount,
    ) -> Transfer;

    /// The number of fraction digits of the smallest unit the method pays to `endpoint_id`
    /// in, from 0 to 18 (Paykit spec 7.2 step 1, Paykit wire 1.2): 8 for satoshis, 11 for
    /// millisatoshis, 6 for a token with six decimals. The SDK rounds the amount of a payment
    /// priced by a rate up once to that unit ([`paykit_lib::amount_for_endpoint`]), as payer
    /// and as payee, so both sides compute the same amount, and the amount of a request to
    /// an endpoint of the requested asset likewise. The unit belongs to the identifier, not
    /// to the method: the payer's and the payee's methods must name the same one for the same
    /// identifier, or an honest payment isn't credited. A method names the unit of every
    /// endpoint it pays: `None` makes a payment of a request to that endpoint unusable,
    /// priced by a rate or of the requested asset, and a payee credits none to it. A payment
    /// without a request states its own amount and doesn't use it.
    fn fraction_digits(&self, endpoint_id: &PaymentEndpointIdentifier) -> Option<u32>;

    /// Pay, with the attempt ID as the idempotency key (Paykit spec 7.2 step 2).
    /// [`RailPayment::first_handoff`] says whether the attempt was handed off before.
    ///
    /// # Errors
    ///
    /// A [`RailError`]: [`RailError::Refused`] only when nothing was and nothing will be
    /// submitted, which the SDK writes `failed`; any other error the SDK reads as nothing
    /// yet, since a payment may have been submitted.
    fn pay(&self, payment: RailPayment) -> BoxFuture<'_, Result<RailOutcome, RailError>>;

    /// The method's history of the handoff under `idempotency_key`, with its proof and
    /// verified payment time; `None` when the history shows none (Paykit spec 7.2, 7.3).
    ///
    /// The SDK asks only through [`Rail::payment_by`], whose default calls this. A `Rail`
    /// that wraps another forwards [`Rail::payment_by`] too, or the inner method never learns
    /// the attempt's maker; a wrapper that changes the answer, such as one converting the
    /// proof, changes it in both methods.
    ///
    /// # Errors
    ///
    /// A [`RailError`] when the history can't be read now.
    fn payment(
        &self,
        idempotency_key: AttemptId,
    ) -> BoxFuture<'_, Result<Option<RailOutcome>, RailError>>;

    /// [`Rail::payment`] for an attempt the SDK knows `maker` made: the App ID of the own
    /// app that wrote the attempt, from the claim's `attempt` record or this app's journal.
    /// A method that can tell from the maker that an attempt isn't its own, such as one only
    /// some own apps can make, overrides this; the default asks [`Rail::payment`].
    ///
    /// An override uses the maker only to narrow what it can't place. A `Rail` routing among
    /// the wallet's methods checks the maker before it asks each one: it skips a method the
    /// maker never used and answers from the rest, so a method a maker never used isn't asked
    /// about its attempts. A swap's answer wins over its funding method's, which knows the
    /// same attempt ID, an error from either included: funding isn't completion, and
    /// completion comes from the swap's history (`specs/v0.2/capabilities-and-routing.md`
    /// Section 4.2 items 4 and 5). The swap method's [`RailError::Unavailable`] for an attempt
    /// it can't place wins too, over every other method's answer, an outcome included, since
    /// the attempt may be a funded swap's. That holds only while it can't place the attempt:
    /// one it can place as no swap's goes to the other methods, and while it can't, only a
    /// maker it can show never held `swap` leaves the attempt to them (item 5).
    ///
    /// Of the other answers, an error wins over `Ok(None)`, since the method that failed to
    /// answer may hold the attempt; it answers `Ok(None)` only when it asked at least one
    /// method and each answered `Ok(None)`, and [`RailError::Unavailable`] when the maker used
    /// none it can ask.
    ///
    /// A method never answers `Ok(None)` for an attempt on the ground that its maker never
    /// used it. For this app's own attempt, the SDK reads `None` within the history's
    /// retention as never started and writes it `failed`, freeing the claim for a second
    /// payment; only a restored handoff on a method whose history doesn't survive a restore
    /// stays uncertain instead. A maker it can't account for, a removed app included, counts
    /// as one that may have used it. The method answers from its history when it can read it,
    /// and [`RailError::Unavailable`] while it can't place the attempt or can't yet answer for
    /// it safely, such as a swap whose contract it reads but whose funding isn't recorded yet
    /// (`specs/v0.2/capabilities-and-routing.md` Section 4.2 item 5).
    ///
    /// # Errors
    ///
    /// As [`Rail::payment`], and [`RailError::Unavailable`] while the method can't place the
    /// attempt or can't yet answer for it safely.
    fn payment_by(
        &self,
        idempotency_key: AttemptId,
        maker: [u8; 16],
    ) -> BoxFuture<'_, Result<Option<RailOutcome>, RailError>> {
        let _ = maker;
        self.payment(idempotency_key)
    }

    /// The method's own answer to the handoff of `idempotency_key`, which the own app `maker`
    /// made, such as the late answer of its [`Rail::pay`] call kept since it came, and not one
    /// read from its history (Paykit spec 7.2).
    ///
    /// The SDK asks this before any lookup of the attempt. `None` sends the SDK to
    /// [`Rail::payment_by`], whose answer it reads as history. `Some(Ok(_))` is the method's own
    /// answer: only a `Paid` ends the question; after a `Pending` or a `Failed`, a method that
    /// declares a history ([`RailDeclaration::history`]) is still asked there, for a payment
    /// completed or running since, and the stronger answer stands, `Paid` over `Pending` over
    /// `Failed` (Paykit spec 7.1, 7.2). `Some(Err(_))` with [`RailError::Refused`] says that the
    /// method refused the attempt's first handoff, so nothing was and nothing will be submitted:
    /// it is recorded as [`Rail::pay`]'s own refusal is, with no payment started, and the
    /// history isn't asked, unless the payment was seen made or running, over which a refusal
    /// stands no more than a `Failed` does. A method never gives a repeat's refusal here
    /// ([`RailPayment::first_handoff`]): it says nothing of the handoff before it. Any other
    /// error is no answer.
    ///
    /// Such an answer, a refusal included, is newer than a read of the history that began before
    /// it came. A method whose [`Rail::pay`] call can outlive the SDK's wait answers such a read
    /// with [`RailError::Unavailable`] where the history lacks the attempt or shows it failed,
    /// and a later step finds the answer here. While the call still runs, a history that lacks
    /// the attempt is `Unavailable` too: the call may still submit it, so the payment stays
    /// open (Paykit spec 7.2). The SDK asks this once more right before it writes the attempt
    /// `failed`, and a `Paid` that came meanwhile stands over what the history showed.
    ///
    /// A method's own answer to a handoff is definitive even for an attempt
    /// a restore left in doubt, while its history is not when it doesn't survive a restore of
    /// the paying device ([`RailDeclaration::history_survives_restore`]; Dispatch spec 12.4).
    /// The default, `None`, reads every answer as history, so a method that keeps no answer of
    /// its own needs nothing here. A `Rail` that wraps another forwards this too, or the inner
    /// method's own answers read as history.
    fn handoff_answer(
        &self,
        idempotency_key: AttemptId,
        maker: [u8; 16],
    ) -> Option<Result<RailOutcome, RailError>> {
        let _ = (idempotency_key, maker);
        None
    }

    /// Whether the handoff of `idempotency_key` is still being made by a [`Rail::pay`] call
    /// running in this process, so that its history can't answer for it now: the method's
    /// own answer to that handoff is the call itself, and [`Rail::handoff_answer`] gives it
    /// (`Pending` while it runs). While this is `true` the SDK doesn't ask
    /// [`Rail::payment_by`] about the attempt, and reads that as neither a listing nor an
    /// empty history: beside the method's own `Pending` the payment is running; beside any
    /// other own answer it is no answer yet (Paykit spec 7.2).
    ///
    /// A lookup that was asked and failed is not this: [`Rail::payment_by`] returns its error,
    /// which is no answer whatever the own answer says. The default, `false`, suits a method
    /// whose lookups can always be asked. A `Rail` that wraps another forwards this too.
    fn handoff_running(&self, idempotency_key: AttemptId) -> bool {
        let _ = idempotency_key;
        false
    }

    /// Read the complete history of this payer's wallet accounts, across installations,
    /// methods and manual or automatic paths (Paykit spec 8.3). Start at the accounts'
    /// creation and include closed accounts, unresolved handoffs and later corrections
    /// through one consistent current wallet snapshot. The wallet establishes coverage
    /// using its own history. A Dispatch timestamp cannot date a wallet handoff.
    ///
    /// `Some`: the complete history, for a host that supplies one. An error: the host supplies
    /// one but can't read it now; it holds automatic payment. `None`: the host supplies none,
    /// whether or not the wallet keeps one.
    ///
    /// Which to choose: with a history supplied, an Allowance can go on after a restore even
    /// where the method's own lookups expire, and without asking the user where the history
    /// explains everything since the backup and no resume was confirmed before. But it then
    /// counts for every automatic payment, except under an Allowance resumed after a provider
    /// loss, where only the method's own lookups answer (Paykit spec 8.3, After provider loss).
    /// In this version a failed or still pending payment the user made by hand in it holds
    /// automatic payment. A host whose method's own lookups last, for every installation that
    /// uses the App ID, can do without one: after each restore the user confirms a resume, and
    /// again if another installation moves the ledger on by more than one write before this app
    /// reads it.
    ///
    /// Only a complete scan may return `Some`, including `Some(vec![])` for an account that has
    /// never submitted a payment. A wallet where an account, path, original attempt ID, transfer
    /// amount or part of that history can never be accounted for supplies none.
    ///
    /// While it answers `None`, an executor can still pay automatically from its own method's
    /// lookups instead (Paykit spec 8.3, Own lookups outside a restore): it asks
    /// [`Rail::payment_by`] about each attempt its Allowance ledger lists that isn't `done`,
    /// and reads an attempt its installation made that the lookup doesn't know as never handed
    /// off; any other one the lookup doesn't know stays reserved until it is `done`. It does so
    /// only when all of these hold; otherwise `None` holds automatic payment, and this history
    /// is what lets it pay:
    /// - its state for the Allowance was never restored from a backup, or its user confirmed
    ///   a resume since the last restore: then the lookups answer for the attempts this
    ///   installation journaled after that confirmation, and every attempt the confirmation
    ///   counted spent stays spent without one (Paykit spec 8.3, Resuming on confirmation);
    /// - its app has held every grant of the Allowance, and it has written no repair;
    /// - the method keeps its history for good (no [`RailDeclaration::history_retention_ms`]);
    /// - the lookup answers for every installation that uses its App ID: a wallet that shares
    ///   its App ID across installations answers it for all of them, or supplies this history
    ///   (Paykit spec 11, App IDs across installations).
    ///
    /// An `Err` never falls back to those lookups.
    ///
    /// **Records that move:** the executor tells whose payment an entry is from the payer's
    /// records at the Dispatch, for every payment here, those made by hand included. So an app
    /// that executes Allowances leaves its paid records there while this answers `Some`
    /// ([`crate::HistoryWork::idle`]). Another own app whose method answers `None` can still move
    /// one to the Homeserver: the executor then can't account for that payment, and pays nothing
    /// automatically. Nothing is paid twice.
    ///
    /// It is asked only of a method whose declaration has both [`RailDeclaration::history`]
    /// and [`RailDeclaration::history_survives_restore`]; any other method supplies no complete
    /// history without being asked, which reads as `None` here.
    ///
    /// # Errors
    ///
    /// A [`RailError`] when the wallet cannot read its payment history.
    fn allowance_history(
        &self,
        _payer: [u8; 32],
    ) -> BoxFuture<'_, Result<Option<Vec<AllowanceHandoff>>, RailError>> {
        Box::pin(async { Ok(None) })
    }

    /// The payee's own check of a proof (Paykit spec 8.1 step 4): the verified payment time,
    /// in Unix milliseconds, when the method confirms the payment reached the endpoint for the
    /// amount; `None` when it doesn't. That time decides credit: the payee credits the
    /// occurrence only when it lies within the occurrence's times (Paykit spec 7.1), so it is
    /// the time the payment's evidence dates it, never a placeholder.
    ///
    /// It is asked about a payment without a request too, on every endpoint, also where the
    /// method can't state who paid: a confirmed payment to a single-use endpoint of a list
    /// this app sent brings its sender the next one, and while a request for that waits, each
    /// receive asks again (Paykit spec 8.4, "Answering a list request").
    ///
    /// # Errors
    ///
    /// A [`RailError`] when the method can't check now.
    fn verify(&self, check: ProofCheck) -> BoxFuture<'_, Result<Option<u64>, RailError>>;

    /// The settlement ID of a proof's `proof` object made by this method, paid to
    /// `endpoint_id` (Paykit wire 1.5): the bytes the method defines to name one settlement,
    /// the same for every proof of it, read from the endpoint and the proof alone and
    /// deterministic, so a payee credits a payment without a
    /// request once whoever sends its proof (Paykit spec 8.4). `None` for a proof that names
    /// none, which isn't credited. Paykit defines no settlement ID and reads no proof
    /// itself: whether a method names one settlement per transaction, per output or
    /// otherwise is the method's own rule, and this answer is the answer. The ID is 1 to
    /// [`paykit_lib::identifiers::MAX_SETTLEMENT_ID_LEN`] bytes, and the payee's record names
    /// it with the receipt (Paykit wire 5.3).
    fn settlement_id(
        &self,
        endpoint_id: &PaymentEndpointIdentifier,
        proof: &Map<String, Value>,
    ) -> Option<Vec<u8>>;

    /// [`Rail::settlement_id`], telling "this proof names no settlement" apart from "the
    /// method can't say now", as when its own source can't be reached or it fails on this
    /// proof (Paykit spec 8.4, "Opened once verified"; Paykit wire 1.5). A proof the method
    /// can't say about now isn't dropped: a proof of a payment without a request is kept as a
    /// reply before its record, under no record yet, and asked about again after each later
    /// receive, and a requested proof is credited by nothing
    /// until the method answers. The default answers by [`Rail::settlement_id`], which can't
    /// say "not now".
    fn settlement_answer(
        &self,
        endpoint_id: &PaymentEndpointIdentifier,
        proof: &Map<String, Value>,
    ) -> SettlementAnswer {
        match self.settlement_id(endpoint_id, proof) {
            Some(id) => SettlementAnswer::Named(id),
            None => SettlementAnswer::NoSettlement,
        }
    }

    /// Whether the method can state, for a payment to `endpoint_id` that it confirms, that the
    /// identity that sent the proof is the one that paid ([`Rail::paid_by`]; Paykit spec 7.2,
    /// "What a payment method declares"; 8.4, "Who paid"). Where it can't, the payer is
    /// unknown: the app opens no record for a proof of a payment without a request to that
    /// endpoint, and keeps the proof only to ask [`Rail::verify`] when its sender's next list
    /// may go. It answers from what the method is, at once and always the same for one
    /// endpoint. The default is `false`.
    fn states_payer(&self, _endpoint_id: &PaymentEndpointIdentifier) -> bool {
        false
    }

    /// Whether the method states, for the payment `check` names, which it confirms, that
    /// `sender`, the identity that sent the proof, is the one that paid (Paykit spec 7.2,
    /// "What a payment method declares"; 8.4, "Who paid"). Asked only for an endpoint for
    /// which [`Rail::states_payer`] is `true`. `sender` is always the `payer` of `check`.
    /// `false` states that `sender` didn't pay it: the app keeps nothing of a proof that waits
    /// for its record. A record already open stays and isn't credited, and the method may be
    /// asked again. The default can't say now, so the proof of a rail that
    /// declares an endpoint and doesn't answer here waits instead of being dropped. A rail that
    /// wraps another hands on both, this one and [`Rail::states_payer`].
    ///
    /// # Errors
    ///
    /// A [`RailError`] when the method can't answer now; the proof waits as one unconfirmed.
    fn paid_by(
        &self,
        check: ProofCheck,
        sender: [u8; 32],
    ) -> BoxFuture<'_, Result<bool, RailError>> {
        let _ = (check, sender);
        Box::pin(async {
            Err(RailError::Unavailable(
                "the payment method doesn't answer who paid".into(),
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rail_payment_debug_hides_the_payload() {
        let mut payment = RailPayment {
            payer: [1; 32],
            payee: [2; 32],
            endpoint_id: PaymentEndpointIdentifier::new("btc-lightning-bolt11").unwrap(),
            payload: PaymentEndpointPayload::new("lnbc-secret-invoice").unwrap(),
            amount: PaymentAmount {
                value: paykit_lib::Decimal::new("1").unwrap(),
                asset: paykit_lib::Asset::new("btc").unwrap(),
            },
            idempotency_key: AttemptId::from_bytes([1; 16]),
            payment_reference: Some("order-secret".into()),
            user_started: false,
            allowance_record_key: Some([7; 32]),
            first_handoff: true,
        };
        assert_eq!(
            format!("{payment:?}"),
            "RailPayment(btc-lightning-bolt11, first handoff)"
        );
        payment.first_handoff = false;
        assert_eq!(
            format!("{payment:?}"),
            "RailPayment(btc-lightning-bolt11, repeat)"
        );
    }

    #[test]
    fn test_rail_settlement_of_a_length_no_id_has_is_not_now() {
        // An empty answer, or one longer than a settlement ID may be, is one the method
        // can't give now, never "names none" (Paykit wire 1.5).
        let max = paykit_lib::identifiers::MAX_SETTLEMENT_ID_LEN;
        for len in [1, 33, max] {
            assert_eq!(
                Settled::from(SettlementAnswer::Named(vec![7; len])),
                Settled::Named(SettlementId::new(vec![7; len]).unwrap())
            );
        }
        for len in [0, max + 1] {
            assert_eq!(
                Settled::from(SettlementAnswer::Named(vec![7; len])),
                Settled::NotNow
            );
        }
        assert_eq!(Settled::from(SettlementAnswer::NotNow), Settled::NotNow);
        assert_eq!(
            Settled::from(SettlementAnswer::NoSettlement),
            Settled::NoSettlement
        );
    }

    #[test]
    fn test_rail_settlement_debug_hides_the_id() {
        let answer = SettlementAnswer::Named(b"visible".to_vec());
        assert_eq!(format!("{answer:?}"), "Named(..)");
        let named = Settled::Named(SettlementId::new(b"visible".to_vec()).unwrap());
        assert_eq!(format!("{named:?}"), "Named(SettlementId(..))");
    }

    #[test]
    fn test_rail_selection_debug_hides_the_order() {
        let selection = EndpointSelection::new(vec![CandidateId::new(7), CandidateId::new(3)])
            .with_undecided(
                CandidateId::new(5),
                RailError::Unavailable("node offline".into()),
            );
        let text = format!("{selection:?}");
        assert_eq!(text, "EndpointSelection(2 payable, 1 undecided)");
    }

    #[test]
    fn test_rail_candidate_debug_hides_the_payload() {
        let candidate = PaymentEndpointCandidate::new(
            CandidateId::new(3),
            PaymentEndpointIdentifier::new("btc-lightning-bolt11").unwrap(),
            PaymentEndpointPayload::new("lnbc-secret-invoice").unwrap(),
            EndpointSource::PrivatePaymentList,
            PaidFor::Request,
        );
        let text = format!("{candidate:?}");
        assert!(!text.contains("secret"), "{text}");
        assert!(
            text.contains("btc-lightning-bolt11") && text.contains('3'),
            "{text}"
        );
    }

    /// A rail that says it can state who paid, and answers nothing more than a rail must.
    struct Unanswering;

    impl Rail for Unanswering {
        fn declaration(&self) -> RailDeclaration {
            RailDeclaration::new(1, 0)
        }
        fn select_endpoints(
            &self,
            _: &[PaymentEndpointCandidate],
            _: Option<&PaymentAmount>,
        ) -> Result<EndpointSelection, RailError> {
            Ok(EndpointSelection::new(Vec::new()))
        }
        fn endpoint_identifiers(&self) -> Vec<PaymentEndpointIdentifier> {
            Vec::new()
        }
        fn transfer(
            &self,
            _: &PaymentEndpointIdentifier,
            _: &PaymentEndpointPayload,
            amount: &PaymentAmount,
        ) -> Transfer {
            Transfer::new(Some(amount.clone()))
        }
        fn fraction_digits(&self, _: &PaymentEndpointIdentifier) -> Option<u32> {
            None
        }
        fn pay(&self, _: RailPayment) -> BoxFuture<'_, Result<RailOutcome, RailError>> {
            Box::pin(async { Ok(RailOutcome::Pending) })
        }
        fn payment(&self, _: AttemptId) -> BoxFuture<'_, Result<Option<RailOutcome>, RailError>> {
            Box::pin(async { Ok(None) })
        }
        fn verify(&self, _: ProofCheck) -> BoxFuture<'_, Result<Option<u64>, RailError>> {
            Box::pin(async { Ok(Some(1)) })
        }
        fn settlement_id(
            &self,
            _: &PaymentEndpointIdentifier,
            _: &Map<String, Value>,
        ) -> Option<Vec<u8>> {
            None
        }
        fn states_payer(&self, _: &PaymentEndpointIdentifier) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn test_rail_who_paid_is_not_now_unless_the_rail_answers() {
        // `false` would drop the proof for good (Paykit spec 8.4, "Who paid").
        let check = ProofCheck {
            payer: [1; 32],
            payee: [2; 32],
            endpoint_id: PaymentEndpointIdentifier::new("btc-lightning-bolt11").unwrap(),
            payload: None,
            amount: PaymentAmount {
                value: paykit_lib::Decimal::new("1").unwrap(),
                asset: paykit_lib::Asset::new("btc").unwrap(),
            },
            paid_for: PaidFor::Unrequested,
            attempt_id: AttemptId::from_bytes([1; 16]),
            proof: Map::new(),
        };
        let answer = Unanswering.paid_by(check, [1; 32]).await;
        assert!(matches!(answer, Err(RailError::Unavailable(_))));
    }
}
