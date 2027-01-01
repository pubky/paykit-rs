//! The payment method belongs to the host. The SDK journals and reuses its attempt ID.
use crate::flights::Waited;
use crate::runtime::{host_call, in_callback, HOST_CALL_LIMIT};
use paykit_lib::{
    Asset, AttemptId, Decimal, PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload,
};
use paykit_sdk::rail::{AllowanceHandoff, CandidateId, ProofCheck};
use paykit_sdk::{
    EndpointSelection, PaymentEndpointCandidate, Rail, RailDeclaration, RailError, RailOutcome,
    RailPaid, RailPayment, Transfer,
};
use pubky_dispatch_client::transport::BoxFuture;
use serde_json::{Map, Value};
use std::sync::Arc;

/// An exact payment amount and its asset (Paykit wire 1.2).
#[derive(Clone, uniffi::Record)]
pub struct Amount {
    /// The asset identifier, in the protocol's canonical spelling.
    pub asset: String,
    /// The exact decimal amount, encoded as a string.
    pub value: String,
}

impl From<&PaymentAmount> for Amount {
    fn from(v: &PaymentAmount) -> Self {
        Self {
            asset: v.asset.as_str().into(),
            value: v.value.as_str().into(),
        }
    }
}

impl TryFrom<Amount> for PaymentAmount {
    type Error = paykit_lib::Error;
    fn try_from(v: Amount) -> Result<Self, Self::Error> {
        Ok(Self {
            asset: Asset::new(&v.asset)?,
            value: Decimal::new(&v.value)?,
        })
    }
}

/// What a payment method declares (Paykit spec 7.2, "What a payment method declares"), given
/// once to `WalletHost`. A method whose guarantees change is given to a new `WalletHost`.
#[derive(Clone, uniffi::Record)]
pub struct MethodDeclaration {
    /// A repeat under the same idempotency key returns the payment made, while the method
    /// remembers the key.
    pub idempotent: bool,
    /// How long the method remembers an idempotency key; `None` for good.
    pub idempotency_retention_ms: Option<u64>,
    /// The method's history can show the outcome of a handoff.
    pub history: bool,
    /// How long the history keeps a handoff; `None` for good.
    pub history_retention_ms: Option<u64>,
    /// The history lives with the account, not only on the paying device, so a restored device
    /// sees every handoff made after its backup.
    pub history_survives_restore: bool,
    /// The longest a handoff takes to complete or fail, in milliseconds: a day for an ordinary
    /// Lightning payment (Dispatch spec 10.2).
    pub longest_completion_ms: u64,
    /// How far, in milliseconds, the method's verified payment time may lie before the
    /// request's signed `created_at` for a payment made after it (Paykit spec 7.1, "Not
    /// before the request"). The payee credits no evidence dated earlier than `created_at`
    /// less this. Cover the method's time precision (at least 1,000 ms for whole seconds),
    /// the skew of the clock that dates the evidence, and the method's timestamp rules: two
    /// hours is a conservative early tolerance for a Bitcoin block timestamp. A block
    /// timestamp ahead of real time can also put a payment made in time past a deadline, and
    /// no tolerance covers that.
    pub payment_time_tolerance_ms: u64,
}

/// A Payment Endpoint Identifier the method pays, and what the method can do on it.
#[derive(Clone, uniffi::Record)]
pub struct EndpointSupport {
    /// The Payment Endpoint Identifier the method pays.
    pub identifier: String,
    /// The fractional digits the method supports for this endpoint, at most 18. Name them for
    /// every endpoint the method pays: `None` makes a payment of a request to this endpoint
    /// unusable, and a payee credits no payment of a request to it. A payment without a
    /// request states its own amount and doesn't use them.
    pub fraction_digits: Option<u32>,
    /// Whether the method can state who paid a payment to this endpoint, which
    /// `PaymentMethod::paid_by` then answers (Paykit spec 7.2, 8.4, "Who paid"). Where it
    /// can't, or for an endpoint not listed here, the wallet credits no payment without a
    /// request, and keeps nothing of its proof but to ask `PaymentMethod::verify` when the
    /// sender's next Private Payment List may go.
    pub states_payer: bool,
}

/// An [`EndpointSupport`] whose values were checked.
#[derive(Clone)]
pub(crate) struct SupportedEndpoint {
    pub(crate) id: PaymentEndpointIdentifier,
    pub(crate) fraction_digits: Option<u32>,
    pub(crate) states_payer: bool,
}

/// Where a Payment Endpoint a payment may take comes from (Paykit spec 7.2, 8.4). A method
/// can judge the same payload differently by it, such as a public address, which anyone may
/// have paid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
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

impl From<paykit_sdk::EndpointSource> for EndpointSource {
    fn from(source: paykit_sdk::EndpointSource) -> Self {
        match source {
            paykit_sdk::EndpointSource::Request => Self::Request,
            paykit_sdk::EndpointSource::PeriodDetails => Self::PeriodDetails,
            paykit_sdk::EndpointSource::PrivatePaymentList => Self::PrivatePaymentList,
            paykit_sdk::EndpointSource::Public => Self::Public,
        }
    }
}

/// A Payment Endpoint a payment may take, handed to `Rail::select_endpoints`: its candidate
/// ID, its Payment Endpoint Identifier and its payload, where it comes from, and what the
/// payment is for, the same for every candidate of a call.
#[derive(uniffi::Record)]
pub struct EndpointCandidate {
    /// The candidate's ID in this call.
    pub id: u32,
    /// The Payment Endpoint Identifier offered by this candidate.
    pub identifier: String,
    /// The payload, sensitive, which only the rail interprets.
    pub payload: String,
    /// Where the endpoint comes from.
    pub source: EndpointSource,
    /// What the payment is for.
    pub paid_for: PaidFor,
}

/// A failure of the payment method's call (Paykit spec 7.2). `Unknown` is ambiguous: a payment
/// may have been submitted, so it means nothing yet and the attempt stays open; a thrown host
/// error is read as `Unknown`. `NotSubmitted` is authoritative: nothing was and nothing will be
/// submitted, so a first handoff it answers is written `failed`, its journal entry is
/// finished, and a replacement payment may follow.
#[derive(Debug, Clone, uniffi::Error, thiserror::Error)]
pub enum MethodError {
    /// The method can't tell now, can't be reached, or its call timed out: a payment may have
    /// been submitted, and the SDK reads it as nothing yet.
    #[error("payment method outcome unknown: {reason}")]
    Unknown {
        /// The content-free explanation supplied by the payment method.
        reason: String,
    },
    /// Authoritative: nothing was and nothing will be submitted for this call.
    #[error("payment method submitted nothing: {reason}")]
    NotSubmitted {
        /// The content-free explanation supplied by the payment method.
        reason: String,
    },
    /// The method's answer to `Rail::select_endpoints` breaks that call's rules: an ID it wasn't
    /// handed, or one ID returned twice, or both as payable and undecided.
    #[error("invalid endpoint selection: {reason}")]
    InvalidSelection {
        /// The content-free explanation supplied by the payment method.
        reason: String,
    },
}

impl From<MethodError> for RailError {
    fn from(v: MethodError) -> Self {
        match v {
            MethodError::Unknown { reason } => Self::Unavailable(reason),
            MethodError::NotSubmitted { reason } => Self::Refused(reason),
            MethodError::InvalidSelection { reason } => Self::InvalidSelection(reason),
        }
    }
}

/// A candidate the method can't judge now but may pay in a moment, such as while its node
/// starts or has no connection (Paykit spec 7.2).
#[derive(uniffi::Record)]
pub struct UndecidedEndpoint {
    /// The candidate's ID, as handed to this call.
    pub id: u32,
    /// Why the method can't judge it now.
    pub error: MethodError,
}
/// The method's answer to `PaymentMethod.select_endpoints` (Paykit spec 7.2). Each candidate
/// belongs in one of three places, by its ID:
///
/// - in `payable`: the method pays it;
/// - in `undecided`: the method can't tell now, and the answer may differ in a moment;
/// - in neither: the method doesn't pay it, such as an unsupported endpoint, an invalid
///   address, a payment method switched off or an amount it can't send there.
///
/// Where nothing is payable, the last two differ. One undecided candidate ends the payment as
/// one to try again, and the payee is asked for nothing. With none undecided, the payment is
/// refused, and the payee may be asked for a newer Private Payment List. So an endpoint the
/// method never pays, put in `undecided`, keeps the payer from asking for one it can pay.
#[derive(uniffi::Record)]
pub struct SelectedEndpoints {
    /// The candidates the method pays, best first, each once.
    pub payable: Vec<u32>,
    /// The candidates the method can't judge now, each once and none of them in `payable`.
    /// One it doesn't pay is left out of both.
    pub undecided: Vec<UndecidedEndpoint>,
}

/// Validated before the method returns a quote to the SDK.
#[derive(uniffi::Object)]
pub struct MethodTransfer(Transfer);

#[uniffi::export]
impl MethodTransfer {
    /// Validate the exact amount the payment method would submit. The fee is the payment
    /// method's, which must bound it: the SDK configures, reports and checks none (Paykit
    /// spec 7.2 step 1).
    #[uniffi::constructor]
    pub fn new(amount: Option<Amount>) -> Result<Arc<Self>, MethodError> {
        let amount = amount
            .map(PaymentAmount::try_from)
            .transpose()
            .map_err(invalid_answer)?;
        Ok(Arc::new(Self(Transfer::new(amount))))
    }
}

fn invalid_answer(_: paykit_lib::Error) -> MethodError {
    MethodError::Unknown {
        reason: "invalid amount or identifier from payment method".into(),
    }
}

/// One payment to make: the endpoint, the amount, and the attempt ID as the idempotency key
/// (Paykit spec 7.2).
#[derive(uniffi::Record)]
pub struct MethodPayment {
    /// The payer: the wallet's own identity, 32 bytes.
    pub payer: Vec<u8>,
    /// The payee this attempt pays, 32 bytes. A later call for the attempt names the same one.
    pub payee: Vec<u8>,
    /// The selected Payment Endpoint Identifier.
    pub endpoint: String,
    /// The payload, which only the rail interprets.
    pub payload: String,
    /// The amount to pay.
    pub amount: Amount,
    /// The SDK's original idempotency key. Preserve it through submission and lookup.
    pub attempt_id: String,
    /// The request's payment reference, copied into the payment where the method allows it.
    pub payment_reference: Option<String>,
    /// Whether the user started this attempt, even on a later call for it.
    pub user_started: bool,
    /// The original attempt's Allowance record, if any. It grants no authority.
    #[uniffi(default = None)]
    pub allowance_record_key: Option<Vec<u8>>,
}
/// The outcome of a handoff, as the method reports it.
#[derive(Clone, uniffi::Enum)]
pub enum MethodOutcome {
    /// Verified success.
    Paid {
        /// The method-defined payment proof, encoded as a JSON object.
        proof_json: Vec<u8>,
        /// The time in Unix milliseconds the payment method verified, when available.
        paid_at_ms: Option<u64>,
    },
    /// Definitive failure: no money moved, and none will.
    Failed,
    /// Nothing yet: in flight, or the method can't tell.
    Pending,
}
impl MethodOutcome {
    pub(crate) fn into_rail(self) -> Result<RailOutcome, RailError> {
        Ok(match self {
            Self::Pending => RailOutcome::Pending,
            Self::Failed => RailOutcome::Failed,
            Self::Paid {
                proof_json,
                paid_at_ms,
            } => {
                // Decoded only: the payment is made, so a proof that reads is carried.
                let proof = crate::opaque::object(&proof_json, crate::opaque::Place::Proof)
                    .ok_or_else(|| RailError::Unavailable("invalid payment proof".into()))?;
                let mut paid = RailPaid::new(proof);
                if let Some(at) = paid_at_ms {
                    paid = paid.with_paid_at_ms(at);
                }
                RailOutcome::Paid(paid)
            }
        })
    }
}

/// A payment submitted or possibly submitted through the payer's wallet.
#[derive(uniffi::Record)]
pub struct MethodHandoff {
    /// The original idempotency key used to pay.
    pub attempt_id: String,
    /// The amount transferred, or durably bound to the handoff, excluding fees.
    pub amount: Amount,
    /// The method's outcome, including a payment whose result is still unknown.
    pub outcome: MethodOutcome,
}
/// What a payment is for: one to make (`EndpointCandidate`), or the one a proof reports, as
/// the proof message says (Paykit wire 4.10).
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum PaidFor {
    /// A one-time Payment Request.
    Request,
    /// One Billing Period of a Recurring Payment Request.
    BillingPeriod,
    /// No request: the payer chose the amount, which a proof message states.
    Unrequested,
}

impl From<paykit_sdk::PaidFor> for PaidFor {
    fn from(paid_for: paykit_sdk::PaidFor) -> Self {
        match paid_for {
            paykit_sdk::PaidFor::Request => Self::Request,
            paykit_sdk::PaidFor::BillingPeriod => Self::BillingPeriod,
            paykit_sdk::PaidFor::Unrequested => Self::Unrequested,
        }
    }
}

/// A proof a payee checks by its own method (Paykit spec 8.1 step 4).
#[derive(uniffi::Record)]
pub struct MethodProof {
    /// The payer: the verified sender of the proof message, 32 bytes, never an identity the
    /// proof states.
    pub payer: Vec<u8>,
    /// The payee: the wallet's own identity, 32 bytes.
    pub payee: Vec<u8>,
    /// The selected Payment Endpoint Identifier.
    pub endpoint: String,
    /// The payload the payment must have been made to, when the payee knows it: the one the
    /// request or the period details gave, or the one this app offered the payer at the
    /// Private Payment List version the proof names, kept until 30 days after that list's
    /// expiry. Absent where this app knows none, as for some proofs of a request to a required
    /// app or to any destination, or of a payment without a request: the method then checks
    /// that the payment went to one of the payee's own endpoints for `endpoint`, earlier ones
    /// included.
    pub payload: Option<String>,
    /// The amount the payee expects: the request's, or the proof's own for a payment without a
    /// request.
    pub amount: Amount,
    /// What the payment is for.
    pub paid_for: PaidFor,
    /// The attempt the proof reports.
    pub attempt_id: String,
    /// The method-defined payment proof, encoded as a JSON object.
    pub proof_json: Vec<u8>,
}

/// The host's payment method. Paykit calls it from its own threads, never the main thread,
/// and a callback never calls the wallet it serves. `pay` runs as a task of its own: Paykit
/// waits for it at most 30 seconds, then records the payment as possibly sent, and records
/// `pay`'s answer by itself when it comes. Other wallet calls go on while `pay` runs. A lookup
/// is waited for at most 10 seconds, and an answer that comes later is thrown away. Paykit never
/// cancels a call: it goes on after Paykit stopped waiting, and after the wallet closed. Answer
/// only when its request is really over, and give every request some limit of its own. A
/// timeout or unknown submission returns `Unknown`. `NotSubmitted` means no submission took
/// place or can follow. The synchronous calls answer at local speed, with no network. The
/// method's declaration and the endpoints it pays are given to `WalletHost`, not asked here.
#[uniffi::export(with_foreign)]
#[async_trait::async_trait]
pub trait PaymentMethod: Send + Sync {
    /// Return the candidates the method pays, best first, and the ones it can't judge now. One
    /// it doesn't pay is left out of both (`SelectedEndpoints`). An error for the whole call
    /// pays none of the candidates.
    ///
    /// Each candidate says where it comes from and what the payment is for, so the method can
    /// leave out one it doesn't pay for that, such as a public address for a request.
    ///
    /// `requested_amount` is what the payee asked for, or the user entered for a payment
    /// without a request, in its own asset: dollars for a dollar request. It isn't what an
    /// endpoint gets: a request's rate may price a Bitcoin endpoint in bitcoin. Don't leave a
    /// candidate out because this asset isn't the endpoint's: `transfer` is handed the amount
    /// computed for each endpoint, and says there what the method would send.
    fn select_endpoints(
        &self,
        candidates: Vec<EndpointCandidate>,
        requested_amount: Option<Amount>,
    ) -> Result<SelectedEndpoints, MethodError>;
    /// Describe the amount the method would transfer before authorizing payment. Its fee is
    /// the method's own to bound. A failure reads as a transfer the method can't quantify,
    /// which the user is asked to confirm.
    fn transfer(
        &self,
        endpoint: String,
        payload: String,
        amount: Amount,
    ) -> Result<Arc<MethodTransfer>, MethodError>;
    /// Submit the selected endpoint payment under its original idempotency key.
    async fn pay(&self, payment: MethodPayment) -> Result<MethodOutcome, MethodError>;
    /// Look up the original attempt by its idempotency key without starting a transfer.
    /// Answer `Pending`, never null, for any attempt ID `pay` was called with that hasn't
    /// settled, from the moment `pay` starts and across restarts. Null means `pay` was never
    /// called with this ID, which lets the payment be made again. Paykit doesn't ask while its
    /// own `pay` call for the ID runs, up to four times the pay limit. After that it asks, and
    /// takes null as no answer for as long as the call hasn't returned: the call may still
    /// submit. So a `pay` that never returns, for an ID answered null, keeps that payment open
    /// until the process ends. After a restart null counts again. Null or `Failed` is no answer
    /// either when the call returned while it was looked up: it may be older than what the call
    /// answered.
    async fn payment(&self, attempt_id: String) -> Result<Option<MethodOutcome>, MethodError>;
    /// Complete account-wide handoff inventory, including manual, failed and pending attempts. A
    /// list: the complete history, for a host that supplies one, empty only for proven empty
    /// history. An error: the host supplies one but can't read it now; it holds automatic
    /// payment. Null: the host supplies none, whether or not the wallet keeps one.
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
    /// While it is null, an executor can still pay automatically by asking `payment` about each
    /// attempt of its Allowance ledger that isn't `done`, where null means that an attempt this
    /// installation made never went out; any other attempt answered null stays reserved until it
    /// is `done`. It does so only when its state for the Allowance was never restored, or its user
    /// confirmed a resume since the last restore (then `payment` answers only for attempts this
    /// installation journaled after it), its app has held every grant of the Allowance
    /// and written no repair, the method keeps its history for good (no history retention), and
    /// `payment` answers for every installation that uses its App ID (a wallet sharing its App
    /// ID across installations answers for all of them, or supplies this history). Otherwise null holds automatic payment. An error never falls
    /// back to `payment`. A list that lacks an attempt whose `pay` hasn't
    /// returned yet, or shows it failed, isn't complete: Paykit takes it as no answer until the
    /// list has the attempt as pending or paid, or the call returns. The same goes for an attempt
    /// whose `pay` answered paid after Paykit stopped waiting for it, if Paykit asked for the
    /// list before the wallet that made the payment had recorded it. Both hold for the payments
    /// of all the payer's wallets in this process.
    async fn allowance_history(
        &self,
        payer: Vec<u8>,
    ) -> Result<Option<Vec<MethodHandoff>>, MethodError>;
    /// Verify the proof against the original payment and return its verified payment time,
    /// in Unix milliseconds, or null when it can't be verified. That time decides credit:
    /// the payee credits the request only when it lies within the request's times, so
    /// return the time the payment's evidence dates it, never a placeholder. Answer for a
    /// payment without a request too, on every endpoint, also one declared without
    /// `EndpointSupport::states_payer`: once a payment to a single-use endpoint of a contact's
    /// list is confirmed, that contact gets its next list, however often it pays. While the
    /// contact waits for one, each receive asks again (Paykit spec 8.4, "Answering a list
    /// request").
    async fn verify(&self, proof: MethodProof) -> Result<Option<u64>, MethodError>;
    /// Whether `sender`, the identity that sent the proof, is the one that paid (Paykit spec
    /// 8.4, "Who paid"). Asked for a payment without a request that `verify` confirmed, to an
    /// endpoint declared with `EndpointSupport::states_payer`. `true` lets the wallet keep and
    /// credit the payment. `false` says that the sender didn't pay it: a wallet that still
    /// waits to open the payment's record drops the proof for good, tells nobody and never asks
    /// again. A record already open stays, as the wallet's other apps share it: `false` then
    /// only means that this call credits nothing, and the wallet may ask again. So throw when
    /// the method can't say now: the proof waits, at most 30 days, and the wallet asks again
    /// after a later receive. A call that takes too long counts as one that threw. `sender` is
    /// always the proof's own `payer`.
    async fn paid_by(&self, proof: MethodProof, sender: Vec<u8>) -> Result<bool, MethodError>;
    /// The settlement ID of a proof this method made, paid to `endpoint`: the bytes the
    /// method defines to name one settlement, the same for every proof of it, read from the
    /// endpoint and the proof alone and deterministic. Paykit defines none and reads no
    /// proof; whether one transaction carries several payments, named apart, is the
    /// method's rule. The endpoint lets a method name apart settlements that are distinct,
    /// such as those of several endpoints whose proofs can carry the same inner value. A
    /// method for which one transaction is one settlement returns the same ID for every proof
    /// of it, whatever the endpoint (Paykit wire 1.5): naming it apart would give one
    /// settlement two marks. The ID is 1 to 1,024 bytes: an empty or longer one is taken as a
    /// failure, so a method whose own names are longer returns their hash. Null for a proof
    /// that names none. Fail when the method can't say now, as when its own source can't be
    /// reached: a requested proof is then credited by nothing until the method answers, and a
    /// proof of a payment without a request waits. Failing never fails a receive, even for a
    /// proof the method fails on every time. It isn't asked about a payment without a request
    /// to an endpoint declared without `EndpointSupport::states_payer`: its proof opens no
    /// record (Paykit spec 8.4, "Who paid").
    fn settlement_id(
        &self,
        endpoint: String,
        proof_json: Vec<u8>,
    ) -> Result<Option<Vec<u8>>, MethodError>;
}

pub(crate) struct HostRail {
    method: Arc<dyn PaymentMethod>,
    declaration: MethodDeclaration,
    endpoints: Vec<SupportedEndpoint>,
    flights: crate::flights::Flights,
    pay_limit: std::time::Duration,
    lookup_limit: std::time::Duration,
}

impl HostRail {
    /// Use the host's method, as it declares itself, for the endpoints it supports, with the
    /// record of payments in flight this process shares.
    pub(crate) fn new(
        method: Arc<dyn PaymentMethod>,
        declaration: MethodDeclaration,
        endpoints: Vec<SupportedEndpoint>,
    ) -> Self {
        Self {
            method,
            declaration,
            endpoints,
            flights: crate::flights::Flights::process(),
            pay_limit: crate::runtime::PAY_LIMIT,
            lookup_limit: HOST_CALL_LIMIT,
        }
    }

    /// Wait for the host's `pay` at most `limit` instead.
    #[cfg(any(test, feature = "test-wallet"))]
    pub(crate) fn with_pay_limit(mut self, limit: std::time::Duration) -> Self {
        self.pay_limit = limit;
        self
    }

    /// Keep the payments in flight in `flights`, as every host of one process does.
    #[cfg(test)]
    pub(crate) fn with_flights(mut self, flights: crate::flights::Flights) -> Self {
        self.flights = flights;
        self
    }

    /// Keep a record of payments in flight of its own, as another device would.
    #[cfg(any(test, feature = "test-wallet"))]
    pub(crate) fn with_own_flights(mut self) -> Self {
        self.flights = Default::default();
        self
    }

    pub(crate) fn flights(&self) -> &crate::flights::Flights {
        &self.flights
    }

    /// Whether the method can find a handoff again by its attempt ID. Without that a payment
    /// the wallet stopped waiting for could never be settled, so paying is refused; every
    /// other wallet call works with any declaration (Paykit spec 7.2).
    pub(crate) fn has_lookup(&self) -> bool {
        self.declaration.history
    }

    /// Hand `payment`, which pays for `payer`, to the host's `pay`, unless the attempt's `pay` runs
    /// already or has paid. `first` is the SDK's word ([`RailPayment::first_handoff`]).
    pub(crate) async fn hand_off(
        &self,
        payment: MethodPayment,
        payer: [u8; 32],
        first: bool,
    ) -> Result<RailOutcome, RailError> {
        // Authoritative: nothing is submitted, so the SDK may record the attempt failed.
        if !self.has_lookup() {
            return Err(RailError::Refused(
                "payment method can't look up a payment by its attempt ID".into(),
            ));
        }
        let attempt = payment.attempt_id.clone();
        let method = self.method.clone();
        let pay = async move { method.pay(payment).await };
        let app = crate::wallet::current_app();
        let waited = self
            .flights
            .handoff(attempt, app, payer, pay, self.pay_limit, first)
            .await;
        crate::wallet::method_answered();
        match waited {
            Waited::Answered(answer) => return answer?.into_rail(),
            // The same attempt's call is in flight at the host: pending, not a second payment.
            Waited::AlreadyRunning => return Ok(RailOutcome::Pending),
            Waited::Called(paying) => crate::wallet::left_paying(paying),
            Waited::StillRunning => {}
        }
        // The SDK keeps the attempt open: nothing yet, possibly sent (Paykit spec 7.2).
        Err(RailError::Unavailable(
            "payment method still paying; its answer is recorded when it comes".into(),
        ))
    }

    /// What the host declared for the endpoint `id`, if its method pays it.
    fn endpoint(&self, id: &PaymentEndpointIdentifier) -> Option<&SupportedEndpoint> {
        self.endpoints.iter().find(|known| known.id == *id)
    }
}

impl TryFrom<ProofCheck> for MethodProof {
    type Error = RailError;

    fn try_from(p: ProofCheck) -> Result<Self, Self::Error> {
        let proof_json = serde_json::to_vec(&p.proof)
            .map_err(|_| RailError::Unavailable("invalid proof".into()))?;
        Ok(Self {
            payer: p.payer.into(),
            payee: p.payee.into(),
            endpoint: p.endpoint_id.as_str().into(),
            payload: p.payload.map(|p| p.as_str().to_owned()),
            amount: (&p.amount).into(),
            paid_for: p.paid_for.into(),
            attempt_id: p.attempt_id.to_text(),
            proof_json,
        })
    }
}

/// Make a host lookup ([`host_call`]) and wait for it at most `limit` ([`HOST_CALL_LIMIT`]);
/// past it the answer is "not now".
async fn bounded<T: Send + 'static>(
    limit: std::time::Duration,
    call: impl std::future::Future<Output = Result<T, MethodError>> + Send + 'static,
) -> Result<T, RailError> {
    host_call(tokio::time::Instant::now() + limit, call)
        .await
        .ok_or_else(|| RailError::Unavailable("payment method did not answer in time".into()))?
        .map_err(Into::into)
}

impl Rail for HostRail {
    fn declaration(&self) -> RailDeclaration {
        let d = &self.declaration;
        let mut v = RailDeclaration::new(d.longest_completion_ms, d.payment_time_tolerance_ms)
            .with_idempotent(d.idempotent)
            .with_history(d.history)
            .with_history_survives_restore(d.history_survives_restore);
        if let Some(ms) = d.idempotency_retention_ms {
            v = v.with_idempotency_retention_ms(ms);
        }
        if let Some(ms) = d.history_retention_ms {
            v = v.with_history_retention_ms(ms);
        }
        v
    }

    fn endpoint_identifiers(&self) -> Vec<PaymentEndpointIdentifier> {
        self.endpoints.iter().map(|e| e.id.clone()).collect()
    }

    fn select_endpoints(
        &self,
        candidates: &[PaymentEndpointCandidate],
        requested_amount: Option<&PaymentAmount>,
    ) -> Result<EndpointSelection, RailError> {
        let offered = candidates
            .iter()
            .map(|c| EndpointCandidate {
                id: c.id.get(),
                identifier: c.endpoint_id.as_str().into(),
                payload: c.payload.as_str().into(),
                source: c.source.into(),
                paid_for: c.paid_for.into(),
            })
            .collect();
        let choices = in_callback(|| {
            self.method
                .select_endpoints(offered, requested_amount.map(Amount::from))
        })?;
        let mut selected =
            EndpointSelection::new(choices.payable.into_iter().map(CandidateId::new).collect());
        for u in choices.undecided {
            selected = selected.with_undecided(CandidateId::new(u.id), u.error.into());
        }
        Ok(selected)
    }

    fn transfer(
        &self,
        id: &PaymentEndpointIdentifier,
        payload: &PaymentEndpointPayload,
        amount: &PaymentAmount,
    ) -> Transfer {
        let answer = in_callback(|| {
            self.method
                .transfer(id.as_str().into(), payload.as_str().into(), amount.into())
        });
        match answer {
            Ok(transfer) => transfer.0.clone(),
            Err(_) => Transfer::new(None),
        }
    }

    fn fraction_digits(&self, id: &PaymentEndpointIdentifier) -> Option<u32> {
        self.endpoint(id)?.fraction_digits
    }

    fn pay(&self, p: RailPayment) -> BoxFuture<'_, Result<RailOutcome, RailError>> {
        Box::pin(async move {
            let payment = MethodPayment {
                payer: p.payer.into(),
                payee: p.payee.into(),
                endpoint: p.endpoint_id.as_str().into(),
                payload: p.payload.as_str().into(),
                amount: (&p.amount).into(),
                attempt_id: p.idempotency_key.to_text(),
                payment_reference: p.payment_reference,
                user_started: p.user_started,
                allowance_record_key: p.allowance_record_key.map(Into::into),
            };
            self.hand_off(payment, p.payer, p.first_handoff).await
        })
    }

    fn payment(&self, id: AttemptId) -> BoxFuture<'_, Result<Option<RailOutcome>, RailError>> {
        Box::pin(async move {
            let attempt = id.to_text();
            // In flight at the host: the host is not asked while its `pay` runs, so its history
            // can't answer now, which is never "it lists nothing": that would read as the
            // payment never made, and a resume keeps the answer for its later steps. The
            // running `pay` is the handoff's own answer, `Pending`, given by `handoff_answer`
            // (Paykit spec 7.2).
            if self.flights.in_flight(&attempt) {
                return Err(RailError::Unavailable(
                    "the host's pay for this attempt is still running; its history is not \
                     asked meanwhile"
                        .into(),
                ));
            }
            // The host's lookup answers, never the late answer of its own `pay`: that one is
            // the method's answer to the handoff, given only by `handoff_answer`, and is no
            // word of its history (Paykit spec 7.2).
            let before = self.flights.standing(&attempt);
            let method = self.method.clone();
            let asked = attempt.clone();
            let lookup = async move { method.payment(asked).await };
            let listed = bounded(self.lookup_limit, lookup).await?;
            // The `pay` can answer `Paid` while its history is read, which is then older than
            // that answer. Only a read that would fail the payment, nothing listed or
            // `Failed`, is withheld, so the payment isn't taken for one never made:
            // `handoff_answer` gives the kept `Paid` to the next step. `Pending` passes, as
            // the SDK keeps from it that the history listed the attempt, which is then never
            // handed off again (Paykit spec 7.2). The wallet that paid can record the answer,
            // or leave, before the read is in, and nothing is kept then: a `Paid` kept as the
            // read began counts too, and so does a call that ended since, whatever it answered:
            // a refusal kept meanwhile is newer than the read as well.
            let after = self.flights.standing(&attempt);
            let answered = before.paid || after.paid || (before.running && !after.running);
            if answered && matches!(listed, None | Some(MethodOutcome::Failed)) {
                return Err(RailError::Unavailable(
                    "the host's pay answered while its history was read".into(),
                ));
            }
            let Some(outcome) = listed else {
                // A call that hasn't returned may have been frozen with the app before the host
                // saved the attempt, and may still submit it: an empty lookup is no word that
                // the payment was never made.
                if after.running {
                    return Err(RailError::Unavailable(
                        "the host's pay for this attempt hasn't returned, and its lookup \
                         doesn't know the attempt"
                            .into(),
                    ));
                }
                return Ok(None);
            };
            outcome.into_rail().map(Some)
        })
    }

    /// The late answer of the host's own `pay` for this attempt, kept for the app that made it
    /// (`maker`) until that app's journal records it, is the method's answer to that handoff,
    /// not its history: it finishes the attempt even after a restore in this process (Paykit
    /// spec 7.2). It is given to whoever judges that maker's attempt: the maker's own steps,
    /// and another own wallet in this process checking the attempt before a new payment of
    /// its obligation, which a late `Paid` stops (Paykit spec 7.1, No new attempt once paid).
    /// Reading it never removes it: only the maker's settle lets it go, once the maker's
    /// journal records the attempt (`wallet::settle`, `Flights::recorded`), or, for any but a
    /// kept `Paid`, a new handoff of the attempt by the maker, whose own answer replaces it; a new
    /// handoff by the maker is answered with a kept `Paid` instead of a second `pay`. One kept
    /// for another maker, or one whose `pay` runs again, is not given here. While the host's
    /// `pay` runs, its own answer is `Pending`.
    fn handoff_answer(
        &self,
        id: AttemptId,
        maker: [u8; 16],
    ) -> Option<Result<RailOutcome, RailError>> {
        let attempt = id.to_text();
        // The host's `pay` still running is the handoff's own answer: pending, which its late
        // answer ends.
        if self.flights.in_flight(&attempt) {
            return Some(Ok(RailOutcome::Pending));
        }
        let answer = self.flights.own_late(&attempt, &maker)?;
        Some(
            answer
                .map_err(Into::into)
                .and_then(MethodOutcome::into_rail),
        )
    }

    /// The host's `pay` for this attempt still running is the handoff being made: its history
    /// isn't asked meanwhile, and the SDK reads that as no word of the history, never as an
    /// empty one (Paykit spec 7.2). A host can't say this: only the bindings' own record of the
    /// calls in flight does.
    fn handoff_running(&self, id: AttemptId) -> bool {
        self.flights.in_flight(&id.to_text())
    }

    fn allowance_history(
        &self,
        payer: [u8; 32],
    ) -> BoxFuture<'_, Result<Option<Vec<AllowanceHandoff>>, RailError>> {
        Box::pin(async move {
            // Read as complete, a list that lacks a payment says that it never went out, and one
            // that shows it failed that it took nothing: either could free what the payment took
            // of an Allowance (Paykit spec 8.3). So neither counts for a payment whose `pay`
            // hasn't returned, or whose `Paid` is kept, when the host is asked or once it has
            // answered: the list may be older, as in `payment`.
            let mut owed = self.flights.owed_by_history(&payer);
            let method = self.method.clone();
            let lookup = async move { method.allowance_history(payer.to_vec()).await };
            let Some(history) = bounded(self.lookup_limit, lookup).await? else {
                return Ok(None);
            };
            owed.extend(self.flights.owed_by_history(&payer));
            let missed = |attempt: &String| {
                let listed = history.iter().find(|h| h.attempt_id == *attempt);
                matches!(
                    listed.map(|h| &h.outcome),
                    None | Some(MethodOutcome::Failed)
                )
            };
            if owed.iter().any(missed) {
                return Err(RailError::Unavailable(
                    "the host's history lacks a payment its pay was called for, or shows it failed"
                        .into(),
                ));
            }
            let all = history
                .into_iter()
                .map(|entry| {
                    Ok(AllowanceHandoff {
                        attempt_id: AttemptId::parse(&entry.attempt_id).map_err(invalid_answer)?,
                        amount: PaymentAmount::try_from(entry.amount).map_err(invalid_answer)?,
                        outcome: entry.outcome.into_rail()?,
                    })
                })
                .collect::<Result<Vec<_>, RailError>>()?;
            Ok(Some(all))
        })
    }

    fn verify(&self, p: ProofCheck) -> BoxFuture<'_, Result<Option<u64>, RailError>> {
        Box::pin(async move {
            let proof = MethodProof::try_from(p)?;
            let method = self.method.clone();
            let check = async move { method.verify(proof).await };
            bounded(self.lookup_limit, check).await
        })
    }

    fn states_payer(&self, id: &PaymentEndpointIdentifier) -> bool {
        self.endpoint(id).is_some_and(|known| known.states_payer)
    }

    fn paid_by(&self, p: ProofCheck, sender: [u8; 32]) -> BoxFuture<'_, Result<bool, RailError>> {
        Box::pin(async move {
            let proof = MethodProof::try_from(p)?;
            let method = self.method.clone();
            let answer = async move { method.paid_by(proof, sender.into()).await };
            bounded(self.lookup_limit, answer).await
        })
    }

    fn settlement_id(
        &self,
        endpoint_id: &PaymentEndpointIdentifier,
        proof: &Map<String, Value>,
    ) -> Option<Vec<u8>> {
        let proof = serde_json::to_vec(proof).ok()?;
        in_callback(|| {
            self.method
                .settlement_id(endpoint_id.as_str().to_owned(), proof)
        })
        .ok()
        .flatten()
    }

    fn settlement_answer(
        &self,
        endpoint_id: &PaymentEndpointIdentifier,
        proof: &Map<String, Value>,
    ) -> paykit_sdk::SettlementAnswer {
        // A proof that doesn't encode names nothing the method could read.
        let Ok(proof) = serde_json::to_vec(proof) else {
            return paykit_sdk::SettlementAnswer::NoSettlement;
        };
        match in_callback(|| {
            self.method
                .settlement_id(endpoint_id.as_str().to_owned(), proof)
        }) {
            Ok(Some(id)) => paykit_sdk::SettlementAnswer::Named(id),
            Ok(None) => paykit_sdk::SettlementAnswer::NoSettlement,
            Err(_) => paykit_sdk::SettlementAnswer::NotNow,
        }
    }
}

impl From<uniffi::UnexpectedUniFFICallbackError> for MethodError {
    fn from(_: uniffi::UnexpectedUniFFICallbackError) -> Self {
        Self::Unknown {
            reason: "payment method callback interrupted".into(),
        }
    }
}
