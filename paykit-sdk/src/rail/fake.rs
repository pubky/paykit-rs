//! A fake payment rail, for tests only (feature `test-support`).
//!
//! It pays a payload in memory, keyed by the idempotency key, and can be told to fail, hang
//! or err for the next payment. It is idempotent on the key unless told otherwise, and keeps
//! a history every device sees. Its proofs are `{ "rail": "fake", "tx": ... }`, of no real
//! payment method, and it names their settlements itself ([`fake_settlement_id`]), as every
//! rail does for its own proofs (Paykit wire 1.5), so a payee credits a payment without a
//! request by it. A payload `...?amount=<value>` fixes the amount it transfers, as an invoice does.
//!
//! It pays the identifiers of [`FAKE_ENDPOINT_IDENTIFIERS`], in that order, unless told
//! another order or another choice, and keeps every set of candidates it was handed.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use paykit_lib::{AttemptId, PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::transport::BoxFuture;
use serde_json::{Map, Value};

use super::{
    AllowanceHandoff, CandidateId, EndpointSelection, PaymentEndpointCandidate, ProofCheck, Rail,
    RailDeclaration, RailError, RailOutcome, RailPaid, RailPayment, Transfer,
};

/// A choice of candidates in place of the fake rail's own.
type Choice = Arc<
    dyn Fn(
            &[PaymentEndpointCandidate],
            Option<&PaymentAmount>,
        ) -> Result<EndpointSelection, RailError>
        + Send
        + Sync,
>;

/// The longest a fake handoff takes to complete or fail, as its declaration says: an hour.
pub const FAKE_LONGEST_COMPLETION_MS: u64 = 3_600_000;
/// How early the fake method's verified payment time may lie: it reports the time it pays.
pub const FAKE_PAYMENT_TIME_TOLERANCE_MS: u64 = 0;

/// What the next new payment does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Behaviour {
    /// Paid at once.
    Succeed,
    /// Paid in the settlement this names: several payments may share it, as the fake rail's
    /// own rule, and are then one settlement (Paykit wire 1.5).
    InSettlement([u8; 32]),
    /// Fails at once: no money moved.
    Fail,
    /// Stays in flight until [`FakeRail::settle`].
    Hang,
    /// The call errs while the payment goes through: the payer gets no answer.
    LoseAnswer,
    /// The method refuses the call: nothing is submitted ([`RailError::Refused`]).
    Refuse,
}

#[derive(Clone, Debug)]
struct Paid {
    /// The payload paid; `None` for a payment shown without one ([`FakeRail::confirm_payment`]).
    payload: Option<String>,
    amount: PaymentAmount,
    outcome: RailOutcome,
}

#[derive(Default)]
struct Inner {
    payments: BTreeMap<AttemptId, Paid>,
    history_payer: Option<[u8; 32]>,
    complete_beside_retention: bool,
    running_handoffs: Vec<AttemptId>,
    held_history_outcomes: BTreeMap<AttemptId, RailOutcome>,
    held_lookup_outcomes: BTreeMap<AttemptId, RailOutcome>,
    handoff_answers: BTreeMap<AttemptId, Result<RailOutcome, RailError>>,
    /// Lookups of an attempt still answered as before, after which it reads pending.
    lookups_before_pending: BTreeMap<AttemptId, usize>,
    /// Attempts not handed off yet that the account inventory lists pending, for their
    /// amount: a host's own funding record, made before it asks for the handoff.
    funding_before_handoff: BTreeMap<AttemptId, PaymentAmount>,
    lost_handoff: bool,
    executions: BTreeMap<AttemptId, u64>,
    next: VecDeque<Behaviour>,
    counter: u64,
    idempotent: bool,
    forgotten: Vec<AttemptId>,
    lookups_failing: u64,
    scripted_lookups: VecDeque<Option<RailOutcome>>,
    history_unavailable: bool,
    /// Reads of the complete history still answered before every later one fails.
    history_reads_left: Option<u64>,
    unavailable_lookups: Vec<AttemptId>,
    unanswered_payers: Vec<[u8; 32]>,
    refused_lookups: Vec<AttemptId>,
    makers: Vec<(AttemptId, [u8; 16])>,
    lookups: Vec<AttemptId>,
    next_proof: Option<Map<String, Value>>,
    calls: BTreeMap<AttemptId, u64>,
    call_amounts: BTreeMap<AttemptId, Vec<PaymentAmount>>,
    call_contexts: Vec<(bool, Option<[u8; 32]>)>,
    call_identities: Vec<([u8; 32], [u8; 32])>,
    call_first_handoffs: BTreeMap<AttemptId, Vec<bool>>,
    declaration: Option<RailDeclaration>,
    /// See [`FakeRail::declare_once`].
    declared_once: Option<RailDeclaration>,
    endpoints: Option<Vec<PaymentEndpointIdentifier>>,
    choice: Option<Choice>,
    selections: Vec<(Vec<PaymentEndpointCandidate>, Option<PaymentAmount>)>,
    fraction_digits: BTreeMap<PaymentEndpointIdentifier, Option<u32>>,
    proof_checks: Vec<ProofCheck>,
    transfer_amount: Option<Option<PaymentAmount>>,
    next_transfer_amounts: VecDeque<Option<PaymentAmount>>,
    stated_payers: BTreeMap<AttemptId, [u8; 32]>,
    stated_once: BTreeMap<AttemptId, [u8; 32]>,
    settlement_not_now: bool,
    /// The member whose absence from a proof makes the rail unable to say now which
    /// settlement it names ([`FakeRail::settlement_not_now_without`]).
    not_now_without: Option<String>,
    /// The rail can't state who paid ([`FakeRail::declare_no_payer`]).
    declares_no_payer: bool,
    /// The endpoints on which the rail can't state who paid.
    no_payer_on: Vec<String>,
    /// The endpoints on which the rail can't say now which settlement a proof names.
    not_now_on: Vec<String>,
    /// See [`FakeRail::names_no_settlement_on`].
    none_on: Vec<String>,
    settlement_lookups: usize,
    failing_lookup: Option<usize>,
    verify_paused: bool,
    /// By attempt: the payer stated from the answer numbered here on.
    stated_from: BTreeMap<AttemptId, ([u8; 32], usize)>,
    /// By attempt: how many times who paid was asked.
    paid_by_asked: BTreeMap<AttemptId, usize>,
    /// How many times who paid was asked of each sender the rail can't answer for now.
    unanswered_asked: BTreeMap<[u8; 32], usize>,
    states_no_payer: bool,
    /// Run when the next history lookup is made, before it answers.
    during_next_lookup: Option<Box<dyn FnOnce() + Send>>,
    /// The call that ends right after the next read of its handoff, and its own answer
    /// ([`FakeRail::end_call_after_next_read`]).
    call_ending: Option<(AttemptId, RailOutcome)>,
}

impl Inner {
    /// End the call of `key`'s handoff, if it was to end after this read of it.
    fn end_call_read(&mut self, key: &AttemptId) {
        if let Some((_, outcome)) = self.call_ending.take_if(|(ending, _)| ending == key) {
            self.running_handoffs.retain(|k| k != key);
            self.handoff_answers.insert(*key, Ok(outcome));
        }
    }
}

/// An in-memory payment rail shared by payers and payees. Tests only.
pub struct FakeRail {
    inner: Mutex<Inner>,
    clock: Option<Arc<dyn Clock>>,
}

impl std::fmt::Debug for FakeRail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FakeRail({} payments)", self.lock().payments.len())
    }
}

impl Default for FakeRail {
    fn default() -> Self {
        Self::new()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl FakeRail {
    /// State that `payer` paid the payment of `key` ([`Rail::paid_by`]), which the rail
    /// answers only for an endpoint where it can state who paid ([`Rail::states_payer`]).
    pub fn state_payer(&self, key: &AttemptId, payer: [u8; 32]) {
        self.lock().stated_payers.insert(*key, payer);
    }

    /// State that `payer` paid the payment of `key` for one answer naming `payer` only, then
    /// state as if never told ([`FakeRail::state_payer`]).
    pub fn state_payer_once(&self, key: &AttemptId, payer: [u8; 32]) {
        self.lock().stated_once.insert(*key, payer);
    }

    /// Whether the rail can't say now which settlement a proof names when it lacks the
    /// member `member` ([`Rail::settlement_answer`]; [`Rail::settlement_id`] names none), whatever its endpoint: two proofs of one
    /// payment on one endpoint can then answer apart. `None` ends it.
    pub fn settlement_not_now_without(&self, member: Option<&str>) {
        self.lock().not_now_without = member.map(str::to_owned);
    }

    /// Whether `proof` lacks the member the rail can't answer without
    /// ([`FakeRail::settlement_not_now_without`]).
    fn not_now_for(&self, proof: &Map<String, Value>) -> bool {
        self.lock()
            .not_now_without
            .as_ref()
            .is_some_and(|member| !proof.contains_key(member))
    }

    /// Whether the rail can't state who paid on any endpoint ([`Rail::states_payer`]): the app
    /// then keeps nothing of a proof of a payment without a request.
    pub fn declare_no_payer(&self, no_payer: bool) {
        self.lock().declares_no_payer = no_payer;
    }

    /// Make the rail unable to state who paid on the endpoint `on` ([`Rail::states_payer`]),
    /// whatever it can on the others.
    pub fn declare_no_payer_on(&self, on: &str) {
        self.lock().no_payer_on.push(on.to_owned());
    }

    /// Whether the rail can't say now which settlement any proof names
    /// ([`Rail::settlement_answer`]), as a method whose source can't be reached.
    pub fn settlement_not_now(&self, not_now: bool) {
        self.lock().settlement_not_now = not_now;
    }

    /// Whether the rail can't say now which settlement a proof on the endpoint `on` names
    /// ([`Rail::settlement_answer`]), whatever the other endpoints answer.
    pub fn settlement_not_now_on(&self, on: &str, not_now: bool) {
        let mut inner = self.lock();
        inner.not_now_on.retain(|held| held != on);
        if not_now {
            inner.not_now_on.push(on.to_owned());
        }
    }

    /// Whether the rail names no settlement for a proof on the endpoint `on`
    /// ([`Rail::settlement_answer`]), whatever it names on the other endpoints.
    pub fn names_no_settlement_on(&self, on: &str, none: bool) {
        let mut inner = self.lock();
        inner.none_on.retain(|held| held != on);
        if none {
            inner.none_on.push(on.to_owned());
        }
    }

    /// The settlement of `proof` on `on`, unless the rail names none there.
    fn settlement_named(
        &self,
        on: &PaymentEndpointIdentifier,
        proof: &Map<String, Value>,
    ) -> Option<Vec<u8>> {
        if self.lock().none_on.iter().any(|held| held == on.as_str()) {
            return None;
        }
        fake_settlement_id(proof)
    }

    /// Fail, once, the settlement lookup `after` lookups from now, as a method whose source
    /// can't be reached that moment ([`Rail::settlement_answer`]; [`Rail::settlement_id`]
    /// reads it as the bindings do, as no settlement named).
    pub fn fail_settlement_lookup(&self, after: usize) {
        let mut inner = self.lock();
        inner.failing_lookup = Some(inner.settlement_lookups.saturating_add(after));
    }

    /// Whether a check of a proof ([`Rail::verify`]) stays unanswered, as a method that
    /// takes its time: the caller's future stays pending until this is set back.
    pub fn pause_verify(&self, paused: bool) {
        self.lock().verify_paused = paused;
    }

    /// How many times the settlement of a proof was asked of the rail so far.
    pub fn settlement_lookups(&self) -> usize {
        self.lock().settlement_lookups
    }

    /// Count a settlement lookup of a proof on `on`; whether it fails
    /// ([`FakeRail::fail_settlement_lookup`], [`FakeRail::settlement_not_now_on`]).
    fn lookup_fails(&self, on: &PaymentEndpointIdentifier) -> bool {
        let mut inner = self.lock();
        let at = inner.settlement_lookups;
        inner.settlement_lookups = at.saturating_add(1);
        if inner.failing_lookup == Some(at) {
            inner.failing_lookup = None;
            return true;
        }
        inner.settlement_not_now || inner.not_now_on.iter().any(|held| held == on.as_str())
    }

    /// State that `payer` paid the payment of `key` ([`FakeRail::state_payer`]) from the
    /// `answer`th time who paid is asked on ([`FakeRail::paid_by_asked`]), counted from 1.
    pub fn state_payer_from(&self, key: &AttemptId, payer: [u8; 32], answer: usize) {
        self.lock().stated_from.insert(*key, (payer, answer));
    }

    /// How many times who paid the payment of `key` was asked ([`Rail::paid_by`]).
    pub fn paid_by_asked(&self, key: &AttemptId) -> usize {
        self.lock().paid_by_asked.get(key).copied().unwrap_or(0)
    }

    /// How many times whether `sender` paid was asked while the rail couldn't answer
    /// ([`FakeRail::set_paid_by_unanswered`]).
    pub fn unanswered_asked(&self, sender: [u8; 32]) -> usize {
        self.lock()
            .unanswered_asked
            .get(&sender)
            .copied()
            .unwrap_or(0)
    }

    /// Stop stating who paid the payment of `key` ([`FakeRail::state_payer`]): it is
    /// answered as if never told.
    pub fn forget_payer(&self, key: &AttemptId) {
        self.lock().stated_payers.remove(key);
    }

    /// Make every question of whether `sender` paid ([`Rail::paid_by`]) fail as the method
    /// unavailable now, until `unanswered` is false again.
    pub fn set_paid_by_unanswered(&self, sender: [u8; 32], unanswered: bool) {
        let mut inner = self.lock();
        inner.unanswered_payers.retain(|s| *s != sender);
        if unanswered {
            inner.unanswered_payers.push(sender);
        }
    }

    /// Whether the rail states that no sender paid, for a payment no
    /// [`FakeRail::state_payer`] names. By default it states the sender of any proof of a
    /// payment it confirms.
    pub fn state_no_payer(&self, none: bool) {
        self.lock().states_no_payer = none;
    }

    /// A rail where every payment succeeds unless told otherwise.
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                idempotent: true,
                ..Inner::default()
            }),
            clock: None,
        }
    }

    /// The same, stamping each payment's verified payment time from `clock`.
    pub fn with_clock(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock: Some(clock),
            ..Self::new()
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        lock(&self.inner)
    }

    fn now(&self) -> Option<u64> {
        self.clock.as_ref().map(|c| c.now_ms())
    }

    /// Run `then` while the next history lookup is made, before it answers: a test moves the
    /// clock there, as time passes while a real method answers.
    pub fn during_next_lookup(&self, then: impl FnOnce() + Send + 'static) {
        self.lock().during_next_lookup = Some(Box::new(then));
    }

    /// The makers the SDK named, in order, each time it asked for the history of `key`
    /// through [`Rail::payment_by`].
    pub fn makers_asked(&self, key: &AttemptId) -> Vec<[u8; 16]> {
        self.lock()
            .makers
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, maker)| *maker)
            .collect()
    }

    /// How many times the SDK asked for the history of `key`, through either method.
    pub fn lookups_asked(&self, key: &AttemptId) -> usize {
        self.lock().lookups.iter().filter(|k| *k == key).count()
    }

    /// Bind this rail instance to one payer for account-wide enumeration after restore.
    /// The test wallet routes all of that payer's manual and automatic handoffs here.
    pub fn set_history_payer(&self, payer: [u8; 32]) {
        self.lock().history_payer = Some(payer);
    }

    /// Report the handoff of `key` as still being made by a running call, or no longer
    /// ([`Rail::handoff_running`]).
    pub fn set_handoff_running(&self, key: &AttemptId, running: bool) {
        let mut inner = self.lock();
        inner.running_handoffs.retain(|k| k != key);
        if running {
            inner.running_handoffs.push(*key);
        }
    }

    /// End the running call of `key`'s handoff, with `outcome` as its own answer, right after
    /// the SDK's next read of that handoff ([`Rail::handoff_running`] or
    /// [`Rail::handoff_answer`], whichever comes first): that read still finds the call
    /// running, and the read after it finds it over.
    pub fn end_call_after_next_read(&self, key: &AttemptId, outcome: RailOutcome) {
        self.lock().call_ending = Some((*key, outcome));
    }

    /// Supply the payer's complete history ([`Rail::allowance_history`]) even while the
    /// declaration gives the lookup's history a retention, as a wallet whose complete history
    /// comes from a store of its own does.
    pub fn keep_complete_history_beside_retention(&self) {
        self.lock().complete_beside_retention = true;
    }

    /// Keep answering a lookup of `key` ([`crate::rail::Rail::payment`]) with its current
    /// outcome while the payment, and the account inventory with it, can complete. Returns
    /// whether it was known.
    pub fn hold_lookup_outcome(&self, key: &AttemptId) -> bool {
        let mut inner = self.lock();
        let Some(payment) = inner.payments.get(key) else {
            return false;
        };
        let outcome = payment.outcome.clone();
        inner.held_lookup_outcomes.insert(*key, outcome);
        true
    }

    /// Answer a lookup of `key` ([`crate::rail::Rail::payment`]) as still pending from now
    /// on, as a method that reported the payment failed and then doubts it, while the account
    /// inventory keeps its outcome.
    pub fn report_lookup_pending(&self, key: &AttemptId) {
        self.lock()
            .held_lookup_outcomes
            .insert(*key, RailOutcome::Pending);
    }

    /// Answer the next `lookups` lookups of `key` as now, and every one after them as still
    /// pending, as a method whose answer changes between two reads of the same payment.
    pub fn report_lookup_pending_after(&self, key: &AttemptId, lookups: usize) {
        self.lock().lookups_before_pending.insert(*key, lookups);
    }

    /// Report `key` as still pending in the account inventory from now on, as a method whose
    /// lookup of the payment answers otherwise ([`FakeRail::hold_lookup_outcome`]).
    pub fn report_history_pending(&self, key: &AttemptId) {
        self.lock()
            .held_history_outcomes
            .insert(*key, RailOutcome::Pending);
    }

    /// List `key`, not handed off yet, in the account inventory as pending for `amount`
    /// until it is, as a host has it that records its own funding before it asks for the
    /// handoff, such as a swap.
    pub fn report_history_funding(&self, key: &AttemptId, amount: PaymentAmount) {
        self.lock().funding_before_handoff.insert(*key, amount);
    }

    /// Keep reporting the current outcome in the account inventory while the
    /// payment and its individual proof can complete. Returns whether it was known.
    pub fn hold_history_outcome(&self, key: &AttemptId) -> bool {
        let mut inner = self.lock();
        let Some(payment) = inner.payments.get(key) else {
            return false;
        };
        let outcome = payment.outcome.clone();
        inner.held_history_outcomes.insert(*key, outcome);
        true
    }

    /// Resume reporting this payment's actual outcome in the account inventory.
    pub fn refresh_history_outcome(&self, key: &AttemptId) {
        self.lock().held_history_outcomes.remove(key);
    }

    /// Keep `outcome` as the method's own answer to the handoff of `key`, as a binding keeps
    /// the late answer of a `pay` call: [`Rail::handoff_answer`] gives it, and a lookup of the
    /// history still reads the history.
    pub fn keep_handoff_answer(&self, key: &AttemptId, outcome: RailOutcome) {
        self.lock().handoff_answers.insert(*key, Ok(outcome));
    }

    /// As [`FakeRail::keep_handoff_answer`], for a late refusal of the first handoff of `key`.
    pub fn keep_handoff_refusal(&self, key: &AttemptId) {
        let refused = Err(RailError::Refused("refused late".into()));
        self.lock().handoff_answers.insert(*key, refused);
    }

    /// Lose the method's own answer to the handoff of `key`, as a restart of a binding that
    /// keeps it in memory does: [`Rail::handoff_answer`] gives nothing for it from then on.
    pub fn forget_handoff_answer(&self, key: &AttemptId) {
        self.lock().handoff_answers.remove(key);
    }

    /// Queue what the next new payment does.
    pub fn next(&self, behaviour: Behaviour) {
        self.lock().next.push_back(behaviour);
    }

    /// Make the rail idempotent on the key, or not: then a repeat pays again.
    pub fn set_idempotent(&self, idempotent: bool) {
        self.lock().idempotent = idempotent;
    }

    /// Pay `endpoints`, in that order, from now on, instead of the default
    /// ([`FAKE_ENDPOINT_IDENTIFIERS`]): of the candidates handed in, those with one of these
    /// identifiers, by identifier in this order, then in the order handed in.
    pub fn set_endpoint_identifiers(&self, endpoints: Vec<PaymentEndpointIdentifier>) {
        self.lock().endpoints = Some(endpoints);
    }

    /// Answer [`Rail::select_endpoints`] with `choose` from now on, instead of by its
    /// identifiers, whatever it returns.
    pub fn set_selection(
        &self,
        choose: impl Fn(
                &[PaymentEndpointCandidate],
                Option<&PaymentAmount>,
            ) -> Result<EndpointSelection, RailError>
            + Send
            + Sync
            + 'static,
    ) {
        self.lock().choice = Some(Arc::new(choose));
    }

    /// Every set of candidates [`Rail::select_endpoints`] was handed, with its amount, in
    /// the order of the calls.
    pub fn selections(&self) -> Vec<(Vec<PaymentEndpointCandidate>, Option<PaymentAmount>)> {
        self.lock().selections.clone()
    }

    /// Name `digits` as the fraction digits of `endpoint_id`'s smallest unit from now on
    /// ([`Rail::fraction_digits`]), `None` for a method that can't name it, instead of the
    /// default: 8, satoshis, for an identifier of the `btc` asset, 2 for any other.
    pub fn set_fraction_digits(&self, endpoint_id: PaymentEndpointIdentifier, digits: Option<u32>) {
        self.lock().fraction_digits.insert(endpoint_id, digits);
    }

    /// The amount money moved for under `key`, as the method was asked to transfer it, or
    /// the amount its payload fixes; `None` when nothing was paid under it.
    pub fn paid_amount(&self, key: &AttemptId) -> Option<PaymentAmount> {
        self.lock()
            .payments
            .get(key)
            .map(|paid| paid.amount.clone())
    }

    /// The payload money moved to under `key`; `None` when nothing was paid under it, or it
    /// was shown without one.
    pub fn paid_payload(&self, key: &AttemptId) -> Option<String> {
        self.lock()
            .payments
            .get(key)
            .and_then(|paid| paid.payload.clone())
    }

    /// Report `amount` for every transfer estimate from now on, including `None` when
    /// the method cannot determine the amount. Actual execution keeps its payload's amount.
    pub fn set_transfer_amount(&self, amount: Option<PaymentAmount>) {
        self.lock().transfer_amount = Some(amount);
    }

    /// Report `amounts` for the next transfer estimates, one each, in order, then the one
    /// [`FakeRail::set_transfer_amount`] set: an estimate whose spelling or value changes
    /// between calls.
    pub fn next_transfer_amounts(&self, amounts: Vec<Option<PaymentAmount>>) {
        self.lock().next_transfer_amounts.extend(amounts);
    }

    /// Every proof handed to [`Rail::verify`], in the order of the calls.
    pub fn proof_checks(&self) -> Vec<ProofCheck> {
        self.lock().proof_checks.clone()
    }

    /// The identifiers it pays, in its order.
    fn identifiers(&self) -> Vec<PaymentEndpointIdentifier> {
        if let Some(endpoints) = &self.lock().endpoints {
            return endpoints.clone();
        }
        FAKE_ENDPOINT_IDENTIFIERS
            .iter()
            .filter_map(|id| PaymentEndpointIdentifier::new(id).ok())
            .collect()
    }

    /// Declare `declaration` from now on instead of the default (idempotent while
    /// [`FakeRail::set_idempotent`] says so, a history kept for good that survives a
    /// restore). A declaration without a history makes [`Rail::payment`] show none.
    pub fn set_declaration(&self, declaration: RailDeclaration) {
        let mut inner = self.lock();
        inner.idempotent = declaration.idempotent;
        inner.declaration = Some(declaration);
    }

    /// Declare `declaration` only the next time the SDK reads what the method declares.
    pub fn declare_once(&self, declaration: RailDeclaration) {
        self.lock().declared_once = Some(declaration);
    }

    /// Pay `amount` to `payload` under `key` outside any attempt of this SDK, as an app of
    /// another version would, with the next behaviour: the proof a payer would send with it.
    /// The call names no identities: both are zero.
    pub async fn pay_outside(
        &self,
        endpoint_id: PaymentEndpointIdentifier,
        payload: PaymentEndpointPayload,
        amount: PaymentAmount,
        key: AttemptId,
    ) -> Result<RailOutcome, RailError> {
        self.pay(RailPayment {
            payer: [0; 32],
            payee: [0; 32],
            endpoint_id,
            payload,
            amount,
            idempotency_key: key,
            payment_reference: None,
            user_started: true,
            allowance_record_key: None,
            first_handoff: true,
        })
        .await
    }

    /// How many times [`Rail::pay`] was called under `key`, repeats included.
    pub fn pay_calls(&self, key: &AttemptId) -> u64 {
        self.lock().calls.get(key).copied().unwrap_or(0)
    }

    /// Every attempt passed to [`Rail::pay`] and its call count, including repeats.
    pub fn all_pay_calls(&self) -> BTreeMap<AttemptId, u64> {
        self.lock().calls.clone()
    }

    /// Original user choice and Allowance key in call order, including repeats.
    pub fn pay_call_contexts(&self) -> Vec<(bool, Option<[u8; 32]>)> {
        self.lock().call_contexts.clone()
    }

    /// The payer and the payee each call of [`Rail::pay`] named, in call order, repeats
    /// included.
    pub fn pay_call_identities(&self) -> Vec<([u8; 32], [u8; 32])> {
        self.lock().call_identities.clone()
    }

    /// Whether each call of [`Rail::pay`] under `key` was named the attempt's first handoff
    /// ([`RailPayment::first_handoff`]), in call order.
    pub fn pay_call_first_handoffs(&self, key: &AttemptId) -> Vec<bool> {
        self.lock()
            .call_first_handoffs
            .get(key)
            .cloned()
            .unwrap_or_default()
    }

    /// The amount each call of [`Rail::pay`] under `key` was asked to transfer, repeats
    /// included, in the order of the calls.
    pub fn pay_call_amounts(&self, key: &AttemptId) -> Vec<PaymentAmount> {
        self.lock()
            .call_amounts
            .get(key)
            .cloned()
            .unwrap_or_default()
    }

    /// How many times money moved under `key`: more than one is a second execution.
    pub fn executions(&self, key: &AttemptId) -> u64 {
        self.lock().executions.get(key).copied().unwrap_or(0)
    }

    /// Every key money moved under, with its count.
    pub fn all_executions(&self) -> BTreeMap<AttemptId, u64> {
        self.lock().executions.clone()
    }

    /// The payer's history loses the record of `key`, as a restored device's local wallet
    /// history would. The payment itself stands.
    pub fn forget_history(&self, key: &AttemptId) {
        self.lock().forgotten.push(*key);
    }

    /// Show `key`'s payment in the history again, after [`FakeRail::forget_history`], as a
    /// history that was silent for a while.
    pub fn remember_history(&self, key: &AttemptId) {
        self.lock().forgotten.retain(|k| k != key);
    }

    /// The next lookups of a payment's outcome, in the method's history, answer `answers` in
    /// turn, as a history read at a moment it showed those; later ones read the history again.
    pub fn next_lookups_answer(&self, answers: Vec<Option<RailOutcome>>) {
        self.lock().scripted_lookups = answers.into();
    }

    /// The next `n` lookups of a payment's outcome fail as the method's history being
    /// unreachable for now ([`RailError::Unavailable`]).
    pub fn fail_next_lookups(&self, n: u64) {
        self.lock().lookups_failing = n;
    }

    /// Make every read of the payer's complete history ([`crate::rail::Rail::allowance_history`])
    /// fail as the method's history being unreachable for now ([`RailError::Unavailable`]),
    /// until `unavailable` is false again.
    pub fn set_history_unavailable(&self, unavailable: bool) {
        self.lock().history_unavailable = unavailable;
    }

    /// Answer the next `reads` reads of the payer's complete history as usual, and make every
    /// one after them fail as [`FakeRail::set_history_unavailable`] does, as a method that
    /// becomes unreachable between two reads.
    pub fn fail_history_after(&self, reads: u64) {
        self.lock().history_reads_left = Some(reads);
    }

    /// Make every lookup of `key`'s payment fail as the method's history being unreachable
    /// for now ([`RailError::Unavailable`]), until `unavailable` is false again.
    pub fn set_lookup_unavailable(&self, key: &AttemptId, unavailable: bool) {
        let mut inner = self.lock();
        inner.unavailable_lookups.retain(|k| k != key);
        if unavailable {
            inner.unavailable_lookups.push(*key);
        }
    }

    /// Make every lookup of `key`'s payment fail with a non-wait refusal
    /// ([`RailError::Refused`]), until `refused` is false again.
    pub fn set_lookup_refused(&self, key: &AttemptId, refused: bool) {
        let mut inner = self.lock();
        inner.refused_lookups.retain(|k| k != key);
        if refused {
            inner.refused_lookups.push(*key);
        }
    }

    /// Return `proof` from the next successful payment instead of the default fake proof.
    pub fn set_next_proof(&self, proof: Map<String, Value>) {
        self.lock().next_proof = Some(proof);
    }

    /// Show a payment made outside this rail as one the method confirms: of `amount` to
    /// `payload`, or to any when `None`, under `key`, with `proof`, as a payer's proof without
    /// a request states it (Paykit spec 8.4, "Opened once verified").
    pub fn confirm_payment(
        &self,
        key: &AttemptId,
        payload: Option<&str>,
        amount: PaymentAmount,
        proof: Map<String, Value>,
    ) {
        let paid_at = self.now();
        let paid = RailPaid::new(proof);
        self.lock().payments.insert(
            *key,
            Paid {
                payload: payload.map(str::to_owned),
                amount,
                outcome: RailOutcome::Paid(match paid_at {
                    Some(ms) => paid.with_paid_at_ms(ms),
                    None => paid,
                }),
            },
        );
    }

    /// Finish a payment left in flight: paid or failed.
    pub fn settle(&self, key: &AttemptId, paid: bool) {
        let now = self.now();
        let mut inner = self.lock();
        let counter = inner.counter;
        if let Some(payment) = inner.payments.get_mut(key) {
            if payment.outcome == RailOutcome::Pending {
                payment.outcome = if paid {
                    paid_outcome(key, counter, now)
                } else {
                    RailOutcome::Failed
                };
            }
        }
    }

    /// Finish a payment left in flight as paid, its evidence dated `paid_at_ms`, as a method
    /// whose verified payment time may lie before or after the real time of the payment.
    pub fn settle_at(&self, key: &AttemptId, paid_at_ms: u64) {
        let mut inner = self.lock();
        let counter = inner.counter;
        if let Some(payment) = inner.payments.get_mut(key) {
            if payment.outcome == RailOutcome::Pending {
                payment.outcome = paid_outcome(key, counter, Some(paid_at_ms));
            }
        }
    }

    /// A payment the method reported failed completes after all: its history shows it paid,
    /// and money moved once.
    pub fn complete_after_failure(&self, key: &AttemptId) {
        let now = self.now();
        let mut inner = self.lock();
        let counter = inner.counter;
        let completed = inner.payments.get_mut(key).is_some_and(|payment| {
            if payment.outcome != RailOutcome::Failed {
                return false;
            }
            payment.outcome = paid_outcome(key, counter, now);
            true
        });
        if completed {
            let count = inner.executions.entry(*key).or_insert(0);
            *count = count.saturating_add(1);
        }
    }

    /// What a payload fixes: `...?amount=<value>`.
    fn fixed_amount(payload: &str, amount: &PaymentAmount) -> Option<Option<PaymentAmount>> {
        let (_, query) = payload.split_once('?')?;
        let value = query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .find(|(k, _)| *k == "amount")
            .map(|(_, v)| v)?;
        if value == "unknown" {
            return Some(None);
        }
        Some(
            paykit_lib::Decimal::new(value)
                .ok()
                .map(|value| PaymentAmount {
                    value,
                    asset: amount.asset.clone(),
                }),
        )
    }
}

fn paid_outcome(key: &AttemptId, counter: u64, now: Option<u64>) -> RailOutcome {
    let digest = pubky_dispatch_core::enc::hash(
        &[key.to_bytes().as_slice(), &counter.to_be_bytes()].concat(),
    );
    paid_in_settlement(&digest, now)
}

fn paid_in_settlement(settlement: &[u8; 32], now: Option<u64>) -> RailOutcome {
    let tx: String = settlement.iter().map(|b| format!("{b:02x}")).collect();
    let mut proof = Map::new();
    proof.insert("rail".into(), Value::String("fake".into()));
    proof.insert("tx".into(), Value::String(tx));
    let paid = RailPaid::new(proof);
    RailOutcome::Paid(match now {
        Some(ms) => paid.with_paid_at_ms(ms),
        None => paid,
    })
}

/// Prefix of the fake rail's settlement IDs.
pub const FAKE_SETTLEMENT_PREFIX: &str = "fake:";

/// The settlement ID of a fake rail proof, `{ "rail": "fake", "tx": ... }` without a `type`:
/// [`FAKE_SETTLEMENT_PREFIX`] followed by its `tx` text, `tx` not empty. `None` for any
/// other proof. This is the fake rail's own rule, as a real method's is its own; Paykit reads
/// no proof (Paykit wire 1.5).
pub fn fake_settlement_id(proof: &Map<String, Value>) -> Option<Vec<u8>> {
    // A `null` type reads as a missing one (Paykit wire, Conventions).
    if proof.get("type").is_some_and(|t| !t.is_null())
        || proof.get("rail").and_then(Value::as_str) != Some("fake")
    {
        return None;
    }
    let tx = proof.get("tx")?.as_str()?;
    (!tx.is_empty()).then(|| [FAKE_SETTLEMENT_PREFIX.as_bytes(), tx.as_bytes()].concat())
}

/// The Payment Endpoint Identifiers the fake rail pays by default, in the order it tries
/// them.
pub const FAKE_ENDPOINT_IDENTIFIERS: [&str; 4] = [
    "btc-bitcoin-p2tr",
    "btc-bitcoin-p2wpkh",
    "btc-lightning-bolt11",
    "btc-lightning-bolt12",
];

impl Rail for FakeRail {
    fn select_endpoints(
        &self,
        candidates: &[PaymentEndpointCandidate],
        amount: Option<&PaymentAmount>,
    ) -> Result<EndpointSelection, RailError> {
        let choice = {
            let mut inner = self.lock();
            inner
                .selections
                .push((candidates.to_vec(), amount.cloned()));
            inner.choice.clone()
        };
        if let Some(choose) = choice {
            return choose(candidates, amount);
        }
        let payable: Vec<CandidateId> = self
            .identifiers()
            .iter()
            .flat_map(|id| {
                candidates
                    .iter()
                    .filter(move |candidate| &candidate.endpoint_id == id)
                    .map(|candidate| candidate.id)
            })
            .collect();
        Ok(EndpointSelection::new(payable))
    }

    fn endpoint_identifiers(&self) -> Vec<PaymentEndpointIdentifier> {
        self.identifiers()
    }

    fn declaration(&self) -> RailDeclaration {
        let mut inner = self.lock();
        if let Some(declared) = inner.declared_once.take().or(inner.declaration) {
            return declared;
        }
        RailDeclaration::new(FAKE_LONGEST_COMPLETION_MS, FAKE_PAYMENT_TIME_TOLERANCE_MS)
            .with_idempotent(inner.idempotent)
            .with_history(true)
            .with_history_survives_restore(true)
    }

    fn transfer(
        &self,
        _endpoint_id: &PaymentEndpointIdentifier,
        payload: &PaymentEndpointPayload,
        amount: &PaymentAmount,
    ) -> Transfer {
        let next = self.lock().next_transfer_amounts.pop_front();
        Transfer::new(
            next.or_else(|| self.lock().transfer_amount.clone())
                .unwrap_or_else(|| {
                    Self::fixed_amount(payload.as_str(), amount).unwrap_or(Some(amount.clone()))
                }),
        )
    }

    fn fraction_digits(&self, endpoint_id: &PaymentEndpointIdentifier) -> Option<u32> {
        if let Some(digits) = self.lock().fraction_digits.get(endpoint_id) {
            return *digits;
        }
        // Satoshis for btc, cents for any other asset, unless set otherwise.
        Some(if endpoint_id.asset_segment() == Some("btc") {
            8
        } else {
            2
        })
    }

    fn pay(&self, payment: RailPayment) -> BoxFuture<'_, Result<RailOutcome, RailError>> {
        let now = self.now();
        let answer = {
            let mut inner = self.lock();
            let key = payment.idempotency_key;
            inner
                .call_contexts
                .push((payment.user_started, payment.allowance_record_key));
            inner.call_identities.push((payment.payer, payment.payee));
            inner
                .call_first_handoffs
                .entry(key)
                .or_default()
                .push(payment.first_handoff);
            let calls = inner.calls.entry(key).or_insert(0);
            *calls = calls.saturating_add(1);
            inner
                .call_amounts
                .entry(key)
                .or_default()
                .push(payment.amount.clone());
            let repeat = inner.payments.get(&key).cloned();
            match repeat {
                Some(held) if inner.idempotent => Ok(held.outcome),
                _ => {
                    let behaviour = inner.next.pop_front().unwrap_or(Behaviour::Succeed);
                    if behaviour == Behaviour::Refuse {
                        return Box::pin(async move {
                            Err(RailError::Refused("the method refused the payment".into()))
                        });
                    }
                    inner.counter = inner.counter.saturating_add(1);
                    let counter = inner.counter;
                    let outcome = match behaviour {
                        Behaviour::Succeed | Behaviour::LoseAnswer => {
                            if let Some(proof) = inner.next_proof.take() {
                                let paid = RailPaid::new(proof);
                                RailOutcome::Paid(match now {
                                    Some(ms) => paid.with_paid_at_ms(ms),
                                    None => paid,
                                })
                            } else {
                                paid_outcome(&key, counter, now)
                            }
                        }
                        Behaviour::InSettlement(settlement) => paid_in_settlement(&settlement, now),
                        // A refusal was answered above.
                        Behaviour::Fail | Behaviour::Refuse => RailOutcome::Failed,
                        Behaviour::Hang => RailOutcome::Pending,
                    };
                    if outcome != RailOutcome::Failed {
                        let count = inner.executions.entry(key).or_insert(0);
                        *count = count.saturating_add(1);
                    }
                    let amount = Self::fixed_amount(payment.payload.as_str(), &payment.amount)
                        .flatten()
                        .unwrap_or(payment.amount.clone());
                    inner.lost_handoff |= inner.payments.contains_key(&key);
                    inner.payments.insert(
                        key,
                        Paid {
                            payload: Some(payment.payload.as_str().to_owned()),
                            amount,
                            outcome: outcome.clone(),
                        },
                    );
                    if behaviour == Behaviour::LoseAnswer {
                        Err(RailError::Unavailable("the answer was lost".into()))
                    } else {
                        Ok(outcome)
                    }
                }
            }
        };
        Box::pin(async move { answer })
    }

    fn payment_by(
        &self,
        idempotency_key: AttemptId,
        maker: [u8; 16],
    ) -> BoxFuture<'_, Result<Option<RailOutcome>, RailError>> {
        self.lock().makers.push((idempotency_key, maker));
        self.payment(idempotency_key)
    }

    fn payment(
        &self,
        idempotency_key: AttemptId,
    ) -> BoxFuture<'_, Result<Option<RailOutcome>, RailError>> {
        let during = self.lock().during_next_lookup.take();
        if let Some(during) = during {
            during();
        }
        let mut inner = self.lock();
        inner.lookups.push(idempotency_key);
        if inner.refused_lookups.contains(&idempotency_key) {
            drop(inner);
            return Box::pin(async {
                Err(RailError::Refused(
                    "the method refused the history lookup".into(),
                ))
            });
        }
        let unavailable = inner.unavailable_lookups.contains(&idempotency_key);
        if unavailable || inner.lookups_failing > 0 {
            if !unavailable {
                inner.lookups_failing -= 1;
            }
            drop(inner);
            return Box::pin(async {
                Err(RailError::Unavailable(
                    "the method's history can't be read now".into(),
                ))
            });
        }
        if let Some(answer) = inner.scripted_lookups.pop_front() {
            drop(inner);
            return Box::pin(async move { Ok(answer) });
        }
        let keeps_history = inner.declaration.is_none_or(|d| d.history);
        let answer = if !keeps_history || inner.forgotten.contains(&idempotency_key) {
            None
        } else if let Some(left) = inner.lookups_before_pending.get(&idempotency_key).copied() {
            if left == 0 {
                return Box::pin(async { Ok(Some(RailOutcome::Pending)) });
            }
            inner
                .lookups_before_pending
                .insert(idempotency_key, left - 1);
            inner
                .held_lookup_outcomes
                .get(&idempotency_key)
                .cloned()
                .or_else(|| {
                    inner
                        .payments
                        .get(&idempotency_key)
                        .map(|p| p.outcome.clone())
                })
        } else if let Some(held) = inner.held_lookup_outcomes.get(&idempotency_key) {
            Some(held.clone())
        } else {
            inner
                .payments
                .get(&idempotency_key)
                .map(|p| p.outcome.clone())
        };
        drop(inner);
        Box::pin(async move { Ok(answer) })
    }

    fn handoff_running(&self, idempotency_key: AttemptId) -> bool {
        let mut inner = self.lock();
        let running = inner.running_handoffs.contains(&idempotency_key);
        inner.end_call_read(&idempotency_key);
        running
    }

    fn handoff_answer(
        &self,
        idempotency_key: AttemptId,
        maker: [u8; 16],
    ) -> Option<Result<RailOutcome, RailError>> {
        let mut inner = self.lock();
        let own = inner.handoff_answers.get(&idempotency_key).cloned();
        inner.end_call_read(&idempotency_key);
        let own = own?;
        inner.lookups.push(idempotency_key);
        inner.makers.push((idempotency_key, maker));
        Some(own)
    }

    fn allowance_history(
        &self,
        payer: [u8; 32],
    ) -> BoxFuture<'_, Result<Option<Vec<AllowanceHandoff>>, RailError>> {
        let declaration = self.declaration();
        let mut inner = self.lock();
        if let Some(left) = inner.history_reads_left {
            if left == 0 {
                inner.history_unavailable = true;
            } else {
                inner.history_reads_left = Some(left - 1);
            }
        }
        if inner.history_unavailable {
            return Box::pin(async { Err(RailError::Unavailable("history unreachable".into())) });
        }
        let complete = inner.history_payer == Some(payer)
            && declaration.history
            && declaration.history_survives_restore
            && (declaration.history_retention_ms.is_none() || inner.complete_beside_retention)
            && inner.forgotten.is_empty()
            && !inner.lost_handoff;
        let history = complete.then(|| {
            inner
                .payments
                .iter()
                .map(|(id, p)| AllowanceHandoff {
                    attempt_id: *id,
                    amount: p.amount.clone(),
                    outcome: inner
                        .held_history_outcomes
                        .get(id)
                        .unwrap_or(&p.outcome)
                        .clone(),
                })
                .chain(
                    inner
                        .funding_before_handoff
                        .iter()
                        .filter(|(id, _)| !inner.payments.contains_key(id))
                        .map(|(id, amount)| AllowanceHandoff {
                            attempt_id: *id,
                            amount: amount.clone(),
                            outcome: RailOutcome::Pending,
                        }),
                )
                .collect()
        });
        Box::pin(async move { Ok(history) })
    }

    fn verify(&self, check: ProofCheck) -> BoxFuture<'_, Result<Option<u64>, RailError>> {
        let mut inner = self.lock();
        inner.proof_checks.push(check.clone());
        let answer = inner.payments.get(&check.attempt_id).and_then(|paid| {
            let RailOutcome::Paid(RailPaid {
                proof, paid_at_ms, ..
            }) = &paid.outcome
            else {
                return None;
            };
            let payload_ok = check
                .payload
                .as_ref()
                .zip(paid.payload.as_ref())
                .is_none_or(|(asked, paid)| asked.as_str() == paid);
            (payload_ok && *proof == check.proof && paid.amount == check.amount)
                .then(|| paid_at_ms.unwrap_or(0))
        });
        drop(inner);
        Box::pin(async move {
            std::future::poll_fn(|cx| {
                if self.lock().verify_paused {
                    cx.waker().wake_by_ref();
                    std::task::Poll::Pending
                } else {
                    std::task::Poll::Ready(())
                }
            })
            .await;
            Ok(answer)
        })
    }

    fn settlement_id(
        &self,
        on: &PaymentEndpointIdentifier,
        proof: &Map<String, Value>,
    ) -> Option<Vec<u8>> {
        // As the bindings read a method's failure: no settlement named.
        if self.lookup_fails(on) || self.not_now_for(proof) {
            return None;
        }
        self.settlement_named(on, proof)
    }

    fn settlement_answer(
        &self,
        on: &PaymentEndpointIdentifier,
        proof: &Map<String, Value>,
    ) -> crate::rail::SettlementAnswer {
        if self.lookup_fails(on) || self.not_now_for(proof) {
            return crate::rail::SettlementAnswer::NotNow;
        }
        match self.settlement_named(on, proof) {
            Some(id) => crate::rail::SettlementAnswer::Named(id),
            None => crate::rail::SettlementAnswer::NoSettlement,
        }
    }

    fn states_payer(&self, endpoint_id: &PaymentEndpointIdentifier) -> bool {
        let inner = self.lock();
        !inner.declares_no_payer
            && !inner
                .no_payer_on
                .iter()
                .any(|on| on == endpoint_id.as_str())
    }

    fn paid_by(
        &self,
        check: ProofCheck,
        sender: [u8; 32],
    ) -> BoxFuture<'_, Result<bool, RailError>> {
        // A payment with no stated payer was made by whoever sends its proof, unless the
        // rail was told it states no one ([`FakeRail::state_no_payer`]).
        let mut inner = self.lock();
        if inner.unanswered_payers.contains(&sender) {
            let asked = inner.unanswered_asked.entry(sender).or_insert(0);
            *asked = asked.saturating_add(1);
            drop(inner);
            return Box::pin(async {
                Err(RailError::Unavailable(
                    "the method can't say now who paid".into(),
                ))
            });
        }
        let asked = inner.paid_by_asked.entry(check.attempt_id).or_insert(0);
        *asked += 1;
        let asked = *asked;
        if let Some((payer, from)) = inner.stated_from.get(&check.attempt_id).copied() {
            if asked >= from {
                inner.stated_from.remove(&check.attempt_id);
                inner.stated_payers.insert(check.attempt_id, payer);
            }
        }
        let stated = if let Some(once) = inner.stated_once.get(&check.attempt_id).copied() {
            if once == sender {
                inner.stated_once.remove(&check.attempt_id);
            }
            once == sender
        } else {
            match inner.stated_payers.get(&check.attempt_id) {
                Some(payer) => *payer == sender,
                None => !inner.states_no_payer,
            }
        };
        drop(inner);
        Box::pin(async move { Ok(stated) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rail::{EndpointSource, PaidFor};

    fn amount(value: &str) -> PaymentAmount {
        PaymentAmount {
            value: paykit_lib::Decimal::new(value).unwrap(),
            asset: paykit_lib::Asset::new("btc").unwrap(),
        }
    }

    fn payment(key: u8, payload: &str) -> RailPayment {
        RailPayment {
            payer: [1; 32],
            payee: [2; 32],
            endpoint_id: PaymentEndpointIdentifier::new("btc-lightning-bolt11").unwrap(),
            payload: PaymentEndpointPayload::new(payload).unwrap(),
            amount: amount("1"),
            idempotency_key: AttemptId::from_bytes([key; 16]),
            payment_reference: None,
            user_started: true,
            allowance_record_key: None,
            first_handoff: true,
        }
    }

    #[tokio::test]
    async fn test_fake_rail_is_idempotent_on_the_key() {
        let rail = FakeRail::new();
        let first = rail.pay(payment(1, "lnbc1")).await.unwrap();
        let again = rail.pay(payment(1, "lnbc1")).await.unwrap();
        assert_eq!(first, again);
        assert_eq!(rail.executions(&AttemptId::from_bytes([1; 16])), 1);
    }

    #[tokio::test]
    async fn test_fake_rail_not_idempotent_pays_again() {
        let rail = FakeRail::new();
        rail.set_idempotent(false);
        rail.pay(payment(2, "lnbc1")).await.unwrap();
        rail.pay(payment(2, "lnbc1")).await.unwrap();
        assert_eq!(rail.executions(&AttemptId::from_bytes([2; 16])), 2);
    }

    #[tokio::test]
    async fn test_fake_rail_failure_moves_nothing_and_hang_settles() {
        let rail = FakeRail::new();
        rail.next(Behaviour::Fail);
        rail.next(Behaviour::Hang);
        assert_eq!(
            rail.pay(payment(3, "a")).await.unwrap(),
            RailOutcome::Failed
        );
        assert_eq!(rail.executions(&AttemptId::from_bytes([3; 16])), 0);
        assert_eq!(
            rail.pay(payment(4, "a")).await.unwrap(),
            RailOutcome::Pending
        );
        rail.settle(&AttemptId::from_bytes([4; 16]), true);
        let history = rail.payment(AttemptId::from_bytes([4; 16])).await.unwrap();
        assert!(matches!(history, Some(RailOutcome::Paid(_))));
    }

    #[tokio::test]
    async fn test_fake_rail_lost_answer_pays_and_history_shows_it() {
        let rail = FakeRail::new();
        rail.next(Behaviour::LoseAnswer);
        assert!(rail.pay(payment(5, "a")).await.is_err());
        let key = AttemptId::from_bytes([5; 16]);
        assert!(matches!(
            rail.payment(key).await.unwrap(),
            Some(RailOutcome::Paid(_))
        ));
        rail.forget_history(&key);
        assert_eq!(rail.payment(key).await.unwrap(), None);
    }

    #[tokio::test]
    async fn test_fake_rail_payment_by_answers_as_payment_and_keeps_the_maker() {
        let rail = FakeRail::new();
        rail.pay(payment(6, "a")).await.unwrap();
        let key = AttemptId::from_bytes([6; 16]);
        assert_eq!(
            rail.payment_by(key, [7; 16]).await.unwrap(),
            rail.payment(key).await.unwrap()
        );
        assert_eq!(rail.makers_asked(&key), vec![[7; 16]]);
        assert_eq!(rail.lookups_asked(&key), 2);
    }

    #[tokio::test]
    async fn test_fake_rail_payment_alone_names_no_maker() {
        let rail = FakeRail::new();
        rail.pay(payment(8, "a")).await.unwrap();
        let key = AttemptId::from_bytes([8; 16]);
        assert!(rail.payment(key).await.unwrap().is_some());
        assert!(rail.makers_asked(&key).is_empty());
        assert_eq!(rail.lookups_asked(&key), 1);
    }

    #[test]
    fn test_fake_rail_names_the_settlements_of_its_own_proofs_only() {
        let proof = |value: Value| value.as_object().cloned().unwrap();
        assert_eq!(
            fake_settlement_id(&proof(serde_json::json!({ "rail": "fake", "tx": "t1" }))),
            Some(b"fake:t1".to_vec())
        );
        // A null type reads as none.
        assert_eq!(
            fake_settlement_id(&proof(
                serde_json::json!({ "type": null, "rail": "fake", "tx": "t1" })
            )),
            Some(b"fake:t1".to_vec())
        );
        for other in [
            serde_json::json!({ "rail": "fake" }),
            serde_json::json!({ "rail": "fake", "tx": "" }),
            serde_json::json!({ "rail": "fake", "tx": 1 }),
            serde_json::json!({ "rail": "other", "tx": "t1" }),
            serde_json::json!({ "rail": "fake", "tx": "t1", "type": "another" }),
            serde_json::json!({ "type": "example", "data": "t1" }),
        ] {
            assert_eq!(fake_settlement_id(&proof(other.clone())), None, "{other}");
        }
    }

    #[tokio::test]
    async fn test_fake_rail_verifies_only_the_proof_it_made() {
        let rail = FakeRail::new();
        let RailOutcome::Paid(RailPaid { proof, .. }) = rail.pay(payment(6, "a")).await.unwrap()
        else {
            panic!("paid");
        };
        let endpoint = PaymentEndpointIdentifier::new("btc-lightning-bolt11").unwrap();
        assert!(rail.settlement_id(&endpoint, &proof).is_some());
        let check = |proof: Map<String, Value>, value: &str| ProofCheck {
            payer: [1; 32],
            payee: [2; 32],
            endpoint_id: PaymentEndpointIdentifier::new("btc-lightning-bolt11").unwrap(),
            payload: None,
            amount: amount(value),
            paid_for: PaidFor::Request,
            attempt_id: AttemptId::from_bytes([6; 16]),
            proof,
        };
        assert!(rail
            .verify(check(proof.clone(), "1"))
            .await
            .unwrap()
            .is_some());
        assert!(rail.verify(check(proof, "2")).await.unwrap().is_none());
        assert!(rail.verify(check(Map::new(), "1")).await.unwrap().is_none());
    }

    #[test]
    fn test_fake_rail_selection_follows_its_identifiers_then_the_order_handed() {
        let rail = FakeRail::new();
        let candidate = |id: u32, endpoint: &str| {
            PaymentEndpointCandidate::new(
                CandidateId::new(id),
                PaymentEndpointIdentifier::new(endpoint).unwrap(),
                PaymentEndpointPayload::new("payload").unwrap(),
                EndpointSource::Public,
                PaidFor::Unrequested,
            )
        };
        let candidates = [
            candidate(0, "btc-lightning-bolt11"),
            candidate(1, "btc-bitcoin-p2wpkh"),
            candidate(2, "x-unpaid"),
            candidate(3, "btc-lightning-bolt11"),
        ];
        let ids = |answer: Result<EndpointSelection, RailError>| {
            let answer = answer.unwrap();
            assert!(answer.undecided.is_empty());
            answer
                .payable
                .into_iter()
                .map(CandidateId::get)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(rail.select_endpoints(&candidates, None)), [1, 0, 3]);
        rail.set_endpoint_identifiers(vec![PaymentEndpointIdentifier::new("x-unpaid").unwrap()]);
        assert_eq!(ids(rail.select_endpoints(&candidates, None)), [2]);
        rail.set_selection(|candidates, _| Ok(EndpointSelection::new(vec![candidates[3].id])));
        assert_eq!(
            ids(rail.select_endpoints(&candidates, Some(&amount("1")))),
            [3]
        );

        let handed = rail.selections();
        assert_eq!(handed.len(), 3);
        assert_eq!(handed[2], (candidates.to_vec(), Some(amount("1"))));
    }

    #[test]
    fn test_fake_rail_transfer_reads_a_fixed_amount() {
        let rail = FakeRail::new();
        let id = PaymentEndpointIdentifier::new("btc-lightning-bolt11").unwrap();
        let fixed = PaymentEndpointPayload::new("lnbc?amount=2").unwrap();
        let open = PaymentEndpointPayload::new("bc1q").unwrap();
        let unknown = PaymentEndpointPayload::new("lnbc?amount=unknown").unwrap();
        assert_eq!(
            rail.transfer(&id, &fixed, &amount("1")).amount,
            Some(amount("2"))
        );
        assert_eq!(
            rail.transfer(&id, &open, &amount("1")).amount,
            Some(amount("1"))
        );
        assert_eq!(rail.transfer(&id, &unknown, &amount("1")).amount, None);
    }
}
