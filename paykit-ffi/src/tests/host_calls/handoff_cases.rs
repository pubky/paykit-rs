//! The rail in every case of [`handoff_cases`].

use super::*;
use crate::{
    flights::{Answer, STALE_AFTER},
    runtime::PAY_LIMIT,
    wallet::as_command_of,
};
use paykit_sdk::{
    rail::handoff_cases::{
        handoff_cases, AskedFor, HandoffCase, HandoffKind, HistoryAnswer, Listed, PayAgain,
        PayAnswer, PayCall,
    },
    RailOutcome,
};
use tokio::task::JoinHandle;

fn answer(answer: PayAnswer) -> Answer {
    match answer {
        PayAnswer::Paid => Ok(paid_answer("answered")),
        PayAnswer::Failed => Ok(MethodOutcome::Failed),
        PayAnswer::Pending => Ok(MethodOutcome::Pending),
        PayAnswer::Refused => Err(MethodError::NotSubmitted {
            reason: "no route".into(),
        }),
        PayAnswer::Unavailable => Err(MethodError::Unknown {
            reason: "timed out".into(),
        }),
    }
}

fn outcome(listed: Listed) -> Option<MethodOutcome> {
    match listed {
        Listed::Nothing => None,
        Listed::Failed => Some(MethodOutcome::Failed),
        Listed::Pending => Some(MethodOutcome::Pending),
        Listed::Paid => Some(paid_answer("listed")),
    }
}

/// What the SDK is told of the host's `answer`.
fn told(answer: Answer) -> Result<RailOutcome, RailError> {
    answer?.into_rail()
}

fn assert_unavailable<T: std::fmt::Debug>(answer: Result<T, RailError>, case: &HandoffCase) {
    assert!(
        matches!(answer, Err(RailError::Unavailable(_))),
        "{case:?}: {answer:?}"
    );
}

/// Let every task run until all of them wait, with no time passed.
async fn settled() {
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
}

/// One attempt of `WALLET`, paid at a scripted host.
struct Attempt {
    id: AttemptId,
    host: Arc<Scripted>,
    rail: Arc<HostRail>,
}

impl Attempt {
    /// Each read of its history waits at the host's gate.
    fn new(listed: Option<MethodOutcome>) -> Self {
        let host = Arc::new(Scripted {
            lookup: std::sync::Mutex::new(listed),
            gate: Some(Gate::closed()),
            ..Default::default()
        });
        let rail = HostRail::new(host.clone(), declared(true), Vec::new()).with_own_flights();
        Self {
            id: AttemptId::from_bytes([40; 16]),
            host,
            rail: Arc::new(rail),
        }
    }

    /// Start a handoff as a command of the wallet.
    async fn hand_off(&self, handoff: HandoffKind) -> JoinHandle<Result<RailOutcome, RailError>> {
        let payment = MethodPayment {
            payer: PAYER.into(),
            payee: vec![5; 32],
            endpoint: "btc-lightning-bolt11".into(),
            payload: "lnbc1".into(),
            amount: Amount {
                asset: "btc".into(),
                value: "1".into(),
            },
            attempt_id: self.id.to_text(),
            payment_reference: None,
            user_started: true,
            allowance_record_key: None,
        };
        let rail = self.rail.clone();
        let first = match handoff {
            HandoffKind::First => true,
            HandoffKind::Repeat => false,
        };
        let call = tokio::spawn(as_command_of(WALLET, async move {
            rail.hand_off(payment, PAYER, first).await
        }));
        settled().await;
        call
    }

    async fn answer(&self, given: PayAnswer) {
        self.host.answer(answer(given));
        settled().await;
    }

    /// Bring the rail into the situation of `case`, and give what it then makes of the history.
    async fn read_history(&self, case: &HandoffCase) -> Result<Option<RailOutcome>, RailError> {
        if case.handoff == HandoffKind::Repeat {
            let earlier = self.hand_off(HandoffKind::First).await;
            self.answer(PayAnswer::Unavailable).await;
            assert_unavailable(earlier.await.unwrap(), case);
        }
        let call = self.hand_off(case.handoff).await;
        if let PayCall::AnsweredInTime(in_time) = case.call {
            self.answer(in_time).await;
            assert_eq!(call.await.unwrap(), told(answer(in_time)), "{case:?}");
        } else {
            // The test's clock goes on to the limit by itself.
            assert_unavailable(call.await.unwrap(), case);
        }
        let past_flight = tokio::time::sleep(PAY_LIMIT * (STALE_AFTER - 1));
        let mut answers = None;
        match case.call {
            PayCall::InFlight | PayCall::AnsweredInTime(_) => {}
            PayCall::AnsweredLate(late) => self.answer(late).await,
            PayCall::PastFlight => past_flight.await,
            PayCall::AnsweredDuringRead(late) => {
                past_flight.await;
                answers = Some(late);
            }
        }
        let gate = self.host.gate.as_ref().unwrap();
        let goes_on = async {
            settled().await;
            if let Some(late) = answers {
                assert_eq!(gate.started(), 1, "{case:?}");
                self.answer(late).await;
            }
            gate.go.add_permits(1);
        };
        tokio::join!(within(self.rail.payment_by(self.id, WALLET)), goes_on).0
    }
}

#[tokio::test(start_paused = true)]
async fn test_host_calls_rail_answers_every_handoff_case() {
    for case in handoff_cases() {
        let attempt = Attempt::new(outcome(case.listed));
        let (rail, host) = (&attempt.rail, &attempt.host);
        let history = attempt.read_history(&case).await;
        match case.history {
            HistoryAnswer::Counts => {
                let listed = outcome(case.listed).map(|listed| listed.into_rail().unwrap());
                assert_eq!(history, Ok(listed), "{case:?}");
            }
            HistoryAnswer::DoesNotCount | HistoryAnswer::NotAsked => {
                assert_unavailable(history, &case);
            }
        }
        let not_asked = case.history == HistoryAnswer::NotAsked;
        assert_eq!(rail.handoff_running(attempt.id), not_asked, "{case:?}");
        let lookups = host.lookups.load(Ordering::SeqCst);
        assert_eq!(lookups, usize::from(!not_asked), "{case:?}");

        let app = match case.asked_for {
            AskedFor::Maker => WALLET,
            AskedFor::AnotherApp => [2; 16],
        };
        let own = rail.handoff_answer(attempt.id, app);
        let expected = case.own_answer.map(|own| told(answer(own)));
        assert_eq!(own, expected, "{case:?}");

        let calls = host.pays();
        let called = match case.again {
            PayAgain::Called => 1,
            PayAgain::NotCalled => 0,
            PayAgain::NotHandedOff => continue,
        };
        attempt.hand_off(HandoffKind::Repeat).await;
        assert_eq!(host.pays(), calls + called, "{case:?}");
    }
}
