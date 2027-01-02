//! The rail against a payment method whose calls the test answers. The double payment these
//! guard against: the SDK pays an attempt again once the history has nothing of it and the
//! handoff has no answer of its own (Paykit spec 7.2).

use super::*;
use crate::flights::IN_FLIGHT_MS;
use crate::runtime::PAY_LIMIT_MS;
use crate::test_world::BOLT11;
use crate::testing::{paid, refused, TestHost, TestMethod, TestRuntime, ONCHAIN};
use paykit_sdk::rail::handoff_cases::{payment, HandoffKind};
use std::future::Future;
use std::sync::atomic::Ordering;
use tokio::task::JoinHandle;

mod handoff_cases;

const WALLET: AppId = [1; 16];
const OTHER_WALLET: AppId = [2; 16];

struct World {
    host: TestHost,
    rail: Arc<HostRail>,
}

impl World {
    fn new() -> Self {
        let host = TestHost::default();
        let rail = host.rail();
        rail.opened(WALLET);
        Self { host, rail }
    }

    /// Start a handoff of `attempt`: its first one, unless it was handed off before.
    async fn pay(&self, attempt: AttemptId) -> JoinHandle<Result<RailOutcome, RailError>> {
        let handoff = if self.host.method.paid_for().contains(&attempt) {
            HandoffKind::Repeat
        } else {
            HandoffKind::First
        };
        self.hand_off(attempt, handoff).await
    }

    /// Start the `handoff` of `attempt`.
    async fn hand_off(
        &self,
        attempt: AttemptId,
        handoff: HandoffKind,
    ) -> JoinHandle<Result<RailOutcome, RailError>> {
        let (rail, payment) = (Arc::clone(&self.rail), payment(attempt, handoff));
        self.started(async move { rail.pay(payment).await }).await
    }

    /// Start a lookup of `attempt` in the history.
    async fn look_up(
        &self,
        attempt: AttemptId,
    ) -> JoinHandle<Result<Option<RailOutcome>, RailError>> {
        let rail = Arc::clone(&self.rail);
        self.started(async move { rail.payment(attempt).await })
            .await
    }

    async fn started<T: Send + 'static>(
        &self,
        call: impl Future<Output = T> + Send + 'static,
    ) -> JoinHandle<T> {
        let call = tokio::spawn(call);
        self.host.runtime.settled().await;
        call
    }

    /// A handoff whose `pay` still runs after the wait for it.
    async fn left_paying(&self) -> AttemptId {
        let attempt = AttemptId::generate().unwrap();
        let call = self.pay(attempt).await;
        self.host.runtime.pass(PAY_LIMIT_MS).await;
        assert_unavailable(&call.await.unwrap());
        attempt
    }

    fn lookups(&self) -> usize {
        self.host.method.lookups.load(Ordering::SeqCst)
    }
}

#[track_caller]
fn assert_unavailable<T: std::fmt::Debug>(answer: &Result<T, RailError>) {
    assert!(
        matches!(answer, Err(RailError::Unavailable(_))),
        "{answer:?}"
    );
}

#[tokio::test]
async fn test_method_pay_answers_within_its_limit() {
    let w = World::new();
    for answer in [
        Ok(paid()),
        Ok(RailOutcome::Failed),
        Ok(RailOutcome::Pending),
        Err(refused()),
    ] {
        let attempt = AttemptId::generate().unwrap();
        let call = w.pay(attempt).await;
        w.host.runtime.pass(PAY_LIMIT_MS - 1).await;
        assert!(!call.is_finished());
        w.host.answer(answer.clone()).await;
        assert_eq!(call.await.unwrap(), answer);
        // The wallet has the answer, so none is kept.
        assert_eq!(w.rail.handoff_answer(attempt, WALLET), None);
        assert!(!w.rail.handoff_running(attempt));
    }
}

#[tokio::test]
async fn test_method_running_pay_is_the_handoffs_answer_and_no_history() {
    let w = World::new();
    let attempt = w.left_paying().await;
    assert!(w.rail.handoff_running(attempt));
    // Whichever app asks.
    for maker in [WALLET, OTHER_WALLET] {
        let answer = w.rail.handoff_answer(attempt, maker);
        assert_eq!(answer, Some(Ok(RailOutcome::Pending)));
    }
    assert_unavailable(&w.rail.payment(attempt).await);
    assert_eq!(w.lookups(), 0, "the history isn't asked while `pay` runs");
}

#[tokio::test]
async fn test_method_attempt_in_flight_is_not_paid_again() {
    let w = World::new();
    let attempt = w.left_paying().await;
    for ms in [0, IN_FLIGHT_MS] {
        w.host.runtime.pass(ms).await;
        let again = w.pay(attempt).await;
        assert_eq!(again.await.unwrap(), Ok(RailOutcome::Pending));
    }
    assert_eq!(w.host.method.paid_for(), [attempt]);
}

#[tokio::test]
async fn test_method_history_without_a_pay_that_may_still_submit_is_no_answer() {
    let w = World::new();
    let attempt = w.left_paying().await;
    w.host.runtime.pass(IN_FLIGHT_MS - PAY_LIMIT_MS - 1).await;
    assert!(w.rail.handoff_running(attempt));
    // No longer in flight, the history is asked. That it has nothing decides nothing: the call
    // may go on and pay.
    w.host.runtime.pass(1).await;
    assert!(!w.rail.handoff_running(attempt));
    assert_eq!(w.rail.handoff_answer(attempt, WALLET), None);
    assert_unavailable(&w.rail.payment(attempt).await);
    assert_eq!(w.lookups(), 1);
    // What the history does have counts.
    for listed in [paid(), RailOutcome::Failed, RailOutcome::Pending] {
        *w.host.method.history.lock().unwrap() = Some(listed.clone());
        assert_eq!(w.rail.payment(attempt).await, Ok(Some(listed)));
    }
}

#[tokio::test]
async fn test_method_history_answers_for_a_payment_never_handed_off() {
    let w = World::new();
    let attempt = AttemptId::generate().unwrap();
    assert_eq!(w.rail.payment(attempt).await, Ok(None));
    assert_eq!(w.rail.handoff_answer(attempt, WALLET), None);
}

#[tokio::test]
async fn test_method_late_answer_is_the_handoffs_and_never_history() {
    for answer in [Ok(paid()), Ok(RailOutcome::Failed), Err(refused())] {
        let w = World::new();
        let attempt = w.left_paying().await;
        w.host.answer(answer.clone()).await;
        assert!(!w.rail.handoff_running(attempt));
        // Given to who asks about the app that paid, as often as asked.
        for _ in 0..2 {
            let kept = w.rail.handoff_answer(attempt, WALLET);
            assert_eq!(kept, Some(answer.clone()));
        }
        assert_eq!(w.rail.handoff_answer(attempt, OTHER_WALLET), None);
        // The history stays the method's own, and one older than a payment is no answer.
        let listed = w.rail.payment(attempt).await;
        if answer == Ok(paid()) {
            assert_unavailable(&listed);
            *w.host.method.history.lock().unwrap() = Some(RailOutcome::Failed);
            assert_unavailable(&w.rail.payment(attempt).await);
        } else {
            assert_eq!(listed, Ok(None));
        }
        assert!(w.lookups() > 0);
    }
}

#[tokio::test]
async fn test_method_late_answer_that_says_nothing_is_not_kept() {
    let unknown = RailError::Unavailable("timed out".into());
    for answer in [Ok(RailOutcome::Pending), Err(unknown)] {
        let w = World::new();
        let attempt = w.left_paying().await;
        w.host.answer(answer).await;
        assert_eq!(w.rail.handoff_answer(attempt, WALLET), None);
        // The call is over, so the history decides.
        assert_eq!(w.rail.payment(attempt).await, Ok(None));
    }
}

#[tokio::test]
async fn test_method_late_payment_answers_the_next_handoff() {
    let w = World::new();
    let attempt = w.left_paying().await;
    w.host.answer(Ok(paid())).await;
    assert_eq!(w.pay(attempt).await.await.unwrap(), Ok(paid()));
    assert_eq!(w.host.method.paid_for(), [attempt]);
}

#[tokio::test]
async fn test_method_late_failure_gives_way_to_the_next_handoff() {
    let w = World::new();
    let attempt = w.left_paying().await;
    w.host.answer(Ok(RailOutcome::Failed)).await;
    let call = w.pay(attempt).await;
    let running = w.rail.handoff_answer(attempt, WALLET);
    assert_eq!(running, Some(Ok(RailOutcome::Pending)));
    w.host.answer(Ok(paid())).await;
    assert_eq!(call.await.unwrap(), Ok(paid()));
    assert_eq!(w.host.method.paid_for(), [attempt, attempt]);
    assert_eq!(w.rail.handoff_answer(attempt, WALLET), None);
}

#[tokio::test]
async fn test_method_history_read_while_pay_answers_is_no_answer() {
    for answer in [Ok(paid()), Err(refused())] {
        for listed in [None, Some(RailOutcome::Failed)] {
            let w = World::new();
            let attempt = w.left_paying().await;
            w.host.runtime.pass(IN_FLIGHT_MS).await;
            let (read, gate) = futures_channel::oneshot::channel();
            *w.host.method.lookup_gate.lock().unwrap() = Some(gate);
            *w.host.method.history.lock().unwrap() = listed;
            let lookup = w.look_up(attempt).await;
            w.host.answer(answer.clone()).await;
            // The wallet may have recorded the answer already, and nothing is kept.
            w.host.flights.recorded(&attempt);
            read.send(()).unwrap();
            assert_unavailable(&lookup.await.unwrap());
        }
    }
}

#[tokio::test]
async fn test_method_lookups_end_at_their_limit() {
    let w = World::new();
    let (_never, gate) = futures_channel::oneshot::channel();
    *w.host.method.lookup_gate.lock().unwrap() = Some(gate);
    let lookup = w.look_up(AttemptId::generate().unwrap()).await;
    w.host.runtime.pass(HOST_CALL_LIMIT_MS - 1).await;
    assert!(!lookup.is_finished());
    w.host.runtime.pass(1).await;
    assert_unavailable(&lookup.await.unwrap());
}

#[tokio::test]
async fn test_method_lookups_of_a_closed_wallet_have_no_answer() {
    let w = World::new();
    let attempt = AttemptId::generate().unwrap();
    let (_never, gate) = futures_channel::oneshot::channel();
    *w.host.method.lookup_gate.lock().unwrap() = Some(gate);
    let lookup = w.look_up(attempt).await;
    w.rail.closed();
    // No time passes here.
    assert_unavailable(&lookup.await.unwrap());
    assert_eq!(w.lookups(), 1);
    // The next one doesn't ask the host, whose history has nothing.
    assert_unavailable(&w.rail.payment(attempt).await);
    assert_eq!(w.lookups(), 1);
    w.rail.opened(WALLET);
    assert_eq!(w.rail.payment(attempt).await, Ok(None));
}

#[tokio::test]
async fn test_method_pays_only_for_an_open_wallet_and_with_a_history() {
    let w = World::new();
    let attempt = AttemptId::generate().unwrap();
    w.rail.closed();
    assert_unavailable(&w.pay(attempt).await.await.unwrap());
    let rail = HostRail::new(
        Arc::clone(&w.host.method) as Arc<_>,
        RailDeclaration::new(1, 1),
        vec![],
        Arc::new(w.host.runtime.clone()),
    )
    .unwrap();
    rail.opened(WALLET);
    let answer = rail
        .hand_off(attempt, true, || w.host.method.start(attempt))
        .await;
    assert!(matches!(answer, Err(RailError::Refused(_))), "{answer:?}");
    assert!(w.host.method.paid_for().is_empty());
}

#[test]
fn test_method_endpoints_are_what_the_host_gave() {
    let w = World::new();
    let id = |id: &str| PaymentEndpointIdentifier::new(id).unwrap();
    assert_eq!(w.rail.endpoint_identifiers(), [id(BOLT11), id(ONCHAIN)]);
    assert_eq!(w.rail.fraction_digits(&id(BOLT11)), Some(11));
    assert!(!w.rail.states_payer(&id(BOLT11)));
    assert_eq!(w.rail.fraction_digits(&id(ONCHAIN)), None);
    assert!(w.rail.states_payer(&id(ONCHAIN)));
    assert_eq!(w.rail.fraction_digits(&id("other")), None);
    assert!(!w.rail.states_payer(&id("other")));
}

#[test]
fn test_method_endpoints_that_break_a_rule_are_refused() {
    let field = |result: Result<EndpointSupport, WalletError>| match result {
        Err(WalletError::InvalidInput { field }) => field,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        field(EndpointSupport::new("private", None, false)),
        "identifier"
    );
    assert_eq!(
        field(EndpointSupport::new(BOLT11, Some(19), false)),
        "fractionDigits"
    );
    let endpoint = EndpointSupport::new(BOLT11, Some(18), false).unwrap();
    let twice = HostRail::new(
        Arc::new(TestMethod::default()),
        RailDeclaration::new(1, 1),
        vec![endpoint.clone(), endpoint],
        Arc::new(TestRuntime::default()),
    );
    assert!(matches!(
        twice.err(),
        Some(WalletError::InvalidInput { field: "endpoints" })
    ));
}

#[test]
fn test_method_settlement_it_cannot_name_now_is_told_apart_from_none() {
    let w = World::new();
    let endpoint = PaymentEndpointIdentifier::new(BOLT11).unwrap();
    let answer = |settlement: Option<Value>| {
        let proof = settlement.map(|id| ("settlement".to_owned(), id));
        w.rail
            .settlement_answer(&endpoint, &proof.into_iter().collect())
    };
    let named = SettlementAnswer::Named(b"a".to_vec());
    assert!(answer(Some("a".into())) == named);
    assert!(answer(None) == SettlementAnswer::NoSettlement);
    assert!(answer(Some(1.into())) == SettlementAnswer::NotNow);
}
