//! Paykit's shared record values (Paykit spec 6, 8.3; Paykit wire 5): stored messages,
//! activity records, `payment_lists`, `allowances`, `block_floor` and the `settlements`
//! buckets, with their binding rules. The ledger of `allowance_ledgers` is
//! [`crate::allowances::Ledger`]; its binding is [`bind_ledger`].
//!
//! A value is JSON (Dispatch wire 1.1), sealed by the Dispatch under the collection's read scope
//! (Dispatch wire 6.2). Readers verify every stored message on use and work out status from
//! the verified messages and the claim, never from an unsigned member alone, but for two of an
//! activity record: `manual_only`, which only withholds, and `paid_periods`, which shows a
//! Billing Period as paid once its own record has moved and makes no payment and no credit
//! (Paykit wire 5).
//!
//! Security: a record binds its key by its messages' own signed fields (Dispatch spec 8.2).
//! The reader recomputes the key with its own naming key and acts on a record only if the
//! messages it stores name that key's request, period, payee, app or Allowance, so no own
//! app can file a counterparty's message under another obligation, label or Allowance.
//! Writers may write every member, with `null` for absent; readers read `null` as absent.

mod paid_periods;
mod pending;
pub use paid_periods::{PaidPeriods, PaidRange, MAX_PAID_RANGES};
pub use pending::PendingAllowanceRecord;

use std::collections::{BTreeMap, HashMap, HashSet};

use pubky_dispatch_core::enc::{b64, pubky_id, unb64, zbase32_encode};
use pubky_dispatch_core::ident::NamingKey;
use pubky_dispatch_core::message::{Message, MessagePlaintext, VerifiedSender};
use pubky_dispatch_core::ops::{Condition, RecordVersion};
use pubky_dispatch_core::records::{AppCert, MAX_CERT_BODY_BYTES};
use pubky_dispatch_core::sealed::MAX_JSON_LEN;
use pubky_dispatch_core::sig::SignedDoc;
use pubky_dispatch_core::time::rfc3339;
use serde::Serialize;
use serde_json::{Map, Value};

use crate::allowances::Ledger;
use crate::amount::PaymentAmount;
use crate::bodies::{check_body, Body, PaymentRequest, ProposerRole};
use crate::collections::Collection;
use crate::derive::{
    mark_settlement_tag, natural_key, request_obligation, settlement_bucket, terms_hash,
    OCCURRENCE_TAG_LEN, SETTLEMENT_BUCKETS, SETTLEMENT_TAG_LEN,
};
use crate::error::{ensure, invalid, Error, Result};
use crate::grant::{ExecutorGrant, LedgerHandoff};
use crate::identifiers::{
    AllowanceId, AttemptId, PaymentEndpointIdentifier, PaymentEndpointPayload, SettlementId,
    MAX_SETTLEMENT_ID_LEN,
};
use crate::json::{bad, check_v1, parse_object, Obj};
use crate::kinds::{
    check_sender_for_request, check_sender_scopes, Kind, Side, MAX_RECORDED_KIND_LEN,
    OPAQUE_MEMBERS,
};
use crate::periods::{PeriodRef, Recurrence};
use crate::scopes::{self, Label};
use crate::ListVersion;

/// How many `msg_id`s of messages a record doesn't store it keeps, the newest (Paykit wire
/// 5.3).
pub const RECENT_MSG_IDS: usize = 16;

/// The most Billing Periods `attempted_periods` lists (Paykit spec 8.2, Paykit wire 5.3).
pub const MAX_ATTEMPTED_PERIODS: usize = 16;

/// The most entries a request record's `reassociations` lists (Paykit wire 5.3).
pub const MAX_REASSOCIATIONS: usize = 16;

/// The most conditions a Paykit `record.put` carries (Paykit wire 5.3 "Conditions per
/// operation"): a `claim_step` for each of the at most 16 listed periods, the
/// `record_version`, and the `server_time_in` of a write that adds a reassociation.
pub const MAX_RECORD_PUT_CONDITIONS: usize = MAX_ATTEMPTED_PERIODS + 2;

/// The canonical `msg_ids` (Paykit wire 5.3): the IDs of the messages the record stores,
/// then the 16 newest distinct IDs of the others it reflects (`others`, oldest first), each
/// ID once. Duplicates are dropped in order, each ID kept at its first place, before the 16
/// are taken, so repeats never push out an older distinct ID. Writers write this list, and
/// readers read a record's list as this list of what it names.
pub fn bounded_msg_ids(stored: &[String], others: &[String]) -> Vec<String> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for id in stored {
        if seen.insert(id) {
            out.push(id.clone());
        }
    }
    let rest: Vec<&String> = others.iter().filter(|id| seen.insert(id)).collect();
    let skip = rest.len().saturating_sub(RECENT_MSG_IDS);
    out.extend(rest.into_iter().skip(skip).cloned());
    out
}

/// The members a writer of a shared record value doesn't know, kept as it read them (Paykit
/// wire 5): in the value, and in each object of it the writer keeps, so a member a later
/// version adds survives an older writer.
///
/// A reader collects them when it reads a value; the writer puts each back into the object
/// it was read in when it writes the value again.
///
/// - Objects of the kinds that may validly sit beside an equal one carry their own
///   [`Origin`], where they were read: the current grant and the grants of the history, the
///   grant history entries and the `used` entries. So do the ranges of paid periods, whose ends
///   move as periods are added. Their members travel with the element in memory, so removing,
///   reordering or inserting elements moves no members between them, a copy keeps its
///   original's, and a new element has none.
/// - Any other object is found again by where it sits, below the nearest object that has an
///   identity of its own, which the record's rules make unique: a stored message by its
///   signature, a ledger entry or `totals.failed` item by its attempt, a reassociation by its
///   members. So a stored message moved to another role keeps its members.
///
/// The members of an object the writer no longer holds, such as a compacted ledger entry, are
/// dropped with it. An empty set, as a value built in code has, writes nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnknownMembers {
    /// The read the members come from: the hash of the value read; `None` without members.
    read: Option<[u8; 32]>,
    held: Vec<HeldMembers>,
}

/// Where an element of a shared record value was read, so the members its writer doesn't know
/// go back into it alone ([`UnknownMembers`]): the read, by the hash of the value read, the
/// kind of element and its place among those of its kind. A writer puts an element's members
/// back only when its origin is of the read the record holds, so an element of another
/// record, of an older read of the same record, or built in code (no origin) gets none.
///
/// It isn't part of the element's value: two origins always compare equal, so two elements
/// equal in every member are equal wherever they were read.
#[derive(Clone, Copy, Debug, Default)]
pub struct Origin(Option<Place>);

/// An element's place in a read, for [`Origin`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Place {
    read: [u8; 32],
    kind: &'static str,
    index: u32,
}

impl PartialEq for Origin {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Origin {}

/// The origins of the elements of one value as read, by JSON pointer. A value may hold any number
/// of elements, so each is found without a scan of the others.
#[derive(Clone, Debug, Default)]
pub(crate) struct Origins {
    places: BTreeMap<String, Place>,
    /// How many elements of each kind were read.
    counts: BTreeMap<&'static str, u32>,
}

impl Origins {
    /// The origin of the element read at `pointer`.
    pub(crate) fn at(&self, pointer: &str) -> Origin {
        Origin(self.places.get(pointer).copied())
    }

    /// The place of the next element of `kind` read, after those already read.
    fn next(&mut self, read: [u8; 32], kind: &'static str, pointer: &str) -> Place {
        let count = self.counts.entry(kind).or_default();
        let place = Place {
            read,
            kind,
            index: *count,
        };
        *count = count.saturating_add(1);
        self.places.insert(pointer.to_owned(), place);
        place
    }
}

/// The unknown members of one object, and where the object sits.
#[derive(Clone, Debug, PartialEq, Eq)]
struct HeldMembers {
    /// The nearest object at or above it that is found by itself; `None` for the value
    /// itself.
    anchor: Option<Anchor>,
    /// The members from there down to the object.
    path: Vec<&'static str>,
    /// The members.
    members: Map<String, Value>,
}

/// How an object is found by itself.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Anchor {
    /// By its shape's name and its identity.
    Identity(&'static str, Value),
    /// By the kind and place its element carries, in the read the members come from.
    Origin(&'static str, u32),
    /// An element without an origin, built in code: nothing of what was read goes into it.
    New,
}

/// Where an object sits: what it is found by, and the path from there.
type Sits<'a> = (Option<&'a Anchor>, &'a [&'static str]);

/// What a writer puts back into a value, each found without a scan of the others.
struct PutBack<'a> {
    /// The read the members come from.
    read: Option<[u8; 32]>,
    /// The members of each object.
    members: HashMap<Sits<'a>, &'a Map<String, Value>>,
    /// The origin of each carried element written, by its JSON pointer.
    origins: BTreeMap<&'a str, Origin>,
}

/// The members a writer knows in one object of a shared record value (Paykit wire 5).
pub(crate) struct Shape {
    /// The shape's name, which tells apart identities of different objects.
    pub(crate) name: &'static str,
    /// The members, dotted for nested ones, that name the object wherever it sits; empty for
    /// an object found by where it sits.
    pub(crate) id: &'static [&'static str],
    /// Whether its elements carry their [`Origin`] in memory: for objects an equal one may
    /// validly sit beside, and for those whose identity changes.
    pub(crate) carried: bool,
    /// The members it knows, each with what it holds.
    pub(crate) members: &'static [(&'static str, Member)],
}

/// What a known member holds, for [`UnknownMembers`].
pub(crate) enum Member {
    /// A value whose inside the writer keeps as a whole, or doesn't keep: a string, a number,
    /// an array of them, or an object it writes again in full.
    Leaf,
    /// An object of the shape.
    Object(&'static Shape),
    /// An array of objects of the shape, each found by its identity or its origin.
    Array(&'static Shape),
}

impl Shape {
    /// Whether the objects of an array of this shape are found by themselves.
    fn found_alone(&self) -> bool {
        self.carried || !self.id.is_empty()
    }
}

/// The identity of an object of `shape`, `None` for one found by where it sits.
fn identity(obj: &Map<String, Value>, shape: &Shape) -> Option<Value> {
    if shape.id.is_empty() {
        return None;
    }
    let parts = shape
        .id
        .iter()
        .map(|dotted| {
            let mut at: Option<&Value> = None;
            for (i, step) in dotted.split('.').enumerate() {
                at = if i == 0 {
                    obj.get(step)
                } else {
                    at.and_then(|v| v.get(step))
                };
            }
            at.cloned().unwrap_or(Value::Null)
        })
        .collect();
    Some(Value::Array(parts))
}

impl UnknownMembers {
    /// The unknown members of `value`, read as `shape`, and the origins of its carried
    /// elements, which the reader gives the elements it builds.
    pub(crate) fn read(value: &Map<String, Value>, shape: &'static Shape) -> (Self, Origins) {
        let read = serde_json::to_vec(value)
            .map(|bytes| pubky_dispatch_core::enc::hash(&bytes))
            .unwrap_or_default();
        let mut held = Vec::new();
        let mut origins = Origins::default();
        collect(
            value,
            shape,
            None,
            Vec::new(),
            "",
            read,
            &mut origins,
            &mut held,
        );
        (
            Self {
                // Without members, nothing is put back, so the read isn't kept.
                read: (!held.is_empty()).then_some(read),
                held,
            },
            origins,
        )
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
    }

    /// Merge the members of retained objects found by identity or path, never by a carried
    /// origin. The known output selects the objects; removed objects contribute nothing.
    /// An unknown member is opaque: equal values coalesce and unequal values refuse
    /// (Paykit wire 5).
    pub(crate) fn merge_identified(
        &self,
        other: &Self,
        known: &[u8],
        shape: &'static Shape,
    ) -> Result<Self> {
        let read = |bytes: &[u8]| -> Result<Self> {
            let map: Map<String, Value> = serde_json::from_slice(bytes)
                .map_err(|_| Error::Invalid("Paykit wire 5: the record doesn't read".into()))?;
            let (members, origins) = Self::read(&map, shape);
            if !origins.places.is_empty() {
                return invalid("Paykit wire 5: carried origins cannot be merged by identity");
            }
            Ok(members)
        };
        let mut merged = read(&self.write_into(known.to_vec(), shape, &[])?)?;
        for incoming in read(&other.write_into(known.to_vec(), shape, &[])?)?.held {
            match merged
                .held
                .iter_mut()
                .find(|held| held.anchor == incoming.anchor && held.path == incoming.path)
            {
                Some(held) => {
                    for (name, value) in incoming.members {
                        if held.members.get(&name).is_some_and(|prior| prior != &value) {
                            return invalid("Paykit wire 5: retained unknown members conflict");
                        }
                        held.members.insert(name, value);
                    }
                }
                None => merged.held.push(incoming),
            }
        }
        read(&merged.write_into(known.to_vec(), shape, &[])?)
    }

    /// The value `json` a writer wrote, as `shape`, with the unknown members put back into the
    /// objects it keeps; `origins` names the origin of each carried element written, by its
    /// JSON pointer in `json`. Without unknown members, `json` as it is.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] if the value can't be written.
    pub(crate) fn write_into(
        &self,
        json: Vec<u8>,
        shape: &'static Shape,
        origins: &[(String, Origin)],
    ) -> Result<Vec<u8>> {
        if self.held.is_empty() {
            return Ok(json);
        }
        let cant = || Error::Invalid(format!("Paykit wire 5: {}: can't be written", shape.name));
        let mut value: Value = serde_json::from_slice(&json).map_err(|_| cant())?;
        let Value::Object(map) = &mut value else {
            return Err(cant());
        };
        let mut members = HashMap::new();
        for held in &self.held {
            let at = (held.anchor.as_ref(), held.path.as_slice());
            members.entry(at).or_insert(&held.members);
        }
        let put_back = PutBack {
            read: self.read,
            members,
            origins: origins.iter().map(|(at, of)| (at.as_str(), *of)).collect(),
        };
        if !put_back.apply(map, shape, None, Vec::new(), "") {
            return Ok(json);
        }
        serde_json::to_vec(&value).map_err(|_| cant())
    }
}

impl PutBack<'_> {
    /// Put the members of `obj` and of what it holds back. Returns whether there were any.
    fn apply(
        &self,
        obj: &mut Map<String, Value>,
        shape: &'static Shape,
        anchor: Option<Anchor>,
        path: Vec<&'static str>,
        pointer: &str,
    ) -> bool {
        let (anchor, path) = if shape.carried {
            // Only an element of the read this record holds takes members back.
            let place = self.origins.get(pointer).and_then(|origin| origin.0);
            let place = place.filter(|place| Some(place.read) == self.read);
            (
                Some(place.map_or(Anchor::New, |p| Anchor::Origin(p.kind, p.index))),
                Vec::new(),
            )
        } else {
            match identity(obj, shape) {
                Some(id) => (Some(Anchor::Identity(shape.name, id)), Vec::new()),
                None => (anchor, path),
            }
        };
        let mut inserted = false;
        if let Some(members) = self.members.get(&(anchor.as_ref(), path.as_slice())) {
            for (name, value) in *members {
                obj.entry(name.clone()).or_insert_with(|| {
                    inserted = true;
                    value.clone()
                });
            }
        }
        for (name, member) in shape.members {
            let mut below = path.clone();
            below.push(name);
            let at = format!("{pointer}/{name}");
            match (member, obj.get_mut(*name)) {
                (Member::Object(s), Some(Value::Object(child))) => {
                    inserted |= self.apply(child, s, anchor.clone(), below, &at);
                }
                (Member::Array(s), Some(Value::Array(items))) if s.found_alone() => {
                    for (i, item) in items.iter_mut().enumerate() {
                        if let Value::Object(child) = item {
                            let at = format!("{at}/{i}");
                            inserted |= self.apply(child, s, anchor.clone(), below.clone(), &at);
                        }
                    }
                }
                _ => {}
            }
        }
        inserted
    }
}

#[allow(clippy::too_many_arguments)] // the walk's state, passed down as it recurses
fn collect(
    obj: &Map<String, Value>,
    shape: &'static Shape,
    anchor: Option<Anchor>,
    path: Vec<&'static str>,
    pointer: &str,
    read: [u8; 32],
    origins: &mut Origins,
    out: &mut Vec<HeldMembers>,
) {
    let (anchor, path) = if shape.carried {
        let place = origins.next(read, shape.name, pointer);
        (Some(Anchor::Origin(place.kind, place.index)), Vec::new())
    } else {
        match identity(obj, shape) {
            Some(id) => (Some(Anchor::Identity(shape.name, id)), Vec::new()),
            None => (anchor, path),
        }
    };
    let members: Map<String, Value> = obj
        .iter()
        .filter(|(name, _)| !shape.members.iter().any(|(known, _)| known == name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    if !members.is_empty() {
        out.push(HeldMembers {
            anchor: anchor.clone(),
            path: path.clone(),
            members,
        });
    }
    for (name, member) in shape.members {
        let mut below = path.clone();
        below.push(name);
        let at = format!("{pointer}/{name}");
        match (member, obj.get(*name)) {
            (Member::Object(s), Some(Value::Object(child))) => {
                collect(child, s, anchor.clone(), below, &at, read, origins, out);
            }
            (Member::Array(s), Some(Value::Array(items))) if s.found_alone() => {
                for (i, item) in items.iter().enumerate() {
                    if let Value::Object(child) = item {
                        let at = format!("{at}/{i}");
                        let below = below.clone();
                        collect(child, s, anchor.clone(), below, &at, read, origins, out);
                    }
                }
            }
            _ => {}
        }
    }
}

static SIGNED_DOC: Shape = Shape {
    name: "signed",
    id: &[],
    carried: false,
    members: &[("body", Member::Leaf), ("sig", Member::Leaf)],
};

static PLAINTEXT: Shape = Shape {
    name: "plaintext",
    id: &[],
    carried: false,
    members: &[
        ("sender_app", Member::Leaf),
        ("signature", Member::Leaf),
        ("json", Member::Leaf),
    ],
};

/// A stored message (Paykit wire 5.2), found by its signature wherever it sits.
static STORED: Shape = Shape {
    name: "stored message",
    id: &["plaintext.signature"],
    carried: false,
    members: &[
        ("sender", Member::Leaf),
        ("cert", Member::Object(&SIGNED_DOC)),
        ("plaintext", Member::Object(&PLAINTEXT)),
        ("accepted_at", Member::Leaf),
    ],
};

static BILLING_PERIOD: Shape = Shape {
    name: "billing_period",
    id: &[],
    carried: false,
    members: &[("starts_at", Member::Leaf), ("ends_at", Member::Leaf)],
};

static AMOUNT: Shape = Shape {
    name: "amount",
    id: &[],
    carried: false,
    members: &[("asset", Member::Leaf), ("value", Member::Leaf)],
};

static UNREQUESTED: Shape = Shape {
    name: "unrequested",
    id: &[],
    carried: false,
    members: &[
        ("app_id", Member::Leaf),
        ("endpoint_id", Member::Leaf),
        ("payload", Member::Leaf),
        ("source", Member::Leaf),
        ("list_version", Member::Object(&LIST_VERSION)),
        ("single_use", Member::Leaf),
        ("amount", Member::Object(&AMOUNT)),
    ],
};

/// A Private Payment List version (Paykit wire 4.13).
static LIST_VERSION: Shape = Shape {
    name: "list version",
    id: &[],
    carried: false,
    members: &[("generation", Member::Leaf), ("counter", Member::Leaf)],
};

static REASSOCIATION: Shape = Shape {
    name: "reassociation",
    id: &["allowance_id", "from_period"],
    carried: false,
    members: &[
        ("allowance_id", Member::Leaf),
        ("from_period", Member::Leaf),
    ],
};

/// A range grows as periods are added to it, so it is found by the origin it carries, not by its
/// ends.
static PAID_RANGE: Shape = Shape {
    name: "paid range",
    id: &[],
    carried: true,
    members: &[("first", Member::Leaf), ("last", Member::Leaf)],
};

/// An activity record value (Paykit wire 5.3).
static ACTIVITY_SHAPE: Shape = Shape {
    name: "activity record",
    id: &[],
    carried: false,
    members: &[
        ("v", Member::Leaf),
        ("counterparty", Member::Leaf),
        ("request", Member::Object(&STORED)),
        ("response", Member::Object(&STORED)),
        ("cancellation", Member::Object(&STORED)),
        ("proof", Member::Object(&STORED)),
        ("receipt", Member::Object(&STORED)),
        ("period_details", Member::Object(&STORED)),
        ("earlier_details", Member::Array(&STORED)),
        ("request_hash", Member::Leaf),
        ("billing_period", Member::Object(&BILLING_PERIOD)),
        ("attempt_id", Member::Leaf),
        ("unrequested", Member::Object(&UNREQUESTED)),
        ("settlement_id", Member::Leaf),
        ("msg_ids", Member::Leaf),
        ("status", Member::Leaf),
        ("allowance_id", Member::Leaf),
        ("attempted_periods", Member::Leaf),
        ("paid_periods", Member::Array(&PAID_RANGE)),
        ("reassociations", Member::Array(&REASSOCIATION)),
        ("manual_only", Member::Leaf),
    ],
};

static USED: Shape = Shape {
    name: "used",
    id: &[],
    carried: true,
    members: &[
        ("version", Member::Object(&LIST_VERSION)),
        ("endpoint", Member::Leaf),
        ("attempt_id", Member::Leaf),
    ],
};

/// A `payment_lists` record value (Paykit wire 5.4).
static LIST_SHAPE: Shape = Shape {
    name: "payment_lists",
    id: &[],
    carried: false,
    members: &[
        ("v", Member::Leaf),
        ("payee", Member::Leaf),
        ("app_id", Member::Leaf),
        ("list", Member::Object(&STORED)),
        ("used", Member::Array(&USED)),
        ("msg_ids", Member::Leaf),
    ],
};

/// The members of an executor grant (Paykit wire 3.3).
const GRANT_MEMBERS: &[(&str, Member)] = &[
    ("app_id", Member::Leaf),
    ("cert", Member::Object(&SIGNED_DOC)),
    ("confirmed_generation", Member::Leaf),
    ("sig", Member::Leaf),
    ("terms_hash", Member::Leaf),
];

/// The current executor grant, found by the origin it carries.
static CURRENT_GRANT: Shape = Shape {
    name: "current grant",
    id: &[],
    carried: true,
    members: GRANT_MEMBERS,
};

/// A grant of the history, found by the origin it carries. Its own kind, so the places of
/// the history's grants don't depend on whether the record holds a current one.
static GRANT: Shape = Shape {
    name: "history grant",
    id: &[],
    carried: true,
    members: GRANT_MEMBERS,
};

static GRANT_ENTRY: Shape = Shape {
    name: "grant history entry",
    id: &[],
    carried: true,
    members: &[
        ("generation", Member::Leaf),
        ("version", Member::Leaf),
        ("grant", Member::Object(&GRANT)),
    ],
};

/// An `allowances` record value (Paykit wire 5.4).
static ALLOWANCE_SHAPE: Shape = Shape {
    name: "allowances",
    id: &[],
    carried: false,
    members: &[
        ("v", Member::Leaf),
        ("counterparty", Member::Leaf),
        ("allowance_id", Member::Leaf),
        ("proposal", Member::Object(&STORED)),
        ("response", Member::Object(&STORED)),
        ("end", Member::Object(&STORED)),
        ("conflicted", Member::Object(&STORED)),
        ("grant", Member::Object(&CURRENT_GRANT)),
        ("grants", Member::Array(&GRANT_ENTRY)),
        ("msg_ids", Member::Leaf),
        ("ledger_handoff", Member::Object(&LEDGER_HANDOFF)),
    ],
};

static RECORD_VERSION: Shape = Shape {
    name: "record version",
    id: &[],
    carried: false,
    members: &[("generation", Member::Leaf), ("version", Member::Leaf)],
};

/// A ledger handoff (Paykit wire 5.4), found by the origin it carries: a later handoff
/// replaces it with one of its own, which gets none of its members.
static LEDGER_HANDOFF: Shape = Shape {
    name: "ledger handoff",
    id: &[],
    carried: true,
    members: &[
        ("app_id", Member::Leaf),
        ("grant", Member::Object(&RECORD_VERSION)),
        ("ledger", Member::Object(&RECORD_VERSION)),
        ("item_hash", Member::Leaf),
        ("cert", Member::Object(&SIGNED_DOC)),
        ("sig", Member::Leaf),
    ],
};

/// A verified copy of one message (Paykit wire 5.2, Dispatch spec 8.2).
#[derive(Clone, Debug)]
pub struct StoredMessage {
    sender: [u8; 32],
    cert: AppCert,
    plaintext: MessagePlaintext,
    message: Message,
    body: Body,
    accepted_at: Option<u64>,
}

#[derive(Serialize)]
struct StoredOut {
    sender: String,
    cert: CertOut,
    plaintext: PlaintextOut,
    accepted_at: Option<String>,
}

#[derive(Serialize)]
struct CertOut {
    body: String,
    sig: String,
}

#[derive(Serialize)]
struct PlaintextOut {
    sender_app: String,
    signature: String,
    json: String,
}

impl StoredOut {
    /// A stored message of the largest size an activity record holds (Paykit wire 5.3 "Room
    /// for period details"): the largest message of a stored kind (Paykit spec 5) with the
    /// largest certificate (Dispatch wire 3.1).
    fn largest() -> Self {
        Self {
            sender: pubky_id(&[0; 32]),
            cert: CertOut {
                body: b64(&[0; MAX_CERT_BODY_BYTES]),
                sig: b64(&[0; 64]),
            },
            plaintext: PlaintextOut {
                sender_app: b64(&[0; 16]),
                signature: b64(&[0; 64]),
                json: b64(&[0; MAX_RECORDED_KIND_LEN]),
            },
            accepted_at: Some(rfc3339(0)),
        }
    }
}

impl StoredMessage {
    /// A stored message from a received one: the sender identity, its certificate as the
    /// inbox entry carried it, the signed plaintext and the acceptance time. It is checked as
    /// [`StoredMessage::read`] checks it, for `recipient`.
    ///
    /// # Errors
    ///
    /// As [`StoredMessage::read`].
    pub fn new(
        sender: [u8; 32],
        cert: &SignedDoc,
        plaintext: MessagePlaintext,
        accepted_at: Option<u64>,
        recipient: &[u8; 32],
    ) -> Result<Self> {
        Self::checked(sender, cert, plaintext, accepted_at, recipient, None)
    }

    fn checked(
        sender: [u8; 32],
        cert: &SignedDoc,
        plaintext: MessagePlaintext,
        accepted_at: Option<u64>,
        recipient: &[u8; 32],
        certs: Option<&mut scopes::CertificateMemo>,
    ) -> Result<Self> {
        let cert = match certs {
            Some(certs) => certs.verify(cert, &sender)?,
            None => scopes::verify_certificate(cert, &sender)?,
        };
        if let Some(at) = accepted_at {
            ensure(
                !cert.expired_at(at),
                "Paykit wire 5.2: the certificate had expired at accepted_at (Dispatch wire 5.1 check 3)",
            )?;
        }
        ensure(
            cert.app_id() == plaintext.sender_app_id(),
            "Paykit wire 5.2: the plaintext's App ID isn't the certificate's (Dispatch wire 5.1 check 6)",
        )?;
        let message = plaintext.check(
            recipient,
            &sender,
            &VerifiedSender::from_cert(&cert),
            OPAQUE_MEMBERS,
        )?;
        let own_kind = Kind::from_kind(&message.kind).is_some_and(Kind::sent_between_own_apps);
        ensure(
            message.is_from_own_app() == own_kind,
            "Paykit wire 4.3: executor_notice goes between own apps, every other kind between identities",
        )?;
        // Check 8's sender side, as at the inbox: the kind and its label are the sender's
        // to send (Paykit spec 3.3, 3.4). Which own app received it isn't recorded, so the
        // recipient side stays the inbox's.
        check_sender_scopes(&message, cert.scopes())?;
        let body = check_body(&message, plaintext.json())?;
        Ok(Self {
            sender,
            cert,
            plaintext,
            message,
            body,
            accepted_at,
        })
    }

    /// A stored message from one the Dispatch client received and checked: the sender, its
    /// certificate, the signed plaintext and the parsed message the client gives. The stored
    /// copy is rebuilt from the sender, the certificate and the plaintext alone, through
    /// [`StoredMessage::new`], as a reader rebuilds it from the record (Paykit wire 5.2), and
    /// `message` must be what that plaintext parses to, addressed as it says. So the copy a
    /// record holds is always the one its readers verify, and its parts can't disagree.
    ///
    /// # Errors
    ///
    /// As [`StoredMessage::new`], and [`Error::Invalid`] for a `message` or certificate that
    /// isn't the plaintext's.
    pub fn from_received(
        sender: [u8; 32],
        cert: AppCert,
        plaintext: MessagePlaintext,
        message: Message,
        accepted_at: Option<u64>,
    ) -> Result<Self> {
        let stored = Self::new(sender, cert.signed(), plaintext, accepted_at, &message.to)?;
        ensure(
            stored.message == message && stored.cert.signed() == cert.signed(),
            "Paykit wire 5.2: the parsed message or certificate isn't the stored plaintext's",
        )?;
        Ok(stored)
    }

    /// Read a stored message addressed to `recipient` (Paykit wire 5.2), with the recipient
    /// checks that need no `identity.json` (Dispatch wire 5.1 checks 2 to 6), Paykit's
    /// certificate checks (Paykit wire 3.1), the sender's side of check 8
    /// ([`check_sender_scopes`]) and the body (check 10). The sender's standing,
    /// check 7, was checked once when the message was recorded (Dispatch spec 8.2).
    ///
    /// # Errors
    ///
    /// [`Error::Dispatch`] for the Dispatch's checks, [`Error::Invalid`] for Paykit's.
    pub fn read(value: &Value, recipient: &[u8; 32]) -> Result<Self> {
        Self::read_checked(value, recipient, None)
    }

    /// [`StoredMessage::read`], with the certificate verified through `certs`: every other
    /// check runs in full.
    ///
    /// # Errors
    ///
    /// As [`StoredMessage::read`].
    pub fn read_with(
        value: &Value,
        recipient: &[u8; 32],
        certs: &mut scopes::CertificateMemo,
    ) -> Result<Self> {
        Self::read_checked(value, recipient, Some(certs))
    }

    fn read_checked(
        value: &Value,
        recipient: &[u8; 32],
        certs: Option<&mut scopes::CertificateMemo>,
    ) -> Result<Self> {
        const CTX: &str = "Paykit wire 5.2: stored message";
        let obj = Obj::of(value, CTX, "stored message")?;
        let cert = obj.req_obj("cert")?;
        let cert = SignedDoc {
            body: cert.req_str("body")?.to_owned(),
            sig: cert.req_str("sig")?.to_owned(),
        };
        let p = obj.req_obj("plaintext")?;
        let json = unb64(p.req_str("json")?).map_err(|_| bad(CTX, "json", "not base64url"))?;
        let plaintext = MessagePlaintext::from_parts(
            p.req_b64::<16>("sender_app")?,
            p.req_b64::<64>("signature")?,
            json,
        )?;
        Self::checked(
            obj.req_pubky("sender")?,
            &cert,
            plaintext,
            obj.opt_time("accepted_at")?,
            recipient,
            certs,
        )
    }

    fn out(&self) -> StoredOut {
        StoredOut {
            sender: pubky_id(&self.sender),
            cert: CertOut {
                body: self.cert.signed().body.clone(),
                sig: self.cert.signed().sig.clone(),
            },
            plaintext: PlaintextOut {
                sender_app: b64(&self.plaintext.sender_app_id()),
                signature: b64(&self.plaintext.signature()),
                json: b64(self.plaintext.json()),
            },
            accepted_at: self.accepted_at.map(rfc3339),
        }
    }

    /// The sender identity.
    pub fn sender(&self) -> [u8; 32] {
        self.sender
    }

    /// The sender's certificate, verified.
    pub fn cert(&self) -> &AppCert {
        &self.cert
    }

    /// The signed plaintext.
    pub fn plaintext(&self) -> &MessagePlaintext {
        &self.plaintext
    }

    /// The message's common fields.
    pub fn message(&self) -> &Message {
        &self.message
    }

    /// The body, read by its kind.
    pub fn body(&self) -> &Body {
        &self.body
    }

    /// The acceptance time at the recipient's inbox, when known.
    pub fn accepted_at(&self) -> Option<u64> {
        self.accepted_at
    }

    /// The message hash (Paykit wire 1.5).
    pub fn hash(&self) -> [u8; 32] {
        self.plaintext.hash()
    }

    /// The payee's message about `request`, its period details, receipt or cancellation, is
    /// from an app whose certificate may send it about that request: one holding
    /// `paykit_request`, or `paykit_request:<label>` for the request's label (Paykit spec 3.4,
    /// [`crate::kinds::may_send`]). The payer judges it wherever it reads the request the
    /// message names.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`]: the message is dropped with no effect, never stored, paid by or
    /// kept as a stop, and a record holding it is invalid.
    pub fn check_payee_sender(&self, request: &PaymentRequest) -> Result<()> {
        check_sender_for_request(
            &self.message,
            Side::Payee,
            self.cert.scopes(),
            request.label.as_ref(),
        )
    }
}

/// Which activity collection a record is in (Paykit spec 6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivitySide {
    /// `payer_activity`.
    Payer,
    /// `payee_activity`.
    Payee,
}

impl ActivitySide {
    /// The collection.
    pub fn collection(self) -> Collection {
        match self {
            Self::Payer => Collection::PayerActivity,
            Self::Payee => Collection::PayeeActivity,
        }
    }
}

/// Where a payment without a request's destination came from (Paykit wire 5.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DestinationSource {
    /// `request`.
    Request,
    /// `list`: a Private Payment List.
    List,
    /// `public`: the payee's public endpoints.
    Public,
}

/// The destination of a payment without a request (Paykit wire 5.3 `unrequested`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnrequestedDestination {
    /// The payee app.
    pub app_id: [u8; 16],
    /// The identifier paid.
    pub endpoint_id: PaymentEndpointIdentifier,
    /// The payload paid.
    pub payload: PaymentEndpointPayload,
    /// Where it came from.
    pub source: DestinationSource,
    /// The list's version, for a list.
    pub list_version: Option<ListVersion>,
    /// Whether the endpoint was single-use.
    pub single_use: bool,
    /// The asset and amount being paid, written with the `attempt` (Paykit wire 5.3).
    pub amount: PaymentAmount,
}

/// An entry of a payer's request record's `reassociations` (Paykit spec 8.3, Paykit wire
/// 5.3): the Allowance the user moved the request's Billing Periods to, from `from_period`
/// on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reassociation {
    /// The Allowance the periods are moved to.
    pub allowance_id: AllowanceId,
    /// The start, in Unix seconds as in `attempted_periods`, of the first Billing Period it
    /// covers.
    pub from_period: u64,
}

/// What an activity record is, by its messages' signed fields (Paykit wire 5.3 "Binding").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordBinding {
    /// A request record: its stored request's hash.
    Request {
        /// The request hash.
        request_hash: [u8; 32],
    },
    /// A Billing Period record: the request and period every message names.
    Period {
        /// The request hash.
        request_hash: [u8; 32],
        /// The Billing Period.
        billing_period: PeriodRef,
    },
    /// A payment without a request.
    Unrequested,
}

/// The settlement a payee's activity record names (Paykit wire 5.3, Settlement credited).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordedSettlement {
    /// The settlement the receipt is for, or, in the record of a payment without a request,
    /// the one received.
    Named(SettlementId),
    /// Beside the receipt of a request or a Billing Period: the payment method of the app that
    /// credited it named no settlement for the proof. `null` on the wire.
    NoneNamed,
}

impl RecordedSettlement {
    /// The settlement ID, where the record names one.
    pub fn id(&self) -> Option<&SettlementId> {
        match self {
            Self::Named(id) => Some(id),
            Self::NoneNamed => None,
        }
    }
}

/// An activity record value of `payer_activity` or `payee_activity` (Paykit wire 5.3): one
/// message per role.
#[derive(Clone, Debug)]
pub struct ActivityRecord {
    /// Which collection.
    pub side: ActivitySide,
    /// The other identity.
    pub counterparty: [u8; 32],
    /// The `payment_request`.
    pub request: Option<StoredMessage>,
    /// The acceptance or rejection.
    pub response: Option<StoredMessage>,
    /// A cancellation from either side.
    pub cancellation: Option<StoredMessage>,
    /// The proof.
    pub proof: Option<StoredMessage>,
    /// The receipt.
    pub receipt: Option<StoredMessage>,
    /// The period details, in a period record.
    pub period_details: Option<StoredMessage>,
    /// A period record's `request_hash` member.
    pub request_hash: Option<[u8; 32]>,
    /// A period record's `billing_period` member.
    pub billing_period: Option<PeriodRef>,
    /// A payment without a request's attempt.
    pub attempt_id: Option<AttemptId>,
    /// A payment without a request's destination.
    pub unrequested: Option<UnrequestedDestination>,
    /// A payee's record: the settlement its receipt is for, always there beside one, or, in
    /// the record of a payment without a request, the one received, from its first write.
    pub settlement: Option<RecordedSettlement>,
    /// The `msg_id`s the record reflects.
    pub msg_ids: Vec<String>,
    /// Informational, written by the last writer, never trusted.
    pub status: Option<String>,
    /// A payer's request record: the Allowance its first automatic payment was made under.
    pub allowance_id: Option<AllowanceId>,
    /// A payer's request record of a recurring request: the start, in Unix seconds, of every
    /// Billing Period that may have an open attempt; empty when absent.
    pub attempted_periods: Vec<u64>,
    /// The request record of a recurring request, on either side: the Billing Periods that were
    /// paid and whose own records may have moved; empty when absent.
    pub paid_periods: PaidPeriods,
    /// A period record: every other period details held for the period, in the order of
    /// Paykit wire 4.9; empty when absent.
    pub earlier_details: Vec<StoredMessage>,
    /// A payer's request record of a recurring request, beside `allowance_id`: the Allowances
    /// the user moved later Billing Periods to, by ascending `from_period`; empty when absent.
    pub reassociations: Vec<Reassociation>,
    /// A payer's request record, or a payer's period record: no app pays the occurrence
    /// automatically; in the request record of a recurring request, no executor accepts the
    /// request and no app pays one of its Billing Periods automatically (Paykit spec 8.2,
    /// 8.3). Never lifted once set.
    pub manual_only: bool,
    /// The members the writer doesn't know, kept as read (Paykit wire 5).
    pub unknown: UnknownMembers,
}

const ACTIVITY: &str = "Paykit wire 5.3: activity record";

/// The stored-message members of an activity record, the kinds each holds and the side that
/// sends them (Paykit wire 4.3, 5.3).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sends {
    Payee,
    Payer,
    Either,
}

const ROLES: [(&str, &[Kind], Sends); 6] = [
    ("request", &[Kind::PaymentRequest], Sends::Payee),
    (
        "response",
        &[
            Kind::PaymentRequestAcceptance,
            Kind::PaymentRequestRejection,
        ],
        Sends::Payer,
    ),
    (
        "cancellation",
        &[Kind::PaymentRequestCancellation],
        Sends::Either,
    ),
    ("proof", &[Kind::PaymentProof], Sends::Payer),
    ("receipt", &[Kind::PaymentReceipt], Sends::Payee),
    (
        "period_details",
        &[Kind::PaymentPeriodDetails],
        Sends::Payee,
    ),
];

/// The member of a period record that holds the other period details of its period (Paykit
/// wire 5.3), each read as `period_details` is.
const EARLIER_DETAILS: (&str, &[Kind], Sends) = (
    "earlier_details",
    &[Kind::PaymentPeriodDetails],
    Sends::Payee,
);

#[derive(Serialize)]
struct ActivityOut<'a> {
    v: u64,
    counterparty: String,
    request: Option<StoredOut>,
    response: Option<StoredOut>,
    cancellation: Option<StoredOut>,
    proof: Option<StoredOut>,
    receipt: Option<StoredOut>,
    unrequested: Option<Value>,
    attempt_id: Option<String>,
    /// Left out when absent; `null` says that the method named none (Paykit wire 5.3).
    #[serde(skip_serializing_if = "Option::is_none")]
    settlement_id: Option<Option<String>>,
    msg_ids: &'a [String],
    status: Option<&'a str>,
    period_details: Option<StoredOut>,
    request_hash: Option<String>,
    billing_period: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowance_id: Option<&'a str>,
    #[serde(skip_serializing_if = "<[u64]>::is_empty")]
    attempted_periods: &'a [u64],
    #[serde(skip_serializing_if = "PaidPeriods::is_empty")]
    paid_periods: &'a PaidPeriods,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    earlier_details: Vec<StoredOut>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    reassociations: Vec<ReassociationOut<'a>>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    manual_only: bool,
}

#[derive(Serialize)]
struct ReassociationOut<'a> {
    allowance_id: &'a str,
    from_period: u64,
}

/// Read `msg_ids` (Paykit wire 5.3), each a lower-case UUID v4, as its canonical list for a
/// record storing the messages `stored`: [`bounded_msg_ids`] of what it names. A reader
/// keeps no more than a writer would, so a record listing repeats, or more than 16 other
/// IDs, reads as the list its writer should have written.
fn read_msg_ids(obj: &Obj<'_>, stored: &[String]) -> Result<Vec<String>> {
    let mut named: Vec<String> = Vec::new();
    for id in obj.opt_arr("msg_ids")?.into_iter().flatten() {
        let id = id
            .as_str()
            .ok_or_else(|| bad(obj.ctx(), "msg_ids", "not a string"))?;
        pubky_dispatch_core::json::check_uuid_v4(id)
            .map_err(|_| bad(obj.ctx(), "msg_ids", "not a lower-case UUID v4"))?;
        named.push(id.to_owned());
    }
    Ok(bounded_msg_ids(stored, &named))
}

/// The `msg_ids` a writer writes (Paykit wire 5.3, 5.4): the canonical list,
/// [`bounded_msg_ids`] of the stored messages' IDs and `others`, each a lower-case UUID v4,
/// as readers read them (Dispatch wire 1.1).
///
/// # Errors
///
/// [`Error::Validation`] for an ID that isn't a lower-case UUID v4.
fn written_msg_ids(stored: &[String], others: &[String]) -> Result<Vec<String>> {
    let ids = bounded_msg_ids(stored, others);
    for id in &ids {
        pubky_dispatch_core::json::check_uuid_v4(id).map_err(|_| {
            Error::Validation(
                "Paykit wire 5.3: msg_ids: an ID that isn't a lower-case UUID v4".into(),
            )
        })?;
    }
    Ok(ids)
}

/// The `msg_id`s of stored messages, in order.
fn msg_ids_of<'a>(stored: impl IntoIterator<Item = &'a StoredMessage>) -> Vec<String> {
    stored
        .into_iter()
        .map(|s| s.message.msg_id.clone())
        .collect()
}

fn read_attempted_periods(obj: &Obj<'_>) -> Result<Vec<u64>> {
    let items = obj
        .opt_arr("attempted_periods")?
        .map_or(&[][..], Vec::as_slice);
    ensure(
        items.len() <= MAX_ATTEMPTED_PERIODS,
        "Paykit wire 5.3: attempted_periods lists at most 16 periods",
    )?;
    let out = items
        .iter()
        .map(|item| crate::json::as_int(item, obj.ctx(), "attempted_periods"))
        .collect::<Result<Vec<u64>>>()?;
    check_attempted_periods(&out)?;
    Ok(out)
}

/// The shape of `attempted_periods` (Paykit wire 5.3): at most 16, ascending, each once.
fn check_attempted_periods(periods: &[u64]) -> Result<()> {
    ensure(
        periods.len() <= MAX_ATTEMPTED_PERIODS,
        "Paykit wire 5.3: attempted_periods lists at most 16 periods",
    )?;
    ensure(
        periods.windows(2).all(|w| w.first() < w.get(1)),
        "Paykit wire 5.3: attempted_periods is ascending, each start once",
    )
}

fn read_unrequested(value: &Value) -> Result<UnrequestedDestination> {
    let u = Obj::of(value, ACTIVITY, "unrequested")?;
    let source = match u.req_str("source")? {
        "request" => DestinationSource::Request,
        "list" => DestinationSource::List,
        "public" => DestinationSource::Public,
        _ => {
            return Err(bad(
                ACTIVITY,
                "unrequested.source",
                "is request, list or public",
            ))
        }
    };
    let list_version = u
        .opt("list_version")
        .map(ListVersion::from_value)
        .transpose()?;
    if (source == DestinationSource::List) != list_version.is_some() {
        return Err(bad(
            ACTIVITY,
            "unrequested.list_version",
            "for a list, and only for a list",
        ));
    }
    Ok(UnrequestedDestination {
        app_id: u.req_app_id("app_id")?,
        endpoint_id: PaymentEndpointIdentifier::parse(u.req_str("endpoint_id")?)?,
        payload: PaymentEndpointPayload::parse(u.req_str("payload")?)?,
        source,
        list_version,
        single_use: u
            .opt_bool("single_use")?
            .ok_or_else(|| bad(ACTIVITY, "unrequested.single_use", "missing"))?,
        amount: crate::bodies::read_amount(u.req("amount")?, ACTIVITY, "unrequested.amount")?,
    })
}

fn read_reassociations(obj: &Obj<'_>) -> Result<Vec<Reassociation>> {
    let mut out = Vec::new();
    for item in obj.opt_arr("reassociations")?.into_iter().flatten() {
        let entry = Obj::of(item, ACTIVITY, "reassociations")?;
        out.push(Reassociation {
            allowance_id: AllowanceId::parse(entry.req_str("allowance_id")?)?,
            from_period: entry.req_int("from_period")?,
        });
    }
    Ok(out)
}

/// The shape of `reassociations` (Paykit wire 5.3): at most 16, `from_period` strictly
/// ascending, the first naming another Allowance than `allowance_id`, each another than the
/// entry before it.
fn check_reassociations(
    entries: &[Reassociation],
    allowance_id: Option<&AllowanceId>,
) -> Result<()> {
    ensure(
        entries.len() <= MAX_REASSOCIATIONS,
        "Paykit wire 5.3: reassociations lists at most 16 entries",
    )?;
    ensure(
        entries
            .windows(2)
            .all(|w| matches!(w, [a, b] if a.from_period < b.from_period)),
        "Paykit wire 5.3: reassociations is strictly ascending by from_period",
    )?;
    let mut before = allowance_id;
    for entry in entries {
        ensure(
            before.is_none_or(|b| b != &entry.allowance_id),
            "Paykit wire 5.3: a reassociation names the Allowance before it, allowance_id for the first",
        )?;
        before = Some(&entry.allowance_id);
    }
    Ok(())
}

/// Whether `start`, in Unix seconds, is the start of one of `recurrence`'s Billing Periods,
/// from the first through the last, in the unit the wire names periods by: the period's
/// `start_secs`, its `starts_at` cut to whole seconds (Paykit spec 8.2, Paykit wire 1.5,
/// 4.4). A period starting at `...00.500Z` is named by its second, `...00Z`, so the period
/// starting within that second is looked up.
fn is_period_start(recurrence: &Recurrence, start: u64) -> bool {
    recurrence.by_start_secs(start).ok().flatten().is_some()
}

fn unrequested_json(u: &UnrequestedDestination) -> Value {
    let mut map = Map::new();
    map.insert("app_id".into(), Value::String(zbase32_encode(&u.app_id)));
    map.insert(
        "endpoint_id".into(),
        Value::String(u.endpoint_id.as_str().into()),
    );
    if let Some(v) = u.list_version {
        map.insert("list_version".into(), v.to_value());
    }
    map.insert("payload".into(), Value::String(u.payload.as_str().into()));
    map.insert("single_use".into(), Value::Bool(u.single_use));
    let source = match u.source {
        DestinationSource::Request => "request",
        DestinationSource::List => "list",
        DestinationSource::Public => "public",
    };
    map.insert("source".into(), Value::String(source.into()));
    map.insert("amount".into(), crate::bodies::amount_json(&u.amount));
    Value::Object(map)
}

/// The request hash a stored message names at its place in `refs` (Paykit wire 5.3
/// "Binding"): its own hash for the request, second in a receipt, first otherwise.
fn named_request(role: &str, stored: &StoredMessage) -> Option<[u8; 32]> {
    match role {
        "request" => Some(stored.hash()),
        "receipt" => stored.message.refs.get(1).copied(),
        _ => stored.message.refs.first().copied(),
    }
}

/// A stored message's role, and the request and Billing Period it names.
type NamedBinding<'a> = (&'a str, Option<[u8; 32]>, Option<PeriodRef>);

impl ActivityRecord {
    /// An empty record of `side` with `counterparty`, which a writer fills before it writes
    /// it.
    pub fn new(side: ActivitySide, counterparty: [u8; 32]) -> Self {
        Self {
            side,
            counterparty,
            request: None,
            response: None,
            cancellation: None,
            proof: None,
            receipt: None,
            period_details: None,
            request_hash: None,
            billing_period: None,
            attempt_id: None,
            unrequested: None,
            settlement: None,
            msg_ids: Vec::new(),
            status: None,
            allowance_id: None,
            attempted_periods: Vec::new(),
            paid_periods: PaidPeriods::default(),
            earlier_details: Vec::new(),
            reassociations: Vec::new(),
            manual_only: false,
            unknown: UnknownMembers::default(),
        }
    }

    /// The stored messages, by role: the members of Paykit wire 5.3 in order, then each of
    /// `earlier_details`.
    pub fn stored(&self) -> Vec<(&'static str, &StoredMessage)> {
        let members = [
            ("request", &self.request),
            ("response", &self.response),
            ("cancellation", &self.cancellation),
            ("proof", &self.proof),
            ("receipt", &self.receipt),
            ("period_details", &self.period_details),
        ];
        members
            .into_iter()
            .filter_map(|(role, s)| s.as_ref().map(|s| (role, s)))
            .chain(self.earlier_details.iter().map(|s| (EARLIER_DETAILS.0, s)))
            .collect()
    }

    /// Every period details the record holds, `period_details` first, then
    /// `earlier_details`.
    pub fn details(&self) -> Vec<&StoredMessage> {
        self.period_details
            .iter()
            .chain(self.earlier_details.iter())
            .collect()
    }

    /// The `msg_id`s of the messages the record stores, by role.
    fn stored_msg_ids(&self) -> Vec<String> {
        msg_ids_of(self.stored().into_iter().map(|(_, s)| s))
    }

    fn payer_payee(&self, own: &[u8; 32]) -> ([u8; 32], [u8; 32]) {
        match self.side {
            ActivitySide::Payer => (*own, self.counterparty),
            ActivitySide::Payee => (self.counterparty, *own),
        }
    }

    /// Read an activity record value as the identity `own` holds it (Paykit wire 5.3): each
    /// stored message verified, from the side that sends its kind and addressed to the
    /// other; the binding; the `refs` that tie the messages to the request and the proof;
    /// and the members' rules.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] or [`Error::Dispatch`] naming the rule: the record is invalid.
    pub fn read(json: &[u8], own: &[u8; 32], side: ActivitySide) -> Result<Self> {
        Self::read_checked(json, own, side, None)
    }

    /// [`ActivityRecord::read`], with each stored message's certificate verified through
    /// `certs` ([`scopes::CertificateMemo`]): every other check runs in full.
    ///
    /// # Errors
    ///
    /// As [`ActivityRecord::read`].
    pub fn read_with(
        json: &[u8],
        own: &[u8; 32],
        side: ActivitySide,
        certs: &mut scopes::CertificateMemo,
    ) -> Result<Self> {
        Self::read_checked(json, own, side, Some(certs))
    }

    fn read_checked(
        json: &[u8],
        own: &[u8; 32],
        side: ActivitySide,
        mut certs: Option<&mut scopes::CertificateMemo>,
    ) -> Result<Self> {
        let map = parse_object(json, ACTIVITY)?;
        let obj = Obj::new(&map, ACTIVITY);
        check_v1(&obj)?;
        let counterparty = obj.req_pubky("counterparty")?;
        ensure(
            &counterparty != own,
            "Paykit wire 5.3: the counterparty is another identity",
        )?;
        let (payer, payee) = match side {
            ActivitySide::Payer => (*own, counterparty),
            ActivitySide::Payee => (counterparty, *own),
        };
        let mut roles: Vec<Option<StoredMessage>> = Vec::with_capacity(ROLES.len());
        for (role, kinds, sends) in ROLES {
            let Some(value) = obj.opt(role) else {
                roles.push(None);
                continue;
            };
            let sender = Obj::of(value, ACTIVITY, role)?.req_pubky("sender")?;
            let side_ok = match sends {
                Sends::Payee => sender == payee,
                Sends::Payer => sender == payer,
                Sends::Either => sender == payer || sender == payee,
            };
            ensure(
                side_ok,
                "Paykit wire 5.3: a stored message from the wrong side",
            )?;
            let recipient = if sender == payer { payee } else { payer };
            let stored = StoredMessage::read_checked(value, &recipient, certs.as_deref_mut())?;
            ensure(
                kinds.contains(&stored.body.kind()),
                "Paykit wire 5.3: a member holds another kind",
            )?;
            roles.push(Some(stored));
        }
        let [request, response, cancellation, proof, receipt, period_details]: [Option<
            StoredMessage,
        >; 6] = roles
            .try_into()
            .map_err(|_| Error::Invalid(format!("{ACTIVITY}: roles")))?;
        let earlier = obj
            .opt_arr(EARLIER_DETAILS.0)?
            .map_or(&[][..], Vec::as_slice);
        let mut earlier_details = Vec::with_capacity(earlier.len());
        for value in earlier {
            let sender = Obj::of(value, ACTIVITY, EARLIER_DETAILS.0)?.req_pubky("sender")?;
            ensure(
                sender == payee,
                "Paykit wire 5.3: a stored message from the wrong side",
            )?;
            let stored = StoredMessage::read_checked(value, &payer, certs.as_deref_mut())?;
            ensure(
                EARLIER_DETAILS.1.contains(&stored.body.kind()),
                "Paykit wire 5.3: a member holds another kind",
            )?;
            earlier_details.push(stored);
        }
        let manual_only = match obj.opt_bool("manual_only")? {
            None => false,
            Some(true) => true,
            Some(false) => return Err(bad(ACTIVITY, "manual_only", "is true or absent")),
        };
        // `null` has its own meaning only beside a payee's receipt; anywhere else it is an
        // absent member, as every other `null` (Paykit wire 5.3, Conventions).
        let settlement = match map.get("settlement_id") {
            Some(Value::Null) if side == ActivitySide::Payee && receipt.is_some() => {
                Some(RecordedSettlement::NoneNamed)
            }
            _ => obj
                .opt_str("settlement_id")?
                .map(|text| SettlementId::parse(text).map(RecordedSettlement::Named))
                .transpose()?,
        };
        // Checked before anything is collected of its ranges.
        let mut paid_periods = PaidPeriods::read(&obj)?;
        let (unknown, origins) = UnknownMembers::read(&map, &ACTIVITY_SHAPE);
        paid_periods.set_origins(&origins);
        let record = Self {
            side,
            counterparty,
            request,
            response,
            cancellation,
            proof,
            receipt,
            period_details,
            request_hash: obj.opt_b64::<32>("request_hash")?,
            billing_period: obj
                .opt("billing_period")
                .map(|p| PeriodRef::from_json(p, ACTIVITY))
                .transpose()?,
            attempt_id: obj.opt_b64::<16>("attempt_id")?.map(AttemptId::from_bytes),
            unrequested: obj.opt("unrequested").map(read_unrequested).transpose()?,
            settlement,
            msg_ids: Vec::new(),
            status: obj.opt_str("status")?.map(str::to_owned),
            allowance_id: obj
                .opt_str("allowance_id")?
                .map(AllowanceId::parse)
                .transpose()?,
            attempted_periods: read_attempted_periods(&obj)?,
            paid_periods,
            earlier_details,
            reassociations: read_reassociations(&obj)?,
            manual_only,
            unknown,
        };
        let mut record = record;
        record.msg_ids = read_msg_ids(&obj, &record.stored_msg_ids())?;
        record.check()?;
        Ok(record)
    }

    /// The record's rules (Paykit wire 5.3), the same for the reader and the writer: the
    /// stored messages are between the counterparty and one other identity, each of its
    /// role's kind, from the side that sends it and addressed to the other; the members'
    /// shapes; the binding; the members only some records carry, the settlement a payee's
    /// record names among them; the `refs` that tie the
    /// messages together; `attempt_id` and `unrequested.amount`, the stored proof's;
    /// `attempted_periods`, only in a payer's request record of a recurring request,
    /// ascending, each once, at most 16; `paid_periods`, only in the request record of a
    /// recurring request, of either side; `reassociations`, only in a payer's, beside `allowance_id`,
    /// each from a Billing Period start of the request; `manual_only`, only in a payer's
    /// request record or a payer's period record; and the period
    /// details ([`ActivityRecord::details`]), `period_details` the latest unless a proof names
    /// it.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] naming the rule: the record is invalid.
    fn check(&self) -> Result<()> {
        let mut own: Option<[u8; 32]> = None;
        for (role, stored) in self.stored() {
            let (kinds, sends) = ROLES
                .iter()
                .chain(std::iter::once(&EARLIER_DETAILS))
                .find(|(r, _, _)| *r == role)
                .map(|(_, k, s)| (*k, *s))
                .ok_or_else(|| Error::Invalid(format!("{ACTIVITY}: roles")))?;
            ensure(
                kinds.contains(&stored.body.kind()),
                "Paykit wire 5.3: a member holds another kind",
            )?;
            let (sender, to) = (stored.sender, stored.message.to);
            let other = if sender == self.counterparty {
                to
            } else {
                sender
            };
            ensure(
                (sender == self.counterparty || to == self.counterparty)
                    && other != self.counterparty
                    && own.is_none_or(|o| o == other),
                "Paykit wire 5.3: a stored message isn't between this identity and the counterparty",
            )?;
            own = Some(other);
            let (payer, payee) = self.payer_payee(&other);
            let side_ok = match sends {
                Sends::Payee => sender == payee,
                Sends::Payer => sender == payer,
                Sends::Either => sender == payer || sender == payee,
            };
            ensure(
                side_ok,
                "Paykit wire 5.3: a stored message from the wrong side",
            )?;
        }
        if let Some(p) = &self.billing_period {
            ensure(
                p.ends_at > p.starts_at,
                "Paykit wire 5.3: billing_period: ends_at isn't after starts_at",
            )?;
        }
        if let Some(u) = &self.unrequested {
            ensure(
                (u.source == DestinationSource::List) == u.list_version.is_some(),
                "Paykit wire 5.3: unrequested.list_version: for a list, and only for a list",
            )?;
        }
        check_attempted_periods(&self.attempted_periods)?;
        check_reassociations(&self.reassociations, self.allowance_id.as_ref())?;
        // Paykit wire 4.11: a receipt confirms the proof's attempt, of the proof's Billing
        // Period; in the record of a payment without a request, the record's attempt. Checked
        // before the binding, which would refuse a receipt of another period only as a
        // message of another period than the record's.
        let receipt = match self.receipt.as_ref().map(StoredMessage::body) {
            Some(Body::PaymentReceipt(r)) => Some(r),
            _ => None,
        };
        if let (Some(r), Some(Body::PaymentProof(p))) =
            (receipt, self.proof.as_ref().map(StoredMessage::body))
        {
            ensure(
                r.attempt_id == p.attempt_id && r.billing_period == p.billing_period,
                "Paykit wire 4.11: the receipt isn't of the stored proof's attempt and Billing Period",
            )?;
        }
        // Paykit spec 3.4: in a request record, of either side, the payee's messages but the
        // request are from an app the request's label lets send them.
        if let Some(request_stored) = &self.request {
            if let Body::PaymentRequest(request) = &request_stored.body {
                for (role, stored) in self.stored() {
                    if role != "request" && stored.sender == request_stored.sender {
                        stored.check_payee_sender(request)?;
                    }
                }
            }
        }
        let binding = self.binding()?;
        self.check_members(&binding)?;
        self.check_settlement(&binding)?;
        self.check_details()?;
        self.check_refs(&binding)?;
        if let (RecordBinding::Unrequested, Some(a), Some(Body::PaymentProof(p))) = (
            binding,
            self.attempt_id,
            self.proof.as_ref().map(StoredMessage::body),
        ) {
            ensure(
                p.attempt_id == a,
                "Paykit wire 5.3: attempt_id isn't the stored proof's",
            )?;
        }
        // Paykit wire 4.10: in the record of a payment without a request, the proof names the
        // list version exactly when it paid a list.
        if let (RecordBinding::Unrequested, Some(u), Some(Body::PaymentProof(p))) = (
            binding,
            &self.unrequested,
            self.proof.as_ref().map(StoredMessage::body),
        ) {
            ensure(
                p.list_version == u.list_version,
                "Paykit wire 4.10: the proof's list_version isn't the destination's",
            )?;
        }
        if let (RecordBinding::Unrequested, Some(a), Some(r)) = (binding, self.attempt_id, receipt)
        {
            ensure(
                r.attempt_id == a,
                "Paykit wire 4.11: the receipt isn't of the record's attempt_id",
            )?;
        }
        // Paykit wire 5.3: the destination's amount is the stored proof's.
        if let (RecordBinding::Unrequested, Some(amount), Some(Body::PaymentProof(p))) = (
            binding,
            self.unrequested.as_ref().map(|u| &u.amount),
            self.proof.as_ref().map(StoredMessage::body),
        ) {
            ensure(
                p.amount.as_ref() == Some(amount),
                "Paykit wire 5.3: unrequested.amount isn't the stored proof's",
            )?;
        }
        let recurring_request = matches!(
            self.request.as_ref().map(StoredMessage::body),
            Some(Body::PaymentRequest(r)) if r.is_recurring()
        );
        if !self.attempted_periods.is_empty() {
            ensure(
                self.side == ActivitySide::Payer && recurring_request,
                "Paykit wire 5.3: attempted_periods only in a payer's request record of a recurring request",
            )?;
        }
        ensure(
            self.paid_periods.is_empty() || recurring_request,
            "Paykit wire 5.3: paid_periods only in the request record of a recurring request",
        )?;
        if !self.reassociations.is_empty() {
            ensure(
                self.side == ActivitySide::Payer
                    && recurring_request
                    && self.allowance_id.is_some(),
                "Paykit wire 5.3: reassociations only in a payer's request record of a recurring request, beside allowance_id",
            )?;
        }
        // Paykit wire 5.3: each from_period is a Billing Period start of the stored request,
        // so no entry moves a time that names no period.
        if let Some(Body::PaymentRequest(PaymentRequest {
            recurrence: Some(recurrence),
            ..
        })) = self.request.as_ref().map(StoredMessage::body)
        {
            ensure(
                self.reassociations
                    .iter()
                    .all(|r| is_period_start(recurrence, r.from_period)),
                "Paykit wire 5.3: a reassociation's from_period isn't a Billing Period start of the request",
            )?;
        }
        if self.manual_only {
            let request = matches!(binding, RecordBinding::Request { .. });
            let period = matches!(binding, RecordBinding::Period { .. });
            ensure(
                self.side == ActivitySide::Payer && (request || period),
                "Paykit wire 5.3: manual_only only in a payer's request record or a payer's period record",
            )?;
        }
        Ok(())
    }

    /// The period details a period record holds (Paykit wire 4.9, 5.3): `earlier_details` in
    /// order, no two as late as each other, and `period_details` the latest of them, or, once
    /// the record holds a proof that names details, those.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] naming the rule: the record is invalid.
    fn check_details(&self) -> Result<()> {
        use std::cmp::Ordering;
        if self.earlier_details.is_empty() {
            return Ok(());
        }
        let Some(current) = &self.period_details else {
            return invalid("Paykit wire 5.3: earlier_details without period_details");
        };
        ensure(
            self.earlier_details.windows(2).all(|w| {
                matches!(w, [a, b] if crate::bodies::period_details_order(&a.message, &b.message) == Ordering::Less)
            }),
            "Paykit wire 5.3: earlier_details isn't in the order of Paykit wire 4.9, each as late as no other",
        )?;
        let named = self
            .proof
            .as_ref()
            .and_then(|p| p.message.refs.get(1).copied());
        for earlier in &self.earlier_details {
            let order = crate::bodies::period_details_order(&current.message, &earlier.message);
            ensure(
                order != Ordering::Equal,
                "Paykit wire 4.9: a period record holds two details as late as each other",
            )?;
            ensure(
                named.is_some() || order == Ordering::Greater,
                "Paykit wire 5.3: period_details isn't the latest details held, and no proof names it",
            )?;
        }
        Ok(())
    }

    /// What the record is, from its messages' signed fields (Paykit wire 5.3 "Binding"): a
    /// request record when it stores the request, whose messages all name it and no period;
    /// a period record when any message names a request or a period, or `request_hash` or
    /// `billing_period` is set, every message then naming the same request and period, or,
    /// for a payer's period record that holds no message, both set and nothing else but
    /// `manual_only`; else a payment without a request.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a record that breaks the binding: it is invalid.
    pub fn binding(&self) -> Result<RecordBinding> {
        let named: Vec<NamedBinding<'_>> = self
            .stored()
            .into_iter()
            .map(|(role, s)| {
                (
                    role,
                    named_request(role, s),
                    s.body.billing_period().copied(),
                )
            })
            .collect();
        if let Some(request) = &self.request {
            let hash = request.hash();
            for (_, h, p) in &named {
                ensure(
                    *h == Some(hash),
                    "Paykit wire 5.3: a stored message doesn't name the record's request",
                )?;
                ensure(
                    p.is_none(),
                    "Paykit wire 5.3: a message in a request record names a Billing Period",
                )?;
            }
            ensure(
                self.request_hash.is_none_or(|h| h == hash),
                "Paykit wire 5.3: request_hash isn't the stored request's",
            )?;
            return Ok(RecordBinding::Request { request_hash: hash });
        }
        let names_any = named.iter().any(|(_, h, p)| h.is_some() || p.is_some());
        if !names_any && self.request_hash.is_none() && self.billing_period.is_none() {
            return Ok(RecordBinding::Unrequested);
        }
        // A payer's period record that holds no message names its request and period by its
        // own members alone, as the record a `manual_only` mark creates (Paykit wire 5.3): it
        // binds nothing a reader acts on but what those members say.
        if let (true, Some(request_hash), Some(billing_period)) =
            (named.is_empty(), self.request_hash, self.billing_period)
        {
            ensure(
                self.side == ActivitySide::Payer && self.msg_ids.is_empty() && self.status.is_none(),
                "Paykit wire 5.3: a period record without a message is a payer's, holding only request_hash, billing_period and manual_only",
            )?;
            return Ok(RecordBinding::Period {
                request_hash,
                billing_period,
            });
        }
        let Some((_, Some(h), Some(p))) = named.first().copied() else {
            return invalid(
                "Paykit wire 5.3: a period record's message misses a binding field, or it has none",
            );
        };
        for (_, hk, pk) in &named {
            ensure(
                *hk == Some(h) && *pk == Some(p),
                "Paykit wire 5.3: a message names another request or period than the record's",
            )?;
        }
        ensure(
            self.request_hash.is_none_or(|x| x == h) && self.billing_period.is_none_or(|x| x == p),
            "Paykit wire 5.3: request_hash or billing_period isn't the messages'",
        )?;
        Ok(RecordBinding::Period {
            request_hash: h,
            billing_period: p,
        })
    }

    /// The members only some records carry (Paykit wire 5.3), against the record's binding
    /// and side: `request_hash` and `billing_period` only in a period record (as
    /// `earlier_details`, whose details each name their period, so the binding refuses them
    /// anywhere else), `attempt_id` and `unrequested` only in that of a payment without a request,
    /// and `allowance_id` and `reassociations` only in a payer's request record.
    /// `attempted_periods`, `paid_periods`, `reassociations` and `manual_only` are checked with
    /// the request they concern.
    ///
    /// Security: these members are unsigned. A record that carries one where its messages
    /// don't put it is invalid, so a writer can't make a record that reads as two kinds at
    /// once, such as a request record that also names an attempt of a payment without one.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] naming the member: the record is invalid.
    fn check_members(&self, binding: &RecordBinding) -> Result<()> {
        let period = matches!(binding, RecordBinding::Period { .. });
        let unrequested = matches!(binding, RecordBinding::Unrequested);
        let payer_request =
            matches!(binding, RecordBinding::Request { .. }) && self.side == ActivitySide::Payer;
        ensure(
            period || self.request_hash.is_none(),
            "Paykit wire 5.3: request_hash only in a period record",
        )?;
        ensure(
            period || self.billing_period.is_none(),
            "Paykit wire 5.3: billing_period only in a period record",
        )?;
        ensure(
            unrequested || self.attempt_id.is_none(),
            "Paykit wire 5.3: attempt_id only in the record of a payment without a request",
        )?;
        ensure(
            unrequested || self.unrequested.is_none(),
            "Paykit wire 5.3: unrequested only in the record of a payment without a request",
        )?;
        ensure(
            payer_request || self.allowance_id.is_none(),
            "Paykit wire 5.3: allowance_id only in a payer's request record",
        )?;
        ensure(
            payer_request || self.reassociations.is_empty(),
            "Paykit wire 5.3: reassociations only in a payer's request record",
        )
    }

    /// The settlement the record names (Paykit wire 5.3, Settlement credited): one, whatever
    /// the receipt, in a payee's record of a payment without a request; one, or that the
    /// method named none, exactly beside the receipt in a payee's request or period record;
    /// and none in a payer's.
    ///
    /// Security: a receipt whose record doesn't say what it was for is refused, never read as
    /// a credit of no settlement: a reader would miss it and credit the settlement again.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] naming the member: the record is invalid.
    fn check_settlement(&self, binding: &RecordBinding) -> Result<()> {
        if self.side == ActivitySide::Payer {
            return ensure(
                self.settlement.is_none(),
                "Paykit wire 5.3: settlement_id only in a payee's record",
            );
        }
        if matches!(binding, RecordBinding::Unrequested) {
            return ensure(
                matches!(self.settlement, Some(RecordedSettlement::Named(_))),
                "Paykit wire 5.3: a payee's record of a payment without a request names its settlement_id",
            );
        }
        ensure(
            self.receipt.is_none() || self.settlement.is_some(),
            "Paykit wire 5.3: a payee's record with a receipt has settlement_id",
        )?;
        ensure(
            self.receipt.is_some() || self.settlement.is_none(),
            "Paykit wire 5.3: a payee's request or period record has settlement_id only with its receipt",
        )
    }

    /// `refs` (Paykit wire 4.3): a response, cancellation and period details name the
    /// request first; a proof the request, then the period details it used; a receipt the
    /// proof, then the request.
    fn check_refs(&self, binding: &RecordBinding) -> Result<()> {
        let request_hash = match binding {
            RecordBinding::Request { request_hash }
            | RecordBinding::Period { request_hash, .. } => Some(*request_hash),
            RecordBinding::Unrequested => None,
        };
        for (role, stored) in self.stored() {
            let refs = &stored.message.refs;
            match role {
                "response" | "cancellation" | "period_details" | "earlier_details" | "proof"
                    if request_hash.is_some() =>
                {
                    ensure(
                        refs.first() == request_hash.as_ref(),
                        "Paykit wire 4.3: refs don't name the request first",
                    )?;
                }
                "receipt" => {
                    if let Some(proof) = &self.proof {
                        ensure(
                            refs.first() == Some(&proof.hash()),
                            "Paykit wire 4.11: a receipt's refs don't name the proof first",
                        )?;
                    }
                    if let Some(h) = &request_hash {
                        ensure(
                            refs.get(1) == Some(h),
                            "Paykit wire 4.11: a receipt's refs don't name the request second",
                        )?;
                    }
                }
                _ => {}
            }
        }
        if let (Some(proof), Some(details)) = (&self.proof, &self.period_details) {
            if let Some(used) = proof.message.refs.get(1) {
                ensure(
                    *used == details.hash(),
                    "Paykit wire 5.3: the stored period details aren't the ones the proof used",
                )?;
            }
        }
        Ok(())
    }

    /// The natural key the record sits at (Paykit wire 1.5, 5.3), from its binding: a
    /// request record at `lp(payee, request hash)`, a period record at `lp(payee, request
    /// hash, u64(period start))`, a payer's payment without a request at `lp(own, attempt
    /// ID)`, and a payee's at `lp(Payment Endpoint Identifier, settlement ID)`, of its proof's
    /// endpoint and the settlement the record names. No payment method is asked: one that
    /// names another settlement, or can't say now, leaves the record at its key.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a record without what its key needs, such as a payee's of a
    /// payment without a request that holds no proof.
    pub fn natural_key(&self, own: &[u8; 32]) -> Result<Vec<u8>> {
        let (_, payee) = self.payer_payee(own);
        Ok(match self.binding()? {
            RecordBinding::Request { request_hash } => {
                natural_key::request_record(&payee, &request_hash)
            }
            RecordBinding::Period {
                request_hash,
                billing_period,
            } => natural_key::period_record(&payee, &request_hash, billing_period.start_secs()),
            RecordBinding::Unrequested => match self.side {
                ActivitySide::Payer => natural_key::payer_payment_record(
                    own,
                    &self.attempt_id.ok_or_else(|| {
                        Error::Invalid(
                            "Paykit wire 5.3: a payment without a request names attempt_id".into(),
                        )
                    })?,
                ),
                ActivitySide::Payee => {
                    let Some(Body::PaymentProof(proof)) =
                        self.proof.as_ref().map(StoredMessage::body)
                    else {
                        return invalid(
                            "Paykit wire 5.3: a payee's record of a payment without a request holds its proof",
                        );
                    };
                    let Some(settlement) =
                        self.settlement.as_ref().and_then(RecordedSettlement::id)
                    else {
                        return invalid(
                            "Paykit wire 5.3: a payee's record of a payment without a request names its settlement_id",
                        );
                    };
                    natural_key::payee_payment_record(
                        &proof.payment_endpoint_identifier,
                        settlement.as_bytes(),
                    )
                }
            },
        })
    }

    /// The record key, recomputed with the reader's own naming key under the policy of
    /// `label` (Paykit wire 5.1, 5.3); a payer's record keeps the fixed policy whatever the
    /// label.
    ///
    /// # Errors
    ///
    /// As [`ActivityRecord::natural_key`].
    pub fn record_key(
        &self,
        own: &[u8; 32],
        naming_key: &NamingKey,
        label: Option<&Label>,
    ) -> Result<[u8; 32]> {
        self.side
            .collection()
            .record_key(own, naming_key, &self.natural_key(own)?, label)
    }

    /// "Labels" (Paykit spec 6, Paykit wire 5.3): in a `payee_activity` record under the
    /// policy of `label`, the stored request and every message from the payer carry that
    /// label; under the fixed policy (`None`) none does. The payee's own messages but the
    /// request aren't checked. A `payer_activity` record isn't checked.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`]: the record is invalid.
    pub fn check_label(&self, label: Option<&Label>) -> Result<()> {
        if self.side != ActivitySide::Payee {
            return Ok(());
        }
        for (role, stored) in self.stored() {
            if role != "request" && stored.sender != self.counterparty {
                continue;
            }
            ensure(
                stored.body.label() == label,
                "Paykit wire 5.3: a message names another label than the record's policy",
            )?;
        }
        Ok(())
    }

    /// Read an activity record at `key` under `policy_label` (Paykit wire 5.1, 5.3): the
    /// record reads, its labels are its policy's, and it sits at the key recomputed with the
    /// reader's own naming key ([`ActivityRecord::natural_key`]).
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] or [`Error::Dispatch`]: the reader doesn't act on it.
    pub fn bind(
        json: &[u8],
        own: &[u8; 32],
        side: ActivitySide,
        naming_key: &NamingKey,
        key: &[u8; 32],
        policy_label: Option<&Label>,
    ) -> Result<Self> {
        let record = Self::read(json, own, side)?;
        record.check_label(policy_label)?;
        ensure(
            &record.record_key(own, naming_key, policy_label)? == key,
            "Paykit wire 5.3: the record isn't at the key its messages name",
        )?;
        Ok(record)
    }

    /// Whether the record reflects a message: one it stores always, else one `msg_ids`
    /// names (Paykit wire 5.3).
    pub fn reflects(&self, msg_id: &str) -> bool {
        self.stored()
            .iter()
            .any(|(_, s)| s.message.msg_id == msg_id)
            || self.msg_ids.iter().any(|x| x == msg_id)
    }

    /// Whether the record carries the proof of a payment: then no app attempts its
    /// obligation, whatever the claim shows (Paykit spec 7.2).
    pub fn shows_paid(&self) -> bool {
        self.proof.is_some()
    }

    /// The Allowance a payer's request record names for the Billing Period starting at
    /// `start`, in Unix seconds (Paykit spec 8.3, Paykit wire 5.3): that of the last entry of
    /// `reassociations` starting at or before it, else `allowance_id`. An attempt on the
    /// period counts under it, whether made early or not.
    pub fn allowance_for(&self, start: u64) -> Option<&AllowanceId> {
        self.reassociations
            .iter()
            .rev()
            .find(|r| r.from_period <= start)
            .map(|r| &r.allowance_id)
            .or(self.allowance_id.as_ref())
    }

    /// "Seen roles", "Seen Allowance" and "Seen marks" (Paykit wire 5.3, Dispatch spec 8.2): a
    /// reader that holds `self` ignores, and shows with its writer, a later write of the same
    /// record that drops or replaces a message in a role it saw; that drops period details it
    /// saw, in `period_details` or `earlier_details`; that changes or drops the
    /// `allowance_id` or an entry of `reassociations` it saw, or adds an entry not after the
    /// last it saw; that changes or drops the settlement it saw the record name, or that none
    /// was named; that doesn't note a paid Billing Period it saw noted; or that drops a
    /// `manual_only` it saw. These hold whatever version the write builds on, so they apply to
    /// a reader that holds an older one too. A later write moves `period_details` only to
    /// later details, or, when it stores the proof, to the details the proof names: both
    /// records are valid, and the later keeps every details seen.
    ///
    /// A reader that holds the version the write builds on checks
    /// [`ActivityRecord::check_later_write_built_on`] instead.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] naming the rule `later` breaks.
    pub fn check_later_write(&self, later: &ActivityRecord) -> Result<()> {
        // Records built in code are held to the reader's rules first (Paykit wire 5.3).
        self.check()?;
        later.check()?;
        self.check_same_record(later)?;
        let later_roles = later.stored();
        for (role, seen) in self.stored() {
            if role == "period_details" || role == EARLIER_DETAILS.0 {
                continue;
            }
            let now = later_roles
                .iter()
                .find(|(r, _)| *r == role)
                .map(|(_, s)| *s);
            ensure(
                now.is_some_and(|n| n.hash() == seen.hash()),
                "Paykit wire 5.3: a later write drops or replaces a message in a role seen",
            )?;
        }
        // Paykit wire 4.9: each details stays valid until its own expiry, so none replaces
        // another. Other details as late as those seen, an equivocation, can't come beside
        // them: a valid record holds no two details as late as each other.
        let (seen, now) = (self.details(), later.details());
        ensure(
            seen.iter()
                .all(|s| now.iter().any(|n| n.hash() == s.hash())),
            "Paykit wire 5.3: a later write drops period details seen",
        )?;
        // Where period_details may move follows: a valid record holds the latest details in
        // it unless its proof names others, and a later write keeps every details seen, so
        // only the write that stores a proof naming earlier details moves it back.
        if let Some(seen) = &self.allowance_id {
            ensure(
                later.allowance_id.as_ref() == Some(seen),
                "Paykit wire 5.3: a later write changes or drops the allowance_id seen",
            )?;
        }
        if let Some(seen) = &self.settlement {
            ensure(
                later.settlement.as_ref() == Some(seen),
                "Paykit wire 5.3: a later write changes or drops the settlement_id seen",
            )?;
        }
        // Entries only follow those seen: the list is strictly ascending, so an entry added
        // after them is after the last one seen.
        ensure(
            later.reassociations.starts_with(&self.reassociations),
            "Paykit wire 5.3: a later write changes or drops a reassociation seen",
        )?;
        ensure(
            later.paid_periods.keeps(&self.paid_periods),
            "Paykit wire 5.3: a later write drops a paid period seen",
        )?;
        ensure(
            !self.manual_only || later.manual_only,
            "Paykit wire 5.3: a later write drops the manual_only seen",
        )
    }

    /// [`ActivityRecord::check_later_write`] for a reader that holds the version `later`
    /// builds on, `self`: the write's `expected_version` is the version the reader holds.
    /// Such a reader also ignores and flags a write that adds a reassociation whose
    /// `from_period` is at or before a period of `self`'s `attempted_periods`, so a period
    /// attempted early stays under the Allowance it was attempted under (Paykit spec 8.2,
    /// 8.3, Paykit wire 5.3 "Seen Allowance").
    ///
    /// A reader that holds another version doesn't check that rule: the version the write
    /// builds on may have dropped a period its own lists, once its attempt ended, and a
    /// period attempted after the reassociation, early or not, counts under it.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] naming the rule `later` breaks.
    pub fn check_later_write_built_on(&self, later: &ActivityRecord) -> Result<()> {
        self.check_later_write(later)?;
        let added = later.reassociations.get(self.reassociations.len()..);
        ensure(
            added.into_iter().flatten().all(|entry| {
                self.attempted_periods
                    .iter()
                    .all(|start| entry.from_period > *start)
            }),
            "Paykit wire 5.3: a later write adds a reassociation at or before an attempted period",
        )
    }

    /// Two versions of one activity record (Paykit wire 5.3): the same collection and
    /// counterparty, the same binding (request, Billing Period, or a payment without a
    /// request), and, for a payment without a request, the `attempt_id` held.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for another record.
    fn check_same_record(&self, later: &ActivityRecord) -> Result<()> {
        ensure(
            self.side == later.side
                && self.counterparty == later.counterparty
                && self.binding()? == later.binding()?
                && self.attempt_id.is_none_or(|a| later.attempt_id == Some(a)),
            "Paykit wire 5.3: a later write is another record's",
        )
    }

    /// "Attempted periods" (Paykit wire 5.3): a reader that holds the version a write was
    /// built on (`self`) checks every listed period `later` drops: the write's `conditions`
    /// carry a `claim_step` condition on that period's claim, the obligation of (payee,
    /// request hash, start) with the reader's naming key. An entry that names no Billing
    /// Period start of the request fences nothing, so it is dropped without a condition: no
    /// claim stands behind it. Returns the entries dropped.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a dropped period without its condition: the write is ignored
    /// and flagged, and the reader keeps the period listed.
    pub fn check_dropped_periods(
        &self,
        later: &ActivityRecord,
        conditions: &[Condition],
        own: &[u8; 32],
        naming_key: &NamingKey,
    ) -> Result<Vec<u64>> {
        // Records built in code are held to the reader's rules first (Paykit wire 5.3).
        self.check()?;
        later.check()?;
        self.check_same_record(later)?;
        let RecordBinding::Request { request_hash } = self.binding()? else {
            return invalid("Paykit wire 5.3: attempted_periods belong to a request record");
        };
        let (_, payee) = self.payer_payee(own);
        let recurrence = match self.request.as_ref().map(StoredMessage::body) {
            Some(Body::PaymentRequest(r)) => r.recurrence.as_ref(),
            _ => None,
        };
        let mut dropped = Vec::new();
        for start in &self.attempted_periods {
            if later.attempted_periods.contains(start) {
                continue;
            }
            if !recurrence.is_some_and(|r| is_period_start(r, *start)) {
                dropped.push(*start);
                continue;
            }
            let claim = request_obligation(naming_key, &payee, &request_hash, *start);
            ensure(
                conditions.iter().any(|c| {
                    matches!(c, Condition::ClaimStep { claim_key, .. } if *claim_key == claim)
                }),
                "Paykit wire 5.3: a write drops a listed period without a claim_step condition on its claim",
            )?;
            dropped.push(*start);
        }
        Ok(dropped)
    }

    /// Write the record value: every member, `null` for absent, but `allowance_id` and
    /// `settlement_id` when absent, `manual_only` when false, and `attempted_periods`,
    /// `paid_periods`, `earlier_details` and `reassociations` when empty, which are left out; `msg_ids` as its
    /// canonical list, [`bounded_msg_ids`] of the stored messages and `msg_ids`; and the
    /// members it doesn't know as it read them, [`ActivityRecord::unknown`] (Paykit wire 5,
    /// 5.3). The record's rules are checked first, as a reader checks them, so the writer
    /// never writes a record its readers refuse.
    ///
    /// # Errors
    ///
    /// [`Error::Validation`] for a record that breaks a rule of Paykit wire 5.3, and
    /// [`Error::Invalid`] if the value can't be written.
    pub fn to_json(&self) -> Result<Vec<u8>> {
        self.check().map_err(Error::into_validation)?;
        self.json_unchecked()
    }

    /// Write the record value without its rules, for the vector tests' rejection cases, which
    /// readers must refuse (Paykit wire 5.3). Test-only: no production build has it.
    #[cfg(feature = "test-vectors")]
    #[doc(hidden)]
    pub fn to_json_unchecked(&self) -> Result<Vec<u8>> {
        self.json_unchecked()
    }

    fn json_unchecked(&self) -> Result<Vec<u8>> {
        let msg_ids = written_msg_ids(&self.stored_msg_ids(), &self.msg_ids)?;
        self.write(&self.out(&msg_ids))
    }

    /// Whether the period record has room for `details` too (Paykit wire 5.3 "Room for period
    /// details"): holding them, it still takes everything it may get later, a proof and a
    /// receipt of the largest size, the longest settlement ID, and the newest other
    /// `msg_id`s. The payee sends, and the payer stores, no details without room. Both count
    /// alike, an `accepted_at` for each details and `manual_only`, so the payee, whose own
    /// messages carry no acceptance time, stops no later than the payer.
    pub fn has_room_for_details(&self, details: &StoredMessage) -> bool {
        let missing = usize::from(self.proof.is_none()) + usize::from(self.receipt.is_none());
        // Every `msg_id` is as long as another, a UUID.
        let ids = self.stored().len() + 1 + missing + RECENT_MSG_IDS;
        let msg_ids = vec![details.message.msg_id.clone(); ids];
        let mut full = self.out(&msg_ids);
        full.earlier_details.push(details.out());
        for held in full
            .period_details
            .iter_mut()
            .chain(&mut full.earlier_details)
        {
            held.accepted_at.get_or_insert_with(|| rfc3339(0));
        }
        full.proof.get_or_insert_with(StoredOut::largest);
        full.receipt.get_or_insert_with(StoredOut::largest);
        full.settlement_id
            .get_or_insert_with(|| Some(b64(&[0; MAX_SETTLEMENT_ID_LEN])));
        full.status = Some("receipted");
        full.manual_only = true;
        self.write(&full)
            .is_ok_and(|json| json.len() <= MAX_JSON_LEN)
    }

    /// The members of the record value, with `msg_ids` as given.
    fn out<'a>(&'a self, msg_ids: &'a [String]) -> ActivityOut<'a> {
        ActivityOut {
            v: 1,
            counterparty: pubky_id(&self.counterparty),
            request: self.request.as_ref().map(StoredMessage::out),
            response: self.response.as_ref().map(StoredMessage::out),
            cancellation: self.cancellation.as_ref().map(StoredMessage::out),
            proof: self.proof.as_ref().map(StoredMessage::out),
            receipt: self.receipt.as_ref().map(StoredMessage::out),
            unrequested: self.unrequested.as_ref().map(unrequested_json),
            attempt_id: self.attempt_id.map(AttemptId::to_text),
            settlement_id: self
                .settlement
                .as_ref()
                .map(|s| s.id().map(SettlementId::to_text)),
            msg_ids,
            status: self.status.as_deref(),
            period_details: self.period_details.as_ref().map(StoredMessage::out),
            request_hash: self.request_hash.map(|h| b64(&h)),
            billing_period: self.billing_period.map(|p| p.to_json()),
            allowance_id: self.allowance_id.as_ref().map(AllowanceId::as_str),
            attempted_periods: &self.attempted_periods,
            paid_periods: &self.paid_periods,
            earlier_details: self
                .earlier_details
                .iter()
                .map(StoredMessage::out)
                .collect(),
            reassociations: self
                .reassociations
                .iter()
                .map(|r| ReassociationOut {
                    allowance_id: r.allowance_id.as_str(),
                    from_period: r.from_period,
                })
                .collect(),
            manual_only: self.manual_only,
        }
    }

    /// `out` as JSON, with the members the record doesn't know as it read them.
    fn write(&self, out: &ActivityOut<'_>) -> Result<Vec<u8>> {
        let json = serde_json::to_vec(out)
            .map_err(|_| Error::Invalid(format!("{ACTIVITY}: can't be written")))?;
        self.unknown
            .write_into(json, &ACTIVITY_SHAPE, &self.paid_periods.origins())
    }
}

/// The condition the `record.put` adding a reassociation for the Billing Period starting at
/// `from_period`, in Unix seconds, carries (Paykit wire 5.3 "Seen Allowance"):
/// `server_time_in(null, from_period)`, so the period hasn't started on the service's clock.
/// The bound is the period's second, `from_period` seconds: a period starting within that
/// second, such as at `...00.500Z`, starts at or after it, so the write never applies once
/// the period has started.
///
/// # Errors
///
/// [`Error::Validation`] for a start past the last time Dispatch wire 1.6 writes.
pub fn reassociation_condition(from_period: u64) -> Result<Condition> {
    let end = from_period
        .checked_mul(1000)
        .filter(|ms| *ms <= pubky_dispatch_core::time::MAX_TIME_MS)
        .ok_or_else(|| {
            Error::Validation(
                "Paykit wire 5.3: from_period past the last time Dispatch wire 1.6 writes".into(),
            )
        })?;
    Ok(Condition::ServerTimeIn {
        start: None,
        end: Some(end),
    })
}

/// A single-use endpoint used, in a `payment_lists` record (Paykit wire 5.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsedEndpoint {
    /// The list version it was in.
    pub version: ListVersion,
    /// The identifier.
    pub endpoint: PaymentEndpointIdentifier,
    /// The attempt whose batch reserved it.
    pub attempt_id: AttemptId,
    /// Where it was read, for the members its writer doesn't know (Paykit wire 5).
    pub origin: Origin,
}

/// A `payment_lists` record value (Paykit wire 5.4): the latest Private Payment List of one
/// payee app, and the single-use endpoints of it used.
#[derive(Clone, Debug)]
pub struct PaymentListRecord {
    /// The payee.
    pub payee: [u8; 32],
    /// The publishing app.
    pub app_id: [u8; 16],
    /// The latest `private_payment_list`.
    pub list: StoredMessage,
    /// Single-use endpoints used. An entry naming another version than `list`'s consumes
    /// nothing, and isn't written.
    pub used: Vec<UsedEndpoint>,
    /// The `msg_id`s the record reflects.
    pub msg_ids: Vec<String>,
    /// The members the writer doesn't know, kept as read (Paykit wire 5).
    pub unknown: UnknownMembers,
}

const LISTS: &str = "Paykit wire 5.4: payment_lists";

#[derive(Serialize)]
struct ListOut<'a> {
    v: u64,
    payee: String,
    app_id: String,
    list: StoredOut,
    used: Vec<UsedOut>,
    msg_ids: &'a [String],
}

#[derive(Serialize)]
struct UsedOut {
    version: ListVersion,
    endpoint: String,
    attempt_id: String,
}

impl PaymentListRecord {
    /// Read a `payment_lists` value held by `own` (Paykit wire 5.4): the stored list
    /// verifies, addressed to this identity, from `payee` and its app `app_id`.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] or [`Error::Dispatch`] naming the rule.
    pub fn read(json: &[u8], own: &[u8; 32]) -> Result<Self> {
        let map = parse_object(json, LISTS)?;
        let obj = Obj::new(&map, LISTS);
        check_v1(&obj)?;
        let payee = obj.req_pubky("payee")?;
        let app_id = obj.req_app_id("app_id")?;
        let list = StoredMessage::read(obj.req("list")?, own)?;
        let msg_ids = read_msg_ids(&obj, &msg_ids_of([&list]))?;
        let (unknown, origins) = UnknownMembers::read(&map, &LIST_SHAPE);
        let mut used = Vec::new();
        for (i, item) in obj.opt_arr("used")?.into_iter().flatten().enumerate() {
            let u = Obj::of(item, LISTS, "used")?;
            used.push(UsedEndpoint {
                version: ListVersion::from_value(u.req("version")?)?,
                endpoint: PaymentEndpointIdentifier::parse(u.req_str("endpoint")?)?,
                attempt_id: AttemptId::from_bytes(u.req_b64::<16>("attempt_id")?),
                origin: origins.at(&format!("/used/{i}")),
            });
        }
        let record = Self {
            payee,
            app_id,
            list,
            used,
            msg_ids,
            unknown,
        };
        record.check()?;
        Ok(record)
    }

    /// The record's rules (Paykit wire 5.4), the same for the reader and the writer: the
    /// stored list is a `private_payment_list` from `payee` and its app `app_id`, addressed
    /// to another identity.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] naming the rule.
    fn check(&self) -> Result<()> {
        ensure(
            self.list.body.kind() == Kind::PrivatePaymentList,
            "Paykit wire 5.4: list holds another kind than private_payment_list",
        )?;
        ensure(
            self.list.sender == self.payee && self.list.message.to != self.payee,
            "Paykit wire 5.4: the stored list's sender identity isn't payee",
        )?;
        ensure(
            self.list.message.from.app_id == self.app_id,
            "Paykit wire 5.4: the stored list's sender app isn't app_id",
        )
    }

    /// The held-to-later rule of a `payment_lists` record (Paykit wire 4.13, 5.4, Dispatch spec
    /// 8.2): a reader that holds `self` ignores, and shows with its writer, a later write of
    /// another payee app or recipient, or one whose list is older than the one it holds, or of
    /// the same `version` but another message, by hash; and one of the same list that drops a
    /// single-use endpoint of it seen used, which could then be paid twice. A later write
    /// holding the same list, its `used` grown, or a list of a greater `version`, is taken.
    ///
    /// Security: the used endpoints of a list go only with that list. An app pays only from
    /// the list the record holds, no lower version replaces it, and the batch that marks a
    /// single-use endpoint writes this record at the version its app read (Paykit spec 7.2
    /// step 1), so none is payable again.
    ///
    /// Security: a publishing app's versions only grow per recipient (Paykit wire 4.13), so two
    /// lists of one version with other content are an equivocation; neither replaces the one
    /// held.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] naming the rule `later` breaks.
    pub fn check_later_write(&self, later: &PaymentListRecord) -> Result<()> {
        // Records built in code are held to the reader's rules first (Paykit wire 5.4).
        self.check()?;
        later.check()?;
        ensure(
            self.payee == later.payee && self.app_id == later.app_id,
            "Paykit wire 5.4: a later write is another payee app's list record",
        )?;
        // List versions and `used` entries are scoped to one publishing app and recipient
        // (Paykit wire 4.13, 5.4).
        ensure(
            later.list.message().to == self.list.message().to,
            "Paykit wire 5.4: a later write is addressed to another recipient",
        )?;
        let (held, now) = (self.list_version()?, later.list_version()?);
        ensure(
            now > held || (now == held && later.list.hash() == self.list.hash()),
            "Paykit wire 4.13: a later write holds an older list, or another list of the same version",
        )?;
        ensure(
            now > held
                || self
                    .used
                    .iter()
                    .filter(|u| u.version == held)
                    .all(|u| later.used.contains(u)),
            "Paykit wire 5.4: a later write drops a single-use endpoint seen used",
        )
    }

    /// The `version` of the list held.
    fn list_version(&self) -> Result<ListVersion> {
        match self.list.body() {
            Body::PrivatePaymentList(list) => Ok(list.version),
            _ => invalid("Paykit wire 5.4: list holds another kind than private_payment_list"),
        }
    }

    /// The record key, for `own` with the reader's own naming key (Paykit wire 1.5):
    /// `lp(payee, app ID)` in `payment_lists`.
    ///
    /// # Errors
    ///
    /// [`Error::Dispatch`] if the policy hash can't be computed.
    pub fn record_key(&self, own: &[u8; 32], naming_key: &NamingKey) -> Result<[u8; 32]> {
        Collection::PaymentLists.record_key(
            own,
            naming_key,
            &natural_key::payment_list(&self.payee, &self.app_id),
            None,
        )
    }

    /// The binding rule (Paykit wire 5.4, Dispatch spec 8.2): read the record at `key` and act
    /// on it only if it is the key derived from `payee` and `app_id`.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] or [`Error::Dispatch`]: the reader doesn't act on it and flags it.
    pub fn bind(
        json: &[u8],
        own: &[u8; 32],
        naming_key: &NamingKey,
        key: &[u8; 32],
    ) -> Result<Self> {
        let record = Self::read(json, own)?;
        ensure(
            &record.record_key(own, naming_key)? == key,
            "Paykit wire 5.4: the record isn't at the key derived from payee and app_id",
        )?;
        Ok(record)
    }

    /// Write the record value, only the `used` entries of the list it holds, `msg_ids` as its
    /// canonical list, [`bounded_msg_ids`] of the stored list and `msg_ids`, and the members
    /// it doesn't know as it read them (Paykit wire 5, 5.3, 5.4), after the record's rules, as
    /// a reader checks them.
    ///
    /// # Errors
    ///
    /// [`Error::Validation`] for a record that breaks a rule of Paykit wire 5.4, and
    /// [`Error::Invalid`] if the value can't be written.
    pub fn to_json(&self) -> Result<Vec<u8>> {
        self.check().map_err(Error::into_validation)?;
        let version = self.list_version()?;
        let used = || self.used.iter().filter(|u| u.version == version);
        let msg_ids = written_msg_ids(&msg_ids_of([&self.list]), &self.msg_ids)?;
        let out = ListOut {
            v: 1,
            payee: pubky_id(&self.payee),
            app_id: zbase32_encode(&self.app_id),
            list: self.list.out(),
            used: used()
                .map(|u| UsedOut {
                    version: u.version,
                    endpoint: u.endpoint.as_str().into(),
                    attempt_id: u.attempt_id.to_text(),
                })
                .collect(),
            msg_ids: &msg_ids,
        };
        let json = serde_json::to_vec(&out)
            .map_err(|_| Error::Invalid(format!("{LISTS}: can't be written")))?;
        let origins: Vec<(String, Origin)> = used()
            .enumerate()
            .map(|(i, u)| (format!("/used/{i}"), u.origin))
            .collect();
        self.unknown.write_into(json, &LIST_SHAPE, &origins)
    }
}

/// A `block_floor` record value (Paykit wire 5.6): the identity's block floor, the time
/// before which a one-time request, by its signed `created_at` less the clock tolerance, is
/// paid only by hand (Paykit spec 8.1, "Blocked counterparties").
///
/// Security: the floor only rises. A reader that holds a floor ignores a later write of a
/// lower one ([`BlockFloorRecord::check_later_write`]), so a writer that lost a raise, or a
/// service that serves an older write, can't lower it; the highest floor an app has seen is
/// the one it applies. The record sits under the permanent policy of Paykit wire 5.1, so no
/// app deletes it and the service refuses a delete in every generation. It defines no
/// `lost_to_delete`: a member of that name is one the reader doesn't know, kept as read on a
/// rewrite and never a restriction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockFloorRecord {
    /// The floor, in Unix milliseconds.
    pub floor_ms: u64,
    /// The members the writer doesn't know, kept as read (Paykit wire 5).
    pub unknown: UnknownMembers,
}

const FLOOR: &str = "Paykit wire 5.6: block_floor";

/// A `block_floor` record value (Paykit wire 5.6).
static FLOOR_SHAPE: Shape = Shape {
    name: "block_floor",
    id: &[],
    carried: false,
    members: &[("v", Member::Leaf), ("floor", Member::Leaf)],
};

#[derive(Serialize)]
struct FloorOut {
    v: u64,
    floor: String,
}

impl BlockFloorRecord {
    /// A record of `floor_ms`, built in code.
    pub fn new(floor_ms: u64) -> Self {
        Self {
            floor_ms,
            unknown: UnknownMembers::default(),
        }
    }

    /// Read a `block_floor` value (Paykit wire 5.6).
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] naming the rule.
    pub fn read(json: &[u8]) -> Result<Self> {
        let map = parse_object(json, FLOOR)?;
        let obj = Obj::new(&map, FLOOR);
        check_v1(&obj)?;
        let floor_ms = obj.req_time("floor")?;
        let (unknown, _) = UnknownMembers::read(&map, &FLOOR_SHAPE);
        Ok(Self { floor_ms, unknown })
    }

    /// The held-to-later rule of the `block_floor` record (Paykit wire 5.6, Dispatch spec 8.2):
    /// a reader that holds `self` ignores, and shows with its writer, a later write of a lower
    /// floor. A later write of the same floor or a higher one is taken.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] naming the rule `later` breaks.
    pub fn check_later_write(&self, later: &BlockFloorRecord) -> Result<()> {
        ensure(
            later.floor_ms >= self.floor_ms,
            "Paykit wire 5.6: a later write lowers the block floor",
        )
    }

    /// The record raised to `to_ms`: the higher of its floor and `to_ms`, the members it
    /// doesn't know kept. `None` when its floor is already at least `to_ms`, so nothing is
    /// written.
    pub fn raised(&self, to_ms: u64) -> Option<Self> {
        (to_ms > self.floor_ms).then(|| Self {
            floor_ms: to_ms,
            unknown: self.unknown.clone(),
        })
    }

    /// The record key, with the reader's own naming key (Paykit wire 1.5): `lp(own identity)`
    /// in `block_floor`.
    ///
    /// # Errors
    ///
    /// [`Error::Dispatch`] if the policy hash can't be computed.
    pub fn record_key(own: &[u8; 32], naming_key: &NamingKey) -> Result<[u8; 32]> {
        Collection::BlockFloor.record_key(own, naming_key, &natural_key::block_floor(own), None)
    }

    /// The binding rule (Paykit wire 5.6, Dispatch spec 8.2): read the record at `key` and act
    /// on it only if it is the key derived from the reader's own identity.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] or [`Error::Dispatch`]: the reader doesn't act on it and flags it.
    pub fn bind(
        json: &[u8],
        own: &[u8; 32],
        naming_key: &NamingKey,
        key: &[u8; 32],
    ) -> Result<Self> {
        let record = Self::read(json)?;
        ensure(
            &Self::record_key(own, naming_key)? == key,
            "Paykit wire 5.6: the record isn't at the key derived from the own identity",
        )?;
        Ok(record)
    }

    /// Write the record value, with the members it doesn't know as it read them (Paykit wire
    /// 5, 5.6).
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] if the value can't be written.
    pub fn to_json(&self) -> Result<Vec<u8>> {
        let out = FloorOut {
            v: 1,
            floor: rfc3339(self.floor_ms),
        };
        let json = serde_json::to_vec(&out)
            .map_err(|_| Error::Invalid(format!("{FLOOR}: can't be written")))?;
        self.unknown.write_into(json, &FLOOR_SHAPE, &[])
    }
}

/// A `private_list_publications` record value (Paykit wire 5.8): a publishing app's counter
/// of the Private Payment Lists it sends one recipient in one generation of its identity,
/// naming the newest list reserved.
///
/// Security: a list's `version` is `{generation, counter}` of the write that reserved it, so
/// the counter only rises while the account is in that generation. A reader that holds a
/// write ignores a later one with a lower counter, or the same counter with another message
/// ([`ListPublicationRecord::check_later_write`]): an app that saw a counter never reserves
/// below it again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListPublicationRecord {
    /// The publishing app.
    pub publisher: [u8; 16],
    /// The recipient identity.
    pub recipient: [u8; 32],
    /// The publishing identity's generation the counter counts in.
    pub generation: u64,
    /// The counter of the newest list reserved: that list's `version` is `{generation,
    /// counter}`.
    pub counter: u64,
    /// That list message's `msg_id`.
    pub msg_id: String,
    /// That list message's hash (Paykit wire 1.5).
    pub message_hash: [u8; 32],
    /// The members the writer doesn't know, kept as read (Paykit wire 5).
    pub unknown: UnknownMembers,
}

const PUBLICATIONS: &str = "Paykit wire 5.8: private_list_publications";

/// A `private_list_publications` record value (Paykit wire 5.8).
static PUBLICATION_SHAPE: Shape = Shape {
    name: "private_list_publications",
    id: &[],
    carried: false,
    members: &[
        ("v", Member::Leaf),
        ("publisher", Member::Leaf),
        ("recipient", Member::Leaf),
        ("generation", Member::Leaf),
        ("counter", Member::Leaf),
        ("msg_id", Member::Leaf),
        ("message_hash", Member::Leaf),
    ],
};

#[derive(Serialize)]
struct PublicationOut<'a> {
    v: u64,
    publisher: String,
    recipient: String,
    generation: u64,
    counter: u64,
    msg_id: &'a str,
    message_hash: String,
}

impl ListPublicationRecord {
    /// Read a `private_list_publications` value (Paykit wire 5.8).
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] naming the rule.
    pub fn read(json: &[u8]) -> Result<Self> {
        let map = parse_object(json, PUBLICATIONS)?;
        let obj = Obj::new(&map, PUBLICATIONS);
        check_v1(&obj)?;
        let (unknown, _) = UnknownMembers::read(&map, &PUBLICATION_SHAPE);
        let record = Self {
            publisher: obj.req_app_id("publisher")?,
            recipient: obj.req_pubky("recipient")?,
            generation: obj.req_int("generation")?,
            counter: obj.req_int("counter")?,
            msg_id: obj.req_str("msg_id")?.to_owned(),
            message_hash: obj.req_b64::<32>("message_hash")?,
            unknown,
        };
        record.check()?;
        Ok(record)
    }

    /// The record's rules (Paykit wire 5.8), the same for the reader and the writer: a
    /// generation and a counter from 1, and a `msg_id` that is a lower-case UUID v4.
    fn check(&self) -> Result<()> {
        ensure(
            self.generation >= 1 && self.counter >= 1,
            "Paykit wire 5.8: generation and counter start at 1",
        )?;
        ensure(
            pubky_dispatch_core::json::check_uuid_v4(&self.msg_id).is_ok(),
            "Paykit wire 5.8: msg_id isn't a lower-case UUID v4",
        )
    }

    /// The seen-counters rule (Paykit wire 5.8, Dispatch spec 8.2): a reader that holds `self`
    /// ignores, and shows with its writer, a later write of a lower counter, or of the same
    /// counter naming another message. A later write of a higher counter, or the very write
    /// held, is taken.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] naming the rule `later` breaks.
    pub fn check_later_write(&self, later: &ListPublicationRecord) -> Result<()> {
        ensure(
            later.publisher == self.publisher && later.recipient == self.recipient && later.generation == self.generation,
            "Paykit wire 5.8: a later write changes the publisher, recipient or generation of the key",
        )?;
        let same = later.msg_id == self.msg_id && later.message_hash == self.message_hash;
        ensure(
            later.counter > self.counter || (later.counter == self.counter && same),
            "Paykit wire 5.8: a later write lowers the counter, or names another list at it",
        )
    }

    /// Write the record value, with the members it doesn't know as it read them (Paykit wire
    /// 5, 5.8), after the record's rules, as a reader checks them; the value written reads
    /// back.
    ///
    /// # Errors
    ///
    /// [`Error::Validation`] for a record that breaks a rule of Paykit wire 5.8, or whose
    /// counter or generation is past the largest Dispatch integer; [`Error::Invalid`] if the
    /// value can't be written.
    pub fn to_json(&self) -> Result<Vec<u8>> {
        self.check().map_err(Error::into_validation)?;
        let out = PublicationOut {
            v: 1,
            publisher: zbase32_encode(&self.publisher),
            recipient: pubky_id(&self.recipient),
            generation: self.generation,
            counter: self.counter,
            msg_id: &self.msg_id,
            message_hash: b64(&self.message_hash),
        };
        let json = serde_json::to_vec(&out)
            .map_err(|_| Error::Invalid(format!("{PUBLICATIONS}: can't be written")))?;
        let json = self.unknown.write_into(json, &PUBLICATION_SHAPE, &[])?;
        match Self::read(&json) {
            Ok(_) => Ok(json),
            Err(_) => Err(Error::Validation(format!(
                "{PUBLICATIONS}: the value written doesn't read back"
            ))),
        }
    }
}

/// The most marks a `settlements` bucket holds (Paykit wire 5.7): the round number under the
/// 8,547 whose JSON fits the 262,140 bytes of the largest value (Dispatch wire 6.2).
pub const MAX_SETTLEMENT_MARKS: usize = 8_500;

/// The bytes of one settlement mark: the settlement's tag (12 bytes), the occurrence's kind
/// (1 byte), the occurrence's tag (8 bytes) and the day (2 bytes) (Paykit wire 5.7).
pub const SETTLEMENT_MARK_LEN: usize = MARK_DAY_AT + 2;

/// Where a mark's day starts, after the settlement's tag, the kind and the occurrence's tag.
const MARK_DAY_AT: usize = SETTLEMENT_TAG_LEN + 1 + OCCURRENCE_TAG_LEN;

/// The kinds of occurrence this version credits a settlement to (Paykit wire 5.7). A mark can
/// name another kind, of a later version ([`SettlementMark::kind`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OccurrenceKind {
    /// `1`: a one-time request.
    OneTimeRequest,
    /// `2`: a Billing Period of a recurring request.
    BillingPeriod,
    /// `3`: a payment without a request.
    PaymentWithoutRequest,
}

impl OccurrenceKind {
    /// The kind's byte in a mark.
    pub fn code(self) -> u8 {
        match self {
            Self::OneTimeRequest => 1,
            Self::BillingPeriod => 2,
            Self::PaymentWithoutRequest => 3,
        }
    }
}

/// One settlement mark of a `settlements` bucket (Paykit wire 5.7): a settlement the identity
/// has credited, and the occurrence it was credited to. It names no counterparty, amount,
/// label or settlement ID, since every payee app reads every bucket (Paykit spec 3.1, 12).
///
/// Marks compare in the byte order of their encoding ([`SettlementMark::to_bytes`]), the
/// order a bucket holds them in. The members hold every byte, so a mark is written again as it
/// was read, also one of a kind this version doesn't know.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SettlementMark {
    /// Bytes 2 to 13 of the settlement's tag ([`crate::derive::mark_settlement_tag`]).
    pub settlement: [u8; SETTLEMENT_TAG_LEN],
    /// The kind of what the settlement was credited to: an [`OccurrenceKind::code`], or another
    /// byte, of a later version. The settlement of such a mark is credited all the same, to
    /// another occurrence than any this version knows.
    pub kind: u8,
    /// The occurrence's tag ([`crate::derive::occurrence_tag`]).
    pub occurrence: [u8; OCCURRENCE_TAG_LEN],
    /// The day of the credit or, if that is later, of the payment: whole days since 1 January
    /// 1970 UTC. It decides no credit. It is kept for a later version, which can then tell the
    /// marks old enough to move out of the bucket.
    pub day: u16,
}

/// The milliseconds of a day.
const DAY_MS: u64 = 86_400_000;

impl SettlementMark {
    /// The mark of a settlement, by its full tag ([`crate::derive::settlement_tag`]), credited
    /// to the occurrence of `kind` whose tag is `occurrence`. `dated_ms`, in Unix milliseconds,
    /// is the later of the payment's verified time and the service time of the credit: the mark
    /// keeps its day, or the last day it can name, in 2149, for a later one.
    pub fn new(
        settlement_tag: &[u8; 32],
        kind: OccurrenceKind,
        occurrence: [u8; OCCURRENCE_TAG_LEN],
        dated_ms: u64,
    ) -> Self {
        Self {
            settlement: mark_settlement_tag(settlement_tag),
            kind: kind.code(),
            occurrence,
            day: u16::try_from(dated_ms / DAY_MS).unwrap_or(u16::MAX),
        }
    }

    /// Whether the mark names the occurrence of `kind` whose tag is `occurrence`.
    pub fn names(&self, kind: OccurrenceKind, occurrence: &[u8; OCCURRENCE_TAG_LEN]) -> bool {
        self.kind == kind.code() && self.occurrence == *occurrence
    }

    /// What was credited to what: the mark without its day. Two marks alike in it are the same
    /// credit, which two apps can date differently around a provider loss (Paykit wire 5.7,
    /// Seen marks).
    fn credit(&self) -> (&[u8; SETTLEMENT_TAG_LEN], u8, &[u8; OCCURRENCE_TAG_LEN]) {
        (&self.settlement, self.kind, &self.occurrence)
    }

    /// The mark's 23 bytes: settlement tag, kind, occurrence tag, and the day, big-endian.
    pub fn to_bytes(&self) -> [u8; SETTLEMENT_MARK_LEN] {
        let mut out = [0; SETTLEMENT_MARK_LEN];
        out[..SETTLEMENT_TAG_LEN].copy_from_slice(&self.settlement);
        out[SETTLEMENT_TAG_LEN] = self.kind;
        out[SETTLEMENT_TAG_LEN + 1..MARK_DAY_AT].copy_from_slice(&self.occurrence);
        out[MARK_DAY_AT..].copy_from_slice(&self.day.to_be_bytes());
        out
    }

    /// The mark of 23 bytes. Any 23 bytes are a mark: a kind this version doesn't know is kept
    /// (Paykit wire 5.7, Kinds).
    pub fn from_bytes(bytes: &[u8; SETTLEMENT_MARK_LEN]) -> Self {
        let mut settlement = [0; SETTLEMENT_TAG_LEN];
        settlement.copy_from_slice(&bytes[..SETTLEMENT_TAG_LEN]);
        let mut occurrence = [0; OCCURRENCE_TAG_LEN];
        occurrence.copy_from_slice(&bytes[SETTLEMENT_TAG_LEN + 1..MARK_DAY_AT]);
        Self {
            settlement,
            kind: bytes[SETTLEMENT_TAG_LEN],
            occurrence,
            day: u16::from_be_bytes([bytes[MARK_DAY_AT], bytes[MARK_DAY_AT + 1]]),
        }
    }
}

/// What adding a mark to a bucket gives.
#[derive(Clone, Debug, PartialEq, Eq)]
enum MarkAdded {
    /// The bucket with the mark in its place.
    Added(SettlementBucket),
    /// The bucket already holds this mark of the settlement.
    Marked(SettlementMark),
    /// The bucket holds 8,500 marks and none of the settlement.
    Full,
}

/// Every mark an app has seen in one settlement bucket, those that didn't fit in it too
/// (Paykit wire 5.7, Seen marks). Marks enter only from buckets bound at that bucket's key
/// ([`SeenMarks::add`]), which keeps another bucket's marks out. Binding checks a value
/// against its key; it can't tell a value the app read from the service from one it made
/// up. So the caller adds only values it read at the Dispatch, never a
/// [`CreditDecision::Credit`] bucket before its write has applied. The app keeps the values
/// it read durably and adds them again after a restart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeenMarks {
    bucket: u16,
    marks: Vec<SettlementMark>,
}

impl SeenMarks {
    /// No mark seen yet in bucket `bucket`.
    pub fn new(bucket: u16) -> Self {
        Self {
            bucket,
            marks: Vec::new(),
        }
    }

    /// Restore marks that the owner previously retained from verified reads of this
    /// bucket. Distinct occurrences for one tag remain distinct evidence.
    ///
    /// # Errors
    ///
    /// [`Error::Validation`] when the bucket number is outside the wire range.
    pub fn from_retained(bucket: u16, mut marks: Vec<SettlementMark>) -> Result<Self> {
        ensure(
            bucket < SETTLEMENT_BUCKETS,
            "Paykit wire 5.7: invalid settlement bucket number",
        )?;
        marks.sort();
        marks.dedup();
        Ok(Self { bucket, marks })
    }

    /// The bucket the marks were read from.
    pub fn bucket(&self) -> u16 {
        self.bucket
    }

    /// The marks, in ascending byte order, each once.
    pub fn marks(&self) -> &[SettlementMark] {
        &self.marks
    }

    /// Add every mark of a value read and bound at this bucket's key.
    ///
    /// # Errors
    ///
    /// [`Error::Validation`] for a value of another bucket.
    pub fn add(&mut self, read: &SettlementBucket) -> Result<()> {
        self.same_bucket(read.bucket)?;
        self.marks.extend_from_slice(&read.marks);
        self.marks.sort();
        self.marks.dedup();
        Ok(())
    }

    fn same_bucket(&self, bucket: u16) -> Result<()> {
        if self.bucket == bucket {
            Ok(())
        } else {
            Err(Error::Validation(
                "Paykit wire 5.7: seen marks of another bucket".into(),
            ))
        }
    }
}

/// What merging the marks a reader has seen into a bucket's current write gives
/// ([`SettlementBucket::merged_with_seen`], [`SettlementBucket::merged_with`]; Paykit wire 5.7,
/// Seen marks and Over capacity).
///
/// `twice` lists the settlements the merged marks name with two occurrences, each once, in
/// ascending order: the merge keeps the lower mark, and the app shows its user that each may
/// be credited twice. `show_writer` is whether the current write raises a seen mark to a
/// higher mark of its settlement, or drops a seen mark while holding fewer than 8,500 marks:
/// the app shows that write with its writer. A full write lacking seen marks isn't shown, as
/// they may be marks that didn't fit. Two marks that differ in their day alone are the same
/// credit: the merge keeps the lower, the earlier day, and tells nothing of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SeenMerge {
    /// The current write holds every seen mark, or a lower mark of its settlement, and every
    /// member of the merged copy: nothing to write.
    Holds {
        /// The settlements named with two occurrences.
        twice: Vec<[u8; SETTLEMENT_TAG_LEN]>,
    },
    /// The current write lacks a seen mark, or a member of the merged copy: the app writes
    /// `bucket` at the current write's version, with every mark of the write and every seen
    /// mark, the lower where two name one settlement.
    WriteBack {
        /// The bucket to write.
        bucket: SettlementBucket,
        /// The settlements named with two occurrences.
        twice: Vec<[u8; SETTLEMENT_TAG_LEN]>,
        /// Whether the current write is shown with its writer.
        show_writer: bool,
    },
    /// The marks to hold exceed 8,500 (Over capacity). The app keeps every seen mark, those
    /// that don't fit too, and tells its host once per bucket (`SettlementBucketFull`).
    OverCapacity {
        /// The full bucket to write at the current write's version: the current write's
        /// settlements, then the other seen marks in ascending byte order while places remain.
        /// `None` when the current write already is that bucket: nothing to write.
        bucket: Option<SettlementBucket>,
        /// The settlements named with two occurrences.
        twice: Vec<[u8; SETTLEMENT_TAG_LEN]>,
        /// Whether the current write is shown with its writer.
        show_writer: bool,
    },
}

/// The marks a merge holds, before it is told as a [`SeenMerge`].
struct MarkMerge {
    marks: Vec<SettlementMark>,
    twice: Vec<[u8; SETTLEMENT_TAG_LEN]>,
    show_writer: bool,
    over: bool,
}

/// The current write of a settlement's bucket, as the read before a credit found it at the
/// Dispatch (Paykit wire 5.7, Reading).
#[derive(Clone, Copy, Debug)]
pub enum CurrentBucket<'a> {
    /// No current value at the bucket's key.
    Absent,
    /// A current hosted absence after a declared provider loss. The caller established that
    /// the missing bucket predates the loss and this payment is eligible under Section 8.1
    /// step 4. Its retained marks still count and must be included in the new bucket.
    AbsentAfterLoss,
    /// A current write that doesn't open or that the app doesn't take, or a view that shows
    /// the bucket divergent (Paykit spec 6, Settlement marks). A read that says nothing of the
    /// bucket now has no current write: the decision waits for a later read (Section 8.1
    /// step 4).
    Unopened,
    /// The opened plaintext of the current write, read at `key`.
    Opened {
        /// The plaintext.
        json: &'a [u8],
        /// The record key the write was read at.
        key: &'a [u8; 32],
    },
}

/// What a credit of a settlement may do, from its bucket's current write and the marks the app
/// has seen in it ([`SettlementBucket::decide_credit`]; Paykit wire 5.7; Paykit spec 8.1
/// step 4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CreditDecision {
    /// The credit's batch writes `bucket`, at the version read or as a new bucket, beside
    /// the receipt: the current write with every seen mark and the mark in its place.
    Credit {
        /// The bucket to write.
        bucket: SettlementBucket,
        /// The settlements the merged marks name with two occurrences (see [`SeenMerge`]).
        twice: Vec<[u8; SETTLEMENT_TAG_LEN]>,
        /// Whether the current write is shown with its writer (see [`SeenMerge`]).
        show_writer: bool,
    },
    /// The bucket or the app's seen marks hold this mark of the settlement: it is credited
    /// already, to the occurrence the mark names, whatever the user confirms.
    Marked(SettlementMark),
    /// The bucket's key holds no value although the app has seen marks in it, so it may have
    /// held a mark of this settlement the app never saw. No automatic credit. After a
    /// provider loss the caller applies the provider-loss rule of Paykit spec 8.1 step 4;
    /// without one, a bucket gone that the app has seen is a rollback, and the caller raises
    /// the rollback alarm (Paykit wire 5.7, Reading; Paykit spec 6, Settlement marks).
    Lost,
    /// The bucket can't take the mark (Full, Over capacity): the settlement is credited only
    /// by hand, its receipt stored without a mark; the host is told once per bucket
    /// (`SettlementBucketFull`). The batch that stores that receipt carries a
    /// `record_version` condition on the bucket at the version of the read the caller passed
    /// in (Paykit wire 5.7, Writing).
    Full,
    /// The current write doesn't open, read or bind, or is divergent: the settlement may
    /// already be credited, and is credited only by hand once the user has been shown that
    /// it may be (`CreditNeedsUser`). The batch that stores that receipt carries a
    /// `record_version` condition on the bucket at the version of the read the caller passed
    /// in (Paykit wire 5.7, Writing).
    NeedsUser,
}

/// A `settlements` bucket record value, read and bound at its bucket's key (Paykit wire 5.7):
/// the marks of the settlements of one bucket that any own payee app has credited, labelled
/// or not, in strictly ascending order of settlement tag, at most 8,500.
///
/// Security: this library builds a bucket only from a value bound at its key
/// ([`SettlementBucket::bind`]), from a merge of such buckets, or from
/// [`SettlementBucket::decide_credit`], the one call that adds a mark no bound value held.
/// Binding checks a value against its key; it can't tell a value the caller read from the
/// service from one it made up. So the caller binds only values it read at the Dispatch, and
/// treats a [`CreditDecision::Credit`] bucket as unwritten until its batch applies. No writer
/// removes or changes a mark, so a reader that has seen a mark shows a later write that drops
/// it or raises it, and writes the bucket back with every mark it has seen
/// ([`SettlementBucket::merged_with_seen`]). A mark outlives the activity record that credited
/// it, so a settlement shown again over a deleted record isn't credited twice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettlementBucket {
    bucket: u16,
    marks: Vec<SettlementMark>,
    /// The members the writer doesn't know, kept as read (Paykit wire 5).
    unknown: UnknownMembers,
}

const SETTLEMENTS: &str = "Paykit wire 5.7: settlements";

/// A `settlements` bucket value (Paykit wire 5.7).
static SETTLEMENTS_SHAPE: Shape = Shape {
    name: "settlements",
    id: &[],
    carried: false,
    members: &[("v", Member::Leaf), ("marks", Member::Leaf)],
};

#[derive(Serialize)]
struct SettlementsOut {
    v: u64,
    marks: String,
}

/// Check marks as a bucket holds them: at least one, at most 8,500, in strictly ascending
/// settlement-tag order.
fn check_marks(marks: &[SettlementMark]) -> Result<()> {
    if marks.is_empty() {
        return Err(bad(SETTLEMENTS, "marks", "no mark"));
    }
    if marks.len() > MAX_SETTLEMENT_MARKS {
        return Err(bad(SETTLEMENTS, "marks", "more than 8,500 marks"));
    }
    for pair in marks.windows(2) {
        match pair[0].settlement.cmp(&pair[1].settlement) {
            std::cmp::Ordering::Less => {}
            std::cmp::Ordering::Equal => {
                return Err(bad(SETTLEMENTS, "marks", "a settlement named twice"));
            }
            std::cmp::Ordering::Greater => {
                return Err(bad(SETTLEMENTS, "marks", "not in ascending order"));
            }
        }
    }
    Ok(())
}

impl SettlementBucket {
    /// An empty bucket `bucket`, the base of a credit at a key with no value.
    fn new(bucket: u16) -> Self {
        Self {
            bucket,
            marks: Vec::new(),
            unknown: UnknownMembers::default(),
        }
    }

    fn check(&self) -> Result<()> {
        check_marks(&self.marks)
    }

    /// The bucket's number.
    pub fn bucket(&self) -> u16 {
        self.bucket
    }

    /// The bucket's marks, in ascending order.
    pub fn marks(&self) -> &[SettlementMark] {
        &self.marks
    }

    /// Read a `settlements` bucket value as bucket `bucket` (Paykit wire 5.7). Refuses every
    /// value no writer produces: malformed or unordered marks, none, more than 8,500, or a
    /// settlement named twice. Marks of a kind it doesn't know (Paykit wire 5.7, Kinds) and
    /// members it doesn't know (Dispatch wire 1.1) are kept as read.
    fn read(json: &[u8], bucket: u16) -> Result<Self> {
        let map = parse_object(json, SETTLEMENTS)?;
        let obj = Obj::new(&map, SETTLEMENTS);
        check_v1(&obj)?;
        let bytes =
            unb64(obj.req_str("marks")?).map_err(|_| bad(SETTLEMENTS, "marks", "not base64url"))?;
        if bytes.len() % SETTLEMENT_MARK_LEN != 0 {
            return Err(bad(SETTLEMENTS, "marks", "not a whole number of marks"));
        }
        let (chunks, _) = bytes.as_chunks::<SETTLEMENT_MARK_LEN>();
        let marks = chunks.iter().map(SettlementMark::from_bytes).collect();
        let (unknown, _) = UnknownMembers::read(&map, &SETTLEMENTS_SHAPE);
        let read = Self {
            bucket,
            marks,
            unknown,
        };
        read.check()?;
        Ok(read)
    }

    /// The bucket's mark of a settlement, by the part of its tag a mark stores.
    pub fn find(&self, settlement: &[u8; SETTLEMENT_TAG_LEN]) -> Option<&SettlementMark> {
        self.marks
            .binary_search_by(|m| m.settlement.cmp(settlement))
            .ok()
            .map(|i| &self.marks[i])
    }

    /// The bucket with `mark` added in its place, the members it doesn't know kept; or the
    /// bucket's mark of its settlement; or [`MarkAdded::Full`] when it holds 8,500 marks.
    fn add(&self, mark: SettlementMark) -> MarkAdded {
        match self
            .marks
            .binary_search_by(|m| m.settlement.cmp(&mark.settlement))
        {
            Ok(i) => MarkAdded::Marked(self.marks[i]),
            Err(_) if self.marks.len() >= MAX_SETTLEMENT_MARKS => MarkAdded::Full,
            Err(i) => {
                let mut bucket = self.clone();
                bucket.marks.insert(i, mark);
                MarkAdded::Added(bucket)
            }
        }
    }

    /// Decide a credit of the settlement whose full tag is `settlement_tag`
    /// ([`crate::derive::settlement_tag`]) to the occurrence of `kind` whose tag is
    /// `occurrence`, dated `dated_ms` ([`SettlementMark::new`]), from its bucket's current write
    /// and every mark the app has seen in that bucket (Paykit wire 5.7, Reading, Full; Paykit
    /// spec 8.1 step 4). The bucket and the mark derive from the tag, so the mark is never
    /// written into another bucket. The only way this library writes a mark no value read held.
    ///
    /// In order: a mark of the settlement the bucket or
    /// the seen marks hold makes it [`CreditDecision::Marked`]. An absent bucket the app has
    /// seen marks in is [`CreditDecision::Lost`] until the caller qualifies
    /// [`CurrentBucket::AbsentAfterLoss`]. A current write that doesn't open, read or
    /// bind is [`CreditDecision::NeedsUser`], and a bucket that can't take the mark once
    /// every seen mark is merged is [`CreditDecision::Full`]. Otherwise the credit writes the
    /// current write (empty when absent) with every seen mark and the mark.
    ///
    /// The caller reads the bucket at the Dispatch, never from its copy or a backup alone, and
    /// keeps the checks of Paykit wire 5.7, Reading, that this library can't make: the
    /// rollback alarm and the provider-loss rule of Paykit spec 8.1 step 4. The library holds
    /// no record version: the caller writes a [`CreditDecision::Credit`] bucket at the
    /// version it read, `{0, 0}` for an absent one, and conditions a receipt-only batch
    /// ([`CreditDecision::Full`], [`CreditDecision::NeedsUser`] by hand, or a bucket write
    /// refused for its size) on the bucket at the version of the read it passed in (Paykit
    /// wire 5.7, Writing).
    ///
    /// # Errors
    ///
    /// [`Error::Validation`] when `seen` holds the marks of another bucket.
    // Each input is a separate part of the decision, the first four those of the mark.
    #[allow(clippy::too_many_arguments)]
    pub fn decide_credit(
        settlement_tag: &[u8; 32],
        kind: OccurrenceKind,
        occurrence: [u8; OCCURRENCE_TAG_LEN],
        dated_ms: u64,
        own: &[u8; 32],
        naming_key: &NamingKey,
        current: CurrentBucket<'_>,
        seen: &SeenMarks,
    ) -> Result<CreditDecision> {
        let bucket = settlement_bucket(settlement_tag);
        seen.same_bucket(bucket)?;
        let mark = SettlementMark::new(settlement_tag, kind, occurrence, dated_ms);
        let read = match current {
            CurrentBucket::Absent | CurrentBucket::AbsentAfterLoss => Some(Self::new(bucket)),
            CurrentBucket::Unopened => None,
            CurrentBucket::Opened { json, key } => {
                Self::bind(json, bucket, own, naming_key, key).ok()
            }
        };
        let marked = seen
            .marks
            .iter()
            .chain(read.as_ref().and_then(|read| read.find(&mark.settlement)))
            .filter(|seen| seen.settlement == mark.settlement)
            .min();
        if let Some(marked) = marked {
            return Ok(CreditDecision::Marked(*marked));
        }
        if matches!(current, CurrentBucket::Absent) && !seen.marks.is_empty() {
            return Ok(CreditDecision::Lost);
        }
        let Some(read) = read else {
            return Ok(CreditDecision::NeedsUser);
        };
        // Over capacity the merged marks are 8,500 already, so the mark doesn't fit: Full.
        let merge = read.merge_marks(&seen.marks);
        let base = Self {
            marks: merge.marks,
            ..read
        };
        Ok(match base.add(mark) {
            MarkAdded::Added(bucket) => CreditDecision::Credit {
                bucket,
                twice: merge.twice,
                show_writer: merge.show_writer,
            },
            MarkAdded::Marked(marked) => CreditDecision::Marked(marked),
            MarkAdded::Full => CreditDecision::Full,
        })
    }

    /// The marks of this write merged with `seen`: the lower of two marks of one settlement,
    /// and over 8,500 the write's settlements, then the other seen marks in ascending byte
    /// order while places remain.
    fn merge_marks(&self, seen: &[SettlementMark]) -> MarkMerge {
        let full = self.marks.len() >= MAX_SETTLEMENT_MARKS;
        let show_writer = seen.iter().any(|mark| match self.find(&mark.settlement) {
            // A full write may lack seen marks that didn't fit: it isn't shown for that.
            None => !full,
            Some(held) => held.credit() > mark.credit(),
        });
        let mut all = self.marks.clone();
        all.extend_from_slice(seen);
        all.sort();
        all.dedup();
        let mut marks: Vec<SettlementMark> = Vec::with_capacity(all.len());
        let mut twice = Vec::new();
        for mark in all {
            match marks.last() {
                Some(last) if last.settlement == mark.settlement => {
                    if last.credit() != mark.credit() && twice.last() != Some(&mark.settlement) {
                        twice.push(mark.settlement);
                    }
                }
                _ => marks.push(mark),
            }
        }
        let over = marks.len() > MAX_SETTLEMENT_MARKS;
        if over {
            let (mut bounded, others): (Vec<_>, Vec<_>) = marks
                .into_iter()
                .partition(|mark| self.find(&mark.settlement).is_some());
            let room = MAX_SETTLEMENT_MARKS.saturating_sub(bounded.len());
            bounded.extend(others.into_iter().take(room));
            bounded.sort();
            marks = bounded;
        }
        MarkMerge {
            marks,
            twice,
            show_writer,
            over,
        }
    }

    /// Tell a merge holding `marks` and the members `unknown` over this current write as a
    /// [`SeenMerge`]: never a write equal to this one.
    fn told(&self, merge: MarkMerge, unknown: UnknownMembers, unknown_changed: bool) -> SeenMerge {
        let MarkMerge {
            marks,
            twice,
            show_writer,
            over,
        } = merge;
        if marks == self.marks && !unknown_changed {
            return if over {
                SeenMerge::OverCapacity {
                    bucket: None,
                    twice,
                    show_writer,
                }
            } else {
                SeenMerge::Holds { twice }
            };
        }
        let bucket = Self {
            marks,
            unknown,
            ..self.clone()
        };
        if over {
            SeenMerge::OverCapacity {
                bucket: Some(bucket),
                twice,
                show_writer,
            }
        } else {
            SeenMerge::WriteBack {
                bucket,
                twice,
                show_writer,
            }
        }
    }

    /// Merge the marks a reader has seen in this bucket into this current write (Paykit wire
    /// 5.7, Seen marks and Over capacity). Two marks of one settlement keep the lower, in byte
    /// order, and name the settlement in `twice`, even when nothing is written. The result is
    /// never a write equal to this one.
    ///
    /// # Errors
    ///
    /// [`Error::Validation`] when `seen` holds the marks of another bucket.
    pub fn merged_with_seen(&self, seen: &SeenMarks) -> Result<SeenMerge> {
        seen.same_bucket(self.bucket)?;
        let merge = self.merge_marks(&seen.marks);
        Ok(self.told(merge, self.unknown.clone(), false))
    }

    /// Merge another copy of this bucket into this current write, as
    /// [`SettlementBucket::merged_with_seen`] with the copy's marks, with the members neither
    /// writer knows from both: a member only the copy holds makes a write too.
    ///
    /// # Errors
    ///
    /// [`Error::Validation`] for a copy of another bucket; [`Error::Invalid`] when the two
    /// copies hold one unknown member with different values.
    pub fn merged_with(&self, copy: &SettlementBucket) -> Result<SeenMerge> {
        if self.bucket != copy.bucket {
            return Err(Error::Validation(
                "Paykit wire 5.7: a copy of another bucket".into(),
            ));
        }
        let merge = self.merge_marks(&copy.marks);
        let known = Self {
            marks: merge.marks.clone(),
            ..Self::new(self.bucket)
        }
        .known_json()?;
        let unknown = self
            .unknown
            .merge_identified(&copy.unknown, &known, &SETTLEMENTS_SHAPE)?;
        let unknown_changed = unknown.write_into(known.clone(), &SETTLEMENTS_SHAPE, &[])?
            != self.unknown.write_into(known, &SETTLEMENTS_SHAPE, &[])?;
        Ok(self.told(merge, unknown, unknown_changed))
    }

    /// The record key of bucket `bucket`, with the payee's own naming key (Paykit wire 1.5):
    /// `lp(u64(bucket))` in `settlements`, under its one policy.
    ///
    /// # Errors
    ///
    /// [`Error::Validation`] for a bucket past 1023; [`Error::Dispatch`] if the policy hash can't
    /// be computed.
    pub fn record_key(bucket: u16, own: &[u8; 32], naming_key: &NamingKey) -> Result<[u8; 32]> {
        if bucket >= SETTLEMENT_BUCKETS {
            return Err(Error::Validation(
                "Paykit wire 1.5: a settlement bucket is a number from 0 to 1023".into(),
            ));
        }
        Collection::Settlements.record_key(
            own,
            naming_key,
            &natural_key::settlement_bucket(bucket),
            None,
        )
    }

    /// The binding rule (Paykit wire 5.7, Dispatch spec 8.2): read the record at `key` as bucket
    /// `bucket` only if it is that bucket's key, under the collection's one policy.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`], [`Error::Validation`] or [`Error::Dispatch`]: the reader doesn't act
    /// on it and flags it.
    pub fn bind(
        json: &[u8],
        bucket: u16,
        own: &[u8; 32],
        naming_key: &NamingKey,
        key: &[u8; 32],
    ) -> Result<Self> {
        let collection_id = Collection::Settlements.id(own, naming_key);
        Self::bind_with_blinding(json, bucket, &collection_id, key, |input| {
            naming_key.record_blind(&collection_id, input)
        })
    }

    /// Bind a bucket using the host's naming-key operation and opaque `collection_id`
    /// (Paykit wire 5.7, Dispatch wire 1.5).
    ///
    /// # Errors
    ///
    /// The same errors as [`Self::bind`] for an invalid bucket or a different key.
    pub fn bind_with_blinding(
        json: &[u8],
        bucket: u16,
        collection_id: &[u8; 32],
        key: &[u8; 32],
        blind: impl FnOnce(&[u8]) -> [u8; 32],
    ) -> Result<Self> {
        ensure(
            bucket < SETTLEMENT_BUCKETS,
            "Paykit wire 5.7: invalid settlement bucket number",
        )?;
        let collection = Collection::Settlements;
        let expected = pubky_dispatch_core::ident::record_key_from_blinded(
            collection_id,
            &blind(&natural_key::settlement_bucket(bucket)),
            &collection.fixed_policy().hash()?,
        );
        ensure(
            &expected == key,
            "Paykit wire 5.7: the record isn't at the key of its bucket",
        )?;
        Self::read(json, bucket)
    }

    /// Bind a bucket using a caller-supplied record-key derivation for the bucket's natural key
    /// (Paykit wire 5.7, Dispatch spec 13.3).
    ///
    /// # Errors
    ///
    /// The same errors as [`Self::bind`] for an invalid bucket or a different key.
    pub fn bind_with_record_key(
        json: &[u8],
        bucket: u16,
        key: &[u8; 32],
        record_key: impl FnOnce(&[u8]) -> Option<[u8; 32]>,
    ) -> Result<Self> {
        ensure(
            bucket < SETTLEMENT_BUCKETS,
            "Paykit wire 5.7: invalid settlement bucket number",
        )?;
        let expected = record_key(&natural_key::settlement_bucket(bucket)).ok_or_else(|| {
            Error::Validation("Paykit wire 5.7: cannot derive the settlement bucket key".into())
        })?;
        ensure(
            &expected == key,
            "Paykit wire 5.7: the record isn't at the key of its bucket",
        )?;
        Self::read(json, bucket)
    }

    /// Write the bucket value, with the members it doesn't know as it read them (Paykit wire
    /// 5, 5.7).
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] if the value can't be written or breaks the bucket's rules, as an
    /// empty bucket does.
    pub fn to_json(&self) -> Result<Vec<u8>> {
        self.check()?;
        self.unknown
            .write_into(self.known_json()?, &SETTLEMENTS_SHAPE, &[])
    }

    /// The value's members this writer knows.
    fn known_json(&self) -> Result<Vec<u8>> {
        let bytes: Vec<u8> = self.marks.iter().flat_map(|m| m.to_bytes()).collect();
        let out = SettlementsOut {
            v: 1,
            marks: b64(&bytes),
        };
        serde_json::to_vec(&out)
            .map_err(|_| Error::Invalid(format!("{SETTLEMENTS}: can't be written")))
    }
}

/// One entry of an Allowance record's grant history (Paykit wire 5.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantEntry {
    /// The Allowance record version the write adding the grant built on: its
    /// `expected_version`, of a record that holds its proposal already. The grant signs it.
    pub built_on: RecordVersion,
    /// The grant.
    pub grant: ExecutorGrant,
    /// Where it was read, for the members its writer doesn't know (Paykit wire 5).
    pub origin: Origin,
}

/// The grant a `ledger_handoff` that doesn't read as one names, when its `grant` member
/// reads as a record version (Paykit wire 5.4): where it sits in the grant history.
fn unread_handoff_grant(unread: &Value) -> Option<RecordVersion> {
    let grant = unread.get("grant")?;
    Some(RecordVersion {
        generation: grant.get("generation")?.as_u64()?,
        version: grant.get("version")?.as_u64()?,
    })
}

/// An `allowances` record value (Paykit wire 5.4), on either side of an Allowance.
#[derive(Clone, Debug)]
pub struct AllowanceRecord {
    /// The other identity.
    pub counterparty: [u8; 32],
    /// The Allowance.
    pub allowance_id: AllowanceId,
    /// The proposal.
    pub proposal: StoredMessage,
    /// The acceptance or rejection.
    pub response: Option<StoredMessage>,
    /// The end.
    pub end: Option<StoredMessage>,
    /// A second proposal under the same `allowance_id`, with another hash than `proposal`,
    /// from either side, or a second response, with another hash than `response`, from the
    /// proposal's recipient: the Allowance is conflicted (Paykit spec 8.3). Nothing binds or
    /// is paid under it, and no later write drops it.
    pub conflicted: Option<StoredMessage>,
    /// The current grant: the last entry of `grants`.
    pub grant: Option<ExecutorGrant>,
    /// The grant history, oldest first.
    pub grants: Vec<GrantEntry>,
    /// The `msg_id`s the record reflects.
    pub msg_ids: Vec<String>,
    /// The previous executor's ledger handoff, for the grant that handed the Allowance on
    /// (Paykit spec 8.3, "Handoff"): at most one, which a later handoff replaces.
    pub ledger_handoff: Option<LedgerHandoff>,
    /// A `ledger_handoff` that doesn't read as one, as read: it doesn't affect whether the
    /// record is valid, counts for nothing, and every writer keeps it as read until a later
    /// handoff's replaces it (Paykit wire 5.4).
    pub ledger_handoff_unread: Option<Value>,
    /// The members the writer doesn't know, kept as read (Paykit wire 5).
    pub unknown: UnknownMembers,
}

const ALLOWANCES: &str = "Paykit wire 5.4: allowances";

/// The kinds `conflicted` may hold (Paykit spec 8.3): a second proposal or a second response.
const CONFLICTING: [Kind; 3] = [
    Kind::AllowanceProposal,
    Kind::AllowanceAcceptance,
    Kind::AllowanceRejection,
];

#[derive(Serialize)]
struct AllowanceOut<'a> {
    v: u64,
    counterparty: String,
    allowance_id: &'a str,
    proposal: StoredOut,
    response: Option<StoredOut>,
    end: Option<StoredOut>,
    // Writers leave it out when absent (Paykit wire 5.4).
    #[serde(skip_serializing_if = "Option::is_none")]
    conflicted: Option<StoredOut>,
    grant: Option<Value>,
    grants: Vec<Value>,
    msg_ids: &'a [String],
    // Writers leave it out when absent (Paykit wire 5.4).
    #[serde(skip_serializing_if = "Option::is_none")]
    ledger_handoff: Option<Value>,
}

/// Read a stored message of an `allowances` record (Paykit wire 5.4 "Binding"): between
/// `own` and `counterparty`, from `from` when its kind fixes the side, addressed to the
/// other side, of one of `kinds`, and naming `allowance_id`.
fn allowance_message(
    value: &Value,
    own: &[u8; 32],
    counterparty: &[u8; 32],
    from: Option<&[u8; 32]>,
    kinds: &[Kind],
    allowance_id: &AllowanceId,
) -> Result<StoredMessage> {
    let sender = Obj::of(value, ALLOWANCES, "stored message")?.req_pubky("sender")?;
    ensure(
        &sender == own || &sender == counterparty,
        "Paykit wire 5.4: a stored message isn't between this identity and counterparty",
    )?;
    if let Some(from) = from {
        ensure(
            &sender == from,
            "Paykit wire 5.4: a stored message isn't from the side its kind requires",
        )?;
    }
    let to = if &sender == own { counterparty } else { own };
    let stored = StoredMessage::read(value, to)?;
    ensure(
        kinds.contains(&stored.body.kind()),
        "Paykit wire 5.4: a member holds another kind",
    )?;
    let named = match &stored.body {
        Body::AllowanceProposal(p) => &p.allowance_id,
        Body::AllowanceAcceptance(r) | Body::AllowanceRejection(r) | Body::AllowanceEnd(r) => {
            &r.allowance_id
        }
        _ => return invalid("Paykit wire 5.4: a member holds another kind"),
    };
    ensure(
        named == allowance_id,
        "Paykit wire 5.4: a stored message names another Allowance",
    )?;
    Ok(stored)
}

impl AllowanceRecord {
    /// Read an `allowances` value held by `own` (Paykit wire 5.4 "Binding"): there is a
    /// proposal with valid terms and its original signed acceptance from the recipient. The
    /// end comes from either side and addresses the other. `conflicted`, when present, is
    /// another proposal, with valid terms and another hash, from either side, or, beside a
    /// response, another response, with another hash, from the proposal's recipient; every
    /// stored message names `allowance_id`; and the response, the end and a conflicting
    /// response refer to the proposal in `refs`. A grant
    /// doesn't affect whether the record is valid: the grant history is checked by
    /// [`AllowanceRecord::current_grant`] and [`AllowanceRecord::executor_at`].
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] or [`Error::Dispatch`] naming the rule.
    pub fn read(json: &[u8], own: &[u8; 32]) -> Result<Self> {
        let map = parse_object(json, ALLOWANCES)?;
        let obj = Obj::new(&map, ALLOWANCES);
        check_v1(&obj)?;
        let counterparty = obj.req_pubky("counterparty")?;
        let allowance_id = AllowanceId::parse(obj.req_str("allowance_id")?)?;
        let Some(proposal) = obj.opt("proposal") else {
            return invalid("Paykit wire 5.4: an allowances record holds its proposal");
        };
        let proposal = allowance_message(
            proposal,
            own,
            &counterparty,
            None,
            &[Kind::AllowanceProposal],
            &allowance_id,
        )?;
        let responder = proposal.message.to;
        let refers = |stored: &StoredMessage| {
            ensure(
                stored.message.refs.first() == Some(&proposal.hash()),
                "Paykit wire 4.16: a response or an end refers to the proposal in refs",
            )
        };
        let response = obj
            .opt("response")
            .map(|v| {
                allowance_message(
                    v,
                    own,
                    &counterparty,
                    Some(&responder),
                    &[Kind::AllowanceAcceptance],
                    &allowance_id,
                )
            })
            .transpose()?;
        let end = obj
            .opt("end")
            .map(|v| {
                allowance_message(
                    v,
                    own,
                    &counterparty,
                    None,
                    &[Kind::AllowanceEnd],
                    &allowance_id,
                )
            })
            .transpose()?;
        let conflicted = obj
            .opt("conflicted")
            .map(|v| allowance_message(v, own, &counterparty, None, &CONFLICTING, &allowance_id))
            .transpose()?;
        for stored in response.iter().chain(end.iter()) {
            refers(stored)?;
        }
        let msg_ids = read_msg_ids(
            &obj,
            &msg_ids_of(
                std::iter::once(&proposal)
                    .chain(&response)
                    .chain(&end)
                    .chain(&conflicted),
            ),
        )?;
        let (unknown, origins) = UnknownMembers::read(&map, &ALLOWANCE_SHAPE);
        let mut grants = Vec::new();
        for (i, item) in obj.opt_arr("grants")?.into_iter().flatten().enumerate() {
            let entry = Obj::of(item, ALLOWANCES, "grants")?;
            grants.push(GrantEntry {
                built_on: RecordVersion {
                    generation: entry.req_int("generation")?,
                    version: entry.req_int("version")?,
                },
                grant: ExecutorGrant {
                    origin: origins.at(&format!("/grants/{i}/grant")),
                    ..ExecutorGrant::from_json(entry.req("grant")?)?
                },
                origin: origins.at(&format!("/grants/{i}")),
            });
        }
        let grant = obj
            .opt("grant")
            .map(ExecutorGrant::from_json)
            .transpose()?
            .map(|g| ExecutorGrant {
                origin: origins.at("/grant"),
                ..g
            });
        // A `ledger_handoff` doesn't affect whether the record is valid (Paykit wire 5.4): one
        // that doesn't read is kept as read, counting for nothing.
        let (ledger_handoff, ledger_handoff_unread) = match obj.opt("ledger_handoff") {
            None => (None, None),
            Some(value) => match LedgerHandoff::from_json(value) {
                Ok(handoff) => (
                    Some(LedgerHandoff {
                        origin: origins.at("/ledger_handoff"),
                        ..handoff
                    }),
                    None,
                ),
                Err(_) => (None, Some(value.clone())),
            },
        };
        let record = Self {
            counterparty,
            allowance_id,
            proposal,
            response,
            end,
            conflicted,
            msg_ids,
            grant,
            grants,
            ledger_handoff,
            ledger_handoff_unread,
            unknown,
        };
        record.check()?;
        Ok(record)
    }

    /// The record's rules (Paykit wire 5.4 "Binding"), the same for the reader and the
    /// writer: the stored messages are between the counterparty and one other identity, each
    /// of its member's kind and naming `allowance_id`; the response comes from the proposal's
    /// recipient; the response and the end refer to the proposal in `refs`; and `conflicted`
    /// is a proposal other than `proposal`, by hash, or, beside a response, a response other
    /// than it, by hash, from the proposal's recipient and referring to the proposal.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] naming the rule.
    fn check(&self) -> Result<()> {
        let Some(response) = &self.response else {
            return invalid("Paykit wire 5.4: a permanent Allowance holds its signed acceptance");
        };
        let members: [(Option<&StoredMessage>, &[Kind]); 4] = [
            (Some(&self.proposal), &[Kind::AllowanceProposal]),
            (Some(response), &[Kind::AllowanceAcceptance]),
            (self.end.as_ref(), &[Kind::AllowanceEnd]),
            (self.conflicted.as_ref(), &CONFLICTING),
        ];
        let mut own: Option<[u8; 32]> = None;
        for (stored, kinds) in members {
            let Some(stored) = stored else { continue };
            let (sender, to) = (stored.sender, stored.message.to);
            let other = if sender == self.counterparty {
                to
            } else {
                sender
            };
            ensure(
                (sender == self.counterparty || to == self.counterparty)
                    && other != self.counterparty
                    && own.is_none_or(|o| o == other),
                "Paykit wire 5.4: a stored message isn't between this identity and counterparty",
            )?;
            own = Some(other);
            ensure(
                kinds.contains(&stored.body.kind()),
                "Paykit wire 5.4: a member holds another kind",
            )?;
            let named = match &stored.body {
                Body::AllowanceProposal(p) => &p.allowance_id,
                Body::AllowanceAcceptance(r)
                | Body::AllowanceRejection(r)
                | Body::AllowanceEnd(r) => &r.allowance_id,
                _ => return invalid("Paykit wire 5.4: a member holds another kind"),
            };
            ensure(
                named == &self.allowance_id,
                "Paykit wire 5.4: a stored message names another Allowance",
            )?;
        }
        ensure(
            response.sender == self.proposal.message.to,
            "Paykit wire 5.4: a stored message isn't from the side its kind requires",
        )?;
        self.check_executor_app_id(response)?;
        let proposal = self.proposal.hash();
        ensure(
            response.message.refs == [proposal],
            "Paykit wire 4.16: a response or an end refers to the proposal in refs",
        )?;
        if let Some(conflicted) = &self.conflicted {
            // Paykit spec 8.3: a conflict is a second, different proposal, or a second,
            // different response. The same message again, a re-send, is the original one.
            if conflicted.body.kind() == Kind::AllowanceProposal {
                ensure(
                    conflicted.hash() != proposal,
                    "Paykit wire 5.4: conflicted holds another proposal than the record's",
                )?;
            } else {
                ensure(
                    conflicted.hash() != response.hash(),
                    "Paykit wire 5.4: conflicted holds another response than the record's",
                )?;
                ensure(
                    conflicted.sender == self.proposal.message.to,
                    "Paykit wire 5.4: a stored message isn't from the side its kind requires",
                )?;
                ensure(
                    conflicted.message.refs == [proposal],
                    "Paykit wire 4.16: a response or an end refers to the proposal in refs",
                )?;
                self.check_executor_app_id(conflicted)?;
            }
        }
        if let Some(end) = &self.end {
            ensure(
                end.message.refs == [proposal, response.hash()],
                "Paykit wire 4.16: an end refers to the proposal and the stored acceptance",
            )?;
        }
        if let Some(handoff) = &self.ledger_handoff {
            handoff.check()?;
        }
        Ok(())
    }

    /// Paykit wire 4.16: `executor_app_id` comes in an acceptance from the allower, the
    /// proposal's recipient when the proposer is the allowee.
    fn check_executor_app_id(&self, response: &StoredMessage) -> Result<()> {
        if let (Body::AllowanceAcceptance(r), Body::AllowanceProposal(p)) =
            (&response.body, &self.proposal.body)
        {
            ensure(
                r.executor_app_id.is_none() || p.proposer_role == ProposerRole::Allowee,
                "Paykit wire 4.16: executor_app_id only in an acceptance from the allower",
            )?;
        }
        Ok(())
    }

    /// The record key, with the reader's own naming key (Paykit wire 1.5): `lp(counterparty,
    /// allowance_id text)` in `allowances`.
    ///
    /// # Errors
    ///
    /// [`Error::Dispatch`] if the policy hash can't be computed.
    pub fn record_key(&self, own: &[u8; 32], naming_key: &NamingKey) -> Result<[u8; 32]> {
        Collection::Allowances.record_key(
            own,
            naming_key,
            &natural_key::allowance(&self.counterparty, &self.allowance_id),
            None,
        )
    }

    /// The key of this Allowance's `allowance_ledgers` record (Paykit wire 1.5, 5.5).
    ///
    /// # Errors
    ///
    /// [`Error::Dispatch`] if the policy hash can't be computed.
    pub fn ledger_key(&self, own: &[u8; 32], naming_key: &NamingKey) -> Result<[u8; 32]> {
        Collection::AllowanceLedgers.record_key(
            own,
            naming_key,
            &natural_key::allowance(&self.counterparty, &self.allowance_id),
            None,
        )
    }

    /// The binding rule (Paykit wire 5.4, Dispatch spec 8.2): read the record at `key`, and act
    /// on it only if the key is the one derived from `counterparty` and `allowance_id`.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] or [`Error::Dispatch`]: the reader doesn't act on it and flags it.
    pub fn bind(
        json: &[u8],
        own: &[u8; 32],
        naming_key: &NamingKey,
        key: &[u8; 32],
    ) -> Result<Self> {
        let record = Self::read(json, own)?;
        ensure(
            &record.record_key(own, naming_key)? == key,
            "Paykit wire 5.4: the record isn't at the key derived from counterparty and allowance_id",
        )?;
        Ok(record)
    }

    /// The terms hash (Paykit wire 1.5, 4.16), once the record holds an acceptance.
    pub fn terms_hash(&self) -> Option<[u8; 32]> {
        let response = self.response.as_ref()?;
        (response.body.kind() == Kind::AllowanceAcceptance)
            .then(|| terms_hash(self.proposal.plaintext.json(), response.plaintext.json()))
    }

    /// Whether the grant history is usable (Paykit wire 5.4): its versions strictly increase
    /// and it ends with an entry whose grant is `grant`. Otherwise every ledger check against
    /// it fails closed.
    pub fn history_usable(&self) -> bool {
        let increasing = self
            .grants
            .windows(2)
            .all(|w| w.first().map(|a| a.built_on) < w.get(1).map(|b| b.built_on));
        increasing
            && match (self.grants.last(), &self.grant) {
                (Some(last), Some(grant)) => &last.grant == grant,
                _ => false,
            }
    }

    /// Whether history entry `entry` names an executor (Paykit wire 5.4 "Valid entries"): its
    /// grant verifies at its version for this identity, counterparty and Allowance, and names
    /// the current terms hash. Returns the executor's certificate.
    fn valid_entry(&self, own: &[u8; 32], entry: &GrantEntry) -> Option<AppCert> {
        let terms = self.terms_hash()?;
        entry
            .grant
            .verify(
                own,
                &self.counterparty,
                &self.allowance_id,
                &terms,
                entry.built_on,
            )
            .ok()
    }

    /// The current grant (Paykit wire 5.4): the last entry of a usable history, if it
    /// verifies for this identity, the counterparty and the Allowance. Returns the grant and
    /// the executor's certificate; `None` means the record has no current grant. A
    /// conflicted record has none, so no app pays under it (Paykit spec 8.3); the history
    /// still names the executor at each version ([`AllowanceRecord::executor_at`]), so the
    /// outcomes of attempts already open are still recorded.
    pub fn current_grant(&self, own: &[u8; 32]) -> Option<(&ExecutorGrant, AppCert)> {
        if self.conflicted.is_some() || !self.history_usable() {
            return None;
        }
        let last = self.grants.last()?;
        self.valid_entry(own, last).map(|cert| (&last.grant, cert))
    }

    /// The executor at record version `version` (Paykit spec 8.3 "Who wrote it", Paykit wire
    /// 5.4): the app named by the last entry whose version is older than `version`. `None`
    /// when that entry doesn't verify, or there is none: no valid grant from that version
    /// on.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a history that isn't usable: every ledger check fails closed.
    pub fn executor_at(&self, own: &[u8; 32], version: RecordVersion) -> Result<Option<[u8; 16]>> {
        ensure(
            self.history_usable(),
            "Paykit wire 5.4: the grant history isn't usable; ledger checks fail closed",
        )?;
        Ok(self
            .grants
            .iter()
            .rev()
            .find(|e| e.built_on < version)
            .and_then(|e| self.valid_entry(own, e).map(|cert| cert.app_id())))
    }

    /// The ledger handoff that counts (Paykit spec 8.3, "Handoff"; Paykit wire 5.4, "Ledger
    /// handoff"): the record's `ledger_handoff`, when it verifies
    /// ([`AllowanceRecord::check_ledger_handoff`]), the history is usable and every entry
    /// after the one it answers names the same app as that entry, so the handoff is the one to
    /// the current executor. `Ok(None)` for none, and for one of an earlier handoff, which
    /// counts for nothing. Whether its app has since been removed is the caller's check
    /// (Dispatch spec 12.2).
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] or [`Error::Dispatch`] for one that doesn't verify: the reader
    /// ignores it and flags it.
    pub fn ledger_handoff_counts(&self, own: &[u8; 32]) -> Result<Option<&LedgerHandoff>> {
        if self.ledger_handoff_unread.is_some() {
            return invalid("Paykit wire 5.4: ledger_handoff doesn't read as one");
        }
        let Some(handoff) = &self.ledger_handoff else {
            return Ok(None);
        };
        let at = self.check_ledger_handoff(own, handoff)?;
        let Some(answered) = self.grants.get(at) else {
            return Ok(None);
        };
        let current = self.history_usable()
            && self
                .grants
                .iter()
                .skip(at + 1)
                .all(|entry| entry.grant.app_id == answered.grant.app_id);
        Ok(current.then_some(handoff))
    }

    /// Whether `handoff` verifies where it sits (Paykit wire 5.4, "Ledger handoff"): its
    /// certificate and signature ([`LedgerHandoff::verify`]), and its `grant` the version of a
    /// grant history entry after the first, valid, naming another app than `app_id`, with the
    /// entry just before it valid and naming `app_id`. Returns the position of the entry it
    /// answers.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] or [`Error::Dispatch`] naming the rule: the reader ignores it and
    /// flags it.
    pub fn check_ledger_handoff(&self, own: &[u8; 32], handoff: &LedgerHandoff) -> Result<usize> {
        handoff.verify(own, &self.counterparty, &self.allowance_id)?;
        let Some(at) = self
            .grants
            .iter()
            .position(|entry| entry.built_on == handoff.grant)
            .filter(|at| *at >= 1)
        else {
            return invalid(
                "Paykit wire 5.4: ledger_handoff's grant isn't a later entry of the grant history",
            );
        };
        let named = |entry: Option<&GrantEntry>| {
            entry
                .and_then(|entry| self.valid_entry(own, entry))
                .map(|cert| cert.app_id())
        };
        let (Some(new), Some(previous)) = (
            named(self.grants.get(at)),
            named(at.checked_sub(1).and_then(|before| self.grants.get(before))),
        ) else {
            return invalid(
                "Paykit wire 5.4: ledger_handoff answers a grant whose history entries don't verify",
            );
        };
        ensure(
            previous == handoff.app_id,
            "Paykit wire 5.4: ledger_handoff's app isn't the executor just before the grant it answers",
        )?;
        ensure(
            new != handoff.app_id,
            "Paykit wire 5.4: ledger_handoff answers a grant of the same app, which is no handoff",
        )?;
        Ok(at)
    }

    /// "Ledger handoff" (Paykit wire 5.4, Dispatch spec 8.2): a later write of the Allowance
    /// record keeps a `ledger_handoff` a reader has seen, or replaces it by one that verifies
    /// where it sits ([`AllowanceRecord::check_ledger_handoff`]) and is for a later grant of
    /// the later write's grant history; one that drops it, or replaces it by one for the same
    /// or an earlier grant, is ignored and flagged. Whether a handoff counts for the current
    /// grant is [`AllowanceRecord::ledger_handoff_counts`]'s question, not this one's: a
    /// reader that skipped versions sees a later write whose handoff was for a grant since
    /// followed by another. A `ledger_handoff` seen that doesn't read is placed by its `grant`
    /// member; one that can't be placed is replaced by none, so a reader holding it takes no
    /// handoff until it reads one it can place.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] or [`Error::Dispatch`] naming the rule `later` breaks.
    pub fn check_later_handoff(&self, later: &AllowanceRecord, own: &[u8; 32]) -> Result<()> {
        if later.ledger_handoff == self.ledger_handoff
            && later.ledger_handoff_unread == self.ledger_handoff_unread
        {
            return Ok(());
        }
        if later.ledger_handoff_unread.is_some() {
            return invalid("Paykit wire 5.4: a later write's ledger_handoff doesn't read as one");
        }
        let Some(handoff) = &later.ledger_handoff else {
            return invalid("Paykit wire 5.4: a later write drops the ledger_handoff seen");
        };
        let at = later.check_ledger_handoff(own, handoff)?;
        let seen = match (&self.ledger_handoff, &self.ledger_handoff_unread) {
            (Some(seen), _) => Some(Some(seen.grant)),
            (None, Some(unread)) => Some(unread_handoff_grant(unread)),
            (None, None) => None,
        };
        let Some(seen) = seen else {
            return Ok(());
        };
        let seen_at = seen.and_then(|grant| {
            later
                .grants
                .iter()
                .position(|entry| entry.built_on == grant)
        });
        ensure(
            seen_at.is_some_and(|seen_at| at > seen_at),
            "Paykit wire 5.4: a later write replaces the ledger_handoff seen by one that isn't for a later grant",
        )
    }

    /// "Seen roles" of an Allowance record (Paykit spec 6, Paykit wire 5.4, Dispatch spec 8.2):
    /// a reader that holds `self` ignores, and shows with its writer, a later write of the
    /// record that drops or replaces the proposal, the response, the end or the conflicting
    /// proposal it saw, by hash, so a conflict is never cleared, whose current grant isn't the
    /// last entry of its grant history, or whose grant history doesn't start with the one it
    /// saw ([`AllowanceRecord::check_later_history`]). No message of these roles replaces
    /// another, so a tie never decides.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] naming the rule `later` breaks.
    pub fn check_later_write(&self, later: &AllowanceRecord) -> Result<()> {
        // Records built in code are held to the reader's rules first (Paykit wire 5.4).
        self.check()?;
        later.check()?;
        let kept = |seen: Option<&StoredMessage>, now: Option<&StoredMessage>| {
            seen.is_none_or(|s| now.is_some_and(|n| n.hash() == s.hash()))
        };
        ensure(
            kept(Some(&self.proposal), Some(&later.proposal))
                && kept(self.response.as_ref(), later.response.as_ref())
                && kept(self.end.as_ref(), later.end.as_ref())
                && kept(self.conflicted.as_ref(), later.conflicted.as_ref()),
            "Paykit wire 5.4: a later write drops or replaces a message in a role seen",
        )?;
        // A writer only appends to the grant history and writes its last entry as the current
        // grant: a write that drops it, or names an earlier entry's, would leave readers that
        // missed it with another current grant than the history gives.
        ensure(
            later.grant.as_ref() == later.grants.last().map(|entry| &entry.grant),
            "Paykit wire 5.4: a later write's current grant isn't the last entry of its grant history",
        )?;
        self.check_later_history(later)
    }

    /// "Rewrites" (Paykit wire 5.4): an app that has seen this history ignores and flags a
    /// later write whose `grants` doesn't start with it. Writers only append.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a later write that changes or drops an entry seen.
    pub fn check_later_history(&self, later: &AllowanceRecord) -> Result<()> {
        ensure(
            self.counterparty == later.counterparty && self.allowance_id == later.allowance_id,
            "Paykit wire 5.4: a later write is another Allowance's record",
        )?;
        ensure(
            later.grants.len() >= self.grants.len()
                && self.grants.iter().zip(&later.grants).all(|(a, b)| a == b),
            "Paykit wire 5.4: a later write doesn't start with the grant history seen",
        )
    }

    /// Write the record value: every member, `null` for absent but `conflicted`, which is left
    /// out when absent, `grants` always, `msg_ids` as its canonical list, [`bounded_msg_ids`] of the stored messages and `msg_ids`, and the
    /// members it doesn't know as it read them (Paykit wire 5, 5.3, 5.4), after the record's
    /// rules, as a reader checks them.
    ///
    /// # Errors
    ///
    /// [`Error::Validation`] for a record that breaks a rule of Paykit wire 5.4, and
    /// [`Error::Invalid`] if the value can't be written.
    pub fn to_json(&self) -> Result<Vec<u8>> {
        self.check().map_err(Error::into_validation)?;
        self.json_unchecked()
    }

    /// Write the record value without its rules, for the vector tests' rejection cases, which
    /// readers must refuse (Paykit wire 5.4). Test-only: no production build has it.
    #[cfg(feature = "test-vectors")]
    #[doc(hidden)]
    pub fn to_json_unchecked(&self) -> Result<Vec<u8>> {
        self.json_unchecked()
    }

    fn json_unchecked(&self) -> Result<Vec<u8>> {
        let stored = std::iter::once(&self.proposal)
            .chain(&self.response)
            .chain(&self.end)
            .chain(&self.conflicted);
        let msg_ids = written_msg_ids(&msg_ids_of(stored), &self.msg_ids)?;
        let out = AllowanceOut {
            v: 1,
            counterparty: pubky_id(&self.counterparty),
            allowance_id: self.allowance_id.as_str(),
            proposal: self.proposal.out(),
            response: self.response.as_ref().map(StoredMessage::out),
            end: self.end.as_ref().map(StoredMessage::out),
            conflicted: self.conflicted.as_ref().map(StoredMessage::out),
            grant: self.grant.as_ref().map(ExecutorGrant::to_json),
            grants: self
                .grants
                .iter()
                .map(|e| {
                    let mut map = Map::new();
                    map.insert("generation".into(), Value::from(e.built_on.generation));
                    map.insert("grant".into(), e.grant.to_json());
                    map.insert("version".into(), Value::from(e.built_on.version));
                    Value::Object(map)
                })
                .collect(),
            msg_ids: &msg_ids,
            ledger_handoff: self
                .ledger_handoff
                .as_ref()
                .map(LedgerHandoff::to_json)
                .or_else(|| self.ledger_handoff_unread.clone()),
        };
        let json = serde_json::to_vec(&out)
            .map_err(|_| Error::Invalid(format!("{ALLOWANCES}: can't be written")))?;
        let mut origins: Vec<(String, Origin)> = Vec::new();
        if let Some(grant) = &self.grant {
            origins.push(("/grant".into(), grant.origin));
        }
        if let Some(handoff) = &self.ledger_handoff {
            origins.push(("/ledger_handoff".into(), handoff.origin));
        }
        for (i, entry) in self.grants.iter().enumerate() {
            origins.push((format!("/grants/{i}"), entry.origin));
            origins.push((format!("/grants/{i}/grant"), entry.grant.origin));
        }
        self.unknown.write_into(json, &ALLOWANCE_SHAPE, &origins)
    }
}

/// The binding rule of an `allowance_ledgers` record (Paykit wire 5.5, Dispatch spec 8.2):
/// read the ledger at `key`, and act on it only if the key is the one derived from its
/// `counterparty` and `allowance_id` with the reader's naming key, and both equal those of
/// the Allower's accepted Allowance record. Its signed proposal names the Allowee,
/// and the ledger names its original signed acceptance by hash.
///
/// # Errors
///
/// [`Error::Invalid`]: the reader doesn't act on it and flags it.
pub fn bind_ledger(
    json: &[u8],
    own: &[u8; 32],
    naming_key: &NamingKey,
    key: &[u8; 32],
    allowance: &AllowanceRecord,
) -> Result<Ledger> {
    let ledger = Ledger::from_json(json)?;
    let derived = Collection::AllowanceLedgers.record_key(
        own,
        naming_key,
        &natural_key::allowance(&ledger.counterparty, &ledger.allowance_id),
        None,
    )?;
    ensure(
        &derived == key,
        "Paykit wire 5.5: the ledger isn't at the key derived from its counterparty and allowance_id",
    )?;
    ensure(
        ledger.counterparty == allowance.counterparty
            && ledger.allowance_id == allowance.allowance_id,
        "Paykit wire 5.5: the ledger's counterparty or allowance_id isn't its Allowance record's",
    )?;
    allowance.check()?;
    let Some(acceptance) = allowance
        .response
        .as_ref()
        .filter(|response| matches!(response.body(), Body::AllowanceAcceptance(_)))
    else {
        return invalid("Paykit wire 5.5: a ledger requires the original signed acceptance");
    };
    let Body::AllowanceProposal(proposal) = allowance.proposal.body() else {
        return invalid("Paykit wire 5.4: the Allowance record holds its signed proposal");
    };
    let allowee = match proposal.proposer_role {
        ProposerRole::Allowee => allowance.proposal.sender(),
        ProposerRole::Allower => allowance.proposal.message.to,
    };
    ensure(
        ledger.counterparty == allowee,
        "Paykit wire 5.9: only the Allower's account holds the ledger",
    )?;
    ensure(
        ledger.acceptance == acceptance.hash(),
        "Paykit wire 5.5: the ledger's acceptance must match its Allowance record's signed response",
    )?;
    Ok(ledger)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_unknown_members_merge_keeps_carried_origins_separate() {
        // Shape-only input: this checks member placement, not a signed grant.
        let input = serde_json::json!({"generation": 1, "version": 2, "note": "kept"});
        let (members, origins) = UnknownMembers::read(input.as_object().unwrap(), &GRANT_ENTRY);
        let known = br#"{"generation":1,"version":2}"#;
        let copied = members
            .write_into(
                known.to_vec(),
                &GRANT_ENTRY,
                &[(String::new(), origins.at(""))],
            )
            .unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&copied).unwrap(), input);
        assert!(matches!(
            members.merge_identified(&members, known, &GRANT_ENTRY),
            Err(Error::Invalid(_))
        ));
    }

    /// The day of every mark a test doesn't date: 1 January 2026.
    const DAY: u16 = 20_454;

    fn mark(settlement: u8, kind: OccurrenceKind, occurrence: u8) -> SettlementMark {
        SettlementMark {
            settlement: [settlement; SETTLEMENT_TAG_LEN],
            kind: kind.code(),
            occurrence: [occurrence; OCCURRENCE_TAG_LEN],
            day: DAY,
        }
    }

    /// `mark`, dated `day`.
    fn on(day: u16, mark: SettlementMark) -> SettlementMark {
        SettlementMark { day, ..mark }
    }

    /// The bucket every settlement test reads.
    const BUCKET: u16 = 17;

    /// A bucket of `marks`, as if read at bucket [`BUCKET`].
    fn bucket_of(mut marks: Vec<SettlementMark>) -> SettlementBucket {
        marks.sort();
        let bucket = SettlementBucket {
            marks,
            ..SettlementBucket::new(BUCKET)
        };
        bucket.check().unwrap();
        bucket
    }

    /// Marks seen in bucket [`BUCKET`].
    fn seen_of(marks: &[SettlementMark]) -> SeenMarks {
        let mut seen = SeenMarks::new(BUCKET);
        seen.marks = marks.to_vec();
        seen.marks.sort();
        seen
    }

    fn marks_value(bytes: &[u8]) -> Vec<u8> {
        format!(r#"{{"v":1,"marks":"{}"}}"#, b64(bytes)).into_bytes()
    }

    fn read(json: &[u8]) -> Result<SettlementBucket> {
        SettlementBucket::read(json, BUCKET)
    }

    #[test]
    fn test_settlement_bucket_reads_the_wire_example() {
        let example =
            br#"{"v":1,"marks":"fMwzZXxKU-r3TUswAdLhLnFb3qh7T-a4tFrEm-YmM-bQ0nACgequ7kPxL9dQIA"}"#;
        let bucket = read(example).unwrap();
        let marks: Vec<_> = bucket.marks().iter().map(|m| (m.kind, m.day)).collect();
        assert_eq!(
            marks,
            [
                (OccurrenceKind::OneTimeRequest.code(), 20_454),
                (OccurrenceKind::BillingPeriod.code(), 20_512),
            ]
        );
        assert_eq!(bucket.to_json().unwrap(), example);
    }

    #[test]
    fn test_settlement_mark_order_is_byte_order() {
        let marks = [
            mark(1, OccurrenceKind::PaymentWithoutRequest, 0),
            mark(2, OccurrenceKind::OneTimeRequest, 9),
            on(255, mark(2, OccurrenceKind::BillingPeriod, 1)),
            on(256, mark(2, OccurrenceKind::BillingPeriod, 1)),
            on(0, mark(2, OccurrenceKind::BillingPeriod, 2)),
        ];
        for pair in marks.windows(2) {
            assert!(pair[0] < pair[1]);
            assert!(pair[0].to_bytes() < pair[1].to_bytes());
        }
        for m in marks {
            assert_eq!(SettlementMark::from_bytes(&m.to_bytes()), m);
        }
        let bytes = on(0x4fe6, mark(0, OccurrenceKind::BillingPeriod, 7)).to_bytes();
        assert_eq!(bytes[12], 2);
        assert_eq!(bytes[20..], [7, 0x4f, 0xe6]);
    }

    /// A mark's day is the whole days since 1970 of the time it is dated, and the last day it
    /// can name for any later time (Paykit wire 5.7).
    #[test]
    fn test_settlement_mark_day_is_that_of_the_time_given() {
        const FIRST_OF_2026_MS: u64 = 1_767_225_600_000;
        let day = |dated_ms| {
            SettlementMark::new(&[1; 32], OccurrenceKind::OneTimeRequest, [1; 8], dated_ms).day
        };
        for (dated_ms, expected) in [
            (0, 0),
            (FIRST_OF_2026_MS - 1, DAY - 1),
            (FIRST_OF_2026_MS, DAY),
            (FIRST_OF_2026_MS + DAY_MS - 1, DAY),
            (u64::from(u16::MAX) * DAY_MS, u16::MAX),
            (u64::from(u16::MAX) * DAY_MS + DAY_MS, u16::MAX),
            (u64::MAX, u16::MAX),
        ] {
            assert_eq!(day(dated_ms), expected, "{dated_ms}");
        }
    }

    /// A mark of a kind this version doesn't know leaves its bucket valid, is written again as
    /// it was read, and keeps its settlement credited to another occurrence (Paykit wire 5.7,
    /// Kinds).
    #[test]
    fn test_settlement_mark_of_an_unknown_kind_is_kept_and_counts_as_credited() {
        let known = mark(1, OccurrenceKind::OneTimeRequest, 1);
        for kind in [0, 4, 255] {
            let unknown = SettlementMark {
                kind,
                ..mark(CREDITED, OccurrenceKind::OneTimeRequest, 9)
            };
            let value = marks_value(&[known.to_bytes(), unknown.to_bytes()].concat());
            let bucket = read(&value).unwrap();
            assert_eq!(bucket.marks(), [known, unknown]);
            assert_eq!(bucket.to_json().unwrap(), value);
            // A credit of another settlement, a merge and a write back keep its bytes.
            let MarkAdded::Added(added) = bucket.add(mark(9, OccurrenceKind::BillingPeriod, 1))
            else {
                panic!("the mark is added")
            };
            assert_eq!(added.find(&unknown.settlement), Some(&unknown));
            let SeenMerge::WriteBack { bucket: back, .. } =
                bucket_of(vec![known]).merged_with(&bucket).unwrap()
            else {
                panic!("the seen mark is written back")
            };
            assert_eq!(back, bucket);
            // Its settlement is credited, to no occurrence this version knows, whether the
            // bucket shows the mark or the app has only seen it.
            let at = At::new();
            for (current, seen) in [
                (
                    CurrentBucket::Opened {
                        json: &value,
                        key: &at.key,
                    },
                    vec![],
                ),
                (CurrentBucket::Absent, vec![unknown]),
            ] {
                assert_eq!(at.decide(current, &seen), CreditDecision::Marked(unknown));
            }
            assert!(!unknown.names(OccurrenceKind::OneTimeRequest, &unknown.occurrence));
        }
    }

    /// Two marks that differ in their day alone are one credit: the merge keeps the earlier
    /// day, names no settlement credited twice and shows no writer. Another occurrence is
    /// still told, whatever the days (Paykit wire 5.7, Seen marks).
    #[test]
    fn test_settlement_marks_of_one_credit_on_two_days_are_no_conflict() {
        let earlier = mark(1, OccurrenceKind::OneTimeRequest, 1);
        let later = on(DAY + 40, earlier);
        assert_eq!(
            bucket_of(vec![earlier])
                .merged_with_seen(&seen_of(&[earlier, later]))
                .unwrap(),
            SeenMerge::Holds { twice: Vec::new() }
        );
        assert_eq!(
            bucket_of(vec![later])
                .merged_with_seen(&seen_of(&[earlier]))
                .unwrap(),
            SeenMerge::WriteBack {
                bucket: bucket_of(vec![earlier]),
                twice: Vec::new(),
                show_writer: false,
            }
        );
        let other = on(DAY - 40, mark(1, OccurrenceKind::OneTimeRequest, 2));
        assert_eq!(
            bucket_of(vec![other])
                .merged_with_seen(&seen_of(&[earlier, later]))
                .unwrap(),
            SeenMerge::WriteBack {
                bucket: bucket_of(vec![earlier]),
                twice: vec![earlier.settlement],
                show_writer: true,
            }
        );
    }

    /// The largest value a record holds (Dispatch wire 6.2).
    const LARGEST_VALUE: usize = 262_140;

    /// A full bucket fits the largest value, and so would no round number of marks above it
    /// (Paykit wire 5.7, Full).
    #[test]
    fn test_settlement_bucket_full_of_marks_fits_the_largest_value() {
        let full = even(MAX_SETTLEMENT_MARKS as u64).to_json().unwrap();
        assert_eq!(full.len(), 260_685);
        assert!(full.len() <= LARGEST_VALUE);
        let value = |marks: usize| marks_value(&vec![0; marks * SETTLEMENT_MARK_LEN]).len();
        assert_eq!(value(MAX_SETTLEMENT_MARKS), full.len());
        assert!(value(8_547) <= LARGEST_VALUE);
        assert!(value(8_548) > LARGEST_VALUE);
    }

    #[test]
    fn test_settlement_bucket_round_trips_and_keeps_unknown_members() {
        let bucket = bucket_of(vec![
            mark(3, OccurrenceKind::PaymentWithoutRequest, 3),
            mark(1, OccurrenceKind::OneTimeRequest, 1),
        ]);
        let json = bucket.to_json().unwrap();
        // Two marks are 46 bytes, 62 characters of base64url in the value.
        let text = String::from_utf8(json.clone()).unwrap();
        assert_eq!(text.len(), r#"{"v":1,"marks":""}"#.len() + 62);
        assert_eq!(read(&json).unwrap(), bucket);
        let later = format!(
            r#"{{"v":1,"marks":"{}","note":{{"by":"a later version"}}}}"#,
            b64(&mark(1, OccurrenceKind::OneTimeRequest, 1).to_bytes())
        );
        let read = read(later.as_bytes()).unwrap();
        let MarkAdded::Added(added) = read.add(mark(2, OccurrenceKind::BillingPeriod, 2)) else {
            panic!("the mark is added");
        };
        let written: Value = serde_json::from_slice(&added.to_json().unwrap()).unwrap();
        assert_eq!(written["note"]["by"], "a later version");
        // An empty bucket has no value.
        let error = SettlementBucket::new(BUCKET)
            .to_json()
            .unwrap_err()
            .to_string();
        assert!(error.contains("no mark"), "{error}");
    }

    #[test]
    fn test_settlement_bucket_refuses_values_no_writer_produces() {
        let one = mark(1, OccurrenceKind::OneTimeRequest, 1).to_bytes();
        let two = mark(2, OccurrenceKind::BillingPeriod, 2).to_bytes();
        let twice = mark(1, OccurrenceKind::BillingPeriod, 2).to_bytes();
        let over: Vec<u8> = (0..=MAX_SETTLEMENT_MARKS as u64)
            .flat_map(|i| numbered(i).to_bytes())
            .collect();
        let cases: Vec<(Vec<u8>, &str)> = vec![
            (marks_value(&[two, one].concat()), "not in ascending order"),
            (
                marks_value(&[one, twice].concat()),
                "a settlement named twice",
            ),
            (
                marks_value(&[one, one].concat()),
                "a settlement named twice",
            ),
            (marks_value(&one[..22]), "not a whole number of marks"),
            (
                marks_value(&[&one[..], &two[..1]].concat()),
                "not a whole number of marks",
            ),
            (marks_value(&over), "more than 8,500 marks"),
            (br#"{"v":1,"marks":"AA=="}"#.to_vec(), "not base64url"),
            (br#"{"v":1,"marks":1}"#.to_vec(), "marks"),
            (br#"{"v":1}"#.to_vec(), "marks"),
            (br#"{"v":2,"marks":""}"#.to_vec(), "isn't 1"),
            (br#"{"v":1,"marks":""}"#.to_vec(), "no mark"),
        ];
        for (value, rule) in cases {
            let error = read(&value).unwrap_err();
            assert!(error.to_string().contains(rule), "{rule}: {error}");
        }
        // 8,500 marks are a full bucket, which reads.
        let full = read(&marks_value(
            &over[..MAX_SETTLEMENT_MARKS * SETTLEMENT_MARK_LEN],
        ))
        .unwrap();
        assert_eq!(full.marks().len(), MAX_SETTLEMENT_MARKS);
    }

    #[test]
    fn test_settlement_bucket_add_finds_a_mark_already_there_and_a_full_bucket() {
        let bucket = bucket_of(vec![mark(5, OccurrenceKind::OneTimeRequest, 1)]);
        let MarkAdded::Added(added) = bucket.add(mark(2, OccurrenceKind::BillingPeriod, 7)) else {
            panic!("the mark is added");
        };
        assert_eq!(
            added.marks(),
            [
                mark(2, OccurrenceKind::BillingPeriod, 7),
                mark(5, OccurrenceKind::OneTimeRequest, 1)
            ]
        );
        assert_eq!(
            added.find(&[2; SETTLEMENT_TAG_LEN]),
            Some(&mark(2, OccurrenceKind::BillingPeriod, 7))
        );
        assert_eq!(added.find(&[3; SETTLEMENT_TAG_LEN]), None);
        // Another occurrence, or the same, of a settlement marked: the mark already there.
        for again in [
            mark(5, OccurrenceKind::PaymentWithoutRequest, 9),
            mark(5, OccurrenceKind::OneTimeRequest, 1),
        ] {
            assert_eq!(
                added.add(again),
                MarkAdded::Marked(mark(5, OccurrenceKind::OneTimeRequest, 1))
            );
        }
        let full = even(MAX_SETTLEMENT_MARKS as u64);
        let first = full.marks()[0];
        assert_eq!(full.add(numbered(1)), MarkAdded::Full);
        // A full bucket still answers for a settlement it holds.
        assert_eq!(full.add(first), MarkAdded::Marked(first));
    }

    #[test]
    fn test_settlement_bucket_merge_with_seen_keeps_the_lower_mark() {
        let current = bucket_of(vec![
            mark(1, OccurrenceKind::OneTimeRequest, 1),
            mark(4, OccurrenceKind::BillingPeriod, 4),
        ]);
        // Every seen mark there, or a lower one of its settlement: nothing to write.
        assert_eq!(
            current.merged_with_seen(&seen_of(&[])).unwrap(),
            SeenMerge::Holds { twice: Vec::new() }
        );
        assert_eq!(
            current
                .merged_with_seen(&seen_of(&[
                    mark(1, OccurrenceKind::OneTimeRequest, 1),
                    mark(4, OccurrenceKind::PaymentWithoutRequest, 0),
                ]))
                .unwrap(),
            SeenMerge::Holds {
                twice: vec![[4; SETTLEMENT_TAG_LEN]]
            }
        );
        // A seen mark the write lacks, and a lower mark of a settlement it holds.
        let merged = current
            .merged_with_seen(&seen_of(&[
                mark(2, OccurrenceKind::PaymentWithoutRequest, 2),
                mark(4, OccurrenceKind::OneTimeRequest, 9),
            ]))
            .unwrap();
        let SeenMerge::WriteBack {
            bucket,
            twice,
            show_writer: true,
        } = merged
        else {
            panic!("a write back over a write that drops a seen mark");
        };
        assert_eq!(
            bucket.marks(),
            [
                mark(1, OccurrenceKind::OneTimeRequest, 1),
                mark(2, OccurrenceKind::PaymentWithoutRequest, 2),
                mark(4, OccurrenceKind::OneTimeRequest, 9),
            ]
        );
        assert_eq!(twice, vec![[4; SETTLEMENT_TAG_LEN]]);
        // Seen marks of another bucket are the caller's error.
        let mut other = SeenMarks::new(BUCKET + 1);
        assert!(matches!(
            current.merged_with_seen(&other),
            Err(Error::Validation(_))
        ));
        assert!(matches!(other.add(&current), Err(Error::Validation(_))));
        let mut seen = SeenMarks::new(BUCKET);
        seen.add(&current).unwrap();
        seen.add(&current).unwrap();
        assert_eq!(seen.marks(), current.marks());
    }

    /// The mark of settlement number `number`, its tag ending in the number's bytes.
    fn numbered(number: u64) -> SettlementMark {
        let mut settlement = [0; SETTLEMENT_TAG_LEN];
        settlement[4..].copy_from_slice(&number.to_be_bytes());
        SettlementMark {
            settlement,
            kind: OccurrenceKind::OneTimeRequest.code(),
            occurrence: [0; OCCURRENCE_TAG_LEN],
            day: DAY,
        }
    }

    /// A bucket of the even-numbered settlements from 0, `count` of them.
    fn even(count: u64) -> SettlementBucket {
        bucket_of((0..count).map(|i| numbered(i * 2)).collect())
    }

    #[test]
    fn test_settlement_bucket_merge_over_capacity_fills_in_byte_order() {
        // Room for one of two new settlements: the lower in byte order fits.
        let current = even(MAX_SETTLEMENT_MARKS as u64 - 1);
        let (later, earlier) = (numbered(3), numbered(1));
        let SeenMerge::OverCapacity {
            bucket: Some(bucket),
            twice,
            show_writer: true,
        } = current
            .merged_with_seen(&seen_of(&[later, earlier]))
            .unwrap()
        else {
            panic!("one place remains");
        };
        assert!(twice.is_empty());
        assert_eq!(bucket.marks().len(), MAX_SETTLEMENT_MARKS);
        assert_eq!(bucket.find(&earlier.settlement), Some(&earlier));
        assert_eq!(bucket.find(&later.settlement), None);
        // No room: the bounded write is the current write, so nothing is written. A full
        // write lacking seen marks that didn't fit isn't shown.
        let full = even(MAX_SETTLEMENT_MARKS as u64);
        for seen in [vec![earlier], vec![later, earlier]] {
            assert_eq!(
                full.merged_with_seen(&seen_of(&seen)).unwrap(),
                SeenMerge::OverCapacity {
                    bucket: None,
                    twice: Vec::new(),
                    show_writer: false,
                }
            );
        }
        assert_eq!(
            full.merged_with_seen(&seen_of(full.marks())).unwrap(),
            SeenMerge::Holds { twice: Vec::new() }
        );
        // A full write that raises a seen mark is shown, and the lower mark written back.
        let lower = numbered(2);
        let mut higher = lower;
        higher.kind = OccurrenceKind::BillingPeriod.code();
        let mut with_higher: Vec<_> = full.marks().to_vec();
        with_higher[1] = higher;
        let current = bucket_of(with_higher);
        let SeenMerge::OverCapacity {
            bucket: Some(bucket),
            twice,
            show_writer: true,
        } = current
            .merged_with_seen(&seen_of(&[lower, earlier]))
            .unwrap()
        else {
            panic!("the lower mark is written");
        };
        assert_eq!(bucket.find(&lower.settlement), Some(&lower));
        assert_eq!(bucket.find(&earlier.settlement), None);
        assert_eq!(twice, vec![lower.settlement]);
    }

    #[test]
    fn test_settlement_bucket_merge_keeps_unknown_members_of_both_copies() {
        let value = |value: Value| read(&serde_json::to_vec(&value).unwrap()).unwrap();
        let one = b64(&mark(1, OccurrenceKind::OneTimeRequest, 1).to_bytes());
        let two = b64(&mark(2, OccurrenceKind::OneTimeRequest, 2).to_bytes());
        let current = value(serde_json::json!({"v":1,"marks":one,"extra":{"a":7}}));
        let members = |bucket: &SettlementBucket| {
            let out: Value = serde_json::from_slice(&bucket.to_json().unwrap()).unwrap();
            (out["extra"].clone(), out["other"].clone())
        };
        // With a new mark, and with the same marks only: the copy's members are written.
        for copy in [
            value(serde_json::json!({"v":1,"marks":two,"other":8})),
            value(serde_json::json!({"v":1,"marks":one,"other":8})),
        ] {
            let SeenMerge::WriteBack { bucket, .. } = current.merged_with(&copy).unwrap() else {
                panic!("the copy's members are written");
            };
            assert_eq!(
                members(&bucket),
                (serde_json::json!({"a":7}), serde_json::json!(8))
            );
        }
        // Members the current write holds already: nothing to write.
        let same = value(serde_json::json!({"v":1,"marks":one,"extra":{"a":7}}));
        assert_eq!(
            current.merged_with(&same).unwrap(),
            SeenMerge::Holds { twice: Vec::new() }
        );
        // One member with two values is refused, not chosen, whatever the marks.
        for marks in [&one, &two] {
            let clash = value(serde_json::json!({"v":1,"marks":marks,"extra":8}));
            assert!(matches!(
                current.merged_with(&clash),
                Err(Error::Invalid(_))
            ));
        }
        // A copy of another bucket is the caller's error.
        let other = SettlementBucket {
            bucket: BUCKET + 1,
            ..current.clone()
        };
        assert!(matches!(
            current.merged_with(&other),
            Err(Error::Validation(_))
        ));
    }

    #[test]
    fn test_settlement_bucket_binds_only_at_its_key() {
        let own = [2; 32];
        let nk = NamingKey::from_bytes([3; 32]);
        let bucket = bucket_of(vec![mark(1, OccurrenceKind::OneTimeRequest, 1)]);
        let json = bucket.to_json().unwrap();
        let key = SettlementBucket::record_key(BUCKET, &own, &nk).unwrap();
        assert_eq!(
            key,
            Collection::Settlements
                .record_key(&own, &nk, &natural_key::settlement_bucket(BUCKET), None)
                .unwrap()
        );
        assert_eq!(
            SettlementBucket::bind(&json, BUCKET, &own, &nk, &key).unwrap(),
            bucket
        );
        for (bucket, own, nk) in [
            (BUCKET + 1, own, nk.clone()),
            (BUCKET, [5; 32], nk.clone()),
            (BUCKET, own, NamingKey::from_bytes([4; 32])),
        ] {
            let error = SettlementBucket::bind(&json, bucket, &own, &nk, &key).unwrap_err();
            assert!(
                error.to_string().contains("the key of its bucket"),
                "{error}"
            );
        }
        // Under another policy, the bucket's natural key gives another key.
        let other = Collection::PayeeActivity
            .record_key(&own, &nk, &natural_key::settlement_bucket(BUCKET), None)
            .unwrap();
        assert!(SettlementBucket::bind(&json, BUCKET, &own, &nk, &other).is_err());
        assert!(SettlementBucket::record_key(1023, &own, &nk).is_ok());
        assert!(matches!(
            SettlementBucket::record_key(1024, &own, &nk),
            Err(Error::Validation(_))
        ));
    }

    /// The settlement every credit test decides: settlement 5, in bucket [`BUCKET`].
    const CREDITED: u8 = 5;

    /// The full tag of settlement `settlement` in bucket `bucket`.
    fn full_tag(bucket: u16, settlement: u8) -> [u8; 32] {
        let mut tag = [settlement; 32];
        tag[..2].copy_from_slice(&(bucket << 6).to_be_bytes());
        tag
    }

    /// The bucket [`BUCKET`] key and another bucket's, under one naming key.
    struct At {
        own: [u8; 32],
        nk: NamingKey,
        key: [u8; 32],
        other: [u8; 32],
    }

    impl At {
        fn new() -> Self {
            let own = [2; 32];
            let nk = NamingKey::from_bytes([3; 32]);
            Self {
                key: SettlementBucket::record_key(BUCKET, &own, &nk).unwrap(),
                other: SettlementBucket::record_key(BUCKET + 1, &own, &nk).unwrap(),
                own,
                nk,
            }
        }

        /// Decide the credit of settlement [`CREDITED`] to a one-time request.
        fn decide(&self, current: CurrentBucket<'_>, seen: &[SettlementMark]) -> CreditDecision {
            SettlementBucket::decide_credit(
                &full_tag(BUCKET, CREDITED),
                OccurrenceKind::OneTimeRequest,
                [9; OCCURRENCE_TAG_LEN],
                u64::from(DAY) * DAY_MS,
                &self.own,
                &self.nk,
                current,
                &seen_of(seen),
            )
            .unwrap()
        }
    }

    /// The mark [`At::decide`] credits.
    fn credited() -> SettlementMark {
        mark(CREDITED, OccurrenceKind::OneTimeRequest, 9)
    }

    /// A bucket value of `marks`, in the order given.
    fn bucket_value(marks: &[SettlementMark]) -> Vec<u8> {
        let bytes: Vec<u8> = marks.iter().flat_map(|m| m.to_bytes()).collect();
        marks_value(&bytes)
    }

    #[test]
    fn test_settlement_credit_outcomes() {
        let at = At::new();
        let credited = credited();
        let elsewhere = mark(CREDITED, OccurrenceKind::BillingPeriod, 1);
        let (one, three) = (
            mark(1, OccurrenceKind::OneTimeRequest, 1),
            mark(3, OccurrenceKind::OneTimeRequest, 3),
        );
        let full = |count: u64| bucket_value(&(0..count).map(numbered).collect::<Vec<_>>());
        let new = |marks: &[SettlementMark]| bucket_of(marks.to_vec());
        // (case, value read (`None`: absent, `Some(None)`: unopened), at the bucket's key,
        // seen, the decision)
        type Case<'a> = (
            &'a str,
            Option<Option<Vec<u8>>>,
            bool,
            Vec<SettlementMark>,
            CreditDecision,
        );
        let cases: Vec<Case<'_>> = vec![
            (
                "a new bucket",
                None,
                true,
                vec![],
                CreditDecision::Credit {
                    bucket: new(&[credited]),
                    twice: vec![],
                    show_writer: false,
                },
            ),
            (
                "an absent bucket with seen marks",
                None,
                true,
                vec![one],
                CreditDecision::Lost,
            ),
            (
                "an absent bucket with a seen mark of the settlement",
                None,
                true,
                vec![elsewhere],
                CreditDecision::Marked(elsewhere),
            ),
            (
                "a current write",
                Some(Some(bucket_value(&[one]))),
                true,
                vec![one],
                CreditDecision::Credit {
                    bucket: new(&[one, credited]),
                    twice: vec![],
                    show_writer: false,
                },
            ),
            (
                "a seen mark the current write lacks joins the write",
                Some(Some(bucket_value(&[one]))),
                true,
                vec![three],
                CreditDecision::Credit {
                    bucket: new(&[one, three, credited]),
                    twice: vec![],
                    show_writer: true,
                },
            ),
            (
                "the bucket's mark of the settlement",
                Some(Some(bucket_value(&[one, elsewhere]))),
                true,
                vec![],
                CreditDecision::Marked(elsewhere),
            ),
            (
                "a seen mark of the settlement over a bucket that drops it",
                Some(Some(bucket_value(&[one]))),
                true,
                vec![elsewhere],
                CreditDecision::Marked(elsewhere),
            ),
            (
                "a seen mark of the settlement over a value that doesn't read",
                Some(Some(b"not JSON".to_vec())),
                true,
                vec![elsewhere],
                CreditDecision::Marked(elsewhere),
            ),
            (
                "a seen mark of the settlement over an unopened bucket",
                Some(None),
                true,
                vec![elsewhere],
                CreditDecision::Marked(elsewhere),
            ),
            (
                "an unopened bucket",
                Some(None),
                true,
                vec![one],
                CreditDecision::NeedsUser,
            ),
            (
                "a value that doesn't read",
                Some(Some(b"not JSON".to_vec())),
                true,
                vec![],
                CreditDecision::NeedsUser,
            ),
            (
                "an invalid value",
                Some(Some(bucket_value(&[three, one]))),
                true,
                vec![],
                CreditDecision::NeedsUser,
            ),
            (
                "a value at another key",
                Some(Some(bucket_value(&[one]))),
                false,
                vec![],
                CreditDecision::NeedsUser,
            ),
            (
                "a full bucket",
                Some(Some(full(MAX_SETTLEMENT_MARKS as u64))),
                true,
                vec![],
                CreditDecision::Full,
            ),
            (
                "a bucket that seen marks fill",
                Some(Some(full(MAX_SETTLEMENT_MARKS as u64 - 1))),
                true,
                vec![one],
                CreditDecision::Full,
            ),
            (
                "a bucket over capacity with seen marks",
                Some(Some(full(MAX_SETTLEMENT_MARKS as u64))),
                true,
                vec![one],
                CreditDecision::Full,
            ),
        ];
        for (name, value, at_key, seen, decision) in cases {
            let key = if at_key { &at.key } else { &at.other };
            let current = match &value {
                None => CurrentBucket::Absent,
                Some(None) => CurrentBucket::Unopened,
                Some(Some(json)) => CurrentBucket::Opened { json, key },
            };
            assert_eq!(at.decide(current, &seen), decision, "{name}");
        }
        assert_eq!(
            at.decide(CurrentBucket::AbsentAfterLoss, &[elsewhere]),
            CreditDecision::Marked(elsewhere)
        );
        let CreditDecision::Credit { bucket, .. } =
            at.decide(CurrentBucket::AbsentAfterLoss, &[one, three])
        else {
            panic!("the qualified payment rebuilds the bucket")
        };
        assert_eq!(bucket.marks(), &[one, three, credited]);
        let filled: Vec<_> = (0..MAX_SETTLEMENT_MARKS as u64).map(numbered).collect();
        assert_eq!(
            at.decide(CurrentBucket::AbsentAfterLoss, &filled),
            CreditDecision::Full
        );
        // The mark is the settlement's and the bucket is its own: the tag's first bytes
        // name the bucket, so a settlement of another bucket can't be credited here.
        let other_tag = full_tag(BUCKET + 1, CREDITED);
        assert!(matches!(
            SettlementBucket::decide_credit(
                &other_tag,
                OccurrenceKind::OneTimeRequest,
                [9; OCCURRENCE_TAG_LEN],
                u64::from(DAY) * DAY_MS,
                &at.own,
                &at.nk,
                CurrentBucket::Absent,
                &seen_of(&[]),
            ),
            Err(Error::Validation(_))
        ));
        let mut elsewhere_seen = SeenMarks::new(BUCKET + 1);
        let json = bucket_value(&[one]);
        elsewhere_seen
            .add(&SettlementBucket::bind(&json, BUCKET + 1, &at.own, &at.nk, &at.other).unwrap())
            .unwrap();
        assert_eq!(
            SettlementBucket::decide_credit(
                &other_tag,
                OccurrenceKind::OneTimeRequest,
                [9; OCCURRENCE_TAG_LEN],
                u64::from(DAY) * DAY_MS,
                &at.own,
                &at.nk,
                CurrentBucket::Opened {
                    json: &json,
                    key: &at.key,
                },
                &elsewhere_seen,
            )
            .unwrap(),
            CreditDecision::NeedsUser,
            "a value read at another bucket's key"
        );
    }

    #[test]
    fn test_block_floor_round_trips_and_keeps_unknown_members() {
        let record = BlockFloorRecord::new(1_700_000_000_123);
        let json = record.to_json().unwrap();
        assert_eq!(BlockFloorRecord::read(&json).unwrap(), record);
        let later =
            br#"{"v":1,"floor":"2023-11-14T22:13:20.123Z","note":{"by":"a later version"}}"#;
        let read = BlockFloorRecord::read(later).unwrap();
        assert_eq!(read.floor_ms, 1_700_000_000_123);
        let raised = read.raised(1_700_000_000_124).unwrap();
        let written: Value = serde_json::from_slice(&raised.to_json().unwrap()).unwrap();
        assert_eq!(written["note"]["by"], "a later version");
        assert_eq!(written["floor"], "2023-11-14T22:13:20.124Z");
    }

    #[test]
    fn test_block_floor_refuses_a_lower_write_and_a_bad_value() {
        let held = BlockFloorRecord::new(500);
        assert!(held.check_later_write(&BlockFloorRecord::new(500)).is_ok());
        assert!(held.check_later_write(&BlockFloorRecord::new(501)).is_ok());
        assert!(held.check_later_write(&BlockFloorRecord::new(499)).is_err());
        assert_eq!(held.raised(500), None);
        assert_eq!(held.raised(400), None);
        assert_eq!(held.raised(600).map(|r| r.floor_ms), Some(600));
        for bad in [
            &br#"{"v":2,"floor":"2023-11-14T22:13:20.123Z"}"#[..],
            br#"{"v":1}"#,
            br#"{"v":1,"floor":1700000000123}"#,
            br#"[1]"#,
        ] {
            assert!(BlockFloorRecord::read(bad).is_err());
        }
    }

    #[test]
    fn test_block_floor_keeps_lost_to_delete_as_a_member_it_does_not_define() {
        // Paykit wire 5.6: the permanent record carries no `lost_to_delete`; whatever a writer
        // put there is kept as read and restricts nothing, a value no other collection allows
        // included.
        for marker in [r#""AAAA""#, "null", "true", r#"{"kind":"x"}"#] {
            let json = format!(
                r#"{{"v":1,"floor":"2023-11-14T22:13:20.123Z","lost_to_delete":{marker}}}"#
            );
            let read = BlockFloorRecord::read(json.as_bytes()).unwrap();
            assert_eq!(read.floor_ms, 1_700_000_000_123, "{marker}");
            let raised = read.raised(1_700_000_000_124).unwrap();
            let written: Value = serde_json::from_slice(&raised.to_json().unwrap()).unwrap();
            let marker: Value = serde_json::from_str(marker).unwrap();
            assert_eq!(written["lost_to_delete"], marker);
        }
    }

    #[test]
    fn test_block_floor_binds_only_under_the_permanent_policy() {
        let own = [3u8; 32];
        let nk = NamingKey::from_bytes([7; 32]);
        let json = BlockFloorRecord::new(9).to_json().unwrap();
        assert!(Collection::BlockFloor.fixed_policy().permanent.is_some());
        // The key the ordinary `paykit_pay` policy derives isn't the record's.
        let ordinary = pubky_dispatch_core::ident::Policy::new("paykit_pay", &["paykit_pay"]);
        let collection_id = Collection::BlockFloor.id(&own, &nk);
        let at_ordinary = nk
            .record_key(&collection_id, &natural_key::block_floor(&own), &ordinary)
            .unwrap();
        assert_ne!(
            at_ordinary,
            BlockFloorRecord::record_key(&own, &nk).unwrap()
        );
        assert!(BlockFloorRecord::bind(&json, &own, &nk, &at_ordinary).is_err());
    }

    #[test]
    fn test_block_floor_binds_only_at_the_own_key() {
        let own = [3u8; 32];
        let nk = NamingKey::from_bytes([7; 32]);
        let json = BlockFloorRecord::new(9).to_json().unwrap();
        let key = BlockFloorRecord::record_key(&own, &nk).unwrap();
        assert!(BlockFloorRecord::bind(&json, &own, &nk, &key).is_ok());
        let other = BlockFloorRecord::record_key(&[4u8; 32], &nk).unwrap();
        assert!(BlockFloorRecord::bind(&json, &own, &nk, &other).is_err());
        let lists = Collection::PaymentLists
            .record_key(&own, &nk, &natural_key::block_floor(&own), None)
            .unwrap();
        assert!(BlockFloorRecord::bind(&json, &own, &nk, &lists).is_err());
    }

    /// A lower-case UUID v4 for `i`.
    fn uuid(i: u64) -> String {
        format!("00000000-0000-4000-8000-{i:012x}")
    }

    #[test]
    fn test_bounded_msg_ids_keeps_stored_and_sixteen_newest() {
        let stored = vec!["s".to_owned()];
        let others: Vec<String> = (0..20).map(|i| format!("o{i}")).collect();
        let kept = bounded_msg_ids(&stored, &others);
        assert_eq!(kept.len(), 1 + RECENT_MSG_IDS);
        assert_eq!(kept[0], "s");
        assert_eq!(kept[1..], others[4..]);
        let few = bounded_msg_ids(&stored, &others[..3]);
        assert_eq!(few.len(), 4);
        // A stored ID among the others is kept once, first.
        let with_stored = bounded_msg_ids(&stored, &["s".to_owned(), "o1".to_owned()]);
        assert_eq!(with_stored, ["s", "o1"]);
    }

    #[test]
    fn test_bounded_msg_ids_dedupes_a_duplicate_heavy_suffix() {
        // 16 distinct IDs, then one ID repeated 20 times: the repeats count once, so the
        // list keeps 16 distinct others, the 15 newest of the first run and the repeated one.
        let mut others: Vec<String> = (0..16).map(|i| format!("o{i}")).collect();
        others.extend(std::iter::repeat_n("x".to_owned(), 20));
        let kept = bounded_msg_ids(&["s".to_owned()], &others);
        let mut want = vec!["s".to_owned()];
        want.extend((1..16).map(|i| format!("o{i}")));
        want.push("x".to_owned());
        assert_eq!(kept, want);
        // Repeats of an older ID don't move it, and never fill the 16.
        let mut mixed: Vec<String> = Vec::new();
        for i in 0..18 {
            mixed.push(format!("o{i}"));
            mixed.push("o0".to_owned());
        }
        let kept = bounded_msg_ids(&[], &mixed);
        assert_eq!(kept.len(), RECENT_MSG_IDS);
        assert_eq!(kept, (2..18).map(|i| format!("o{i}")).collect::<Vec<_>>());
    }

    #[test]
    fn test_msg_ids_read_as_the_canonical_list() {
        let stored = vec![uuid(100)];
        let read = |ids: Vec<String>| {
            let map = serde_json::json!({ "msg_ids": ids })
                .as_object()
                .cloned()
                .unwrap();
            read_msg_ids(&Obj::new(&map, "t"), &stored)
        };
        // More than 16 others: the stored ID, then the 16 newest.
        let many: Vec<String> = (0..20).map(uuid).collect();
        let kept = read(many.clone()).unwrap();
        assert_eq!(kept.len(), 1 + RECENT_MSG_IDS);
        assert_eq!(kept[0], uuid(100));
        assert_eq!(kept[1..], many[4..]);
        // A duplicate-heavy suffix: each ID once, 16 distinct others kept.
        let mut repeats: Vec<String> = (0..16).map(uuid).collect();
        repeats.extend(std::iter::repeat_n(uuid(50), 20));
        let kept = read(repeats).unwrap();
        assert_eq!(kept.len(), 1 + RECENT_MSG_IDS);
        assert_eq!(kept.last(), Some(&uuid(50)));
        assert_eq!(kept[1], uuid(1));
        // Reading the canonical list again gives it back.
        assert_eq!(read(kept.clone()).unwrap(), kept);
        // An ID that isn't a lower-case UUID v4 is still refused.
        assert!(read(vec!["not-a-uuid".to_owned()]).is_err());
    }

    #[test]
    fn test_unrequested_list_version_only_for_a_list() {
        let destination = |source: &str, version: Option<ListVersion>| {
            let mut v = serde_json::json!({ "app_id": "brrz3m6g5rci6iqnzke44q4djc",
                "endpoint_id": "btc-bitcoin-p2wpkh", "payload": "bc1q", "source": source,
                "single_use": false, "amount": { "asset": "btc", "value": "0.0015" } });
            if let Some(version) = version {
                v["list_version"] = version.to_value();
            }
            v
        };
        read_unrequested(&destination("list", Some(ListVersion::new(1, 7).unwrap()))).unwrap();
        read_unrequested(&destination("public", None)).unwrap();
        assert!(read_unrequested(&destination("list", None)).is_err());
        assert!(read_unrequested(&destination(
            "public",
            Some(ListVersion::new(1, 7).unwrap())
        ))
        .is_err());
        assert!(read_unrequested(&destination(
            "request",
            Some(ListVersion::new(1, 7).unwrap())
        ))
        .is_err());
    }

    #[test]
    fn test_activity_record_refuses_bad_documents() {
        let own = [1u8; 32];
        assert!(ActivityRecord::read(b"[]", &own, ActivitySide::Payer).is_err());
        assert!(ActivityRecord::read(br#"{"v":2}"#, &own, ActivitySide::Payer).is_err());
        let me = pubky_id(&own);
        let self_record = format!(r#"{{"v":1,"counterparty":"{me}"}}"#);
        assert!(ActivityRecord::read(self_record.as_bytes(), &own, ActivitySide::Payer).is_err());
    }

    #[test]
    fn test_reassociation_condition_ends_at_the_period_start() {
        assert_eq!(
            reassociation_condition(1_772_236_800).unwrap(),
            Condition::ServerTimeIn {
                start: None,
                end: Some(1_772_236_800_000),
            }
        );
        assert!(reassociation_condition(u64::MAX / 1000).is_err());
        // The most conditions of a record.put: a claim_step per listed period, the
        // record_version and that server_time_in.
        assert_eq!(MAX_RECORD_PUT_CONDITIONS, 18);
    }

    #[test]
    fn test_reassociations_shape() {
        let a = AllowanceId::parse("d0efffb7-191b-4709-b6c7-e343af5500b4").unwrap();
        let b = AllowanceId::parse("55de1f16-1a9e-4504-bc9c-57efc3a2b38c").unwrap();
        let entry = |id: &AllowanceId, from_period| Reassociation {
            allowance_id: id.clone(),
            from_period,
        };
        check_reassociations(&[entry(&b, 10), entry(&a, 20)], Some(&a)).unwrap();
        assert!(check_reassociations(&[entry(&a, 10)], Some(&a)).is_err());
        assert!(check_reassociations(&[entry(&b, 10), entry(&b, 20)], Some(&a)).is_err());
        assert!(check_reassociations(&[entry(&b, 20), entry(&a, 10)], Some(&a)).is_err());
        let many: Vec<Reassociation> = (0..17)
            .map(|i| entry(if i % 2 == 0 { &b } else { &a }, i))
            .collect();
        assert!(check_reassociations(&many, Some(&a)).is_err());
        assert!(check_reassociations(&many[..16], Some(&a)).is_ok());
    }

    #[test]
    fn test_unknown_members_by_shape() {
        static INNER: Shape = Shape {
            name: "inner",
            id: &["id"],
            carried: false,
            members: &[("id", Member::Leaf)],
        };
        static ELEMENT: Shape = Shape {
            name: "element",
            id: &[],
            carried: true,
            members: &[("k", Member::Leaf)],
        };
        static OUTER: Shape = Shape {
            name: "outer",
            id: &[],
            carried: false,
            members: &[
                ("items", Member::Array(&INNER)),
                ("carried", Member::Array(&ELEMENT)),
                ("v", Member::Leaf),
            ],
        };
        let read = serde_json::json!({ "v": 1, "x": 2,
            "items": [{ "id": 1, "a": "one" }, { "id": 2, "a": "two" }],
            "carried": [{ "k": 1, "b": "first" }, { "k": 1, "b": "second" }] });
        let (unknown, origins) = UnknownMembers::read(read.as_object().unwrap(), &OUTER);
        let (first, second) = (origins.at("/carried/0"), origins.at("/carried/1"));
        // The items reordered and one dropped: the kept one keeps its member. The carried
        // elements, the first dropped and a new one put before the second: each has its own.
        let written = serde_json::json!({ "v": 1, "items": [{ "id": 3 }, { "id": 2 }],
            "carried": [{ "k": 1 }, { "k": 1 }] });
        let out: Value = serde_json::from_slice(
            &unknown
                .write_into(
                    serde_json::to_vec(&written).unwrap(),
                    &OUTER,
                    &[
                        ("/carried/0".into(), Origin::default()),
                        ("/carried/1".into(), second),
                    ],
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            out,
            serde_json::json!({ "v": 1, "x": 2, "items": [{ "id": 3 }, { "id": 2, "a": "two" }],
                "carried": [{ "k": 1 }, { "k": 1, "b": "second" }] })
        );
        assert_eq!(first, second, "an origin isn't part of the value");
        // None: the bytes as written.
        let none = UnknownMembers::default();
        assert_eq!(
            none.write_into(b"{\"v\":1}".to_vec(), &OUTER, &[]).unwrap(),
            b"{\"v\":1}"
        );
    }

    /// A counter record of counter `counter` naming message `i`.
    fn publication(counter: u64, i: u64) -> ListPublicationRecord {
        ListPublicationRecord {
            publisher: [5; 16],
            recipient: [6; 32],
            generation: 2,
            counter,
            msg_id: uuid(i),
            message_hash: [i as u8; 32],
            unknown: UnknownMembers::default(),
        }
    }

    #[test]
    fn test_list_publication_round_trips_and_keeps_unknown_members() {
        let record = publication(7, 1);
        let json = record.to_json().unwrap();
        let read = ListPublicationRecord::read(&json).unwrap();
        assert_eq!((read.counter, read.msg_id), (7, uuid(1)));
        let mut value: Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(value["generation"], 2);
        assert_eq!(value["counter"], 7);
        value["note"] = serde_json::json!({"by": "a later version"});
        let read = ListPublicationRecord::read(&serde_json::to_vec(&value).unwrap()).unwrap();
        let next = ListPublicationRecord { counter: 8, ..read };
        let written: Value = serde_json::from_slice(&next.to_json().unwrap()).unwrap();
        assert_eq!(written["note"]["by"], "a later version");
        assert_eq!(written["counter"], 8);
    }

    #[test]
    fn test_list_publication_refuses_a_value_that_breaks_its_rules() {
        let good: Value = serde_json::from_slice(&publication(7, 1).to_json().unwrap()).unwrap();
        let max = pubky_dispatch_core::json::MAX_INT;
        for (member, bad) in [
            ("v", serde_json::json!(2)),
            ("generation", serde_json::json!(0)),
            ("counter", serde_json::json!(0)),
            ("counter", serde_json::json!(max + 1)),
            (
                "msg_id",
                serde_json::json!("123E4567-E89B-42D3-A456-426614174000"),
            ),
            ("message_hash", serde_json::json!(b64(&[1; 31]))),
            ("publisher", serde_json::json!(pubky_id(&[6; 32]))),
            ("recipient", Value::Null),
        ] {
            let mut value = good.clone();
            value[member] = bad;
            let json = serde_json::to_vec(&value).unwrap();
            assert!(ListPublicationRecord::read(&json).is_err(), "{member}");
        }
        // The writer holds itself to the same rules.
        for record in [publication(0, 1), publication(max + 1, 1)] {
            assert!(matches!(record.to_json(), Err(Error::Validation(_))));
        }
    }

    #[test]
    fn test_list_publication_later_write_never_lowers_the_counter() {
        let held = publication(7, 1);
        let mut other = publication(8, 2);
        other.recipient = [9; 32];
        assert!(held.check_later_write(&other).is_err());
        assert!(held.check_later_write(&publication(7, 1)).is_ok());
        assert!(held.check_later_write(&publication(8, 2)).is_ok());
        assert!(held.check_later_write(&publication(6, 3)).is_err());
        assert!(held.check_later_write(&publication(7, 2)).is_err());
        let other_hash = ListPublicationRecord {
            message_hash: [9; 32],
            ..publication(7, 1)
        };
        assert!(held.check_later_write(&other_hash).is_err());
    }

    #[test]
    fn test_period_record_without_a_message_binds_only_as_a_payers_bare_record() {
        let own = [1u8; 32];
        let mut bare = ActivityRecord::new(ActivitySide::Payer, [2u8; 32]);
        bare.request_hash = Some([3u8; 32]);
        bare.billing_period = Some(PeriodRef {
            starts_at: 1_767_225_600_000,
            ends_at: 1_769_904_000_000,
        });
        for manual_only in [false, true] {
            bare.manual_only = manual_only;
            let read =
                ActivityRecord::read(&bare.to_json().unwrap(), &own, ActivitySide::Payer).unwrap();
            assert_eq!(
                read.binding().unwrap(),
                RecordBinding::Period {
                    request_hash: [3u8; 32],
                    billing_period: bare.billing_period.unwrap(),
                }
            );
        }
        // A payee's, one with another member, or one naming only its request, is invalid.
        let mut payee = bare.clone();
        payee.side = ActivitySide::Payee;
        payee.manual_only = false;
        assert!(payee.binding().is_err());
        let mut status = bare.clone();
        status.status = Some("paying".into());
        assert!(status.binding().is_err());
        let mut no_period = bare.clone();
        no_period.billing_period = None;
        assert!(no_period.binding().is_err());
    }

    #[test]
    fn test_attempted_periods_shape() {
        let map = |v: Value| v.as_object().cloned().unwrap();
        let ok = map(serde_json::json!({ "attempted_periods": [1, 2, 3] }));
        assert_eq!(
            read_attempted_periods(&Obj::new(&ok, "t")).unwrap(),
            vec![1, 2, 3]
        );
        for bad in [
            serde_json::json!({ "attempted_periods": [2, 1] }),
            serde_json::json!({ "attempted_periods": [1, 1] }),
            serde_json::json!({ "attempted_periods": (0..17).collect::<Vec<u64>>() }),
        ] {
            let m = map(bad);
            assert!(read_attempted_periods(&Obj::new(&m, "t")).is_err());
        }
    }
}
