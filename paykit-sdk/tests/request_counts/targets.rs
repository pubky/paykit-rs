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
//! - an action above its ceiling with no known gap; or one with a known gap that costs more
//!   than recorded and less on neither requests nor rounds; or, on requests or on rounds,
//!   above both the cost its known gap records and its ceiling: a change made it slower than
//!   the spec allows, or slower than it was;
//! - an action with a known gap that now meets its ceiling, or costs less than recorded on
//!   at least one axis, with an axis that grew staying within its ceiling: the gap closed or
//!   shrank, and its entry is updated or removed in the same pull request.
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
    pub fn mark(self) -> &'static str {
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

/// The own Dispatch's answer to the addition is all the call waits for. The look-up of the
/// contact and the append of the `resend_request` follow it (Paykit spec 9).
const ADD_CONTACT: Row = Row {
    action: "add_contact",
    cite: "Paykit spec 9, A newly added contact",
    target: Target::None {
        why: "the spec sets no target for adding a contact, which waits for the own Dispatch \
              only",
    },
};

/// Nothing of a contact the own Dispatch admits already was refused, so nobody is asked.
const ADD_CONTACT_ADMITTED: Row = Row {
    action: "add_contact_admitted",
    cite: "Paykit spec 9, A newly added contact",
    target: Target::None {
        why: "the spec sets no target for adding a contact: one request to the own Dispatch",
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
        known_gap: None,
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
                requests: 5,
                rounds: 3,
            },
            reason: "the seller's `identity.json` is read in a round of its own before the \
                     `attempt`, and its Dispatch's copy (`GET identity`) is asked for beside \
                     the `attempt`",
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
                requests: 6,
                rounds: 4,
            },
            reason: "the seller's `identity.json` is read in a round of its own before the \
                     `attempt`, and its Dispatch's copy (`GET identity`) is asked for beside \
                     the `attempt`",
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
            reason: "the shop reads its lists (`GET allow`) after its own record write, a \
                     call the design rule doesn't list for a send, and the own write, that \
                     read and the append go one round after the other",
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
                requests: 3,
                rounds: 3,
            },
            reason: "before the batch, the wallet reads its lists (`GET allow`) and the feed \
                     again, each in a round of its own",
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
                requests: 5,
                rounds: 3,
            },
            reason: "the seller's `identity.json` is read in a round of its own before the \
                     `attempt`, and its Dispatch's copy (`GET identity`) is asked for beside \
                     the `attempt`",
            tracking: None,
        }),
    },
};

/// The warm payment's target ("Pay a request", Paykit spec 14), plus "read the deny list
/// from the payer's Dispatch when its copy is missing or too old under Section 8.1" (Paykit
/// spec 14, Payment checks), counted as a round of its own: 4 requests in 3 rounds.
const PAY_REQUEST_STALE_LISTS: Row = Row {
    action: "pay_request_stale_lists",
    cite: "Paykit spec 14, Pay a request and Payment checks",
    target: Target::Ceiling {
        upto: Upto::MoneyCanMove,
        ceiling: Cost {
            requests: 4,
            rounds: 3,
        },
        known_gap: None,
    },
};

/// No money can move: the payment asks the payee for a list and waits for it (Paykit spec 8.4,
/// "No usable list").
const PAY_REQUEST_WITHOUT_LIST_STALE_PAYEE: Row = Row {
    action: "pay_request_without_list_stale_payee",
    cite: "Paykit spec 8.4, No usable list",
    target: Target::None {
        why: "the spec sets no target for a payment that finds no list to pay from, which asks \
              the payee for one",
    },
};

const PAY_REQUEST_WITHOUT_LIST_FIRST_PAYEE: Row = Row {
    action: "pay_request_without_list_first_payee",
    ..PAY_REQUEST_WITHOUT_LIST_STALE_PAYEE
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
        known_gap: None,
    },
};

/// Section 14's table has no row for publishing public Payment Endpoints. Its design rule
/// allows "at most one call to each Pubky Dispatch involved" and lists the only other calls
/// allowed, but the app record this action exists to write goes to the Homeserver (Paykit
/// spec 4), a call that list doesn't name.
const SET_PUBLIC_ENDPOINTS: Row = Row {
    action: "set_public_endpoints",
    cite: "Paykit spec 14, design rule",
    target: Target::None {
        why: "Section 14 has no row for publishing public endpoints, and its design rule \
              doesn't list the Homeserver write of the app record they are published in",
    },
};

/// "Paying a public endpoint. Measure the lookup under Section 7.2, Check the destination.
/// In every sample, verify that the lookup answered before handoff [...]. Compare the
/// number of sequential requests before handoff with and without the public-service
/// lookup" (Paykit spec 14). The scenario checks that the lookup answered before handoff,
/// that it was sent before handoff beside a read of the payee's Homeserver, in no round of
/// its own, and that this action's rounds until money can move are no more than those of
/// [`PAY_PUBLIC_ENDPOINT_WITHOUT_LOOKUP`], where the lookup is sent and fails in the same
/// place: its answer adds no sequential request. A payment without a request "follows
/// Section 8.4" (Paykit spec 14, Payment checks), and no row gives it a count.
const PAY_PUBLIC_ENDPOINT: Row = Row {
    action: "pay_public_endpoint",
    cite: "Paykit spec 14, Paying a public endpoint",
    target: Target::None {
        why: "the spec asks to measure the lookup and to compare the sequential requests \
              before handoff with and without it, and sets no ceiling",
    },
};

/// The comparison of [`PAY_PUBLIC_ENDPOINT`], without the public-service lookup's answer:
/// the payee's Dispatch can't be reached, and the user confirms the Homeserver's copy
/// (Dispatch spec 4.3).
const PAY_PUBLIC_ENDPOINT_WITHOUT_LOOKUP: Row = Row {
    action: "pay_public_endpoint_without_lookup",
    cite: "Paykit spec 14, Paying a public endpoint",
    target: Target::None {
        why: "the comparison the spec asks for, without the lookup's answer; it sets no \
              ceiling",
    },
};

/// "A payment without a request skips the floor read and follows Section 8.4, including
/// its public-endpoint exception when the payer's Dispatch is unavailable" (Paykit spec 14,
/// Payment checks).
const PAY_PUBLIC_ENDPOINT_DISPATCH_UNREACHABLE: Row = Row {
    action: "pay_public_endpoint_dispatch_unreachable",
    cite: "Paykit spec 14, Payment checks",
    target: Target::None {
        why: "the spec sends a payment while the payer's Dispatch is unavailable to Section \
              8.4's public-endpoint exception and sets it no count",
    },
};

/// Recording the attempt after the payer's Dispatch comes back is the payer's follow-up:
/// "Background processing, such as the payer's follow-ups after paying, [...] [is]
/// reported separately" (Paykit spec 14).
const RECORD_PUBLIC_PAYMENT_LATE: Row = Row {
    action: "record_public_payment_late",
    cite: "Paykit spec 14",
    target: Target::None {
        why: "background processing, such as the payer's follow-ups after paying, is \
              reported separately, with no count",
    },
};

/// Section 14's table has no row for reading a payee's public endpoints. Its design rule
/// allows "at most one call to each Pubky Dispatch involved" and says "The only other calls
/// allowed are the background and parallel Homeserver calls listed in Section 14", and that
/// list doesn't name the reads of the payee's `identity.json` and of each of its app records
/// (Paykit spec 4). This action makes the reads of the records together, after the first.
const READ_PUBLIC_ENDPOINTS: Row = Row {
    action: "read_public_endpoints",
    cite: "Paykit spec 14, design rule",
    target: Target::None {
        why: "Section 14 has no row for reading a payee's public endpoints, and its design \
              rule doesn't list the Homeserver reads of the payee's identity.json \
              and of each of its app records",
    },
};

/// [`PAY_PUBLIC_ENDPOINT`] to a payee with several apps, right after
/// [`READ_PUBLIC_ENDPOINTS`]. "Paying a public endpoint" asks to measure the lookup and to
/// compare the sequential requests before handoff with and without it, and sets no ceiling
/// (Paykit spec 14). Its design rule says "The only other calls allowed are the background
/// and parallel Homeserver calls listed in Section 14", and that list doesn't name the reads
/// of each of the payee's app records before handoff, which this action makes together.
const PAY_PUBLIC_ENDPOINT_SEVERAL_APPS: Row = Row {
    action: "pay_public_endpoint_several_apps",
    cite: "Paykit spec 14, design rule; Paying a public endpoint",
    target: Target::None {
        why: "the spec sets a public payment no ceiling, and its design rule doesn't list \
              the Homeserver reads of each of the payee's app records before \
              handoff",
    },
};

/// "Reserve and publish a Private Payment List | A read of the own counter record, then
/// one batch with the conditional counter write and the signed list, then the recipient's
/// delivery calls" (Paykit spec 14). To a recipient the shop has sent to before, the
/// delivery is the append: 3 requests, one after the other.
const PUBLISH_LIST_TO: Row = Row {
    action: "publish_list_to",
    cite: "Paykit spec 14, Reserve and publish a Private Payment List",
    target: Target::Ceiling {
        upto: Upto::UserSeesResult,
        ceiling: Cost {
            requests: 3,
            rounds: 3,
        },
        known_gap: Some(KnownGap {
            measured: Cost {
                requests: 4,
                rounds: 4,
            },
            reason: "the shop first reads its own `identity.json` from its Homeserver, in a \
                     round of its own, a call the row doesn't list",
            tracking: None,
        }),
    },
};

/// The design rule names only the acceptance of an Allowance among its actions, and
/// Section 8.3.1 orders a proposal's reads of the pending and permanent keys before its
/// create and again before each append (Paykit spec 8.3.1, Reading and writing; Delivery),
/// which the rule's "at most one call to each Pubky Dispatch involved" for other actions
/// can't hold.
const PROPOSE_ALLOWANCE: Row = Row {
    action: "propose_allowance",
    cite: "Paykit spec 14, design rule; 8.3.1",
    target: Target::None {
        why: "Section 14 has no row for a proposal, and Section 8.3.1 orders its reads \
              without a count Section 14 adopts",
    },
};

/// "Allowance acceptance uses the ordered own-service reads and conditional write in
/// Section 8.3.1 before delivery to the counterparty" (Paykit spec 14, design rule). In
/// Section 8.3.1, "An app reads the pending key first, then the permanent `allowances`
/// key", writes "one batch", and "Before each inbox append it needs the verified result of
/// the whole original accepting batch, current ordered reads of the pending and permanent
/// keys": 2 ordered reads, the batch, 2 ordered reads and the append, 6 requests in 6
/// rounds.
const ACCEPT_ALLOWANCE: Row = Row {
    action: "accept_allowance",
    cite: "Paykit spec 14, design rule; 8.3.1",
    target: Target::Ceiling {
        upto: Upto::UserSeesResult,
        ceiling: Cost {
            requests: 6,
            rounds: 6,
        },
        known_gap: None,
    },
};

/// "For each automatic handoff of a one-time request [...], also read the current request
/// record and the `block_floor` record, and check that answer against the app's own
/// `identity.json` [...]; an executor also reads the Allowance record [...]. The Dispatch
/// serves each in a separate call. Each is read once per handoff, freshly" (Paykit spec 14,
/// Payment checks). The reads are listed, not their rounds, and this action also receives
/// the request.
const PAY_UNDER_ALLOWANCE: Row = Row {
    action: "pay_under_allowance",
    cite: "Paykit spec 14, Payment checks",
    target: Target::None {
        why: "the spec lists the reads an automatic handoff adds, each made once, with no \
              ceiling in requests or rounds",
    },
};

/// "Before handing off a Billing Period by hand or automatically, read the subscription
/// and period records (Section 8.2)", each "once per handoff, freshly: for a first handoff,
/// after the attempt's batch has succeeded [...] and before the app records in its journal
/// that payment is starting" (Paykit spec 14, Payment checks).
const PAY_PERIOD_UNDER_ALLOWANCE: Row = Row {
    action: "pay_period_under_allowance",
    cite: "Paykit spec 14, Payment checks",
    target: Target::None {
        why: "the spec lists the reads before a Billing Period's handoff, with no ceiling in \
              requests or rounds",
    },
};

/// As [`PAY_UNDER_ALLOWANCE`], for a request received before, by a wallet that has paid under
/// the Allowance already.
const PAY_AGAIN_UNDER_ALLOWANCE: Row = Row {
    action: "pay_again_under_allowance",
    cite: "Paykit spec 14, Payment checks",
    target: PAY_UNDER_ALLOWANCE.target,
};

/// As [`PAY_PERIOD_UNDER_ALLOWANCE`], for a period after one paid.
const PAY_LATER_PERIOD_UNDER_ALLOWANCE: Row = Row {
    action: "pay_later_period_under_allowance",
    cite: "Paykit spec 14, Payment checks",
    target: PAY_PERIOD_UNDER_ALLOWANCE.target,
};

/// As [`PAY_PERIOD_UNDER_ALLOWANCE`], paid by hand: the subscription and period records are
/// read (Paykit spec 14, Payment checks). The first payment also reads whether the period has
/// a record yet.
const PAY_FIRST_PERIOD_BY_HAND: Row = Row {
    action: "pay_first_period_by_hand",
    cite: "Paykit spec 14, Payment checks",
    target: PAY_PERIOD_UNDER_ALLOWANCE.target,
};

/// Showing the destination writes and sends nothing when there is one to show (Paykit spec
/// 8.1, "Showing the destination"; 8.2).
const PREVIEW_SUBSCRIPTION_DESTINATION: Row = Row {
    action: "preview_subscription_destination",
    cite: "Paykit spec 8.2, Paying periods; 14",
    target: Target::None {
        why: "the spec sets no target for showing the destination before the user approves",
    },
};

/// The acceptance is recorded in the request record, then sent (Paykit spec 8.2, Accepting).
const ACCEPT_SUBSCRIPTION: Row = Row {
    action: "accept_subscription",
    cite: "Paykit spec 8.2, Accepting; 14",
    target: Target::None {
        why: "the spec sets no target for accepting a subscription",
    },
};

/// Three calls of the host behind one approval. Spec 14 judges a payment from tapping Pay, and
/// sets nothing for the three together.
const APPROVE_AND_PAY_FIRST_PERIOD: Row = Row {
    action: "approve_and_pay_first_period",
    cite: "Paykit spec 8.2; 14",
    target: Target::None {
        why: "the spec sets no target for previewing, accepting and paying as one",
    },
};

/// As [`PAY_FIRST_PERIOD_BY_HAND`], for a period after one paid, whose claim is read too.
const PAY_LATER_PERIOD_BY_HAND: Row = Row {
    action: "pay_later_period_by_hand",
    cite: "Paykit spec 14, Payment checks",
    target: PAY_PERIOD_UNDER_ALLOWANCE.target,
};

/// As [`PAY_LATER_PERIOD_BY_HAND`], for a period old enough that its record could have been moved
/// to the Homeserver. No read more: the request's record doesn't note the period, so it wasn't
/// (Paykit spec 6.1, "Not here").
const PAY_OLD_PERIOD_BY_HAND: Row = Row {
    action: "pay_old_period_by_hand",
    cite: "Paykit spec 14, Payment checks; 6.1",
    target: PAY_PERIOD_UNDER_ALLOWANCE.target,
};

/// "Background processing, such as the payer's follow-ups after paying, the payee's
/// handling of an acceptance and a proof, [...] [is] reported separately" (Paykit spec 14).
/// The payment's own part until money can move is `pay_request_warm`'s.
const PAY_REQUEST_UNTIL_RECEIPT_VISIBLE: Row = Row {
    action: "pay_request_until_receipt_visible",
    cite: "Paykit spec 14",
    target: Target::None {
        why: "the payer's follow-ups and the payee's handling are background processing, \
              reported separately, with no count",
    },
};

/// Section 14 has no row for a restore or for reconciling.
const RESTORE_AND_RECONCILE: Row = Row {
    action: "restore_and_reconcile",
    cite: "Paykit spec 14",
    target: Target::None {
        why: "Section 14 sets no target for a restore or for reconciling",
    },
};

/// "Add or revoke an app | One operation each for the service, `identity.json` and key
/// bundles, whatever the number of peers" (Paykit spec 14): a count of operations, not of
/// requests or rounds. These are the signer's calls, outside the app.
const APPROVE_APP: Row = Row {
    action: "approve_app",
    cite: "Paykit spec 14, Add or revoke an app",
    target: Target::None {
        why: "the spec counts adding an app in operations, one each for the service, \
              identity.json and key bundles, not in requests or rounds",
    },
};

/// "New app catch-up | 1 list call per collection, then the feed" (Paykit spec 14): a
/// count by collection, with no rounds.
const JOIN_APP: Row = Row {
    action: "join_app",
    cite: "Paykit spec 14, New app catch-up",
    target: Target::None {
        why: "the spec sets one list call per collection, then the feed, a count that \
              depends on the app's collections and states no rounds",
    },
};

/// [`JOIN_APP`], of an app that publishes its app record. "New app catch-up | 1 list call
/// per collection, then the feed" (Paykit spec 14) counts the catch-up by collection, with
/// no rounds. The design rule says "The only other calls allowed are the background and
/// parallel Homeserver calls listed in Section 14", and that list doesn't name the
/// sequential reads and writes of the app record on the app's own Homeserver at its join
/// (Dispatch spec 12.1).
const JOIN_PUBLISHING_APP: Row = Row {
    action: "join_publishing_app",
    cite: "Paykit spec 14, design rule; New app catch-up",
    target: Target::None {
        why: "the spec counts a new app's catch-up by collection with no rounds, and its \
              design rule doesn't list the sequential Homeserver reads and writes of the app \
              record a publishing app makes at its join",
    },
};

/// The issue that tracks removing, in the Dispatch client, the extra reads of the first
/// receive after a load.
const RECEIVE_AFTER_LOAD_ISSUE: &str = "pubky/pubky-dispatch#565";

/// "Receive a message | Delivered on the open long-poll; the shared record batch makes it
/// durable in 1 round trip" (Paykit spec 14). The load before it, a cold start that Paykit
/// spec 14 and 18 judge for latency, is counted apart as [`LOAD_FRESH_HANDLE`]; this row
/// counts the receive that follows. Beyond the warm receive's feed read and durable batch,
/// the Dispatch client reads the app's own directory entry twice after a load: before its
/// first write, to see whether another copy of the app took over (Dispatch spec 3.6), and for
/// the app record's upkeep (Dispatch spec 4.2, "The base after a load"). Section 14's design
/// rule lists neither call.
const RECEIVE_AFTER_LOAD: Row = Row {
    action: "receive_after_load",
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
            reason: "besides reading the feed again, the first receive after a load reads the \
                     app's own directory entry (`GET directory`) twice, each in a round of its \
                     own: before the batch, to see whether another copy of the app took over, \
                     and after it, for the app record's upkeep",
            tracking: Some(RECEIVE_AFTER_LOAD_ISSUE),
        }),
    },
};

/// [`RECEIVE_AFTER_LOAD`], of a wallet that publishes its app record: "Receive a message |
/// Delivered on the open long-poll; the shared record batch makes it durable in 1 round
/// trip" (Paykit spec 14). Beyond the directory reads, an app that publishes its record also
/// reads the record's copy on its own Homeserver (Dispatch spec 4.2, "Where it lives"),
/// which Section 14's list of Homeserver calls outside the critical path doesn't name.
const RECEIVE_AFTER_LOAD_PUBLISHING: Row = Row {
    action: "receive_after_load_publishing",
    cite: "Paykit spec 14, Receive a message and the design rule",
    target: Target::Ceiling {
        upto: Upto::UserSeesResult,
        ceiling: Cost {
            requests: 1,
            rounds: 1,
        },
        known_gap: Some(KnownGap {
            measured: Cost {
                requests: 5,
                rounds: 5,
            },
            reason: "besides reading the feed again, the first receive after a load reads the \
                     app's own directory entry (`GET directory`) before the batch, to see \
                     whether another copy of the app took over, and after it the app record's \
                     copy on its own Homeserver and the directory entry again for the record's \
                     upkeep, each in a round of its own",
            tracking: Some(RECEIVE_AFTER_LOAD_ISSUE),
        }),
    },
};

/// Every counted action's row.
pub const TARGETS: &[Row] = &[
    SEND_REQUEST_WARM,
    SEND_REQUEST_FIRST_CONTACT,
    SEND_REQUEST_FIRST_CONTACT_UNADMITTED,
    ADD_CONTACT,
    ADD_CONTACT_ADMITTED,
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
    PAY_REQUEST_WITHOUT_LIST_STALE_PAYEE,
    PAY_REQUEST_WITHOUT_LIST_FIRST_PAYEE,
    PAY_REQUEST_AFTER_KEY_ROTATION,
    SET_PUBLIC_ENDPOINTS,
    PAY_PUBLIC_ENDPOINT,
    PAY_PUBLIC_ENDPOINT_WITHOUT_LOOKUP,
    PAY_PUBLIC_ENDPOINT_DISPATCH_UNREACHABLE,
    RECORD_PUBLIC_PAYMENT_LATE,
    READ_PUBLIC_ENDPOINTS,
    PAY_PUBLIC_ENDPOINT_SEVERAL_APPS,
    PUBLISH_LIST_TO,
    PROPOSE_ALLOWANCE,
    ACCEPT_ALLOWANCE,
    PAY_UNDER_ALLOWANCE,
    PAY_PERIOD_UNDER_ALLOWANCE,
    PAY_AGAIN_UNDER_ALLOWANCE,
    PAY_LATER_PERIOD_UNDER_ALLOWANCE,
    PAY_FIRST_PERIOD_BY_HAND,
    PREVIEW_SUBSCRIPTION_DESTINATION,
    ACCEPT_SUBSCRIPTION,
    APPROVE_AND_PAY_FIRST_PERIOD,
    PAY_LATER_PERIOD_BY_HAND,
    PAY_OLD_PERIOD_BY_HAND,
    PAY_REQUEST_UNTIL_RECEIPT_VISIBLE,
    RESTORE_AND_RECONCILE,
    APPROVE_APP,
    JOIN_APP,
    JOIN_PUBLISHING_APP,
    RECEIVE_AFTER_LOAD,
    RECEIVE_AFTER_LOAD_PUBLISHING,
];

/// The actions of [`TARGETS`] counted on the scripted backend only: the service never
/// measures them, so none has a file under `observed/service/`. A scenario skips such an
/// action on the service through [`crate::lab::Lab::counts`], which reads this list, and
/// measuring one there fails.
pub const SCRIPTED_ONLY: &[&str] = &[IDLE_FOREGROUND_10_MINUTES.action];

/// Whether `action` is counted on the scripted backend only ([`SCRIPTED_ONLY`]).
pub fn scripted_only(action: &str) -> bool {
    SCRIPTED_ONLY.contains(&action)
}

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
pub fn cost_at(text: &str, upto: Upto) -> Option<Cost> {
    let (requests, rounds) = counts_at(text, upto.mark())?;
    Some(Cost {
        requests,
        rounds: rounds?,
    })
}

/// The requests up to the mark `mark` in an observed text, and the rounds, which a window
/// of time has none of: the mark's line, `  <mark>: <ms> ms, rounds <rounds>, requests
/// <requests>`, or `  <mark>: <ms> ms, requests <requests>` for a window.
pub fn counts_at(text: &str, mark: &str) -> Option<(u64, Option<u64>)> {
    let prefix = format!("  {mark}: ");
    let line = text.lines().find_map(|line| line.strip_prefix(&prefix))?;
    let (_, counts) = line.split_once(" ms, ")?;
    let (rounds, requests) = match counts.strip_prefix("rounds ") {
        Some(counts) => {
            let (rounds, requests) = counts.split_once(", requests ")?;
            (Some(rounds.parse().ok()?), requests)
        }
        None => (None, counts.strip_prefix("requests ")?),
    };
    Some((requests.parse().ok()?, rounds))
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
    // Within the ceiling the gap closed, even where the cost is above the one recorded: a
    // recorded cost can sit below the ceiling on one axis.
    if !measured.above(ceiling) {
        return Err(format!(
            "the gap closed or shrank: {action} costs {measured} up to {mark}, within the spec \
             ceiling of {ceiling} ({cite}), so the gap closed. Remove the known_gap entry, \
             which records {}{tracked}, in the same pull request.",
            gap.measured
        ));
    }
    // An axis may grow up to its ceiling only while the other improves, as when a read moves
    // beside another request. So an axis above both its recorded cost and its ceiling is
    // worse, whatever the other does.
    let bound = Cost {
        requests: gap.measured.requests.max(ceiling.requests),
        rounds: gap.measured.rounds.max(ceiling.rounds),
    };
    if measured.above(bound) {
        return Err(format!(
            "this change makes a known gap worse: {action} costs {measured} up to {mark}, \
             above the {} its known_gap records ({}{tracked}) and the spec ceiling of \
             {ceiling} ({cite}). Fix the code that added the cost.",
            gap.measured, gap.reason
        ));
    }
    // And a cost that grew on one axis while the other did not improve is worse, even within
    // the ceiling on the axis that grew.
    let improved =
        measured.requests < gap.measured.requests || measured.rounds < gap.measured.rounds;
    if measured != gap.measured && !improved {
        return Err(format!(
            "this change makes a known gap worse: {action} costs {measured} up to {mark}, \
             above the {} its known_gap records ({}{tracked}) and lower on neither requests \
             nor rounds; the spec ceiling is {ceiling} ({cite}). Fix the code that added the \
             cost.",
            gap.measured, gap.reason
        ));
    }
    // Any other cost than the one recorded: less on an axis, and on the other at most the
    // recorded cost or the ceiling, whichever is higher.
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
        assert!(error.contains("Remove the known_gap entry"), "{error}");
    }

    #[test]
    fn test_request_counts_targets_call_a_gap_closed_above_its_recorded_cost() {
        // The recorded cost sits below the ceiling in requests: 5 against 6.
        let row = row(cost(6, 2), gap(cost(5, 5)));
        // One request more than recorded, in the rounds the spec allows: the gap closed.
        let error = judge(&row, cost(6, 2)).expect_err("a closed gap passed");
        assert!(error.starts_with("the gap closed or shrank"), "{error}");
        assert!(
            error.contains("within the spec ceiling of 6 requests in 2 rounds"),
            "{error}"
        );
        assert!(!error.contains("makes a known gap worse"), "{error}");
        // An axis above both its recorded cost and its ceiling is still worse.
        for measured in [cost(5, 6), cost(7, 5)] {
            let error = judge(&row, measured).expect_err("a worse gap passed");
            assert!(
                error.starts_with("this change makes a known gap worse"),
                "{error}"
            );
        }
        // Above the ceiling and below the recorded cost is a gap that shrank.
        let error = judge(&row, cost(5, 4)).expect_err("a smaller gap passed");
        assert!(error.starts_with("the gap closed or shrank"), "{error}");
        assert!(
            error.contains("Update or remove the known_gap entry"),
            "{error}"
        );
    }

    #[test]
    fn test_request_counts_targets_take_a_trade_off_within_the_ceiling_as_a_shrink() {
        // send_request_first_contact's row: a ceiling of 6 in 2, a gap of 5 in 5.
        let row = row(cost(6, 2), gap(cost(5, 5)));
        assert_eq!(judge(&row, cost(5, 5)), Ok(()));
        // The directory read moves beside the reply grant: one request more, still within
        // the ceiling, and two rounds fewer. The gap shrank.
        let error = judge(&row, cost(6, 3)).expect_err("a smaller gap passed");
        assert!(error.starts_with("the gap closed or shrank"), "{error}");
        assert!(
            error.contains("Update or remove the known_gap entry"),
            "{error}"
        );
        assert!(!error.contains("makes a known gap worse"), "{error}");
    }

    #[test]
    fn test_request_counts_targets_refuse_a_gap_that_grew_where_nothing_improved() {
        // send_request_first_contact's row: a ceiling of 6 in 2, a gap of 5 in 5.
        let row = row(cost(6, 2), gap(cost(5, 5)));
        // One request more, within the ceiling's requests, and no round fewer: worse.
        let error = judge(&row, cost(6, 5)).expect_err("a worse gap passed");
        assert!(
            error.starts_with("this change makes a known gap worse"),
            "{error}"
        );
        assert!(
            error.contains(
                "above the 5 requests in 5 rounds its known_gap records (an extra read) and \
                 lower on neither requests nor rounds; the spec ceiling is 6 requests in 2 \
                 rounds"
            ),
            "{error}"
        );
        // One round more, and no request fewer: worse.
        let error = judge(&row, cost(5, 6)).expect_err("a worse gap passed");
        assert!(
            error.starts_with("this change makes a known gap worse"),
            "{error}"
        );
        // The same on one axis and lower on the other: the gap shrank.
        for measured in [cost(5, 4), cost(4, 5)] {
            let error = judge(&row, measured).expect_err("a smaller gap passed");
            assert!(error.starts_with("the gap closed or shrank"), "{error}");
            assert!(
                error.contains("Update or remove the known_gap entry"),
                "{error}"
            );
        }
    }

    #[test]
    fn test_request_counts_targets_read_the_cost_at_a_mark() {
        let text = "marks\n  start: 0 ms, rounds 0, requests 0\n  \
                    money_can_move: 480 ms, rounds 6, requests 6\n  \
                    user_sees_result: 560 ms, rounds 7, requests 8\n";
        assert_eq!(cost_at(text, Upto::MoneyCanMove), Some(cost(6, 6)));
        assert_eq!(cost_at(text, Upto::UserSeesResult), Some(cost(8, 7)));
        assert_eq!(cost_at("marks\n", Upto::MoneyCanMove), None);
        // A window counts requests and no rounds.
        let window =
            "marks\n  start: 0 ms, requests 0\n  background_done: 602160 ms, requests 27\n";
        assert_eq!(counts_at(window, "background_done"), Some((27, None)));
        assert_eq!(cost_at(window, Upto::UserSeesResult), None);
        assert_eq!(counts_at(text, "user_sees_result"), Some((8, Some(7))));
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
            // While writing, a new action's file may not be in place yet: another test
            // writes it.
            assert!(
                crate::observed::writing() || crate::observed::shared_path(row.action).is_file(),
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

    #[test]
    fn test_request_counts_targets_cover_every_observed_file() -> std::io::Result<()> {
        // A file whose action was renamed or removed would stay committed, compared by no
        // run, and read as a current count.
        for (sub, folder) in [("", "observed"), ("service", "observed/service")] {
            for name in crate::observed::committed(sub)? {
                assert!(
                    TARGETS
                        .iter()
                        .any(|row| name == format!("{}.txt", row.action)),
                    "{folder}/{name} is the file of no action in the targets table: remove it"
                );
            }
        }
        // The service never measures these, so their service file would be compared by no
        // run either.
        for name in crate::observed::committed("service")? {
            assert!(
                !SCRIPTED_ONLY
                    .iter()
                    .any(|action| name == format!("{action}.txt")),
                "observed/service/{name} is the file of an action counted on the scripted \
                 backend only: remove it"
            );
        }
        Ok(())
    }

    #[test]
    fn test_request_counts_targets_scripted_only_actions_have_rows() {
        for action in SCRIPTED_ONLY {
            assert!(
                TARGETS.iter().any(|row| row.action == *action),
                "{action} has no row"
            );
        }
        assert!(scripted_only("idle_foreground_10_minutes"));
        assert!(!scripted_only("send_request_warm"));
    }
}
