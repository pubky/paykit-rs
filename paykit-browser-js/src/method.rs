//! The host's payment method ([`PaymentMethod`]) as the SDK's [`Rail`] ([`HostRail`]).
//!
//! The rule that keeps a payment from being made twice: while a `pay` may still submit its
//! payment, or its `Paid` waits to be recorded, nothing here says that there is no such payment,
//! since the SDK then pays again (Paykit spec 7.2). A running call and its late answer are the
//! method's own answer to the handoff ([`Rail::handoff_answer`]), never its history
//! ([`Rail::payment`]).

use std::collections::BTreeSet;
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::Poll;

use paykit_lib::amount::MAX_FRACTION_DIGITS;
use paykit_sdk::rail::ProofCheck;
use paykit_sdk::{
    AttemptId, EndpointSelection, PaymentAmount, PaymentEndpointCandidate,
    PaymentEndpointIdentifier, PaymentEndpointPayload, Rail, RailDeclaration, RailError,
    RailOutcome, RailPayment, SettlementAnswer, Transfer,
};
use pubky_dispatch_client::transport::BoxFuture;
use serde_json::{Map, Value};

use crate::error::WalletError;
use crate::flights::{AppId, Flights, Handoff, StillPaying, Waited};
use crate::runtime::{in_callback, within, Runtime, Signal, HOST_CALL_LIMIT_MS};

/// The host's payment method. What it declares and the endpoints it pays are given to
/// [`HostRail::new`], once.
///
/// A failed call is [`RailError::Unavailable`] when the method can't tell, which leaves a
/// payment open; [`RailError::Refused`] only when nothing was and nothing will be submitted; and
/// [`RailError::InvalidSelection`] for a choice of endpoints that breaks its rules. An
/// asynchronous call may run on after the wallet stopped waiting for it.
pub trait PaymentMethod: Send + Sync {
    /// The endpoints the method pays, in the order to try them, and those it can't judge now
    /// ([`Rail::select_endpoints`]).
    ///
    /// # Errors
    ///
    /// The method's error, which pays none of the candidates.
    fn select_endpoints(
        &self,
        candidates: &[PaymentEndpointCandidate],
        requested_amount: Option<&PaymentAmount>,
    ) -> Result<EndpointSelection, RailError>;

    /// The amount the method would transfer, `None` when it can't say ([`Rail::transfer`]).
    ///
    /// # Errors
    ///
    /// The method's error, which counts as an amount it can't say.
    fn transfer(
        &self,
        endpoint: &PaymentEndpointIdentifier,
        payload: &PaymentEndpointPayload,
        amount: &PaymentAmount,
    ) -> Result<Option<PaymentAmount>, RailError>;

    /// Pay, with the attempt ID as the idempotency key ([`Rail::pay`]). The call runs to its end,
    /// however long the wallet waits for it: at most 30 seconds, and only while no other call
    /// waits for the wallet. So it may itself await a wallet call, once this has returned.
    fn pay(&self, payment: RailPayment) -> BoxFuture<'static, Result<RailOutcome, RailError>>;

    /// The payment made under `attempt`, `None` only when `pay` was never called with it: that
    /// lets the payment be made again ([`Rail::payment`]).
    fn payment(
        &self,
        attempt: AttemptId,
    ) -> BoxFuture<'static, Result<Option<RailOutcome>, RailError>>;

    /// The verified time of the payment a proof shows, `None` when it can't be verified
    /// ([`Rail::verify`]).
    fn verify(&self, check: ProofCheck) -> BoxFuture<'static, Result<Option<u64>, RailError>>;

    /// Whether `sender` made the payment a proof shows ([`Rail::paid_by`]). Asked only for an
    /// endpoint that states the payer ([`EndpointSupport::new`]).
    fn paid_by(
        &self,
        check: ProofCheck,
        sender: [u8; 32],
    ) -> BoxFuture<'static, Result<bool, RailError>>;

    /// The settlement a proof names, `None` for one that names none ([`Rail::settlement_id`]).
    ///
    /// # Errors
    ///
    /// The method's error when it can't say now.
    fn settlement_id(
        &self,
        endpoint: &PaymentEndpointIdentifier,
        proof: &Map<String, Value>,
    ) -> Result<Option<Vec<u8>>, RailError>;
}

/// An endpoint the payment method pays, and what the method can do there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointSupport {
    identifier: PaymentEndpointIdentifier,
    fraction_digits: Option<u32>,
    states_payer: bool,
}

impl EndpointSupport {
    /// The endpoint `identifier`. `fraction_digits` are those an amount may have there
    /// ([`Rail::fraction_digits`]); without them no request is paid to it. `states_payer` says
    /// whether the method can tell who paid ([`PaymentMethod::paid_by`]).
    ///
    /// # Errors
    ///
    /// [`WalletError::InvalidInput`] for a text that is no Payment Endpoint Identifier (Paykit
    /// wire 1.4), or more digits than an amount can have (Paykit wire 1.2).
    pub fn new(
        identifier: &str,
        fraction_digits: Option<u32>,
        states_payer: bool,
    ) -> Result<Self, WalletError> {
        let invalid = |field| WalletError::InvalidInput { field };
        let most = u32::try_from(MAX_FRACTION_DIGITS).unwrap_or(u32::MAX);
        if fraction_digits.is_some_and(|digits| digits > most) {
            return Err(invalid("fractionDigits"));
        }
        Ok(Self {
            identifier: PaymentEndpointIdentifier::new(identifier)
                .map_err(|_| invalid("identifier"))?,
            fraction_digits,
            states_payer,
        })
    }
}

/// The open wallet a [`HostRail`] pays for.
struct Payer {
    app: AppId,
    /// The `pay` that the wallet's call left running, as another call waited for the wallet. Only
    /// the first of an attempt: a repeat is a resume's, which no call waits for.
    left: Option<StillPaying>,
}

/// The [`Rail`] of a wallet, on the host's [`PaymentMethod`]. It pays only while the
/// [`Driver`](crate::driver::Driver) it was given to is open.
///
/// It serves one driver at a time, as it holds the state of one open wallet. Give it to another
/// only once [`Driver::close`](crate::driver::Driver::close) of the one before has ended. With two
/// at a time:
///
/// - a payment of either counts as one of the wallet opened last, so the other wallet never gets
///   its late answer;
/// - a call that waits for one wallet can end the other's wait for `pay`, or fail to end its own;
/// - once either wallet closes, neither can start a payment or a lookup.
pub struct HostRail {
    method: Arc<dyn PaymentMethod>,
    declaration: RailDeclaration,
    endpoints: Vec<EndpointSupport>,
    runtime: Arc<dyn Runtime>,
    flights: Flights,
    payer: Mutex<Option<Payer>>,
    /// Set while another call waits for the wallet.
    called: Signal,
    /// Set once the wallet has closed.
    closed: Signal,
}

impl HostRail {
    /// The rail of one wallet, for a `method` that declares `declaration` and pays `endpoints`.
    ///
    /// # Errors
    ///
    /// [`WalletError::InvalidInput`] for an endpoint given twice.
    pub fn new(
        method: Arc<dyn PaymentMethod>,
        declaration: RailDeclaration,
        endpoints: Vec<EndpointSupport>,
        runtime: Arc<dyn Runtime>,
    ) -> Result<Self, WalletError> {
        let known: BTreeSet<_> = endpoints.iter().map(|known| &known.identifier).collect();
        if known.len() != endpoints.len() {
            return Err(WalletError::InvalidInput { field: "endpoints" });
        }
        Ok(Self {
            method,
            declaration,
            endpoints,
            runtime,
            flights: Flights::of_worker(),
            payer: Mutex::new(None),
            called: Signal::default(),
            closed: Signal::default(),
        })
    }

    /// Keep the record of `pay` calls in `flights`, as another worker would.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(crate) fn with_flights(mut self, flights: Flights) -> Self {
        self.flights = flights;
        self
    }

    pub(crate) fn flights(&self) -> &Flights {
        &self.flights
    }

    pub(crate) fn runtime(&self) -> &Arc<dyn Runtime> {
        &self.runtime
    }

    fn payer(&self) -> MutexGuard<'_, Option<Payer>> {
        self.payer.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Pay for the wallet `app` from now on.
    pub(crate) fn opened(&self, app: AppId) {
        self.called.set(false);
        self.closed.set(false);
        *self.payer() = Some(Payer { app, left: None });
    }

    /// Say whether another call waits for the wallet, which ends the wait for a `pay`.
    pub(crate) fn set_called(&self, called: bool) {
        self.called.set(called);
    }

    /// Take the `pay` that the wallet's call left running, the first of its attempt.
    pub(crate) fn left_paying(&self) -> Option<StillPaying> {
        self.payer().as_mut()?.left.take()
    }

    /// Start no payment and no lookup any more, and end the wait for those that run.
    pub(crate) fn closed(&self) {
        self.closed.set(true);
        if let Some(payer) = self.payer().take() {
            self.flights.stop_waiting(&payer.app);
        }
    }

    fn endpoint(&self, id: &PaymentEndpointIdentifier) -> Option<&EndpointSupport> {
        self.endpoints.iter().find(|known| known.identifier == *id)
    }

    /// Hand `attempt` to the method with `pay`, unless the attempt's `pay` runs already or has
    /// paid. `first` is the SDK's word ([`RailPayment::first_handoff`]).
    pub(crate) async fn hand_off(
        &self,
        attempt: AttemptId,
        first: bool,
        pay: impl FnOnce() -> BoxFuture<'static, Result<RailOutcome, RailError>>,
    ) -> Result<RailOutcome, RailError> {
        // Without a history, a payment the wallet stopped waiting for is never settled.
        if !self.declaration.history {
            return Err(RailError::Refused(
                "the payment method can't look up a payment by its attempt ID".into(),
            ));
        }
        let handoff = self.payer().as_mut().map(|payer| {
            // One that an earlier handoff of the same call left isn't the payment it answers.
            payer.left = None;
            Handoff {
                attempt,
                app: payer.app,
                first,
            }
        });
        let Some(handoff) = handoff else {
            return Err(unavailable("the wallet is closed"));
        };
        let pay = || in_callback(pay);
        let flights = &self.flights;
        let waited = flights.handoff(&self.runtime, handoff, &self.called, pay);
        match waited.await {
            Waited::Answered(answer) => return answer,
            Waited::AlreadyRunning => return Ok(RailOutcome::Pending),
            Waited::Called(paying) if first => {
                if let Some(payer) = &mut *self.payer() {
                    payer.left = Some(paying);
                }
            }
            // A payment that is only resumed has no call that waits for it.
            Waited::Called(_) | Waited::StillRunning => {}
        }
        Err(unavailable(
            "the payment method still pays; its answer is recorded when it comes",
        ))
    }

    /// Make a lookup at the host, which makes no payment, and wait for it. Once the wallet closes
    /// it has no answer, which is never one that there is no such payment, and no other is made.
    async fn lookup<T>(
        &self,
        call: impl FnOnce() -> BoxFuture<'static, Result<T, RailError>>,
    ) -> Result<T, RailError> {
        let mut answer = pin!(async { in_callback(call).await });
        let answer = poll_fn(|cx| {
            if self.closed.poll(cx).is_ready() {
                return Poll::Ready(Err(unavailable("the wallet is closed")));
            }
            answer.as_mut().poll(cx)
        });
        within(&*self.runtime, HOST_CALL_LIMIT_MS, answer)
            .await
            .unwrap_or_else(|| Err(unavailable("the payment method did not answer in time")))
    }
}

fn unavailable(why: &str) -> RailError {
    RailError::Unavailable(why.into())
}

impl Rail for HostRail {
    fn declaration(&self) -> RailDeclaration {
        self.declaration
    }

    fn select_endpoints(
        &self,
        candidates: &[PaymentEndpointCandidate],
        requested_amount: Option<&PaymentAmount>,
    ) -> Result<EndpointSelection, RailError> {
        in_callback(|| self.method.select_endpoints(candidates, requested_amount))
    }

    fn endpoint_identifiers(&self) -> Vec<PaymentEndpointIdentifier> {
        let known = self.endpoints.iter();
        known.map(|known| known.identifier.clone()).collect()
    }

    fn transfer(
        &self,
        endpoint_id: &PaymentEndpointIdentifier,
        payload: &PaymentEndpointPayload,
        amount: &PaymentAmount,
    ) -> Transfer {
        let amount = in_callback(|| self.method.transfer(endpoint_id, payload, amount));
        Transfer::new(amount.ok().flatten())
    }

    fn fraction_digits(&self, endpoint_id: &PaymentEndpointIdentifier) -> Option<u32> {
        self.endpoint(endpoint_id)?.fraction_digits
    }

    fn pay(&self, payment: RailPayment) -> BoxFuture<'_, Result<RailOutcome, RailError>> {
        let (attempt, first) = (payment.idempotency_key, payment.first_handoff);
        Box::pin(self.hand_off(attempt, first, move || self.method.pay(payment)))
    }

    /// The method's history alone. It isn't asked while the attempt's `pay` is in flight. After
    /// that, an answer that the payment was never made, or failed, doesn't count if the call may
    /// know better: it still runs and the history has nothing, it ended while the history was
    /// read, or it answered `Paid`.
    fn payment(
        &self,
        idempotency_key: AttemptId,
    ) -> BoxFuture<'_, Result<Option<RailOutcome>, RailError>> {
        Box::pin(async move {
            if self.flights.in_flight(&idempotency_key) {
                return Err(unavailable("the payment method still pays"));
            }
            let before = self.flights.standing(&idempotency_key);
            let listed = self.lookup(|| self.method.payment(idempotency_key)).await?;
            // The wallet may have recorded a `Paid` meanwhile, so one kept before counts too.
            let after = self.flights.standing(&idempotency_key);
            let answered = before.paid || after.paid || (before.running && !after.running);
            let outdated = match listed {
                None => answered || after.running,
                Some(RailOutcome::Failed) => answered,
                Some(_) => false,
            };
            if outdated {
                return Err(unavailable("the history may be older than the payment"));
            }
            Ok(listed)
        })
    }

    fn handoff_answer(
        &self,
        idempotency_key: AttemptId,
        maker: [u8; 16],
    ) -> Option<Result<RailOutcome, RailError>> {
        if self.flights.in_flight(&idempotency_key) {
            return Some(Ok(RailOutcome::Pending));
        }
        self.flights.late(&idempotency_key, &maker)
    }

    fn handoff_running(&self, idempotency_key: AttemptId) -> bool {
        self.flights.in_flight(&idempotency_key)
    }

    fn verify(&self, check: ProofCheck) -> BoxFuture<'_, Result<Option<u64>, RailError>> {
        Box::pin(self.lookup(|| self.method.verify(check)))
    }

    fn settlement_id(
        &self,
        endpoint_id: &PaymentEndpointIdentifier,
        proof: &Map<String, Value>,
    ) -> Option<Vec<u8>> {
        match self.settlement_answer(endpoint_id, proof) {
            SettlementAnswer::Named(id) => Some(id),
            _ => None,
        }
    }

    fn settlement_answer(
        &self,
        endpoint_id: &PaymentEndpointIdentifier,
        proof: &Map<String, Value>,
    ) -> SettlementAnswer {
        match in_callback(|| self.method.settlement_id(endpoint_id, proof)) {
            Ok(Some(id)) => SettlementAnswer::Named(id),
            Ok(None) => SettlementAnswer::NoSettlement,
            Err(_) => SettlementAnswer::NotNow,
        }
    }

    fn states_payer(&self, endpoint_id: &PaymentEndpointIdentifier) -> bool {
        self.endpoint(endpoint_id)
            .is_some_and(|known| known.states_payer)
    }

    fn paid_by(
        &self,
        check: ProofCheck,
        sender: [u8; 32],
    ) -> BoxFuture<'_, Result<bool, RailError>> {
        Box::pin(self.lookup(move || self.method.paid_by(check, sender)))
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
