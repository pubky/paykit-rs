//! The targets of Paykit spec 14, one row per counted action, and the check of each action
//! measured against its row.
//!
//! A row gives the ceiling the spec sets for the action, in requests and sequential rounds,
//! up to the mark the spec judges it at: when the user sees the result, or, for a payment,
//! when money can move. Each row quotes the spec's words in its doc comment and writes no
//! ceiling the spec doesn't state or directly imply. Where the spec gives the action no
//! countable target, its row says why and holds no ceiling; its observed file still pins
//! what it costs.
//!
//! Where the code costs more than the spec allows today, the row carries a [`KnownGap`]: the
//! cost measured, the extra calls, and the issue that tracks it, when one does. The check
//! fails both ways:
//!
//! - an action above its ceiling with no known gap, or above the cost its known gap
//!   records: a change made it slower than the spec allows, or slower than it was;
//! - an action with a known gap that now meets its ceiling, or costs less than recorded:
//!   the gap closed or shrank, and its entry is updated or removed in the same pull request.
//!
//! So this table changes only when the spec changes or a gap closes, never to let a slower
//! action pass.

use std::fmt;

/// The mark an action's cost is read at (see request_counts.rs, "Marks").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Upto {
    /// `user_sees_result`: the call returns, or, for a payment, the rail's `pay` returns.
    UserSeesResult,
    /// `money_can_move`: the rail's `pay` is entered ("tapping Pay until money can move",
    /// Paykit spec 14).
    MoneyCanMove,
}

impl Upto {
    /// The mark's name in the observed files.
    fn mark(self) -> &'static str {
        match self {
            Upto::UserSeesResult => "user_sees_result",
            Upto::MoneyCanMove => "money_can_move",
        }
    }
}

/// What an action costs up to a mark: its requests, and the sequential rounds they took.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cost {
    pub requests: u64,
    pub rounds: u64,
}

impl Cost {
    /// Whether this cost is above `ceiling` in requests or in rounds.
    fn above(self, ceiling: Cost) -> bool {
        self.requests > ceiling.requests || self.rounds > ceiling.rounds
    }
}

impl fmt::Display for Cost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} requests in {} rounds", self.requests, self.rounds)
    }
}

/// A gap the code has today between an action's cost and its spec ceiling.
#[derive(Clone, Copy, Debug)]
pub struct KnownGap {
    /// The cost measured, exactly: the check fails when the action costs more or less.
    pub measured: Cost,
    /// The calls the action makes beyond the spec's, in one sentence.
    pub reason: &'static str,
    /// The issue that tracks closing the gap, when one does.
    pub tracking: Option<&'static str>,
}

/// What the spec sets for one action.
#[derive(Clone, Copy, Debug)]
pub enum Target {
    /// The spec gives the action no countable target, for the reason given.
    None { why: &'static str },
    /// At most `ceiling` up to the mark `upto`.
    Ceiling {
        upto: Upto,
        ceiling: Cost,
        known_gap: Option<KnownGap>,
    },
}

/// One counted action's row: its observed file's name, the spec section it is judged by,
/// and the target.
#[derive(Clone, Copy, Debug)]
pub struct Row {
    pub action: &'static str,
    pub cite: &'static str,
    pub target: Target,
}

/// The issue that tracks the extra requests of a warm payment.
const PAY_PATH_ISSUE: &str = "pubky/paykit-rs#773";

/// The ceiling of a send to a peer whose directory is cached ([`SEND_REQUEST_WARM`]).
const WARM_SEND: Cost = Cost {
    requests: 2,
    rounds: 1,
};

/// The ceiling of a payment until money can move, its copies fresh ([`PAY_REQUEST_WARM`]).
const WARM_PAY: Cost = Cost {
    requests: 3,
    rounds: 2,
};

/// What a warm payment costs today until money can move, and why.
const WARM_PAY_GAP: KnownGap = KnownGap {
    measured: Cost {
        requests: 6,
        rounds: 6,
    },
    reason: "the own `identity.json` read takes a round of its own instead of running beside \
             the claim read, and the request record is read once before the `attempt` batch \
             and twice after it (`GET records`)",
    tracking: Some(PAY_PATH_ISSUE),
};

/// "Send a message other than a newly constructed Private Payment List | 1 round trip: the
/// append to the recipient's inbox and the shared record write at the sender's own Dispatch,
/// in parallel" (Paykit spec 14).
const SEND_REQUEST_WARM: Row = Row {
    action: "send_request_warm",
    cite: "Paykit spec 14, Send a message",
    target: Target::Ceiling {
        upto: Upto::UserSeesResult,
        ceiling: WARM_SEND,
        known_gap: Some(KnownGap {
            measured: Cost {
                requests: 2,
                rounds: 2,
            },
            reason: "the shop writes its own shared record (`POST ops`) and only then appends \
                     to the payer's inbox, one round after the other instead of in parallel",
            tracking: None,
        }),
    },
};

/// "A first message to a new counterparty adds one round for the directory read, made in
/// parallel with delivering the sender's `identity.json` and writing its reply grant", and
/// "A first message to a new counterparty also reads its directory, writes its reply grant
/// and may deliver the sender's `identity.json`, in one parallel round before the append"
/// (Paykit spec 14). That is 2 rounds, and 5 Dispatch requests: the append, the own record
/// write, the directory read, the reply grant write and the delivery of `identity.json`.
/// Section 14 also allows "fetching a counterparty's `identity.json` [...] to route
/// messages", a Homeserver call outside the critical path: 6 requests.
const SEND_REQUEST_FIRST_CONTACT: Row = Row {
    action: "send_request_first_contact",
    cite: "Paykit spec 14, Send a message and the design rule",
    target: Target::Ceiling {
        upto: Upto::UserSeesResult,
        ceiling: Cost {
            requests: 6,
            rounds: 2,
        },
        known_gap: Some(KnownGap {
            measured: Cost {
                requests: 5,
                rounds: 5,
            },
            reason: "the own record write, the payer's `identity.json` read, the reply grant \
                     write (`PUT peers`), the directory read and the append each take a round \
                     of their own, where the spec runs the directory read beside the reply \
                     grant write and the own write beside the append",
            tracking: None,
        }),
    },
};

/// The spec's first-contact target counts a message the recipient admits: "A first message
/// to a new counterparty adds one round for the directory read" (Paykit spec 14).
const SEND_REQUEST_FIRST_CONTACT_UNADMITTED: Row = Row {
    action: "send_request_first_contact_unadmitted",
    cite: "Paykit spec 14, Send a message",
    target: Target::None {
        why: "the spec sets no target for a first message the recipient has not admitted, \
              which waits for admission",
    },
};

/// "Receive a message | Delivered on the open long-poll; the shared record batch makes it
/// durable in 1 round trip" (Paykit spec 14): the message comes on the long-poll, which
/// Section 14 reports apart ("delivery on the open long-poll [is] reported separately"),
/// and the batch is 1 request in 1 round.
const RECEIVE_WARM: Row = Row {
    action: "receive_warm",
    cite: "Paykit spec 14, Receive a message",
    target: Target::Ceiling {
        upto: Upto::UserSeesResult,
        ceiling: Cost {
            requests: 1,
            rounds: 1,
        },
        known_gap: Some(KnownGap {
            measured: Cost {
                requests: 2,
                rounds: 2,
            },
            reason: "the receive reads the feed again (`GET feed`) before its shared record \
                     batch, instead of taking the message from the long-poll answer that woke \
                     it",
            tracking: None,
        }),
    },
};

/// "the shared record batch makes it durable in 1 round trip" (Paykit spec 14, Receive a
/// message), plus "fetching a counterparty's `identity.json` in the background when an event
/// names it [...] to check the apps it hears from" (Paykit spec 14, Homeserver calls outside
/// the critical path): 2 requests in 1 round.
const RECEIVE_FIRST_FROM_NEW_SENDER: Row = Row {
    action: "receive_first_from_new_sender",
    cite: "Paykit spec 14, Receive a message",
    target: Target::Ceiling {
        upto: Upto::UserSeesResult,
        ceiling: Cost {
            requests: 2,
            rounds: 1,
        },
        known_gap: Some(KnownGap {
            measured: Cost {
                requests: 3,
                rounds: 3,
            },
            reason: "besides reading the feed again, the wallet reads the seller's \
                     `identity.json` from its Homeserver in a round of its own before the \
                     batch, not in the background",
            tracking: None,
        }),
    },
};

/// The receive target counts a message received: "Receive a message | Delivered on the open
/// long-poll" (Paykit spec 14).
const RECEIVE_NOTHING_WAITING: Row = Row {
    action: "receive_nothing_waiting",
    cite: "Paykit spec 14, Receive a message",
    target: Target::None {
        why: "the spec sets no target for a read that finds no message",
    },
};

/// "Pay a request | Read the claim and write the conditional `attempt` batch [...], with the
/// payer's own `identity.json` revalidated in parallel as in Section 7.2. Count the payment
/// checks below before money moves" (Paykit spec 14). The claim read and the batch
/// conditioned on it are 2 rounds, and the revalidation beside them a third request. A
/// payment the user starts reads the deny list only "when its copy is missing or too old"
/// (Paykit spec 14, Payment checks), and this one is fresh: 3 requests in 2 rounds.
const PAY_REQUEST_WARM: Row = Row {
    action: "pay_request_warm",
    cite: "Paykit spec 14, Pay a request",
    target: Target::Ceiling {
        upto: Upto::MoneyCanMove,
        ceiling: WARM_PAY,
        known_gap: Some(WARM_PAY_GAP),
    },
};

/// The warm payment's target ("Pay a request", Paykit spec 14), plus "fetching a
/// counterparty's `identity.json` [...] to check the apps it [...] pays to", a Homeserver
/// call outside the critical path (Paykit spec 14): 4 requests in 2 rounds. The spec asks a
/// payer to compare the payee's Dispatch's copy only for a public endpoint (Paykit spec 7.2).
const PAY_REQUEST_FIRST_PAYEE: Row = Row {
    action: "pay_request_first_payee",
    cite: "Paykit spec 14, Pay a request",
    target: Target::Ceiling {
        upto: Upto::MoneyCanMove,
        ceiling: Cost {
            requests: 4,
            rounds: 2,
        },
        known_gap: Some(KnownGap {
            measured: Cost {
                requests: 8,
                rounds: 7,
            },
            reason: "beyond the warm payment's extra rounds, the seller's `identity.json` read \
                     and the seller's Dispatch's copy of it (`GET identity`) come before the \
                     `attempt`, one round after the other",
            tracking: None,
        }),
    },
};

/// The warm payment's target ("Pay a request", Paykit spec 14), plus the deny list read
/// "when its copy is missing or too old" (Paykit spec 14, Payment checks; 10 minutes, Paykit
/// spec 8.1), counted as a round of its own, and the fetch of the payee's `identity.json`
/// "when a copy it doesn't watch is more than 10 minutes old", outside the critical path
/// (Paykit spec 14): 5 requests in 3 rounds.
const PAY_REQUEST_STALE_PAYEE: Row = Row {
    action: "pay_request_stale_payee",
    cite: "Paykit spec 14, Pay a request and Payment checks",
    target: Target::Ceiling {
        upto: Upto::MoneyCanMove,
        ceiling: Cost {
            requests: 5,
            rounds: 3,
        },
        known_gap: Some(KnownGap {
            measured: Cost {
                requests: 9,
                rounds: 8,
            },
            reason: "beyond the warm payment's extra rounds, the deny list read (`GET allow`) \
                     and the seller's `identity.json` reads from its Homeserver and its \
                     Dispatch each take a round of their own before the `attempt`",
            tracking: None,
        }),
    },
};

/// "Latency is judged on a stated network profile for the user's own actions: [...] a first
/// contact and a cold start" (Paykit spec 14; Paykit spec 18): a cold start has no count.
const LOAD_FRESH_HANDLE: Row = Row {
    action: "load_fresh_handle",
    cite: "Paykit spec 14, 18",
    target: Target::None {
        why: "the spec names a cold start among the actions judged for latency but sets it no \
              count of requests or rounds",
    },
};

/// "Idle | Foreground: one long-poll every ~25 s" (Paykit spec 14).
const IDLE_FOREGROUND_10_MINUTES: Row = Row {
    action: "idle_foreground_10_minutes",
    cite: "Paykit spec 14, Idle",
    target: Target::None {
        why: "the spec gives an approximate rate, one long-poll every ~25 s, not a ceiling",
    },
};

/// The warm send's target ("Send a message", Paykit spec 14), plus "fetching a
/// counterparty's `identity.json` in the background [...] when a copy it doesn't watch is
/// more than 10 minutes old, to route messages" (Paykit spec 14, Homeserver calls outside the
/// critical path): 3 requests in 1 round.
const SEND_REQUEST_STALE_PEER_IDENTITY: Row = Row {
    action: "send_request_stale_peer_identity",
    cite: "Paykit spec 14, Send a message",
    target: Target::Ceiling {
        upto: Upto::UserSeesResult,
        ceiling: Cost {
            requests: 3,
            rounds: 1,
        },
        known_gap: Some(KnownGap {
            measured: Cost {
                requests: 3,
                rounds: 3,
            },
            reason: "the payer's `identity.json` read runs between the own record write and \
                     the append, each in a round of its own, instead of in the background",
            tracking: None,
        }),
    },
};

/// The warm send's target: "Send a message [...] | 1 round trip: the append to the
/// recipient's inbox and the shared record write at the sender's own Dispatch, in parallel"
/// (Paykit spec 14). Section 14's design rule lists no read of the lists among the calls a
/// send may add.
const SEND_REQUEST_STALE_LISTS: Row = Row {
    action: "send_request_stale_lists",
    cite: "Paykit spec 14, Send a message and the design rule",
    target: Target::Ceiling {
        upto: Upto::UserSeesResult,
        ceiling: WARM_SEND,
        known_gap: Some(KnownGap {
            measured: Cost {
                requests: 3,
                rounds: 3,
            },
            reason: "the shop reads its lists (`GET allow`) before its own record write, a \
                     call the design rule doesn't list for a send, and the own write and the \
                     append go one round after the other",
            tracking: None,
        }),
    },
};

/// "Receive key rotation | [...] A sender whose cached directory predates the rotation pays
/// one extra round (`stale_key`), unless it refreshed the directory in the background", and
/// the design rule allows "one re-send when the counterparty's inbox answers `stale_key`
/// because a recipient app has just replaced its receive key" (Paykit spec 14): the warm
/// send's target plus one request and one round, 3 requests in 2 rounds.
const SEND_REQUEST_AFTER_KEY_ROTATION: Row = Row {
    action: "send_request_after_key_rotation",
    cite: "Paykit spec 14, Receive key rotation",
    target: Target::Ceiling {
        upto: Upto::UserSeesResult,
        ceiling: Cost {
            requests: 3,
            rounds: 2,
        },
        known_gap: Some(KnownGap {
            measured: Cost {
                requests: 3,
                rounds: 3,
            },
            reason: "the own record write and the first append go one round after the other, \
                     as in the warm send, before the append sealed again",
            tracking: None,
        }),
    },
};

/// The receive target, "the shared record batch makes it durable in 1 round trip", plus
/// "fetching a counterparty's `identity.json` in the background when an event names it, or
/// when a copy it doesn't watch is more than 10 minutes old, [...] to check the apps it hears
/// from" (Paykit spec 14): 2 requests in 1 round.
const RECEIVE_STALE_PEER_IDENTITY: Row = Row {
    action: "receive_stale_peer_identity",
    cite: "Paykit spec 14, Receive a message",
    target: Target::Ceiling {
        upto: Upto::UserSeesResult,
        ceiling: Cost {
            requests: 2,
            rounds: 1,
        },
        known_gap: Some(KnownGap {
            measured: Cost {
                requests: 3,
                rounds: 3,
            },
            reason: "besides reading the feed again, the wallet reads the seller's \
                     `identity.json` from its Homeserver in a round of its own before the \
                     batch, not in the background",
            tracking: None,
        }),
    },
};

/// "Receive a message | Delivered on the open long-poll; the shared record batch makes it
/// durable in 1 round trip" (Paykit spec 14). Section 14's design rule lists no read of the
/// lists among the calls an action may add.
const RECEIVE_STALE_LISTS: Row = Row {
    action: "receive_stale_lists",
    cite: "Paykit spec 14, Receive a message and the design rule",
    target: Target::Ceiling {
        upto: Upto::UserSeesResult,
        ceiling: Cost {
            requests: 1,
            rounds: 1,
        },
        known_gap: Some(KnownGap {
            measured: Cost {
                requests: 4,
                rounds: 4,
            },
            reason: "before the batch, the wallet reads its lists twice (`GET allow`) and the \
                     feed again, each in a round of its own",
            tracking: None,
        }),
    },
};

/// The warm payment's target ("Pay a request", Paykit spec 14), plus the seller's
/// `identity.json` fetched "when a copy it doesn't watch is more than 10 minutes old", a
/// Homeserver call outside the critical path (Paykit spec 14): 4 requests in 2 rounds.
const PAY_REQUEST_STALE_PEER_IDENTITY: Row = Row {
    action: "pay_request_stale_peer_identity",
    cite: "Paykit spec 14, Pay a request",
    target: Target::Ceiling {
        upto: Upto::MoneyCanMove,
        ceiling: Cost {
            requests: 4,
            rounds: 2,
        },
        known_gap: Some(KnownGap {
            measured: Cost {
                requests: 8,
                rounds: 7,
            },
            reason: "beyond the warm payment's extra rounds, the seller's `identity.json` read \
                     and the seller's Dispatch's copy of it (`GET identity`) come before the \
                     `attempt`, one round after the other",
            tracking: None,
        }),
    },
};

/// The warm payment's target ("Pay a request", Paykit spec 14), plus "read the deny list
/// from the payer's Dispatch when its copy is missing or too old under Section 8.1" (Paykit
/// spec 14, Payment checks), counted as a round of its own: 4 requests in 3 rounds. The extra
/// calls beyond that are the warm payment's.
const PAY_REQUEST_STALE_LISTS: Row = Row {
    action: "pay_request_stale_lists",
    cite: "Paykit spec 14, Pay a request and Payment checks",
    target: Target::Ceiling {
        upto: Upto::MoneyCanMove,
        ceiling: Cost {
            requests: 4,
            rounds: 3,
        },
        known_gap: Some(KnownGap {
            measured: Cost {
                requests: 7,
                rounds: 7,
            },
            reason: WARM_PAY_GAP.reason,
            tracking: Some(PAY_PATH_ISSUE),
        }),
    },
};

/// The warm payment's target ("Pay a request", Paykit spec 14). The rotation costs the
/// acceptance and the proof an extra round (Paykit spec 14, Receive key rotation), and
/// both go after money moves: "The acceptance, `done`, the record update and the proof
/// follow in the background" (Paykit spec 14, Pay a request).
const PAY_REQUEST_AFTER_KEY_ROTATION: Row = Row {
    action: "pay_request_after_key_rotation",
    cite: "Paykit spec 14, Pay a request and Receive key rotation",
    target: Target::Ceiling {
        upto: Upto::MoneyCanMove,
        ceiling: WARM_PAY,
        known_gap: Some(WARM_PAY_GAP),
    },
};

/// Every counted action's row.
pub const TARGETS: &[Row] = &[
    SEND_REQUEST_WARM,
    SEND_REQUEST_FIRST_CONTACT,
    SEND_REQUEST_FIRST_CONTACT_UNADMITTED,
    RECEIVE_WARM,
    RECEIVE_FIRST_FROM_NEW_SENDER,
    RECEIVE_NOTHING_WAITING,
    PAY_REQUEST_WARM,
    PAY_REQUEST_FIRST_PAYEE,
    PAY_REQUEST_STALE_PAYEE,
    LOAD_FRESH_HANDLE,
    IDLE_FOREGROUND_10_MINUTES,
    SEND_REQUEST_STALE_PEER_IDENTITY,
    SEND_REQUEST_STALE_LISTS,
    SEND_REQUEST_AFTER_KEY_ROTATION,
    RECEIVE_STALE_PEER_IDENTITY,
    RECEIVE_STALE_LISTS,
    PAY_REQUEST_STALE_PEER_IDENTITY,
    PAY_REQUEST_STALE_LISTS,
    PAY_REQUEST_AFTER_KEY_ROTATION,
];

/// Check `text`, an action's observed text as this run measured it, against the row of
/// `action`.
pub fn check(action: &str, text: &str) -> Result<(), String> {
    let row = TARGETS
        .iter()
        .find(|row| row.action == action)
        .ok_or_else(|| {
            format!(
                "{action} has no row in the targets table (request_counts/targets.rs): add \
                 one with its Paykit spec 14 target, or say that the spec gives it none"
            )
        })?;
    let Target::Ceiling { upto, .. } = row.target else {
        return Ok(());
    };
    let cost = cost_at(text, upto)
        .ok_or_else(|| format!("{action}: the text has no `{}` mark", upto.mark()))?;
    judge(row, cost)
}

/// The cost up to `upto` in an observed text: its mark's line,
/// `  <mark>: <ms> ms, rounds <rounds>, requests <requests>`.
fn cost_at(text: &str, upto: Upto) -> Option<Cost> {
    let prefix = format!("  {}: ", upto.mark());
    let line = text.lines().find_map(|line| line.strip_prefix(&prefix))?;
    let (_, counts) = line.split_once(" ms, rounds ")?;
    let (rounds, requests) = counts.split_once(", requests ")?;
    Some(Cost {
        requests: requests.parse().ok()?,
        rounds: rounds.parse().ok()?,
    })
}

/// Judge `measured` against `row`'s target.
fn judge(row: &Row, measured: Cost) -> Result<(), String> {
    let Target::Ceiling {
        upto,
        ceiling,
        known_gap,
    } = row.target
    else {
        return Ok(());
    };
    let (action, cite, mark) = (row.action, row.cite, upto.mark());
    let Some(gap) = known_gap else {
        if measured.above(ceiling) {
            return Err(format!(
                "{action} costs {measured} up to {mark}, above the spec ceiling of {ceiling} \
                 ({cite}). Fix the code that added the cost: the targets change only when \
                 the spec changes or a gap closes."
            ));
        }
        return Ok(());
    };
    let tracked = gap
        .tracking
        .map_or_else(String::new, |issue| format!(", tracked in {issue}"));
    if measured.above(gap.measured) {
        return Err(format!(
            "this change makes a known gap worse: {action} costs {measured} up to {mark}, \
             above the {} its known_gap records ({}{tracked}) and the spec ceiling of \
             {ceiling} ({cite}). Fix the code that added the cost.",
            gap.measured, gap.reason
        ));
    }
    if measured != gap.measured {
        return Err(format!(
            "the gap closed or shrank: {action} costs {measured} up to {mark}, against the {} \
             its known_gap records{tracked} and the spec ceiling of {ceiling} ({cite}). \
             Update or remove the known_gap entry in the same pull request.",
            gap.measured
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn cost(requests: u64, rounds: u64) -> Cost {
        Cost { requests, rounds }
    }

    const fn row(ceiling: Cost, known_gap: Option<KnownGap>) -> Row {
        Row {
            action: "pay",
            cite: "Paykit spec 14, Pay a request",
            target: Target::Ceiling {
                upto: Upto::MoneyCanMove,
                ceiling,
                known_gap,
            },
        }
    }

    const fn gap(measured: Cost) -> Option<KnownGap> {
        Some(KnownGap {
            measured,
            reason: "an extra read",
            tracking: None,
        })
    }

    #[test]
    fn test_request_counts_targets_accept_an_action_within_its_ceiling() {
        assert_eq!(judge(&row(cost(3, 2), None), cost(3, 2)), Ok(()));
        assert_eq!(judge(&row(cost(3, 2), None), cost(2, 1)), Ok(()));
    }

    #[test]
    fn test_request_counts_targets_refuse_an_action_above_its_ceiling_without_a_gap() {
        for measured in [cost(4, 2), cost(3, 3)] {
            let error = judge(&row(cost(3, 2), None), measured).expect_err("passed");
            assert!(
                error.contains("above the spec ceiling of 3 requests in 2 rounds"),
                "{error}"
            );
            assert!(error.contains("(Paykit spec 14, Pay a request)"), "{error}");
        }
    }

    #[test]
    fn test_request_counts_targets_accept_an_action_at_its_known_gap() {
        assert_eq!(judge(&row(cost(3, 2), gap(cost(6, 6))), cost(6, 6)), Ok(()));
    }

    #[test]
    fn test_request_counts_targets_refuse_a_known_gap_made_worse() {
        // One more request, or one more round, or fewer requests in more rounds.
        for measured in [cost(7, 6), cost(6, 7), cost(5, 7)] {
            let error = judge(&row(cost(3, 2), gap(cost(6, 6))), measured).expect_err("passed");
            assert!(
                error.starts_with("this change makes a known gap worse"),
                "{error}"
            );
            assert!(error.contains("an extra read"), "{error}");
        }
    }

    #[test]
    fn test_request_counts_targets_refuse_a_known_gap_that_shrank() {
        for measured in [cost(5, 6), cost(6, 5)] {
            let error = judge(&row(cost(3, 2), gap(cost(6, 6))), measured).expect_err("passed");
            assert!(error.starts_with("the gap closed or shrank"), "{error}");
            assert!(
                error.contains("Update or remove the known_gap entry in the same pull request"),
                "{error}"
            );
        }
    }

    #[test]
    fn test_request_counts_targets_refuse_a_known_gap_that_closed() {
        let error = judge(&row(cost(3, 2), gap(cost(6, 6))), cost(3, 2)).expect_err("passed");
        assert!(error.starts_with("the gap closed or shrank"), "{error}");
    }

    #[test]
    fn test_request_counts_targets_read_the_cost_at_a_mark() {
        let text = "marks\n  start: 0 ms, rounds 0, requests 0\n  \
                    money_can_move: 480 ms, rounds 6, requests 6\n  \
                    user_sees_result: 560 ms, rounds 7, requests 8\n";
        assert_eq!(cost_at(text, Upto::MoneyCanMove), Some(cost(6, 6)));
        assert_eq!(cost_at(text, Upto::UserSeesResult), Some(cost(8, 7)));
        assert_eq!(cost_at("marks\n", Upto::MoneyCanMove), None);
    }

    #[test]
    fn test_request_counts_targets_refuse_an_action_without_a_row() {
        let error = check("not_counted", "").expect_err("an action without a row passed");
        assert!(error.contains("has no row in the targets table"), "{error}");
        // An action whose spec target is none is never judged.
        assert_eq!(check("receive_nothing_waiting", ""), Ok(()));
    }

    #[test]
    fn test_request_counts_targets_rows_are_consistent() {
        for (at, row) in TARGETS.iter().enumerate() {
            assert!(
                TARGETS[..at].iter().all(|other| other.action != row.action),
                "{} has two rows",
                row.action
            );
            assert!(
                crate::observed::shared_path(row.action).is_file(),
                "{} has no observed file",
                row.action
            );
            assert!(row.cite.starts_with("Paykit spec "), "{}", row.action);
            match row.target {
                Target::None { why } => assert!(!why.is_empty(), "{}", row.action),
                // A known gap is only for an action above its ceiling, so the check that
                // the measured cost equals the gap also keeps it above the ceiling.
                Target::Ceiling {
                    ceiling,
                    known_gap: Some(gap),
                    ..
                } => assert!(gap.measured.above(ceiling), "{}", row.action),
                Target::Ceiling { .. } => {}
            }
        }
    }
}
