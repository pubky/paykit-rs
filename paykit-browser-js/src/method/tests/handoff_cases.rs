//! The rail in every case of [`handoff_cases`].

use super::*;
use paykit_sdk::rail::handoff_cases::{
    handoff_cases, HandoffCase, HistoryAnswer, Listed, PayAgain, PayAnswer, PayCall,
};
use paykit_sdk::RailPaid;

fn answer(answer: PayAnswer) -> Result<RailOutcome, RailError> {
    match answer {
        PayAnswer::Paid => Ok(paid()),
        PayAnswer::Failed => Ok(RailOutcome::Failed),
        PayAnswer::Pending => Ok(RailOutcome::Pending),
        PayAnswer::Refused => Err(refused()),
        PayAnswer::Unavailable => Err(RailError::Unavailable("timed out".into())),
    }
}

/// A payment the history lists has another proof than [`paid`].
fn outcome(listed: Listed) -> Option<RailOutcome> {
    match listed {
        Listed::Nothing => None,
        Listed::Failed => Some(RailOutcome::Failed),
        Listed::Pending => Some(RailOutcome::Pending),
        Listed::Paid => Some(RailOutcome::Paid(RailPaid::new(Map::new()))),
    }
}

/// Bring the rail into the situation of `case`, and give what it then makes of the history.
async fn read_history(
    w: &World,
    attempt: AttemptId,
    case: &HandoffCase,
) -> Result<Option<RailOutcome>, RailError> {
    let runtime = &w.host.runtime;
    match case.handoff {
        HandoffKind::First => {}
        HandoffKind::Repeat => {
            let earlier = w.hand_off(attempt, HandoffKind::First).await;
            w.host.answer(answer(PayAnswer::Unavailable)).await;
            assert_unavailable(&earlier.await.unwrap());
        }
    }
    *w.host.method.history.lock().unwrap() = outcome(case.listed);
    let call = w.hand_off(attempt, case.handoff).await;
    if let PayCall::AnsweredInTime(in_time) = case.call {
        w.host.answer(answer(in_time)).await;
        assert_eq!(call.await.unwrap(), answer(in_time), "{case:?}");
    } else {
        runtime.pass(PAY_LIMIT_MS).await;
        assert_unavailable(&call.await.unwrap());
    }
    match case.call {
        PayCall::InFlight | PayCall::AnsweredInTime(_) => {}
        PayCall::AnsweredLate(late) => w.host.answer(answer(late)).await,
        PayCall::PastFlight => runtime.pass(IN_FLIGHT_MS - PAY_LIMIT_MS).await,
        PayCall::AnsweredDuringRead(late) => {
            runtime.pass(IN_FLIGHT_MS - PAY_LIMIT_MS).await;
            let (read, gate) = futures_channel::oneshot::channel();
            *w.host.method.lookup_gate.lock().unwrap() = Some(gate);
            let lookup = w.look_up(attempt).await;
            assert_eq!(w.lookups(), 1, "{case:?}");
            w.host.answer(answer(late)).await;
            read.send(()).unwrap();
            return lookup.await.unwrap();
        }
    }
    w.rail.payment_by(attempt, WALLET).await
}

#[tokio::test]
async fn test_method_answers_every_handoff_case() {
    for case in handoff_cases() {
        let w = World::new();
        let attempt = AttemptId::generate().unwrap();
        let history = read_history(&w, attempt, &case).await;
        match case.history {
            HistoryAnswer::Counts => assert_eq!(history, Ok(outcome(case.listed)), "{case:?}"),
            HistoryAnswer::DoesNotCount | HistoryAnswer::NotAsked => assert!(
                matches!(history, Err(RailError::Unavailable(_))),
                "{case:?}: {history:?}"
            ),
        }
        let not_asked = case.history == HistoryAnswer::NotAsked;
        assert_eq!(w.rail.handoff_running(attempt), not_asked, "{case:?}");
        assert_eq!(w.lookups(), usize::from(!not_asked), "{case:?}");

        let own = w.rail.handoff_answer(attempt, WALLET);
        assert_eq!(own, case.own_answer.map(answer), "{case:?}");
        if case.call != PayCall::InFlight {
            let others = w.rail.handoff_answer(attempt, OTHER_WALLET);
            assert_eq!(others, None, "{case:?}");
        }

        let calls = w.host.method.paid_for().len();
        let (called, expected) = match case.again {
            PayAgain::Called => (1, None),
            PayAgain::NotCalled(expected) => (0, Some(expected)),
            PayAgain::NotHandedOff => continue,
        };
        let again = w.hand_off(attempt, HandoffKind::Repeat).await;
        assert_eq!(w.host.method.paid_for().len(), calls + called, "{case:?}");
        if let Some(expected) = expected {
            assert_eq!(again.await.unwrap(), answer(expected), "{case:?}");
        }
    }
}
