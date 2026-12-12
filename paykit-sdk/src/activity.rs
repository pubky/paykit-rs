//! Activity records as the SDK writes them (Paykit spec 6, Paykit wire 5.3): the record a
//! message goes into, its role there, and the record's next value. The value's format and
//! its binding rules are `paykit-lib`'s ([`ActivityRecord`]); this module only places
//! messages and names the record.
//!
//! **One message per role** (Paykit spec 6): a record stores one message per role. A later
//! message for a role already held is still processed, but not stored: its `msg_id` joins
//! the bounded list of others the record reflects (Paykit wire 5.3).

use std::collections::{BTreeMap, BTreeSet};

use paykit_lib::bodies::period_details_order;
use paykit_lib::collections::Collection;
use paykit_lib::records::{
    bounded_msg_ids, ActivityRecord, ActivitySide, StoredMessage, MAX_PERIOD_DETAILS,
};
use paykit_lib::{Body, Label};
use pubky_dispatch_client::app::{Collection as DispatchCollection, RecordTarget};
use serde::{Deserialize, Serialize};

/// A message's role in an activity record (Paykit wire 5.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Role {
    /// The `payment_request`.
    Request,
    /// The acceptance or rejection.
    Response,
    /// A cancellation from either side.
    Cancellation,
    /// The proof.
    Proof,
    /// The receipt.
    Receipt,
    /// Period details, in a period record, which keeps every details of its period (Paykit
    /// wire 4.9, 5.3).
    PeriodDetails,
}

impl Role {
    /// The role of a body's kind; `None` for kinds activity records don't hold.
    pub fn of(body: &Body) -> Option<Self> {
        Some(match body {
            Body::PaymentRequest(_) => Self::Request,
            Body::PaymentRequestAcceptance(_) | Body::PaymentRequestRejection(_) => Self::Response,
            Body::PaymentRequestCancellation(_) => Self::Cancellation,
            Body::PaymentProof(_) => Self::Proof,
            Body::PaymentReceipt(_) => Self::Receipt,
            Body::PaymentPeriodDetails(_) => Self::PeriodDetails,
            _ => return None,
        })
    }
}

/// Which activity record a message goes into: the side, the natural key and, for a payee's
/// record of a labelled request, its label (Paykit spec 6, Paykit wire 5.1).
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ActivityTarget {
    pub(crate) side: SideTag,
    pub(crate) natural_key: Vec<u8>,
    pub(crate) label: Option<Label>,
}

impl std::fmt::Debug for ActivityTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ActivityTarget({:?})", self.side)
    }
}

/// The side, as kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SideTag {
    Payer,
    Payee,
}

/// The side a cancellation was sent from, kept under `side/<msg_id>` with that `msg_id`, so a
/// restore binds the value to its key and a reader takes it only for the message it names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeptSide {
    pub(crate) msg_id: String,
    pub(crate) side: SideTag,
    /// The label of the sale a payee's cancellation is about, whose selling scope sends it;
    /// `None` for a payer's and for an unlabelled sale (Paykit spec 3.4).
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) label: Option<String>,
}

impl SideTag {
    pub(crate) fn side(self) -> ActivitySide {
        match self {
            Self::Payer => ActivitySide::Payer,
            Self::Payee => ActivitySide::Payee,
        }
    }
}

impl ActivityTarget {
    /// A payer's record (`payer_activity`, fixed policy whatever the label).
    pub(crate) fn payer(natural_key: Vec<u8>) -> Self {
        Self {
            side: SideTag::Payer,
            natural_key,
            label: None,
        }
    }

    /// A payee's record, under the policy of `label`.
    pub(crate) fn payee(natural_key: Vec<u8>, label: Option<&Label>) -> Self {
        Self {
            side: SideTag::Payee,
            natural_key,
            label: label.cloned(),
        }
    }

    pub(crate) fn label(&self) -> Option<Label> {
        self.label.clone()
    }

    pub(crate) fn collection(&self) -> Collection {
        self.side.side().collection()
    }

    /// The client's record target: the collection with its policy, and the natural key.
    pub(crate) fn record_target(&self) -> RecordTarget {
        let collection = self.collection();
        let policy = collection.policy(self.label().as_ref());
        RecordTarget::new(
            DispatchCollection::new(collection.name(), policy),
            &self.natural_key,
        )
    }
}

/// The client's collection of one of Paykit's collections, under the policy of `label`.
pub(crate) fn dispatch_collection(
    collection: Collection,
    label: Option<&Label>,
) -> DispatchCollection {
    DispatchCollection::new(collection.name(), collection.policy(label))
}

/// The client's collection of one of Paykit's collections with every policy it allows (Paykit spec
/// 6, Paykit wire 5.1): `payee_activity` is a sub-scope family, the fixed `paykit_request` policy
/// and one per label, so an app holding `paykit_request` lists and takes every label's records, and
/// one holding only `paykit_request:<label>` its label's; the others have their fixed policy alone.
pub(crate) fn family(collection: Collection) -> DispatchCollection {
    match collection {
        Collection::PayeeActivity => {
            DispatchCollection::with_sub_scopes(collection.name(), collection.fixed_policy())
        }
        _ => DispatchCollection::new(collection.name(), collection.fixed_policy()),
    }
}

/// An empty activity record of `side` with `counterparty`.
pub(crate) fn empty(side: ActivitySide, counterparty: [u8; 32]) -> ActivityRecord {
    ActivityRecord::new(side, counterparty)
}

fn stored_ids(record: &ActivityRecord) -> Vec<String> {
    record
        .stored()
        .iter()
        .map(|(_, s)| s.message().msg_id.clone())
        .collect()
}

/// The decision for a response whose record role is empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResponsePlacement {
    /// This response is the proven earliest and takes the role.
    Place,
    /// An earlier different response is still kept; only reflect this one.
    Reflect,
    /// Competing responses cannot be ordered; retain this one without writing it.
    Wait,
}

/// The responses that compete for one role at one acceptance millisecond.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ResponseGroup {
    sender: [u8; 32],
    request: Option<[u8; 32]>,
    accepted_at: u64,
}

pub(crate) fn response_group(
    message: &StoredMessage,
    received: crate::records::RetainedAt,
) -> Option<ResponseGroup> {
    (Role::of(message.body()) == Some(Role::Response)).then_some(ResponseGroup {
        sender: message.sender(),
        request: message.message().refs.first().copied(),
        accepted_at: received.accepted_at(),
    })
}

/// Return each response's proven order rank within its group, and the keys left unresolved.
/// A proven winner and any proven losers keep their ranks even when later losers cannot be
/// ordered. Unrelated groups are decided independently.
pub(crate) fn response_placement<T>(
    items: &[T],
    group: impl Fn(&T) -> Option<ResponseGroup>,
    received: impl Fn(&T) -> crate::records::RetainedAt,
    key: impl Fn(&T) -> String,
    order: impl Fn(
        pubky_dispatch_client::app::FeedPosition,
        pubky_dispatch_client::app::FeedPosition,
    ) -> Option<std::cmp::Ordering>,
) -> (BTreeMap<String, usize>, BTreeSet<String>) {
    let mut groups = BTreeMap::<ResponseGroup, Vec<usize>>::new();
    for (index, item) in items.iter().enumerate() {
        if let Some(group) = group(item) {
            groups.entry(group).or_default().push(index);
        }
    }
    let mut comparisons = BTreeMap::<(usize, usize), Option<std::cmp::Ordering>>::new();
    let mut compare = |a: usize, b: usize| {
        if a == b {
            return Some(std::cmp::Ordering::Equal);
        }
        let (first, second, reverse) = if a < b { (a, b, false) } else { (b, a, true) };
        let compared = *comparisons.entry((first, second)).or_insert_with(|| {
            let a = received(&items[first]);
            let b = received(&items[second]);
            crate::records::compare_retained(a, b, &order)
        });
        if reverse {
            compared.map(std::cmp::Ordering::reverse)
        } else {
            compared
        }
    };
    let mut ranks = BTreeMap::new();
    let mut deferred = BTreeSet::new();
    for indices in groups.into_values() {
        let same_generation = indices
            .first()
            .and_then(|index| received(&items[*index]).position())
            .is_some_and(|first| {
                indices.iter().all(|index| {
                    received(&items[*index])
                        .position()
                        .is_some_and(|position| position.generation == first.generation)
                })
            });
        if same_generation {
            let mut sorted = indices;
            sorted.sort_by_key(|index| received(&items[*index]).seq());
            for (rank, index) in sorted.into_iter().enumerate() {
                ranks.insert(key(&items[index]), rank);
            }
            continue;
        }
        let mut remaining = indices;
        let mut rank = 0;
        while !remaining.is_empty() {
            if remaining.len() == 1 {
                ranks.insert(key(&items[remaining[0]]), rank);
                break;
            }
            let first = crate::records::first_received(&remaining, |a, b| compare(*a, *b));
            match first {
                Some(first) => {
                    ranks.insert(key(&items[remaining[first]]), rank);
                    remaining.remove(first);
                    rank += 1;
                }
                None => {
                    deferred.extend(remaining.into_iter().map(|index| key(&items[index])));
                    break;
                }
            }
        }
    }
    (ranks, deferred)
}

/// Reorder competing responses within the slots they already occupy in inbox order. Deferred
/// members go first so an unresolved empty role stays empty; a proven winner then proceeds.
/// Nonresponses and singleton groups never move.
pub(crate) fn order_response_slots<T>(
    items: Vec<T>,
    group: impl Fn(&T) -> Option<ResponseGroup>,
    rank: impl Fn(&T) -> Option<usize>,
) -> Vec<T> {
    let mut groups = BTreeMap::<ResponseGroup, Vec<usize>>::new();
    for (index, item) in items.iter().enumerate() {
        if let Some(group) = group(item) {
            groups.entry(group).or_default().push(index);
        }
    }
    let mut slots = items.into_iter().map(Some).collect::<Vec<_>>();
    for indices in groups.into_values().filter(|indices| indices.len() > 1) {
        let mut members = Vec::with_capacity(indices.len());
        for index in indices.iter().copied() {
            let Some(item) = slots[index].take() else {
                continue;
            };
            let rank = rank(&item);
            members.push((rank.is_some(), rank.unwrap_or(usize::MAX), index, item));
        }
        members.sort_by_key(|(ranked, rank, index, _)| (*ranked, *rank, *index));
        for (index, (_, _, _, item)) in indices.into_iter().zip(members) {
            slots[index] = Some(item);
        }
    }
    slots.into_iter().flatten().collect()
}

/// Decide a response against other responses still kept for the same record role, using the
/// original feed order at equal acceptance times. No sequence or storage-key fallback is
/// allowed when the feed positions are incomparable.
pub(crate) fn replied_before(
    record: &ActivityRecord,
    message: &StoredMessage,
    order: crate::records::RetainedAt,
    kept: &[(StoredMessage, crate::records::RetainedAt)],
    received_order: impl Fn(
        pubky_dispatch_client::app::FeedPosition,
        pubky_dispatch_client::app::FeedPosition,
    ) -> Option<std::cmp::Ordering>,
) -> ResponsePlacement {
    let reply_to = |m: &StoredMessage| {
        Role::of(m.body()) == Some(Role::Response)
            && m.sender() == message.sender()
            && m.message().refs.first() == message.message().refs.first()
    };
    if !reply_to(message) || record.response.is_some() || record.reflects(&message.message().msg_id)
    {
        return ResponsePlacement::Place;
    }
    let mut responses = vec![(message, order)];
    responses.extend(kept.iter().filter_map(|(other, at)| {
        (other.hash() != message.hash()
            && reply_to(other)
            && !record.reflects(&other.message().msg_id))
        .then_some((other, *at))
    }));
    if responses.len() == 1 {
        return ResponsePlacement::Place;
    }
    match crate::records::first_received(&responses, |a, b| {
        crate::records::compare_retained(a.1, b.1, &received_order)
    }) {
        Some(0) => ResponsePlacement::Place,
        Some(_) => ResponsePlacement::Reflect,
        None => ResponsePlacement::Wait,
    }
}

/// Reflect `message` in `record` by its `msg_id` only, leaving every role as it is: a
/// reply that an earlier, different one is still kept to take the response of
/// ([`replied_before`]). Returns `false` when the record already reflects it.
pub(crate) fn reflect(record: &mut ActivityRecord, message: &StoredMessage) -> bool {
    let msg_id = message.message().msg_id.clone();
    if record.reflects(&msg_id) {
        return false;
    }
    let stored = stored_ids(record);
    let mut others: Vec<String> = record
        .msg_ids
        .iter()
        .filter(|id| !stored.contains(id))
        .cloned()
        .collect();
    others.push(msg_id);
    record.msg_ids = bounded_msg_ids(&stored, &others);
    true
}

/// Place `message` in its role of `record` (Paykit spec 6 "One message per role"): stored
/// when the role is empty, otherwise reflected by its `msg_id` only. Returns `false` when
/// the record already reflects the message, so nothing changes.
///
/// So a re-sent message, or one placed again by a later write of the app's own, is never
/// applied twice (Paykit spec 8.1, "Stored entries"): one held in its role is reflected for
/// as long as the record holds it, whatever came since, so its record isn't written again.
/// One only reflected may fall past the 16 newest other `msg_id`s; placing it again
/// reflects it again and changes no role or status, since the role was already held.
pub(crate) fn place(record: &mut ActivityRecord, role: Role, message: StoredMessage) -> bool {
    let msg_id = message.message().msg_id.clone();
    if record.reflects(&msg_id) {
        return false;
    }
    let mut others: Vec<String> = {
        let stored = stored_ids(record);
        record
            .msg_ids
            .iter()
            .filter(|id| !stored.contains(id))
            .cloned()
            .collect()
    };
    let slot = match role {
        Role::Request => &mut record.request,
        Role::Response => &mut record.response,
        Role::Cancellation => &mut record.cancellation,
        Role::Proof => &mut record.proof,
        Role::Receipt => &mut record.receipt,
        Role::PeriodDetails => {
            if !place_details(record, message) {
                others.push(msg_id);
            }
            record.msg_ids = bounded_msg_ids(&stored_ids(record), &others);
            record.status = Some(status_text(record).to_owned());
            return true;
        }
    };
    if slot.is_none() {
        *slot = Some(message);
        // The details a period's proof names are the period's current ones from then on,
        // whichever the record held as latest: the payer may pay by any valid details
        // (Paykit spec 8.2, Paykit wire 5.3).
        if role == Role::Proof {
            order_details(record);
        }
    } else {
        others.push(msg_id);
    }
    record.msg_ids = bounded_msg_ids(&stored_ids(record), &others);
    record.status = Some(status_text(record).to_owned());
    true
}

/// Store period details `message` in the period record `record` (Paykit wire 4.9, 5.3):
/// each details stays, none replacing another, at most [`MAX_PERIOD_DETAILS`] for the
/// period. `period_details` holds the latest, by `created_at` then `msg_id`, and
/// `earlier_details` the others in that order; once the record holds a proof that names
/// details, those stay in `period_details`. Returns `false` when it stores nothing, the
/// record holding 8 already; the caller reflects the `msg_id` then. Details as late as held
/// ones, the same `created_at` and `msg_id`, never reach here: [`place`] takes a message
/// whose `msg_id` the record reflects as placed already, so other details as late, an
/// equivocation, leave the held ones as they are (Paykit wire 4.9).
fn place_details(record: &mut ActivityRecord, message: StoredMessage) -> bool {
    if record.details().len() >= MAX_PERIOD_DETAILS {
        return false;
    }
    // A period record names its request and period, from the details' own signed fields.
    if record.request_hash.is_none() {
        record.request_hash = message.message().refs.first().copied();
    }
    if record.billing_period.is_none() {
        record.billing_period = message.body().billing_period().copied();
    }
    record.earlier_details.push(message);
    order_details(record);
    true
}

/// Order the period details `record` holds (Paykit wire 5.3): the ones its proof names in
/// `period_details`, or else the latest, by `created_at` then `msg_id`, and the others in
/// `earlier_details` in that order.
fn order_details(record: &mut ActivityRecord) {
    let named = record
        .proof
        .as_ref()
        .and_then(|proof| proof.message().refs.get(1).copied());
    let mut all: Vec<StoredMessage> = record
        .period_details
        .take()
        .into_iter()
        .chain(std::mem::take(&mut record.earlier_details))
        .collect();
    if all.is_empty() {
        return;
    }
    all.sort_by(|a, b| period_details_order(a.message(), b.message()));
    let current = named
        .and_then(|hash| all.iter().position(|d| d.hash() == hash))
        .unwrap_or(all.len() - 1);
    record.period_details = Some(all.remove(current));
    record.earlier_details = all;
}

/// Whether the proof `stored` names period details `record` doesn't hold: placed now, the
/// record wouldn't bind (Paykit wire 5.3), so it waits for them as a reply before its record.
pub(crate) fn names_details_not_held(record: &ActivityRecord, stored: &StoredMessage) -> bool {
    matches!(stored.body(), Body::PaymentProof(_))
        && stored
            .message()
            .refs
            .get(1)
            .is_some_and(|named| record.details().iter().all(|d| d.hash() != *named))
}

/// The informational `status` a writer sets (Paykit wire 5.3): written by the last writer,
/// never trusted.
pub(crate) fn status_text(record: &ActivityRecord) -> &'static str {
    let rejected = matches!(
        record.response.as_ref().map(StoredMessage::body),
        Some(Body::PaymentRequestRejection(_))
    );
    if record.receipt.is_some() {
        "receipted"
    } else if record.proof.is_some() {
        "paid"
    } else if record.cancellation.is_some() {
        "cancelled"
    } else if rejected {
        "rejected"
    } else if record.response.is_some() {
        "accepted"
    } else {
        "requested"
    }
}

/// Read an activity record value as `own` holds it, or `None` when it doesn't read: the
/// reader doesn't act on an invalid record (Paykit wire 5.3).
pub(crate) fn read(
    value: Option<&[u8]>,
    own: &[u8; 32],
    side: ActivitySide,
) -> Option<ActivityRecord> {
    ActivityRecord::read(value?, own, side).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use paykit_lib::derive::natural_key;

    struct OrderedResponse {
        key: &'static str,
        group: ResponseGroup,
        at: crate::records::RetainedAt,
    }

    fn ordered_response(key: &'static str, at: crate::records::RetainedAt) -> OrderedResponse {
        OrderedResponse {
            key,
            group: ResponseGroup {
                sender: [7; 32],
                request: Some([8; 32]),
                accepted_at: at.accepted_at(),
            },
            at,
        }
    }

    fn response_ranks(
        items: &[OrderedResponse],
        order: impl Fn(
            pubky_dispatch_client::app::FeedPosition,
            pubky_dispatch_client::app::FeedPosition,
        ) -> Option<std::cmp::Ordering>,
    ) -> (BTreeMap<String, usize>, BTreeSet<String>) {
        response_placement(
            items,
            |item| Some(item.group),
            |item| item.at,
            |item| item.key.into(),
            order,
        )
    }

    #[test]
    fn test_activity_legacy_order_needs_generation_only_at_equal_times() {
        let legacy = crate::records::RetainedAt::parts((10, 9), None);
        let later = crate::records::RetainedAt::parts(
            (11, 1),
            Some(pubky_dispatch_client::app::FeedPosition {
                generation: 2,
                seq: 1,
            }),
        );
        assert_eq!(
            crate::records::compare_retained(legacy, later, |_, _| unreachable!()),
            Some(std::cmp::Ordering::Less)
        );
        let different_times = [legacy, later];
        assert_eq!(
            crate::records::first_received(&different_times, |a, b| {
                crate::records::compare_retained(*a, *b, |_, _| unreachable!())
            }),
            Some(0)
        );
        let same_time = crate::records::RetainedAt::parts(
            (10, 1),
            Some(pubky_dispatch_client::app::FeedPosition {
                generation: 2,
                seq: 1,
            }),
        );
        assert_eq!(
            crate::records::compare_retained(legacy, same_time, |a, b| {
                Some(a.generation.cmp(&b.generation))
            }),
            None
        );
        let items = [
            ordered_response("legacy", legacy),
            ordered_response("current", same_time),
        ];
        let (ranks, deferred) = response_ranks(&items, |_, _| unreachable!());
        assert!(ranks.is_empty());
        assert_eq!(
            deferred,
            BTreeSet::from(["legacy".to_owned(), "current".to_owned()])
        );
    }

    #[test]
    fn test_activity_legacy_and_current_unrelated_groups_both_proceed() {
        let items = [
            ordered_response("legacy", crate::records::RetainedAt::parts((10, 9), None)),
            ordered_response(
                "current",
                crate::records::RetainedAt::parts(
                    (11, 1),
                    Some(pubky_dispatch_client::app::FeedPosition {
                        generation: 2,
                        seq: 1,
                    }),
                ),
            ),
        ];
        let (ranks, deferred) = response_ranks(&items, |_, _| unreachable!());
        assert_eq!(deferred, BTreeSet::new());
        assert_eq!(ranks.get("legacy"), Some(&0));
        assert_eq!(ranks.get("current"), Some(&0));
    }

    #[test]
    fn test_activity_unresolved_group_does_not_hold_another_request_at_one_millisecond() {
        let item = |key, generation| {
            ordered_response(
                key,
                crate::records::RetainedAt::parts(
                    (10, generation),
                    Some(pubky_dispatch_client::app::FeedPosition {
                        generation,
                        seq: generation,
                    }),
                ),
            )
        };
        let mut singleton = item("singleton", 3);
        singleton.group.request = Some([9; 32]);
        let items = [item("first", 2), singleton, item("second", 4)];
        let (ranks, deferred) = response_ranks(&items, |a, b| match (a.generation, b.generation) {
            (2, 4) | (4, 2) => None,
            _ => unreachable!("different request groups are never compared"),
        });
        assert_eq!(ranks.get("singleton"), Some(&0));
        assert_eq!(
            deferred,
            BTreeSet::from(["first".to_owned(), "second".to_owned()])
        );
    }

    #[test]
    fn test_activity_cross_generation_losers_follow_received_order() {
        let at = |generation, seq| {
            ordered_response(
                match generation {
                    2 => "winner",
                    3 => "second",
                    _ => "third",
                },
                crate::records::RetainedAt::parts(
                    (10, seq),
                    Some(pubky_dispatch_client::app::FeedPosition { generation, seq }),
                ),
            )
        };
        let items = [at(4, 1), at(3, 20), at(2, 30)];
        let (ranks, deferred) = response_ranks(&items, |a, b| {
            Some(a.generation.cmp(&b.generation).then(a.seq.cmp(&b.seq)))
        });
        assert!(deferred.is_empty());
        assert_eq!(ranks.get("winner"), Some(&0));
        assert_eq!(ranks.get("second"), Some(&1));
        assert_eq!(ranks.get("third"), Some(&2));
    }

    #[test]
    fn test_activity_cached_comparison_reverses_on_every_lookup() {
        let item = |key, generation| {
            ordered_response(
                key,
                crate::records::RetainedAt::parts(
                    (10, generation),
                    Some(pubky_dispatch_client::app::FeedPosition {
                        generation,
                        seq: generation,
                    }),
                ),
            )
        };
        let items = [item("later", 3), item("winner", 2)];
        let comparisons = std::cell::Cell::new(0);
        let (ranks, deferred) = response_ranks(&items, |a, b| {
            comparisons.set(comparisons.get() + 1);
            Some(a.generation.cmp(&b.generation).then(a.seq.cmp(&b.seq)))
        });
        assert!(deferred.is_empty());
        assert_eq!(ranks.get("winner"), Some(&0));
        assert_eq!(ranks.get("later"), Some(&1));
        assert_eq!(comparisons.get(), 1);
    }

    #[test]
    fn test_activity_unresolved_losers_do_not_block_proven_winner() {
        let item = |key, generation| {
            ordered_response(
                key,
                crate::records::RetainedAt::parts(
                    (10, generation),
                    Some(pubky_dispatch_client::app::FeedPosition {
                        generation,
                        seq: generation,
                    }),
                ),
            )
        };
        let items = [item("third", 3), item("second", 2), item("winner", 1)];
        let (ranks, deferred) = response_ranks(&items, |a, b| match (a.generation, b.generation) {
            (1, 2 | 3) => Some(std::cmp::Ordering::Less),
            (2 | 3, 1) => Some(std::cmp::Ordering::Greater),
            (2, 3) | (3, 2) => None,
            _ => Some(std::cmp::Ordering::Equal),
        });
        assert_eq!(ranks.get("winner"), Some(&0));
        assert_eq!(
            deferred,
            BTreeSet::from(["second".to_owned(), "third".to_owned()])
        );
    }

    #[test]
    fn test_activity_same_generation_backlog_sorts_without_pairwise_scans() {
        use pubky_dispatch_client::app::FeedPosition;

        struct Item {
            key: String,
            group: ResponseGroup,
            at: crate::records::RetainedAt,
        }
        let items: Vec<_> = (0..128)
            .rev()
            .map(|seq| {
                let at = crate::records::RetainedAt::parts(
                    (10, seq),
                    Some(FeedPosition { generation: 2, seq }),
                );
                Item {
                    key: format!("response-{seq}"),
                    group: ResponseGroup {
                        sender: [7; 32],
                        request: Some([8; 32]),
                        accepted_at: 10,
                    },
                    at,
                }
            })
            .collect();
        let comparisons = std::cell::Cell::new(0);
        let (ranks, deferred) = response_placement(
            &items,
            |item| Some(item.group),
            |item| item.at,
            |item| item.key.clone(),
            |a, b| {
                comparisons.set(comparisons.get() + 1);
                Some(a.generation.cmp(&b.generation).then(a.seq.cmp(&b.seq)))
            },
        );
        assert!(deferred.is_empty());
        assert_eq!(comparisons.get(), 0);
        assert_eq!(ranks.get("response-0"), Some(&0));
        assert_eq!(ranks.get("response-127"), Some(&127));
    }

    #[test]
    fn test_activity_partial_order_memoizes_pairwise_comparisons() {
        use pubky_dispatch_client::app::FeedPosition;

        let item = |key, generation| {
            ordered_response(
                key,
                crate::records::RetainedAt::parts(
                    (10, generation),
                    Some(FeedPosition {
                        generation,
                        seq: generation,
                    }),
                ),
            )
        };
        let items = [item("third", 3), item("second", 2), item("winner", 1)];
        let comparisons = std::cell::Cell::new(0);
        let (ranks, deferred) = response_ranks(&items, |a, b| {
            comparisons.set(comparisons.get() + 1);
            match (a.generation, b.generation) {
                (1, 2 | 3) => Some(std::cmp::Ordering::Less),
                (2 | 3, 1) => Some(std::cmp::Ordering::Greater),
                (2, 3) | (3, 2) => None,
                _ => Some(std::cmp::Ordering::Equal),
            }
        });
        assert_eq!(ranks.get("winner"), Some(&0));
        assert_eq!(deferred.len(), 2);
        assert_eq!(comparisons.get(), 3);
    }

    #[test]
    fn test_activity_response_reordering_preserves_unrelated_slots() {
        struct Slot {
            name: &'static str,
            group: Option<ResponseGroup>,
            rank: Option<usize>,
        }
        let group = ResponseGroup {
            sender: [7; 32],
            request: Some([8; 32]),
            accepted_at: 10,
        };
        let singleton = ResponseGroup {
            request: Some([9; 32]),
            ..group
        };
        let items = vec![
            Slot {
                name: "later",
                group: Some(group),
                rank: Some(1),
            },
            Slot {
                name: "nonresponse-a",
                group: None,
                rank: None,
            },
            Slot {
                name: "winner",
                group: Some(group),
                rank: Some(0),
            },
            Slot {
                name: "singleton",
                group: Some(singleton),
                rank: Some(0),
            },
            Slot {
                name: "nonresponse-b",
                group: None,
                rank: None,
            },
            Slot {
                name: "deferred",
                group: Some(group),
                rank: None,
            },
        ];
        let groups = std::cell::Cell::new(0);
        let ordered = order_response_slots(
            items,
            |item| {
                groups.set(groups.get() + 1);
                item.group
            },
            |item| item.rank,
        );
        let names: Vec<_> = ordered.into_iter().map(|item| item.name).collect();
        assert_eq!(
            names,
            [
                "deferred",
                "nonresponse-a",
                "winner",
                "singleton",
                "nonresponse-b",
                "later"
            ]
        );
        assert_eq!(groups.get(), 6);
    }

    #[test]
    fn test_answer_state_side_unknown_member() {
        let value = serde_json::json!({"msg_id":"123e4567-e89b-42d3-a456-426614174000", "side":"payer", "extra":{"nested":[7]}});
        assert!(serde_json::from_value::<KeptSide>(value).is_err());
    }

    #[test]
    fn test_answer_state_side_current_structure() {
        for side in [SideTag::Payer, SideTag::Payee] {
            let value = KeptSide {
                msg_id: "123e4567-e89b-42d3-a456-426614174000".into(),
                side,
                label: None,
            };
            let json = serde_json::to_value(&value).unwrap();
            assert_eq!(
                serde_json::from_value::<KeptSide>(json.clone()).unwrap(),
                value
            );
            for member in ["msg_id", "side", "label"] {
                let mut missing = json.clone();
                missing.as_object_mut().unwrap().remove(member).unwrap();
                assert!(
                    serde_json::from_value::<KeptSide>(missing).is_err(),
                    "{member}"
                );
                let duplicate = serde_json::to_string(&json).unwrap().replacen(
                    "{",
                    &format!("{{\"{member}\":{},", json[member]),
                    1,
                );
                assert!(
                    serde_json::from_str::<KeptSide>(&duplicate).is_err(),
                    "{member}"
                );
            }
            let mut wrong = json;
            wrong["side"] = serde_json::json!("both");
            assert!(serde_json::from_value::<KeptSide>(wrong).is_err());
        }
    }

    #[test]
    fn test_activity_target_payee_label_takes_its_policy() {
        let label = Label::parse("shop1").unwrap();
        let labelled = ActivityTarget::payee(vec![1], Some(&label)).record_target();
        assert_eq!(
            labelled.collection.policy.read_scope,
            "paykit_request:shop1"
        );
        let fixed = ActivityTarget::payee(vec![1], None).record_target();
        assert_eq!(fixed.collection.policy.read_scope, "paykit_request");
        let payer = ActivityTarget::payer(natural_key::request_record(&[1; 32], &[2; 32]));
        assert_eq!(
            payer.record_target().collection.name,
            Collection::PayerActivity.name()
        );
    }

    #[test]
    fn test_activity_payee_family_admits_each_label_policy() {
        let family = family(Collection::PayeeActivity);
        let label = Label::parse("shop1").unwrap();
        assert!(family.admits(&Collection::PayeeActivity.policy(Some(&label))));
        assert!(family.admits(&Collection::PayeeActivity.fixed_policy()));
        assert_eq!(
            family.sub_scope_policy("shop1").unwrap(),
            Collection::PayeeActivity.policy(Some(&label))
        );
        // The payer's records have their fixed policy alone.
        let payer = super::family(Collection::PayerActivity);
        assert!(!payer.admits(&Collection::PayeeActivity.policy(Some(&label))));
    }

    #[test]
    fn test_activity_status_follows_the_roles() {
        let record = empty(ActivitySide::Payer, [3; 32]);
        assert_eq!(status_text(&record), "requested");
    }
}

#[cfg(test)]
mod place_tests {
    use serde_json::json;

    use super::*;
    use crate::testkit::{object, Party};

    fn request(bob: &Party, alice: &Party, reference: &str) -> StoredMessage {
        bob.message(
            alice,
            "paykit.payment_request",
            vec![],
            object(json!({
                "amount": { "asset": "btc", "value": "1" },
                "payment_reference": reference,
                "proposal_expires_at": null
            })),
        )
    }

    #[test]
    fn test_activity_place_stores_one_message_per_role() {
        let alice = Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let bob = Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let mut record = empty(ActivitySide::Payer, bob.id());
        let first = request(&bob, &alice, "order-1");
        assert!(place(&mut record, Role::Request, first.clone()));
        assert_eq!(record.status.as_deref(), Some("requested"));
        // The same message again changes nothing.
        assert!(!place(&mut record, Role::Request, first.clone()));
        // Another for the role held is reflected, not stored.
        let second = request(&bob, &alice, "order-2");
        assert!(place(&mut record, Role::Request, second.clone()));
        assert_eq!(
            record.request.as_ref().map(|s| s.hash()),
            Some(first.hash())
        );
        assert!(record.reflects(&second.message().msg_id));
        let json = record.to_json().unwrap();
        assert!(ActivityRecord::read(&json, &alice.id(), ActivitySide::Payer).is_ok());
    }

    #[test]
    fn test_activity_place_keeps_the_newest_sixteen_others() {
        let alice = Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let bob = Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let mut record = empty(ActivitySide::Payer, bob.id());
        assert!(place(
            &mut record,
            Role::Request,
            request(&bob, &alice, "r0")
        ));
        let mut last = String::new();
        for i in 1..=20 {
            let other = request(&bob, &alice, &format!("r{i}"));
            last = other.message().msg_id.clone();
            assert!(place(&mut record, Role::Request, other));
        }
        assert_eq!(record.msg_ids.len(), 17);
        assert!(record.msg_ids.contains(&last));
    }

    #[test]
    fn test_activity_place_again_changes_no_role_however_long_ago() {
        let alice = Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let bob = Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let mut record = empty(ActivitySide::Payer, bob.id());
        let first = request(&bob, &alice, "r0");
        let second = request(&bob, &alice, "r1");
        assert!(place(&mut record, Role::Request, first.clone()));
        assert!(place(&mut record, Role::Request, second.clone()));
        for i in 2..=20 {
            assert!(place(
                &mut record,
                Role::Request,
                request(&bob, &alice, &format!("r{i}"))
            ));
        }
        // Held in its role, a message is reflected however many others came since.
        assert!(!record.msg_ids[1..].contains(&first.message().msg_id));
        assert!(!place(&mut record, Role::Request, first.clone()));
        // One only reflected and past the newest 16 is reflected again, and the record's
        // roles and status stay as they were.
        assert!(!record.reflects(&second.message().msg_id));
        let before = record.clone();
        assert!(place(&mut record, Role::Request, second.clone()));
        assert!(record.reflects(&second.message().msg_id));
        assert_eq!(record.stored().len(), before.stored().len());
        assert_eq!(
            record.request.as_ref().map(|s| s.hash()),
            Some(first.hash())
        );
        assert_eq!(record.status, before.status);
        assert!(!place(&mut record, Role::Request, second));
    }
}
