//! The cases of one handoff that every [`Rail`](super::Rail) over a host's payment method must
//! pass, as plain data, for tests only (feature `test-support`).
//!
//! Such a rail calls the method's own `pay`, which can outlive the SDK's wait for it. What the
//! rail then says of the handoff decides whether the SDK fails the attempt, repeats it or
//! leaves it open, so a wrong word can pay twice (Paykit spec 7.2, "No second execution" and
//! "Failed means definitively not paid"). [`handoff_cases`] lists what it must say. Each rail
//! has a runner that puts it in the situation of every case, with [`payment`] for each call of
//! [`Rail::pay`](super::Rail::pay), and compares the answers.
//!
//! Every case is of a method that declares a history. The rail answers the same on either side
//! of the history's retention: the SDK judges the retention, not the rail. No enum here is
//! `non_exhaustive`, so a new situation or answer fails to compile in every runner until the
//! runner handles it.
//!
//! Left out, as the rules require neither answer and both are safe:
//!
//! - what the history says after a `pay` that answered [`PayAnswer::Paid`] in time, unless it
//!   lists the payment too: the SDK holds the proof and asks no more;
//! - a history that lists [`Listed::Failed`], read while a call ended with no answer of its own
//!   to the handoff ([`PayAnswer::Unavailable`], or the refusal of a repeat);
//! - a handoff in flight that is asked about for an app that didn't make it.

use paykit_lib::{Asset, AttemptId, Decimal};

use super::{PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload, RailPayment};

/// Which handoff of its attempt a call of [`Rail::pay`](super::Rail::pay) is
/// ([`RailPayment::first_handoff`](super::RailPayment::first_handoff)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandoffKind {
    /// The first one.
    First,
    /// A repeat at a resume, after an earlier call that may have paid.
    Repeat,
}

/// What the method's `pay` answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PayAnswer {
    /// [`RailOutcome::Paid`](super::RailOutcome::Paid), with a proof that can be read.
    Paid,
    /// [`RailOutcome::Failed`](super::RailOutcome::Failed).
    Failed,
    /// [`RailOutcome::Pending`](super::RailOutcome::Pending).
    Pending,
    /// [`RailError::Refused`](super::RailError::Refused).
    Refused,
    /// [`RailError::Unavailable`](super::RailError::Unavailable), as which a call that ends with
    /// no answer counts.
    Unavailable,
}

/// Where the method's `pay` call for the handoff stands, and what it answered when.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PayCall {
    /// It hasn't answered, the SDK waits no more, and it counts as in flight.
    InFlight,
    /// It hasn't answered, and runs for so long that it no longer counts as in flight.
    PastFlight,
    /// It answered while the SDK waited, before the history was read.
    AnsweredInTime(PayAnswer),
    /// It answered after the SDK's wait, before the read of the history began.
    AnsweredLate(PayAnswer),
    /// It answered after the SDK's wait, and while the history was being read: the read began
    /// with the call at [`PayCall::PastFlight`], and ended after the answer.
    AnsweredDuringRead(PayAnswer),
}

/// What the method's history gives for the attempt when it is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Listed {
    /// It doesn't list the attempt.
    Nothing,
    /// The attempt failed.
    Failed,
    /// The attempt is pending.
    Pending,
    /// The attempt is paid.
    Paid,
}

/// What [`Rail::payment_by`](super::Rail::payment_by) makes of the history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryAnswer {
    /// It answers what the history lists, [`Listed::Nothing`] as `Ok(None)`.
    Counts,
    /// It answers [`RailError::Unavailable`](super::RailError::Unavailable): what the history
    /// gives may be older than what the call did, or may still do.
    DoesNotCount,
    /// The history isn't to be asked:
    /// [`Rail::handoff_running`](super::Rail::handoff_running) is `true`, which it is in no
    /// other case. A rail that is asked all the same answers as for
    /// [`HistoryAnswer::DoesNotCount`].
    NotAsked,
}

/// Whether the method's `pay` is called when the app that made the handoff hands the attempt
/// off once more, as a repeat, after the history was read, and what
/// [`Rail::pay`](super::Rail::pay) answers where it isn't.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PayAgain {
    /// It is called. Whether to repeat is the SDK's decision: only once the history's retention
    /// is over, and only on an idempotent method that still remembers the key. Within the
    /// history's retention, a history that never listed the attempt makes the SDK fail it
    /// instead.
    Called,
    /// It isn't called, even if the rail is asked to pay, and the rail gives this answer. The SDK
    /// takes it as the method's answer to the attempt, of a repeat too: a
    /// [`PayAnswer::Failed`] here would end an attempt whose first call may still pay or has
    /// paid (Paykit spec 7.2, Failed means definitively not paid).
    NotCalled(PayAnswer),
    /// The SDK never hands the attempt off again, so nothing is required of the rail.
    NotHandedOff,
}

/// One case: a situation of a handoff, and what the rail must answer in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HandoffCase {
    /// Which handoff the call is.
    pub handoff: HandoffKind,
    /// Where the call stands.
    pub call: PayCall,
    /// What the history gives.
    pub listed: Listed,
    /// Expected of [`Rail::handoff_answer`](super::Rail::handoff_answer) once the history was
    /// read; `None` for no answer of its own. It is for the app that made the handoff, as its
    /// `maker`: once the call isn't in flight, any other app gets `None`.
    pub own_answer: Option<PayAnswer>,
    /// Expected of the history.
    pub history: HistoryAnswer,
    /// Expected of a further handoff.
    pub again: PayAgain,
}

/// The payment to hand to [`Rail::pay`](super::Rail::pay) for `attempt`, as the SDK does for
/// `handoff`. All else in it is a fixed test value.
// For tests only, and no input reaches the values below, which are valid.
#[allow(clippy::expect_used)]
pub fn payment(attempt: AttemptId, handoff: HandoffKind) -> RailPayment {
    RailPayment {
        payer: [1; 32],
        payee: [2; 32],
        endpoint_id: PaymentEndpointIdentifier::new("btc-lightning-bolt11").expect("valid"),
        payload: PaymentEndpointPayload::new("lnbc1").expect("valid"),
        amount: PaymentAmount {
            value: Decimal::new("1").expect("valid"),
            asset: Asset::new("btc").expect("valid"),
        },
        idempotency_key: attempt,
        payment_reference: None,
        user_started: true,
        allowance_record_key: None,
        first_handoff: match handoff {
            HandoffKind::First => true,
            HandoffKind::Repeat => false,
        },
    }
}

/// Every case, each once.
pub fn handoff_cases() -> Vec<HandoffCase> {
    let mut cases = Vec::new();
    for rule in RULES {
        for &(handoffs, call) in rule.calls {
            for &handoff in handoffs {
                for &listed in rule.listed {
                    cases.push(HandoffCase {
                        handoff,
                        call,
                        listed,
                        own_answer: rule.own_answer,
                        history: rule.history,
                        again: rule.again,
                    });
                }
            }
        }
    }
    cases
}

/// The cases of each of `calls`, for the handoffs beside it, with each of `listed`.
struct Rule {
    calls: &'static [(&'static [HandoffKind], PayCall)],
    listed: &'static [Listed],
    own_answer: Option<PayAnswer>,
    history: HistoryAnswer,
    again: PayAgain,
}

const FIRST: &[HandoffKind] = &[HandoffKind::First];
const REPEAT: &[HandoffKind] = &[HandoffKind::Repeat];
const EITHER: &[HandoffKind] = &[HandoffKind::First, HandoffKind::Repeat];

const NOTHING: &[Listed] = &[Listed::Nothing];
const FAILED: &[Listed] = &[Listed::Failed];
const NOT_PAID: &[Listed] = &[Listed::Nothing, Listed::Failed];
const MAYBE_PAID: &[Listed] = &[Listed::Pending, Listed::Paid];
const A_RECORD: &[Listed] = &[Listed::Failed, Listed::Pending, Listed::Paid];
const ANYTHING: &[Listed] = &[
    Listed::Nothing,
    Listed::Failed,
    Listed::Pending,
    Listed::Paid,
];

const RULES: &[Rule] = &[
    // The running call is the handoff being made, so its own answer is "pending" and the
    // history isn't asked (`Rail::handoff_running`). An attempt is never carried out a second
    // time beside it (Paykit spec 7.2, No second execution), so a further handoff gets that
    // same "pending": the outcome isn't known, which keeps the attempt open (Paykit spec 7.2,
    // Failed means definitively not paid).
    Rule {
        calls: &[(EITHER, PayCall::InFlight)],
        listed: ANYTHING,
        own_answer: Some(PayAnswer::Pending),
        history: HistoryAnswer::NotAsked,
        again: PayAgain::NotCalled(PayAnswer::Pending),
    },
    // No answer came, so the history is asked. One that lacks the attempt is no word that the
    // payment was never made while the call may still submit it (`Rail::handoff_answer`; Paykit
    // spec 7.2, Failed means definitively not paid). A further handoff is pending for as long as
    // the call runs, as above.
    Rule {
        calls: &[(EITHER, PayCall::PastFlight)],
        listed: NOTHING,
        own_answer: None,
        history: HistoryAnswer::DoesNotCount,
        again: PayAgain::NotCalled(PayAnswer::Pending),
    },
    // Any record the history shows resolves the attempt (Paykit spec 7.2, No second execution),
    // `Failed` too: no money moved, and none will (`RailOutcome::Failed`). It is the history's
    // to give (`Rail::payment_by`): a further handoff is pending while the call runs, as above.
    Rule {
        calls: &[(EITHER, PayCall::PastFlight)],
        listed: A_RECORD,
        own_answer: None,
        history: HistoryAnswer::Counts,
        again: PayAgain::NotCalled(PayAnswer::Pending),
    },
    // `Rail::pay` itself gave the SDK this answer, which the SDK journals: no late answer is
    // left to give. A paid attempt is never paid again (Paykit spec 7.1, No new attempt once
    // paid).
    Rule {
        calls: &[(EITHER, PayCall::AnsweredInTime(PayAnswer::Paid))],
        listed: &[Listed::Paid],
        own_answer: None,
        history: HistoryAnswer::Counts,
        again: PayAgain::NotHandedOff,
    },
    // As above, for a failure, and for the refusal of a first handoff: no payment started
    // (`RailError::Refused`). Each ends the attempt. A resume's recheck still asks the history
    // about a failure, for a payment completed after all (Paykit spec 7.2, What a payment method
    // declares), but not about the refusal, as nothing was submitted. Before a new payment of
    // the same obligation the SDK may ask about either, and one shown paid stops it (Paykit
    // spec 7.1, No new attempt once paid).
    Rule {
        calls: &[
            (EITHER, PayCall::AnsweredInTime(PayAnswer::Failed)),
            (FIRST, PayCall::AnsweredInTime(PayAnswer::Refused)),
        ],
        listed: ANYTHING,
        own_answer: None,
        history: HistoryAnswer::Counts,
        again: PayAgain::NotHandedOff,
    },
    // None of these ends the attempt, in time or late. `Unavailable` is no answer
    // (`Rail::handoff_answer`). `Pending` is the call's answer only while it runs
    // (`Rail::handoff_running`): given after that, it would stand over every later `Failed` of
    // the history. The refusal of a repeat is never given as the method's own answer: it says
    // nothing of the handoff before it, which may have paid (`Rail::handoff_answer`), and the
    // attempt stays as it was before the repeat. So the history decides. Within its retention,
    // one that never listed the attempt means that the payment never started: the SDK writes the
    // attempt failed, and the obligation is free for a new attempt under a new ID, which is a
    // separate payment (`Rail::payment_by` names the exception after a restore). Only past that
    // retention may the SDK repeat the handoff under the same key, on an idempotent method that
    // still remembers the key (Paykit spec 7.2, What a payment method declares).
    Rule {
        calls: &[
            (EITHER, PayCall::AnsweredInTime(PayAnswer::Pending)),
            (EITHER, PayCall::AnsweredInTime(PayAnswer::Unavailable)),
            (EITHER, PayCall::AnsweredLate(PayAnswer::Pending)),
            (EITHER, PayCall::AnsweredLate(PayAnswer::Unavailable)),
            (REPEAT, PayCall::AnsweredInTime(PayAnswer::Refused)),
            (REPEAT, PayCall::AnsweredLate(PayAnswer::Refused)),
        ],
        listed: NOTHING,
        own_answer: None,
        history: HistoryAnswer::Counts,
        again: PayAgain::Called,
    },
    // As above, where the history shows a record: the attempt is resolved from it and never
    // carried out again, idempotent or not (Paykit spec 7.2, No second execution).
    Rule {
        calls: &[
            (EITHER, PayCall::AnsweredInTime(PayAnswer::Pending)),
            (EITHER, PayCall::AnsweredInTime(PayAnswer::Unavailable)),
            (EITHER, PayCall::AnsweredLate(PayAnswer::Pending)),
            (EITHER, PayCall::AnsweredLate(PayAnswer::Unavailable)),
            (REPEAT, PayCall::AnsweredInTime(PayAnswer::Refused)),
            (REPEAT, PayCall::AnsweredLate(PayAnswer::Refused)),
        ],
        listed: A_RECORD,
        own_answer: None,
        history: HistoryAnswer::Counts,
        again: PayAgain::NotHandedOff,
    },
    // A late `Paid` is the method's own answer, and ends the question (`Rail::handoff_answer`).
    // The attempt is paid whatever else shows, so a history without the payment is never
    // evidence against it, and the payment is never made again (Paykit spec 7.1, No new attempt
    // once paid): a further handoff gets the kept `Paid`, with its proof.
    Rule {
        calls: &[
            (EITHER, PayCall::AnsweredLate(PayAnswer::Paid)),
            (EITHER, PayCall::AnsweredDuringRead(PayAnswer::Paid)),
        ],
        listed: NOT_PAID,
        own_answer: Some(PayAnswer::Paid),
        history: HistoryAnswer::DoesNotCount,
        again: PayAgain::NotCalled(PayAnswer::Paid),
    },
    // As above, where the history doesn't speak against the payment.
    Rule {
        calls: &[
            (EITHER, PayCall::AnsweredLate(PayAnswer::Paid)),
            (EITHER, PayCall::AnsweredDuringRead(PayAnswer::Paid)),
        ],
        listed: MAYBE_PAID,
        own_answer: Some(PayAnswer::Paid),
        history: HistoryAnswer::Counts,
        again: PayAgain::NotCalled(PayAnswer::Paid),
    },
    // A late `Failed` is the method's own answer, of a repeat too: it speaks of the attempt, not
    // of the one call. The history is still asked, as a payment completed or running since is
    // the stronger answer (`Rail::handoff_answer`; Paykit spec 7.1, 7.2).
    Rule {
        calls: &[(EITHER, PayCall::AnsweredLate(PayAnswer::Failed))],
        listed: ANYTHING,
        own_answer: Some(PayAnswer::Failed),
        history: HistoryAnswer::Counts,
        again: PayAgain::NotHandedOff,
    },
    // A late refusal of the first handoff says that no payment started, as one in time does
    // (`Rail::handoff_answer`).
    Rule {
        calls: &[(FIRST, PayCall::AnsweredLate(PayAnswer::Refused))],
        listed: ANYTHING,
        own_answer: Some(PayAnswer::Refused),
        history: HistoryAnswer::Counts,
        again: PayAgain::NotHandedOff,
    },
    // The method's own answer, a refusal included, is newer than a read that began before it
    // came: where that read lacks the attempt or shows it failed, it doesn't count, and a later
    // step finds the answer (`Rail::handoff_answer`).
    Rule {
        calls: &[(EITHER, PayCall::AnsweredDuringRead(PayAnswer::Failed))],
        listed: NOT_PAID,
        own_answer: Some(PayAnswer::Failed),
        history: HistoryAnswer::DoesNotCount,
        again: PayAgain::NotHandedOff,
    },
    Rule {
        calls: &[(FIRST, PayCall::AnsweredDuringRead(PayAnswer::Refused))],
        listed: NOT_PAID,
        own_answer: Some(PayAnswer::Refused),
        history: HistoryAnswer::DoesNotCount,
        again: PayAgain::NotHandedOff,
    },
    // As above, where the read shows the payment made or running: the stronger answer stands
    // (`Rail::handoff_answer`).
    Rule {
        calls: &[(EITHER, PayCall::AnsweredDuringRead(PayAnswer::Failed))],
        listed: MAYBE_PAID,
        own_answer: Some(PayAnswer::Failed),
        history: HistoryAnswer::Counts,
        again: PayAgain::NotHandedOff,
    },
    Rule {
        calls: &[(FIRST, PayCall::AnsweredDuringRead(PayAnswer::Refused))],
        listed: MAYBE_PAID,
        own_answer: Some(PayAnswer::Refused),
        history: HistoryAnswer::Counts,
        again: PayAgain::NotHandedOff,
    },
    // The read began while the call could still submit the payment, so its silence is no word
    // that the payment was never made, as beside a call that still runs
    // (`Rail::handoff_answer`). The refusal of a repeat says nothing of the handoff before it
    // either, so it is no answer.
    Rule {
        calls: &[
            (EITHER, PayCall::AnsweredDuringRead(PayAnswer::Pending)),
            (EITHER, PayCall::AnsweredDuringRead(PayAnswer::Unavailable)),
            (REPEAT, PayCall::AnsweredDuringRead(PayAnswer::Refused)),
        ],
        listed: NOTHING,
        own_answer: None,
        history: HistoryAnswer::DoesNotCount,
        again: PayAgain::Called,
    },
    // `Pending` says that the payment runs, and is newer than the failure read: an ambiguous
    // result keeps the attempt open (Paykit spec 7.2, Failed means definitively not paid).
    Rule {
        calls: &[(EITHER, PayCall::AnsweredDuringRead(PayAnswer::Pending))],
        listed: FAILED,
        own_answer: None,
        history: HistoryAnswer::DoesNotCount,
        again: PayAgain::NotHandedOff,
    },
    // A payment shown made or running resolves the attempt, whatever ended meanwhile (Paykit
    // spec 7.2, No second execution).
    Rule {
        calls: &[
            (EITHER, PayCall::AnsweredDuringRead(PayAnswer::Pending)),
            (EITHER, PayCall::AnsweredDuringRead(PayAnswer::Unavailable)),
            (REPEAT, PayCall::AnsweredDuringRead(PayAnswer::Refused)),
        ],
        listed: MAYBE_PAID,
        own_answer: None,
        history: HistoryAnswer::Counts,
        again: PayAgain::NotHandedOff,
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    const ANSWERS: [PayAnswer; 5] = [
        PayAnswer::Paid,
        PayAnswer::Failed,
        PayAnswer::Pending,
        PayAnswer::Refused,
        PayAnswer::Unavailable,
    ];

    /// The situations the module's docs leave out.
    fn left_out(handoff: HandoffKind, call: PayCall, listed: Listed) -> bool {
        match call {
            PayCall::AnsweredInTime(PayAnswer::Paid) => listed != Listed::Paid,
            PayCall::AnsweredDuringRead(PayAnswer::Unavailable) => listed == Listed::Failed,
            PayCall::AnsweredDuringRead(PayAnswer::Refused) => {
                handoff == HandoffKind::Repeat && listed == Listed::Failed
            }
            _ => false,
        }
    }

    #[test]
    fn test_rail_handoff_cases_hold_every_situation_once() {
        let calls = [PayCall::InFlight, PayCall::PastFlight]
            .into_iter()
            .chain(ANSWERS.map(PayCall::AnsweredInTime))
            .chain(ANSWERS.map(PayCall::AnsweredLate))
            .chain(ANSWERS.map(PayCall::AnsweredDuringRead));
        let cases = handoff_cases();
        for call in calls {
            for &handoff in EITHER {
                for &listed in ANYTHING {
                    let held = cases.iter().filter(|case| {
                        (case.handoff, case.call, case.listed) == (handoff, call, listed)
                    });
                    let expected = usize::from(!left_out(handoff, call, listed));
                    assert_eq!(held.count(), expected, "{handoff:?} {call:?} {listed:?}");
                }
            }
        }
    }
}
