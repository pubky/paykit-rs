//! App records: Paykit's member of a Dispatch app record, `protocols.paykit` (Paykit spec 4,
//! Paykit wire 3.2).
//!
//! **Reading** a payee's public endpoints ([`Paykit::public_endpoints`], and a payment in
//! [`crate::PaymentMode::Public`]): the payee's `identity.json` is taken as for any
//! destination (Paykit spec 7.2; Dispatch spec 4.3), then the record of each app current in it,
//! in its order, is read from the payee's Homeserver, at the Dispatch's path for it (Dispatch spec
//! 4.2), and used only if:
//!
//! - it verifies as the Dispatch's app record for the payee (Dispatch wire 3.2), and its
//!   `app_id` is the one of the path it was read from;
//! - the app is current in the payee's `identity.json` with the certificate the record
//!   carries, which allows `paykit_request`, and a listed certificate hasn't expired (Paykit spec
//!   4);
//! - its Paykit member reads ([`PaykitMember::read`], Paykit wire 3.2);
//! - it is within its lifetime: before the earlier of any finite `expires_at` and its `updated_at`
//!   plus the identity's `record_max_age`, and its `updated_at` isn't ahead of the payer's
//!   clock (Paykit spec 4).
//!
//! Of one app's records, the one used is the one the Dispatch's comparison rules pick (Dispatch
//! spec 4.2, Dispatch wire 3.2 "Equal times"), through the core's `RecordView`: the newest
//! seen, so a record served that is older than one seen is answered from the newest seen,
//! checked as any record used. The records that took part are kept in the store, so the
//! comparison survives a restart; a refused record never displaces one kept.
//!
//! The record served now is judged on its own (Paykit spec 4): one refused, made ahead of
//! the payer's clock, or that can't be kept for the comparison is the app's failure, and the
//! app offers no endpoints in that read, not even those of an earlier record kept: the newer
//! record that can't be used may be the one that withdrew an endpoint. A conflict, two
//! bodies at one `updated_at` until a strictly later record ends it, is reported as the
//! app's failure too, and the reader keeps using the earlier record of the app it holds, if
//! any (Dispatch spec 4.2): that record's endpoints stay offered, judged as any record used,
//! and its own failure, if it has one, follows the conflict. Discovery
//! ([`Paykit::public_endpoints`]) and a public payment apply these same rules.
//!
//! A record that fails any of these is never paid. Each app's failure is that app's own
//! (Paykit spec 4): a record the Homeserver can't serve now, one the reader refuses,
//! or one that has expired is reported as that app's [`PublicAppFailure`], and the other
//! apps' usable endpoints stay available ([`PublicPaymentList`]). An app with no record, or
//! whose record offers no public endpoints, has none, and nothing of it fails. The read takes
//! at most [`MAX_PUBLIC_ENDPOINTS`] endpoints and [`MAX_PUBLIC_PAYLOAD_BYTES`] of payloads over
//! all the apps, in the order of `identity.json`: an app whose usable endpoints don't fit in
//! what is left is reported as over the bound, never cut to fit, and a later app still gets
//! what is left. A payment to a request's `required_app_id` reads only that app's record, so
//! that app's failure leaves it no public destination (Paykit spec 8.1); an app whose records
//! conflict still pays from the earlier record it holds, if any, the conflict reported
//! beside it (Dispatch spec 4.2). The same checks run
//! again before money moves, on the record kept as the destination's carrier.
//!
//! **Publishing** this app's own Paykit member is `crate::own_record`'s.
//!
//! Security: public endpoints are destinations anyone can read from the Homeserver, and so
//! anyone could plant a file there. Only a record signed by the app key the payee's
//! current certificate names, at that app's own path, is used, and only within the lifetime
//! the payee's signer bounds with `record_max_age`, so a stolen app key can't keep a
//! destination payable for long.

use paykit_lib::app_record::PaykitMember;
use paykit_lib::{PaymentEndpointIdentifier, PaymentEndpointPayload};
use std::ops::Range;
use std::sync::Arc;

use pubky_dispatch_client::app::{DispatchCopy, Initiator, PeerIdentity, UserConfirmed};
use pubky_dispatch_client::error::TransportError;
use pubky_dispatch_client::transport::BoxFuture;
use pubky_dispatch_core::enc::zbase32_encode;
use pubky_dispatch_core::records::{
    app_record_path, AppRecord, IdentityDoc, RecordOrder, RecordView, CLOCK_TOLERANCE_MS,
};
use pubky_dispatch_core::sig::SignedDoc;
use serde::{Deserialize, Serialize};

use crate::destination::{
    current, homeserver_window, payee_copy_usable, public_read_window, Carrier, Clocks,
    Confirmation, Need, ReadBind, ReadLimits,
};
use crate::error::{PaykitError, Refusal, Result};
use crate::journal::Destination;
use crate::paykit::Paykit;
use crate::state::{key, Tx};
use paykit_lib::records::DestinationSource;

/// A public endpoint of a payee app, from its app record (Paykit spec 4).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PublicEndpoint {
    /// The payee app that published it.
    pub app_id: [u8; 16],
    /// The Payment Endpoint Identifier.
    pub endpoint_id: PaymentEndpointIdentifier,
    /// The payload, which only the rail interprets.
    pub payload: PaymentEndpointPayload,
}

impl PublicEndpoint {
    /// The hash of the payload, which names it without showing it: the value a public
    /// payment passes as [`crate::PayOptions::expected_payload_hash`] to pay only this
    /// payload (Paykit spec 8.4).
    pub fn payload_hash(&self) -> [u8; 32] {
        pubky_dispatch_core::enc::hash(self.payload.as_str().as_bytes())
    }
}

/// The most public endpoints one read of a payee's public endpoints takes, over all its apps
/// (Paykit spec 4).
pub const MAX_PUBLIC_ENDPOINTS: usize = 256;

/// The most payload bytes, the sum of the payloads' lengths, one read of a payee's public
/// endpoints takes, over all its apps: 4 MiB (Paykit spec 4).
pub const MAX_PUBLIC_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;

/// A payee's public Payment List as a payer reads it now (Paykit spec 4): the usable public
/// endpoints of its current apps, and the apps whose endpoints couldn't be used.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct PublicPaymentList {
    /// The public endpoints that may be paid now, app by app in the order of the payee's
    /// `identity.json`, then by Payment Endpoint Identifier.
    pub endpoints: Vec<PublicEndpoint>,
    /// The apps whose public endpoints couldn't be used, in the same order. An app with no
    /// record has no public endpoints and isn't one of them. An app here has no endpoints in
    /// [`Self::endpoints`], not even those of an earlier record the reader kept, except an app
    /// whose records conflict: the earlier record it holds, if any, is still used (Dispatch
    /// spec 4.2), and when that record fails too its failure follows the conflict (module
    /// docs).
    pub failures: Vec<PublicAppFailure>,
}

/// A payee app whose public endpoints couldn't be used in one read (Paykit spec 4): its
/// failure is its own, and the other apps' usable endpoints stay available.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PublicAppFailure {
    /// The payee app.
    pub app_id: [u8; 16],
    /// Why its endpoints couldn't be used.
    pub reason: PublicAppFailureReason,
}

/// Why a payee app's public endpoints couldn't be used (Paykit spec 4).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PublicAppFailureReason {
    /// The payee's Homeserver couldn't serve the app's record now. A later read may.
    Homeserver(TransportError),
    /// The reader refuses the record: it doesn't verify as the app's (Dispatch wire 3.2), its
    /// Paykit member doesn't read (Paykit wire 3.2), the app isn't current in the payee's
    /// `identity.json` with the record's certificate or that certificate doesn't allow
    /// `paykit_request`, the app's records conflict (Dispatch spec 4.2), or its newest records
    /// are more than the reader keeps of them. The text names the rule.
    Refused(String),
    /// The record has expired: past its `expires_at`, or its `updated_at` plus the identity's
    /// `record_max_age`, or made ahead of the payer's clock (Paykit spec 4). The text names
    /// the limit.
    Expired(String),
    /// The app's usable endpoints don't fit in what is left of [`MAX_PUBLIC_ENDPOINTS`] and
    /// [`MAX_PUBLIC_PAYLOAD_BYTES`] after the apps before it: none of them is taken.
    OverBound,
}

impl std::fmt::Display for PublicAppFailureReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Homeserver(error) => write!(f, "homeserver: {error}"),
            Self::Refused(rule) => write!(f, "refused: {rule}"),
            Self::Expired(limit) => write!(f, "expired: {limit}"),
            Self::OverBound => write!(
                f,
                "over the bound of {MAX_PUBLIC_ENDPOINTS} endpoints and \
                 {MAX_PUBLIC_PAYLOAD_BYTES} payload bytes"
            ),
        }
    }
}

impl std::fmt::Display for PublicAppFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "app {}: {}", zbase32_encode(&self.app_id), self.reason)
    }
}

/// One payee app's records seen, judged in a payment's read and committed once the pass
/// is kept, discarded or ended by an error.
pub(crate) struct SeenWrite {
    /// The key of the app's records seen.
    key: String,
    /// The records seen, when they changed.
    seen: Option<SeenRecords>,
    /// The record the read uses for the app, when it may bind the payment.
    used: Option<AppRecord>,
}

/// What is left of one read's bound ([`MAX_PUBLIC_ENDPOINTS`], [`MAX_PUBLIC_PAYLOAD_BYTES`]).
struct Room {
    endpoints: usize,
    payload_bytes: usize,
}

impl Room {
    fn new() -> Self {
        Self {
            endpoints: MAX_PUBLIC_ENDPOINTS,
            payload_bytes: MAX_PUBLIC_PAYLOAD_BYTES,
        }
    }

    /// Take `member`'s public endpoints whole when they fit in what is left; `false`, taking
    /// nothing, when they don't.
    fn take(&mut self, member: &PaykitMember) -> bool {
        let Some(left) = self.remaining_after(member) else {
            return false;
        };
        *self = left;
        true
    }

    fn remaining_after(&self, member: &PaykitMember) -> Option<Self> {
        let payload_bytes = member
            .public_endpoints
            .values()
            .map(|payload| payload.as_str().len())
            .sum::<usize>();
        Some(Self {
            endpoints: self.endpoints.checked_sub(member.public_endpoints.len())?,
            payload_bytes: self.payload_bytes.checked_sub(payload_bytes)?,
        })
    }
}

/// A payee app's record, verified and usable now, with its Paykit member.
pub(crate) struct UsableRecord {
    pub(crate) record: AppRecord,
    pub(crate) member: PaykitMember,
}

impl UsableRecord {
    /// The destination of its endpoint `id`.
    pub(crate) fn destination(
        &self,
        id: &PaymentEndpointIdentifier,
        payload: &PaymentEndpointPayload,
    ) -> Destination {
        Destination::new(
            self.record.body().app_id,
            id,
            payload,
            DestinationSource::Public,
            None,
            false,
        )
    }
}

/// A record read from `app_id`'s path on `payee`'s Homeserver, verified for the payee and
/// named by its path (Dispatch wire 3.2, Dispatch spec 4.2). `None` when it isn't: it is ignored.
pub(crate) fn read_record(payee: &[u8; 32], app_id: &[u8; 16], bytes: &[u8]) -> Option<AppRecord> {
    let signed: SignedDoc = serde_json::from_slice(bytes).ok()?;
    let record = AppRecord::verify(&signed, payee).ok()?;
    (&record.body().app_id == app_id).then_some(record)
}

/// Whether `record`, the record of `app_id` a reader uses, may be paid now (module docs).
/// `Err` when it isn't, naming why: it is never paid.
pub(crate) fn usable(
    app_id: &[u8; 16],
    record: &AppRecord,
    doc: &IdentityDoc,
    clocks: Clocks,
) -> std::result::Result<UsableRecord, PublicAppFailureReason> {
    let member = PaykitMember::read(record).map_err(|error| {
        PublicAppFailureReason::Refused(format!(
            "Paykit wire 3.2: the record's Paykit member doesn't read: {error}"
        ))
    })?;
    check_record_lifetime_and_certificate(app_id, record, doc, clocks)?;
    Ok(UsableRecord {
        record: record.clone(),
        member,
    })
}

fn check_record_lifetime_and_certificate(
    app_id: &[u8; 16],
    record: &AppRecord,
    doc: &IdentityDoc,
    clocks: Clocks,
) -> std::result::Result<(), PublicAppFailureReason> {
    let age_limit = record.trusted_until(doc.record_max_age_ms() / 1000);
    crate::destination::check_record_time(record, Some(age_limit), clocks)
        .map_err(PublicAppFailureReason::Expired)?;
    let carrier = Carrier::Record(Box::new(record.clone()));
    // The app's standing, with the record's certificate (the record age limit passed above).
    current(doc, app_id, &carrier, clocks).map_err(PublicAppFailureReason::Refused)
}

type AppRecordResult = std::result::Result<Option<Vec<u8>>, TransportError>;

/// Times of the original document and lookup, and the earliest and latest device
/// samples taken at either end of a GET. A pending lookup may finish on either path.
pub(crate) struct PublicRead {
    doc_hash: [u8; 32],
    lookup: Option<Range<u64>>,
    homeserver: Option<Range<u64>>,
    samples: Option<(u64, u64)>,
    /// Verified records with at least one usable endpoint, bounded by `MAX_PUBLIC_ENDPOINTS`.
    offered: Vec<[u8; 32]>,
}

struct RecordReads {
    observed: PublicRead,
    records: Vec<([u8; 16], AppRecordResult)>,
}

impl PublicRead {
    pub(crate) fn qualifies(&self, record: &AppRecord, identity: &PeerIdentity, now: u64) -> bool {
        self.current(identity, now)
            && record
                .signed()
                .doc_hash()
                .is_ok_and(|hash| self.offered.contains(&hash))
    }

    pub(crate) fn current(&self, identity: &PeerIdentity, now: u64) -> bool {
        if self.doc_hash != identity.doc.hash() {
            return false;
        }
        let (original, current) = match identity.dispatch_copy {
            DispatchCopy::Read => (&self.lookup, public_read_window(identity)),
            DispatchCopy::Unavailable | DispatchCopy::Pending | DispatchCopy::Stale => {
                (&self.homeserver, homeserver_window(identity))
            }
            _ => return false,
        };
        let (earliest, latest) = self.samples.unwrap_or((now, now));
        let covers =
            |w: &Range<u64>| w.contains(&earliest) && w.contains(&latest) && w.contains(&now);
        original.as_ref().is_some_and(covers) && current.as_ref().is_some_and(covers)
    }
}

/// How many records of one payee app are kept to rebuild its comparison state.
/// At a renewal a fortnight this is years of records. The oldest timestamp groups are
/// dropped together so compaction can only lose a fallback, never select half a conflict.
const SEEN_RECORDS: usize = 64;

/// The most bytes one payee app's kept records take, encoded: half the client store's cap
/// on one value ([`pubky_dispatch_client::store::MAX_VALUE_BYTES`]), so the kept value always
/// fits with room to spare. Past it the oldest are dropped as past [`SEEN_RECORDS`]; the
/// bound is per app, so one app's large records never crowd out another app's.
const SEEN_RECORDS_BYTES: usize = (pubky_dispatch_client::store::MAX_VALUE_BYTES / 2) as usize;

/// The records of one payee app a reader has seen that took part in its comparison (Dispatch
/// spec 4.2, Dispatch wire 3.2 "Equal times"), oldest first (`p/ar/<payee>/<app>`). Replayed
/// in order, they rebuild the core's [`RecordView`]; kept, they survive a restart, so a
/// copy older than one seen, or one conflicting with it, is never used after a reload.
///
/// A served record whose timestamp group is too large to keep leaves `unkept_at`, its
/// `updated_at`: no record at or before it is used, across restarts too, until a strictly
/// later record is kept (Dispatch spec 4.2).
///
/// Every record that leaves the set, and the time of a served group too large to keep, raise
/// `dropped_at` ([`SeenRecords::raise_floor`]), which nothing lowers or clears. A record at or
/// before it, a whole group at exactly that time included, is never kept, used, nor the
/// fallback under a conflict, whatever the clock: what left may have withdrawn it or
/// conflicted with it, and the set no longer knows ([`SeenRecords::admits`], the one test of
/// the floor, for a read, the view, a merge and a drop alike). Nothing is held for good: a
/// record newer than it is compared and used as usual. A floor is the time of a record the
/// reader kept or was served, never more than the clock tolerance ahead of the clock at that
/// read, so after the clock steps back it holds that app's public endpoints until the clock
/// reaches it again, minutes after a routine correction, as long as the clock ran fast
/// otherwise. Every value a reader writes holds the floor before its newest kept record or
/// at or before `unkept_at`, so a restored value that doesn't is refused
/// ([`SeenRecords::verifies`]). Only public records are compared here; a Private Payment
/// List or a request's own destination never is.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SeenRecords {
    records: Vec<SignedDoc>,
    #[serde(deserialize_with = "Option::deserialize")]
    unkept_at: Option<u64>,
    #[serde(deserialize_with = "Option::deserialize")]
    dropped_at: Option<u64>,
}

impl SeenRecords {
    /// Where the kept part of `held`, in timestamp order, starts: past every record at or
    /// before the floor ([`SeenRecords::admits`]), the newest complete
    /// timestamp groups that fit both bounds. Keeping just one side of a conflict could make
    /// it the fallback for a later conflict (Dispatch spec 4.2).
    fn kept_from(&self, held: &[AppRecord]) -> usize {
        let floor = held.partition_point(|r| !self.admits(r));
        let mut count = 0;
        let mut bytes = 0usize;
        let mut start = held.len();
        for group in held
            .get(floor..)
            .unwrap_or_default()
            .chunk_by(|a, b| a.updated_at() == b.updated_at())
            .rev()
        {
            count += group.len();
            for item in group {
                let size = serde_json::to_vec(item.signed()).map_or(usize::MAX, |b| b.len() + 1);
                bytes = bytes.saturating_add(size);
            }
            if count > SEEN_RECORDS || bytes > SEEN_RECORDS_BYTES {
                break;
            }
            start -= group.len();
        }
        start
    }

    /// Drop the records of `held`, in timestamp order, before `start`, as
    /// [`SeenRecords::kept_from`] places it, and return the rest: the one place a record
    /// leaves the set, so the newest time dropped always raises `dropped_at`.
    fn drop_before(&mut self, mut held: Vec<AppRecord>, start: usize) -> Vec<AppRecord> {
        let start = start.min(held.len());
        if let Some(newest) = start.checked_sub(1).and_then(|i| held.get(i)) {
            self.raise_floor(newest.updated_at());
        }
        held.split_off(start)
    }

    /// Whether `record` may take part: later than the floor, whatever the clock. This is the
    /// one test of the floor, for a read, the view, a merge and a drop alike.
    fn admits(&self, record: &AppRecord) -> bool {
        self.admits_at(record.updated_at())
    }

    /// [`SeenRecords::admits`] of a record made at `updated_at`.
    fn admits_at(&self, updated_at: u64) -> bool {
        self.dropped_at.is_none_or(|at| updated_at > at)
    }

    /// Raise the floor to `at`: the one place it rises, never lowered or cleared. Only the
    /// time of a record that verified and was no more than the clock tolerance ahead of the
    /// clock at the read that saw it raises it: a read keeps, or is refused, only a record that
    /// takes part ([`takes_part`]), which one ahead of the clock never does, and a merge drops
    /// only records a reader kept. So a floor is never more than the tolerance ahead of the
    /// clock at that read, and holds an app at most for the tolerance plus how far the clock
    /// has stepped back since (Paykit spec 4).
    fn raise_floor(&mut self, at: u64) {
        self.dropped_at = self.dropped_at.max(Some(at));
    }

    /// Insert into timestamp order and keep the newest complete groups within both bounds.
    /// Return their view, or `None` if the served record itself would have to be dropped,
    /// which then drops nothing and raises the floor to its time: so a record at or before
    /// the floor is never kept.
    fn keep(
        &mut self,
        record: &AppRecord,
        mut held: Vec<AppRecord>,
        now: u64,
    ) -> Option<RecordView> {
        let at = held.partition_point(|r| r.updated_at() <= record.updated_at());
        held.insert(at, record.clone());
        let start = self.kept_from(&held);
        if at < start {
            // Its group's other bodies are unknown, so no member of it is kept, used or the
            // fallback of a later conflict (Dispatch spec 4.2).
            self.unkept_at = self.unkept_at.max(Some(record.updated_at()));
            self.raise_floor(record.updated_at());
            return None;
        }
        let kept = self.drop_before(held, start);
        let view = Self::replay(&kept, now);
        self.records = kept.into_iter().map(SignedDoc::from).collect();
        if self.unkept_at.is_some_and(|at| record.updated_at() > at) {
            self.unkept_at = None;
        }
        Some(view)
    }

    /// Whether `record`, served now, is at or before a timestamp group the reader couldn't
    /// keep: its other bodies are unknown, so it may be in conflict or withdrawn. A group
    /// ahead of the reader's clock `now` is set aside, as a record ahead of it is (Dispatch
    /// wire 3.2): one is never kept from a record ahead of the clock, so this is only after
    /// the clock went back, or a restored value no record set, which then holds nothing.
    fn before_unkept(&self, served_at: Option<u64>, now: u64) -> bool {
        self.unkept_at.is_some_and(|at| {
            at <= now.saturating_add(CLOCK_TOLERANCE_MS)
                && served_at.is_none_or(|served| served <= at)
        })
    }

    /// Whether the kept records each are `payee`'s, verified as its signer signed it, and of
    /// app `app_id`, and there is one at least or a group the reader couldn't keep, with
    /// `dropped_at` before the newest kept record or at or before `unkept_at`, as every value
    /// a reader writes holds it, a merge's included: checked
    /// before a restore installs a copy (`p/ar/<payee>/<app>`), so none can fail every later
    /// read of the payee. A group's time isn't signed, so one ahead of the clock holds
    /// nothing ([`SeenRecords::before_unkept`]).
    pub(crate) fn verifies(&self, payee: &[u8; 32], app_id: &[u8; 16]) -> bool {
        let mut newest = None;
        for signed in &self.records {
            match AppRecord::verify(signed, payee) {
                Ok(record) if record.cert().app_id() == *app_id => {
                    newest = newest.max(Some(record.updated_at()));
                }
                _ => return false,
            }
        }
        // A group too large to keep raises the floor to its time with it, so the floor is
        // never below `unkept_at`.
        (newest.is_some() || self.unkept_at.is_some())
            && self
                .unkept_at
                .is_none_or(|unkept| self.dropped_at.is_some_and(|at| at >= unkept))
            && self.dropped_at.is_none_or(|at| {
                newest.is_some_and(|newest| newest > at)
                    || self.unkept_at.is_some_and(|unkept| at <= unkept)
            })
    }

    /// These seen records kept as a read keeps them ([`SeenRecords::merged`] with none): a
    /// restored value over the bounds is cut to them, and what is cut raises the floor.
    /// `None` when a record doesn't verify as `payee`'s.
    pub(crate) fn canonical(&self, payee: &[u8; 32]) -> Option<Self> {
        self.merged(&Self::default(), payee)
    }

    /// The union of these seen records and `other`'s, both of one app of `payee` (Dispatch spec
    /// 4.2). The later of the two `dropped_at` comes first: every record of either at or
    /// before it is dropped, so a record one side dropped never comes back through the
    /// other. Every other record of either, once, is then kept as a read keeps them
    /// ([`SeenRecords::kept_from`]), so a conflict either saw stays one, and what doesn't
    /// fit is dropped as at a read ([`SeenRecords::drop_before`]). The unkept bound is the
    /// later of the two, or the newest group's if none fits; a merge never lifts it, as a
    /// copy may hold a later record beside it once the clock went back, and the next record
    /// a read keeps past it lifts it as usual. `None` when a record doesn't verify as
    /// `payee`'s.
    pub(crate) fn merged(&self, other: &Self, payee: &[u8; 32]) -> Option<Self> {
        let mut merged = Self {
            records: Vec::new(),
            unkept_at: self.unkept_at.max(other.unkept_at),
            dropped_at: self
                .dropped_at
                .max(other.dropped_at)
                .max(self.unkept_at)
                .max(other.unkept_at),
        };
        // The same body twice is one record, whatever its signature (Dispatch wire 3.2).
        let mut all: Vec<AppRecord> = Vec::new();
        for signed in self.records.iter().chain(&other.records) {
            let record = AppRecord::verify(signed, payee).ok()?;
            if !all
                .iter()
                .any(|held| record.order(held) == RecordOrder::Same)
            {
                all.push(record);
            }
        }
        all.sort_by_key(AppRecord::updated_at);
        let start = merged.kept_from(&all);
        if let Some(newest) = all
            .last()
            .filter(|n| start == all.len() && merged.admits(n))
        {
            merged.unkept_at = merged.unkept_at.max(Some(newest.updated_at()));
        }
        let kept = merged.drop_before(all, start);
        merged.records = kept.into_iter().map(SignedDoc::from).collect();
        Some(merged)
    }

    /// The view the records give, at the reader's clock `now`, and the records held. A
    /// record at or before the floor, held from before a group too large to keep raised it,
    /// is held until the next record kept drops it, and plays no part in the view. A kept
    /// record that no longer verifies is a corrupt store.
    fn view(&self, payee: &[u8; 32], now: u64) -> Result<(RecordView, Vec<AppRecord>)> {
        let mut records = Vec::with_capacity(self.records.len());
        for signed in &self.records {
            let record = AppRecord::verify(signed, payee).map_err(|_| PaykitError::corrupt())?;
            records.push(record);
        }
        records.sort_by_key(AppRecord::updated_at);
        let from = records.partition_point(|r| !self.admits(r));
        let view = Self::replay(records.get(from..).unwrap_or_default(), now);
        Ok((view, records))
    }

    fn replay(records: &[AppRecord], now: u64) -> RecordView {
        let mut view = RecordView::new();
        for record in records {
            view.see(record, now);
        }
        view
    }
}

/// Whether `record` can change a view that has seen `held`: one ahead of the clock takes part
/// in nothing, one seen already is the same record, and one earlier than a record seen is
/// earlier than the newest, which the view never goes back from (Dispatch wire 3.2).
/// A record conflicting with the newest while the view is in conflict already adds nothing:
/// one more body at that `updated_at` keeps the conflict as it is. It is compared only with
/// the records seen that the view uses at `now`: one ahead of the clock, as after the payer's
/// clock went back, is set aside by the view, so a record served earlier than it but later
/// than the rest, such as a withdrawal, takes part and is used, not the record before it.
fn takes_part(record: &AppRecord, held: &[AppRecord], view: &RecordView, now: u64) -> bool {
    let adds_nothing = |h: &AppRecord| match record.order(h) {
        RecordOrder::Same | RecordOrder::Earlier => true,
        RecordOrder::Conflict => view.in_conflict(),
        RecordOrder::Later => false,
    };
    !record.is_ahead(now) && !held.iter().filter(|h| !h.is_ahead(now)).any(adds_nothing)
}

impl Paykit {
    /// Whether the payee app records this app keeps, judged now, still use `record`, the one
    /// a public payment selected, also as the earlier record kept under a conflict, and it
    /// isn't at or before the floor (Dispatch spec 4.2; Paykit spec 4). A payment that
    /// reuses a read checks this before it pays, so it never pays a record the comparison it
    /// would make now has left behind. A local read only.
    pub(crate) async fn seen_still_uses(
        &self,
        payee: &[u8; 32],
        record: &AppRecord,
    ) -> Result<bool> {
        let seen_key = key::seen_records(payee, &record.cert().app_id());
        let Some(seen) = self.local_get::<SeenRecords>(&seen_key).await? else {
            return Ok(false);
        };
        let (view, _) = seen.view(payee, self.now())?;
        let hash = |r: &AppRecord| r.signed().doc_hash().ok();
        // Under a conflict the record used is the earlier one the Dispatch rule keeps using.
        Ok(seen.admits(record)
            && view
                .used()
                .is_some_and(|used| hash(used).is_some() && hash(used) == hash(record)))
    }

    /// The payee's app records that may be used now (module docs), of `app` only when given,
    /// and the apps whose records couldn't be used: in the order of the payee's
    /// `identity.json`, within the read's bound. `Err` inside holds the refusal of the payee's
    /// `identity.json`. Each app whose records couldn't be used goes into `failures` as it
    /// is judged, so an error later in the read leaves the failures found before it there.
    /// The rules of discovery ([`Paykit::public_endpoints`]) and of a public
    /// payment alike: an app whose record served now fails gives its failure and no endpoints
    /// (Paykit spec 4), except a conflict, reported while an earlier record held is still
    /// used (Dispatch spec 4.2). A payment's destination check passes its entry in `bind`:
    /// once a pass of the read is kept, each record it uses tightens the entry's read limits,
    /// whatever that record's time, in the commit that keeps its records seen
    /// ([`ReadBind`]); a pass discarded binds nothing. Every pass keeps the records seen it
    /// judged, whatever ends it, an error or a refusal included. `confirmed` stands only for
    /// the version of the payee's `identity.json` it covers ([`Confirmation`]). At return, the limits bound are
    /// those of a pass that was valid at a moment after its last commit; a pass found
    /// invalid, or ended by an error after its write, leaves the entry's limits as they were
    /// before it, in memory always and in the journal unless that write fails too, which
    /// leaves the pass's tighter limits there until the entry is next journaled.
    pub(crate) async fn public_records(
        &mut self,
        payee: &[u8; 32],
        app: Option<[u8; 16]>,
        by: Initiator,
        confirmed: Option<Confirmation>,
        failures: &mut Vec<PublicAppFailure>,
        mut bind: Option<&mut ReadBind<'_>>,
    ) -> Result<std::result::Result<(PeerIdentity, Vec<UsableRecord>), Refusal>> {
        // The current apps' records are read from the Homeserver beside the payee's Dispatch
        // lookup, from the copy of identity.json taken first (Paykit spec 4, 14).
        let homeserver = Arc::clone(&self.homeserver);
        let clock = Arc::clone(&self.clock);
        let owner = *payee;
        let read_records = |identity: &PeerIdentity| -> BoxFuture<'static, RecordReads> {
            let doc_hash = identity.doc.hash();
            let lookup = public_read_window(identity);
            let homeserver_observation = homeserver_window(identity);
            let apps: Vec<_> = identity
                .doc
                .body()
                .apps
                .iter()
                .map(|a| a.app_id)
                .filter(|id| app.is_none_or(|a| a == *id))
                .collect();
            let homeserver = Arc::clone(&homeserver);
            let clock = Arc::clone(&clock);
            Box::pin(async move {
                // A clock correction during one GET cannot qualify bytes read outside
                // the original identity's window. Keep the pass only if every read fits.
                let mut samples = None::<(u64, u64)>;
                let mut out = Vec::with_capacity(apps.len());
                for app_id in apps {
                    let started = clock.now_ms();
                    let bytes = homeserver.get(owner, app_record_path(&app_id)).await;
                    let ended = clock.now_ms();
                    let (min, max) = samples.unwrap_or((started, started));
                    samples = Some((min.min(started).min(ended), max.max(started).max(ended)));
                    out.push((app_id, bytes));
                }
                RecordReads {
                    observed: PublicRead {
                        doc_hash,
                        lookup,
                        homeserver: homeserver_observation,
                        samples,
                        offered: Vec::new(),
                    },
                    records: out,
                }
            })
        };
        let (identity, reads) = self
            .payee_identity_with(payee, Need::DispatchCopy, by, confirmed, |identity| {
                Some(read_records(identity))
            })
            .await?;
        let mut identity = match identity {
            Ok(identity) => identity,
            Err(refusal) => return Ok(Err(refusal)),
        };
        // The first reads belong to that signed document while fresh. A later copy can
        // close a renewal even when it still lists the same App ID and certificate.
        let mut first_reads = reads.filter(|reads| reads.observed.current(&identity, self.now()));
        const MAX_REFRESHES: usize = 3;
        let mut refreshes = 0;
        loop {
            let fetched = match first_reads.take() {
                Some(records) => records,
                None => read_records(&identity).await,
            };
            if let Some(answered) = match self.take_kept_lookup(payee).await? {
                Ok(answered) => answered,
                Err(refusal) => return Ok(Err(refusal)),
            } {
                identity = answered;
            }
            let now = self.now();
            if fetched.observed.current(&identity, now)
                && payee_copy_usable(now, &identity, Need::DispatchCopy, by, confirmed)
            {
                let start = failures.len();
                let mut writes = Vec::new();
                // Nothing returns between the judging and the write below: every exit of the
                // pass, an error or a refusal included, keeps the records seen it judged, and
                // only a pass kept binds (Paykit spec 4; Dispatch spec 4.2).
                let judging = self
                    .judge_public_records(
                        payee,
                        &identity.doc,
                        now,
                        fetched.records,
                        failures,
                        bind.is_some().then_some(&mut writes),
                    )
                    .await;
                let mut observed = fetched.observed;
                let looked = match judging {
                    Err(error) => Err(error),
                    Ok(records) => match self.take_kept_lookup(payee).await {
                        Err(error) => Err(error),
                        Ok(Err(refusal)) => Ok(Err(refusal)),
                        Ok(Ok(answered)) => {
                            if let Some(answered) = answered {
                                identity = answered;
                            }
                            Ok(Ok(records))
                        }
                    },
                };
                let used_at = self.now();
                let kept = matches!(looked, Ok(Ok(_)))
                    && observed.current(&identity, used_at)
                    && payee_copy_usable(used_at, &identity, Need::DispatchCopy, by, confirmed);
                // The pass's last check is behind it: only a pass kept binds a payment, in
                // the commits that keep its records seen. The document is the one its records
                // were judged under, as `current` compares its hash (Paykit spec 4, 7.2).
                let judged_by = kept.then_some((&identity.doc, now));
                let prior = bind.as_deref().map(|bind| bind.entry.read_limits);
                // The one place the pass's records seen are committed.
                let written = self.keep_pass(writes, judged_by, bind.as_deref_mut()).await;
                // The first error is the one told; a pass not kept bound nothing.
                let records = match looked {
                    Err(error) => return Err(error),
                    Ok(Err(refusal)) => {
                        written?;
                        return Ok(Err(refusal));
                    }
                    Ok(Ok(records)) => records,
                };
                // Every exit from here but the return of a pass checked again gives the
                // entry back `prior`: in memory first, which can't fail, then in the journal.
                let refused = match written {
                    Err(error) => Err(error),
                    Ok(()) if !kept => Ok(None),
                    // The write awaited: a Dispatch answer or the end of the observation may
                    // have come during it. The pass is checked again after it, with nothing
                    // awaited between this check and the return; found invalid now, it gives
                    // back the limits it bound and the read goes on as for any pass discarded.
                    Ok(()) => match self.take_kept_lookup(payee).await {
                        Err(error) => Err(error),
                        Ok(Err(refusal)) => Ok(Some(refusal)),
                        Ok(Ok(answered)) => {
                            if let Some(answered) = answered {
                                identity = answered;
                            }
                            let checked_at = self.now();
                            if observed.current(&identity, checked_at)
                                && payee_copy_usable(
                                    checked_at,
                                    &identity,
                                    Need::DispatchCopy,
                                    by,
                                    confirmed,
                                )
                            {
                                match records
                                    .iter()
                                    .map(|r| r.record.signed().doc_hash())
                                    .collect::<std::result::Result<_, _>>()
                                {
                                    Ok(offered) => {
                                        observed.offered = offered;
                                        self.last_public_read = Some(observed);
                                        return Ok(Ok((identity, records)));
                                    }
                                    Err(error) => Err(PaykitError::from(error)),
                                }
                            } else {
                                Ok(None)
                            }
                        }
                    },
                };
                let restored = self.restore_limits(bind.as_deref_mut(), prior).await;
                // The first error is the one told.
                if let Some(refusal) = refused? {
                    restored?;
                    return Ok(Err(refusal));
                }
                restored?;
                failures.truncate(start);
            }
            if refreshes == MAX_REFRESHES {
                return Ok(Err(Refusal::IdentityUnavailable(
                    "Dispatch spec 4.3: the payee's identity expired during its app record reads"
                        .into(),
                )));
            }
            refreshes += 1;
            identity = match self
                .payee_identity(payee, Need::DispatchCopy, by, confirmed)
                .await?
            {
                Ok(identity) => identity,
                Err(refusal) => return Ok(Err(refusal)),
            };
        }
    }

    /// Judge the records `fetched` of `payee`'s apps under `doc` at `now`. The records seen
    /// of each app are committed at once, or, with `deferred`, left there for the caller to
    /// commit once the pass is kept, with the record the read uses for the app if it may
    /// bind a payment.
    async fn judge_public_records(
        &mut self,
        payee: &[u8; 32],
        doc: &IdentityDoc,
        now: u64,
        fetched: Vec<([u8; 16], AppRecordResult)>,
        failures: &mut Vec<PublicAppFailure>,
        mut deferred: Option<&mut Vec<SeenWrite>>,
    ) -> Result<Vec<UsableRecord>> {
        // A record's expiry is judged by both clocks (Paykit spec 7.2).
        let clocks = Clocks {
            device: now,
            service: self.service_time(),
        };
        let mut usable_records = Vec::new();
        let mut room = Room::new();
        for (app_id, bytes) in fetched {
            let fail = |reason| PublicAppFailure { app_id, reason };
            // One app's Homeserver read failing is that app's failure (Paykit spec 4).
            let bytes = match bytes {
                Ok(bytes) => bytes,
                Err(error) => {
                    failures.push(fail(PublicAppFailureReason::Homeserver(error)));
                    continue;
                }
            };
            let read = bytes.as_ref().and_then(|b| read_record(payee, &app_id, b));
            // The record served is compared with those seen before (Dispatch spec 4.2): an older
            // one never replaces a newer one, and two bodies at one `updated_at` are a
            // conflict, during which neither is used and the reader goes on with the earlier
            // record it holds, until a strictly later one ends it.
            let seen_key = key::seen_records(payee, &app_id);
            let mut seen = self
                .local_get::<SeenRecords>(&seen_key)
                .await?
                .unwrap_or_default();
            let (mut view, held) = seen.view(payee, now)?;
            // An app with no record has no public endpoints, whatever was seen before, and
            // nothing of it fails (Paykit spec 4).
            if bytes.is_none() {
                continue;
            }
            // Every record that verifies as the app's takes part in the comparison, whatever
            // its Paykit member: two bodies at one `updated_at` are a conflict for every reader
            // (Dispatch wire 3.2), and the newest record is the app's (Dispatch spec 4.2). A Paykit
            // member that doesn't read makes that record's endpoints unusable, as `usable`
            // judges the record used (Paykit wire 3.2), and decides nothing of the comparison.
            let served_ahead = read.as_ref().is_some_and(|record| record.is_ahead(now));
            let served_at = read.as_ref().map(AppRecord::updated_at);
            let served_refused = read.is_none();
            let mut keep = false;
            if let Some(record) = read {
                // A record at or before one dropped from the set takes part in nothing, as a
                // record earlier than one held: what was dropped may have withdrawn it or
                // conflicted with it (Dispatch spec 4.2). The records held answer for it.
                // A record at or before the floor takes part in nothing, as one earlier than
                // a record held. One of the group too large to keep is refused again as it
                // was, by `keep`, which keeps nothing at or before the floor.
                let unkept_again = seen.unkept_at == Some(record.updated_at());
                if (seen.admits(&record) || unkept_again) && takes_part(&record, &held, &view, now)
                {
                    // A record the reader can't keep for the comparison is never used, nor
                    // is an earlier one in its place, which it may withdraw: the app's
                    // failure, and the other apps' reads go on (Paykit spec 4, below).
                    let Some(kept) = seen.keep(&record, held, now) else {
                        // Kept before the failure is told: after a restart the records
                        // retained alone could make an earlier one look current.
                        // The app fails this read: no record of it binds a payment.
                        self.keep_seen(&seen_key, Some(&seen), None, None).await?;
                        // Report the read's bound for otherwise usable endpoints. Compare
                        // the record without retaining it or taking room from later apps.
                        let over_bound = PaykitMember::read(&record)
                            .is_ok_and(|member| room.remaining_after(&member).is_none())
                            && check_record_lifetime_and_certificate(&app_id, &record, doc, clocks)
                                .is_ok()
                            && !view.see(&record, now);
                        let floor = seen.dropped_at.filter(|_| !seen.admits(&record));
                        let reason = if over_bound {
                            PublicAppFailureReason::OverBound
                        } else if let Some(floor) = floor {
                            // At or before the floor: the time a later record must pass.
                            PublicAppFailureReason::Refused(format!(
                                "Paykit spec 4: the app's records up to {floor} ms left the \
                                 history a reader keeps ({SEEN_RECORDS} records, \
                                 {SEEN_RECORDS_BYTES} bytes); its public endpoints are unusable \
                                 until a record of it after that time can be used"
                            ))
                        } else {
                            PublicAppFailureReason::Refused(format!(
                                "Paykit spec 4: the served record exceeds the history a reader keeps \
                                 for this app ({SEEN_RECORDS} records, {SEEN_RECORDS_BYTES} bytes)"
                            ))
                        };
                        failures.push(fail(reason));
                        continue;
                    };
                    view = kept;
                    keep = true;
                }
            }
            // The record this read decides to use for the app, if any: the record served,
            // verified and the newest, or one held that the read keeps using, a conflict's
            // earlier record included (Dispatch spec 4.2). Only it may bind a payment's read
            // limits, whatever its time ([`ReadBind::tighten`]); a record held that the read
            // doesn't use, as when the record served can't be read or is ahead of the clock,
            // binds nothing.
            let judged = 'judged: {
                // A record at or before a group the reader couldn't keep is never used, nor an
                // earlier one in its place, until a strictly later record is kept.
                // A later record held and usable answers for it, as for any older copy.
                let later_used = view
                    .used()
                    .is_some_and(|used| seen.unkept_at.is_some_and(|at| used.updated_at() > at));
                if seen.before_unkept(served_at, now) && !later_used {
                    // The history floor: never below the group's time, and after a merge it may be
                    // later.
                    let at = seen.dropped_at.max(seen.unkept_at).unwrap_or_default();
                    failures.push(fail(PublicAppFailureReason::Refused(format!(
                        "Paykit spec 4: a group of the app's records exceeded the history a reader \
                         keeps ({SEEN_RECORDS} records, {SEEN_RECORDS_BYTES} bytes): its records up \
                         to the history floor at {at} ms are not used, until a record of it after \
                         that time can be used"
                    ))));
                    break 'judged None;
                }
                // A record at or before the floor, with nothing later held to answer for it: the
                // app's public endpoints are unusable until it publishes a record after the floor
                // and that record isn't ahead of the payer's clock (Paykit spec 4).
                if let Some(floor) = seen.dropped_at.filter(|_| {
                    served_at.is_some_and(|at| !seen.admits_at(at))
                        && view.used().is_none()
                        && !view.in_conflict()
                }) {
                    failures.push(fail(PublicAppFailureReason::Refused(format!(
                        "Paykit spec 4: the record served is no later than one dropped from the \
                         history a reader keeps; the app's public endpoints are unusable until a \
                         record of it after {floor} ms can be used"
                    ))));
                    break 'judged None;
                }
                // The record served now is judged on its own: refused, made ahead of the payer's
                // clock, or in conflict with one seen, it is reported as this app's failure.
                let served_failure = if served_refused {
                    Some(PublicAppFailureReason::Refused(
                        "Dispatch wire 3.2: the record served doesn't verify as the app's".into(),
                    ))
                } else if served_ahead {
                    Some(PublicAppFailureReason::Expired(
                        "Paykit spec 4: the record was made ahead of the payer's clock".into(),
                    ))
                } else if view.in_conflict() {
                    Some(PublicAppFailureReason::Refused(
                        "Dispatch spec 4.2: the app's records conflict at one updated_at".into(),
                    ))
                } else if view.used().is_none() {
                    // The view sets aside the records seen that are ahead of the clock, as after
                    // the payer's clock went back; the record served is older than one of them,
                    // so nothing is used until the clock passes them.
                    Some(PublicAppFailureReason::Expired(
                        "Paykit spec 4: the app's newest record seen was made ahead of the \
                         payer's clock"
                            .into(),
                    ))
                } else {
                    None
                };
                // A conflict is told, and the reader "keeps using an earlier record of that app it
                // already holds, if any" (Dispatch spec 4.2): that record, the one the view uses, is
                // judged as any record used. Paykit spec 4 governs every other failure of the
                // record served: "One app's failure, a record it can't read, or one it refuses or
                // that has expired, is reported as that app's, and the other apps' usable
                // endpoints stay available"; "a request with `required_app_id` reads only that
                // app's record, so that app's failure leaves the request with no public
                // destination". So such an app offers nothing in this read, not even an earlier
                // record kept, which only the comparison uses; nor does an app in conflict with
                // no earlier record.
                let in_conflict = !served_refused && !served_ahead && view.in_conflict();
                if let Some(reason) = served_failure {
                    failures.push(fail(reason));
                    if !(in_conflict && view.used().is_some()) {
                        break 'judged None;
                    }
                }
                view.used().cloned()
            };
            // A record whose endpoints don't fit in what is left of the read's bound isn't
            // used either (Paykit spec 4, below): only one that fits may bind.
            let binds = judged.as_ref().filter(|used| {
                PaykitMember::read(used).is_ok_and(|member| room.remaining_after(&member).is_some())
            });
            match deferred.as_deref_mut() {
                Some(writes) => writes.push(SeenWrite {
                    key: seen_key,
                    used: binds.cloned(),
                    seen: keep.then_some(seen),
                }),
                None => {
                    self.keep_seen(&seen_key, keep.then_some(&seen), None, None)
                        .await?
                }
            }
            let Some(used) = judged.as_ref() else {
                continue;
            };
            // A record without public endpoints offers none, and nothing of it fails.
            if PaykitMember::read(used).is_ok_and(|member| member.public_endpoints.is_empty()) {
                continue;
            }
            match usable(&app_id, used, doc, clocks) {
                // An app's endpoints are taken whole or not at all (Paykit spec 4).
                Ok(usable) if room.take(&usable.member) => usable_records.push(usable),
                Ok(_) => failures.push(fail(PublicAppFailureReason::OverBound)),
                Err(reason) => failures.push(fail(reason)),
            }
        }
        Ok(usable_records)
    }

    /// Give the entry in `bind` back the read limits `prior` it held before a pass not
    /// returned: in memory first, then journaling it again when it is journaled and they
    /// changed. When that write fails, the journal may keep the pass's tighter limits until
    /// the entry is next journaled, the strict side.
    async fn restore_limits(
        &mut self,
        bind: Option<&mut ReadBind<'_>>,
        prior: Option<Option<ReadLimits>>,
    ) -> Result<()> {
        let (Some(bind), Some(prior)) = (bind, prior) else {
            return Ok(());
        };
        if bind.entry.read_limits == prior {
            return Ok(());
        }
        bind.entry.read_limits = prior;
        if !bind.journaled {
            return Ok(());
        }
        bind.entry.check_bound(|input| self.app.blind(input))?;
        let mut tx = Tx::default();
        tx.put(&key::journal(&bind.entry.attempt()?), &*bind.entry)?;
        self.local_commit(tx).await
    }

    /// Commit the records seen in `writes`, of a pass of a payment's read, each app's in its
    /// own commit. When the pass is kept, `judged_by` gives the payee's `identity.json` and
    /// the time its records were judged at, and the record each app's read uses may tighten
    /// the limits in `bind` in that commit; a pass discarded binds nothing.
    async fn keep_pass(
        &mut self,
        writes: Vec<SeenWrite>,
        judged_by: Option<(&IdentityDoc, u64)>,
        mut bind: Option<&mut ReadBind<'_>>,
    ) -> Result<()> {
        for write in writes {
            let used =
                judged_by.and_then(|(doc, now)| write.used.as_ref().map(|used| (used, doc, now)));
            self.keep_seen(&write.key, write.seen.as_ref(), used, bind.as_deref_mut())
                .await?;
        }
        Ok(())
    }

    /// Commit `seen`, the records of one payee app kept for the comparison, when given,
    /// together with the entry in `bind` when `used`, the record the reader uses for that
    /// app judged under the payee's `identity.json` at a time, tightens its read limits
    /// ([`ReadBind::tighten`]) and the entry is journaled: a read's records are never
    /// kept ahead of the limits it verified (Paykit spec 4, 7.2; Dispatch spec 4.2). Nothing
    /// is committed when neither changed.
    async fn keep_seen(
        &mut self,
        seen_key: &str,
        seen: Option<&SeenRecords>,
        used: Option<(&AppRecord, &IdentityDoc, u64)>,
        bind: Option<&mut ReadBind<'_>>,
    ) -> Result<()> {
        let mut tx = Tx::default();
        if let Some(seen) = seen {
            tx.put(seen_key, seen)?;
        }
        if let (Some(bind), Some((used, doc, now))) = (bind, used) {
            if bind.tighten(used, doc, now) && bind.journaled {
                bind.entry.check_bound(|input| self.app.blind(input))?;
                tx.put(&key::journal(&bind.entry.attempt()?), &*bind.entry)?;
            }
        }
        self.local_commit(tx).await
    }

    /// The payee's public Payment List (Paykit spec 4): the public endpoints of `payee`'s
    /// current apps that may be paid now, read from their records on the payee's Homeserver
    /// and checked as the module docs say, and each app whose endpoints couldn't be used,
    /// with why: its record unreadable now, refused, expired, or over the read's bound. One
    /// app's failure never fails the read, and a failed app offers no endpoints in it, not
    /// even those of an earlier record kept, except an app whose records conflict, which
    /// keeps the earlier record it holds, if any (module docs); a public payment reads by the
    /// same rules. `confirmed` is the user's confirmation for a payee whose Dispatch couldn't
    /// confirm its apps ([`Refusal::IdentityUnconfirmed`]).
    ///
    /// # Errors
    ///
    /// [`Refusal::IdentityUnavailable`] or [`Refusal::IdentityUnconfirmed`] for the payee's
    /// `identity.json`, including when repeated record reads outlast each fresh identity;
    /// [`Refusal::CertificateRefused`] under a certificate Paykit refuses.
    pub async fn public_endpoints(
        &mut self,
        payee: &[u8; 32],
        confirmed: Option<UserConfirmed>,
    ) -> Result<PublicPaymentList> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        // The call's future goes on the heap, as `receive`'s does: it nests deep.
        Box::pin(self.public_endpoints_inner(payee, confirmed)).await
    }

    async fn public_endpoints_inner(
        &mut self,
        payee: &[u8; 32],
        confirmed: Option<UserConfirmed>,
    ) -> Result<PublicPaymentList> {
        self.refresh_own()?;
        let mut failures = Vec::new();
        let (_, records) = self
            .public_records(
                payee,
                None,
                Initiator::User,
                confirmed.map(Confirmation::any),
                &mut failures,
                None,
            )
            .await??;
        let endpoints = records
            .iter()
            .flat_map(|usable| {
                usable
                    .member
                    .public_endpoints
                    .iter()
                    .map(|(id, payload)| PublicEndpoint {
                        app_id: usable.record.body().app_id,
                        endpoint_id: id.clone(),
                        payload: payload.clone(),
                    })
            })
            .collect();
        Ok(PublicPaymentList {
            endpoints,
            failures,
        })
    }
}

#[cfg(test)]
mod tests {
    use pubky_dispatch_core::records::AppRecordBody;
    use serde_json::json;

    use super::*;
    use crate::destination::carries;
    use crate::testkit::{object, Party, NOW};

    /// The device clock at `now`, with no service time verified.
    fn device(now: u64) -> Clocks {
        Clocks {
            device: now,
            service: None,
        }
    }

    /// A record served at `app_id`'s path, read and checked as one used.
    fn usable_bytes(
        payee: &[u8; 32],
        app_id: &[u8; 16],
        bytes: &[u8],
        doc: &IdentityDoc,
        now: u64,
    ) -> Option<UsableRecord> {
        usable(
            app_id,
            &read_record(payee, app_id, bytes)?,
            doc,
            device(now),
        )
        .ok()
    }

    const DAY_MS: u64 = 86_400_000;

    /// `app`'s record with `member` as its Paykit member, made at `updated_at` and expiring
    /// at `expires_at`, as the Homeserver serves it.
    fn record_bytes(
        app: &Party,
        member: serde_json::Value,
        updated_at: u64,
        expires_at: Option<u64>,
    ) -> Vec<u8> {
        let mut body =
            AppRecordBody::new(&app.cert, vec!["paykit.payment_request".into()], updated_at);
        body.protocols.insert("paykit".into(), object(member));
        body.expires_at = expires_at;
        let record = AppRecord::sign(&app.keys, body).unwrap();
        serde_json::to_vec(record.signed()).unwrap()
    }

    fn tip_jar() -> serde_json::Value {
        json!({ "public_endpoints": { "btc-lightning-bolt12": "lno1tips" } })
    }

    #[test]
    fn test_app_records_current_record_is_usable_and_carries_its_endpoint() {
        let bob = Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let doc = bob.doc(&[&bob]);
        let when = NOW + 31 * DAY_MS;
        let bytes = record_bytes(&bob, tip_jar(), NOW, None);
        let usable = usable_bytes(&bob.id(), &bob.app_id(), &bytes, &doc, when).unwrap();
        let (id, payload) = usable.member.public_endpoints.iter().next().unwrap();
        let destination = usable.destination(id, payload);
        let carrier = Carrier::Record(Box::new(usable.record));
        assert_eq!(
            carries(&bob.id(), &destination, &carrier, None, device(when)),
            Ok(())
        );
        // Another payload isn't carried.
        let mut other = destination.clone();
        other.payload = "lno1other".into();
        assert!(carries(&bob.id(), &other, &carrier, None, device(when)).is_err());
    }

    #[test]
    fn test_app_records_malformed_or_misplaced_record_ignored() {
        let bob = Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let doc = bob.doc(&[&bob]);
        let later = NOW + 30 * DAY_MS;
        // A payload that isn't a string (Paykit wire 3.2).
        let bad = record_bytes(
            &bob,
            json!({ "public_endpoints": { "btc-lightning-bolt12": 7 } }),
            NOW,
            Some(later),
        );
        assert!(usable_bytes(&bob.id(), &bob.app_id(), &bad, &doc, NOW + 1).is_none());
        // Bytes that aren't a signed record, and a record read from another app's path.
        assert!(usable_bytes(&bob.id(), &bob.app_id(), b"{}", &doc, NOW + 1).is_none());
        let good = record_bytes(&bob, tip_jar(), NOW, Some(later));
        assert!(usable_bytes(&bob.id(), &[9; 16], &good, &doc, NOW + 1).is_none());
        // Another identity's record.
        let carol = Party::new(
            "carol",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        assert!(usable_bytes(&carol.id(), &bob.app_id(), &good, &doc, NOW + 1).is_none());
    }

    #[test]
    fn test_app_records_expired_stale_or_ahead_record_ignored() {
        let bob = Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let doc = bob.doc(&[&bob]);
        // Expired at its own expires_at.
        let bytes = record_bytes(&bob, tip_jar(), NOW, Some(NOW + DAY_MS));
        assert!(usable_bytes(&bob.id(), &bob.app_id(), &bytes, &doc, NOW + DAY_MS - 1).is_some());
        assert!(usable_bytes(&bob.id(), &bob.app_id(), &bytes, &doc, NOW + DAY_MS).is_none());
        // Past updated_at plus the identity's record age limit (90 days when absent), whatever
        // expires_at it signed.
        let far = record_bytes(&bob, tip_jar(), NOW, Some(NOW + 365 * DAY_MS));
        assert!(usable_bytes(&bob.id(), &bob.app_id(), &far, &doc, NOW + 89 * DAY_MS).is_some());
        assert!(usable_bytes(&bob.id(), &bob.app_id(), &far, &doc, NOW + 90 * DAY_MS).is_none());
        // The same identity limit also bounds a signed record with no deadline.
        let open = record_bytes(&bob, tip_jar(), NOW, None);
        assert!(usable_bytes(&bob.id(), &bob.app_id(), &open, &doc, NOW + 31 * DAY_MS).is_some());
        assert!(usable_bytes(&bob.id(), &bob.app_id(), &open, &doc, NOW + 90 * DAY_MS).is_none());
        // Made more than 5 minutes ahead of the payer's clock.
        let ahead = record_bytes(&bob, tip_jar(), NOW + 10 * 60_000, Some(NOW + DAY_MS));
        assert!(usable_bytes(&bob.id(), &bob.app_id(), &ahead, &doc, NOW).is_none());
    }

    #[test]
    fn test_app_records_record_with_other_permissions_taken() {
        use pubky_dispatch_core::scopes::Permission;
        // A reader asks for plain `paykit_request` alone: neither a permission missing nor one
        // too many says anything of the destination (Paykit wire 3.1).
        let missing = Party::with_permissions(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
            &[],
        );
        let extra = Party::with_permissions(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
            &[
                Permission::ClaimsRead,
                Permission::ListsRead,
                Permission::ReplyAdd,
            ],
        );
        for app in [&missing, &extra] {
            let doc = app.doc(&[app]);
            let bytes = record_bytes(app, tip_jar(), NOW, Some(NOW + DAY_MS));
            assert!(usable_bytes(&app.id(), &app.app_id(), &bytes, &doc, NOW + 1).is_some());
        }
    }

    #[test]
    fn test_app_records_record_of_an_app_not_current_ignored() {
        let bob = Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let bytes = record_bytes(&bob, tip_jar(), NOW, Some(NOW + DAY_MS));
        assert!(usable_bytes(&bob.id(), &bob.app_id(), &bytes, &bob.doc(&[]), NOW + 1).is_none());
        // An app without `paykit_request` publishes no destination.
        let wallet = Party::new("bob", "wallet", &["paykit_pay", "paykit_contacts"]);
        let bytes = record_bytes(&wallet, tip_jar(), NOW, Some(NOW + DAY_MS));
        let doc = bob.doc(&[&wallet]);
        assert!(usable_bytes(&bob.id(), &wallet.app_id(), &bytes, &doc, NOW + 1).is_none());
    }

    fn discovery_records() -> (Party, SeenRecords) {
        let bob = Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let bytes = record_bytes(&bob, tip_jar(), NOW, Some(NOW + DAY_MS));
        let record =
            AppRecord::verify(&serde_json::from_slice(&bytes).unwrap(), &bob.id()).unwrap();
        let mut records = SeenRecords::default();
        records.keep(&record, Vec::new(), NOW).unwrap();
        (bob, records)
    }

    #[test]
    fn test_app_records_replay_timestamp_groups_from_stored_observations() {
        let (bob, _) = discovery_records();
        let signed = |ms, member| {
            serde_json::from_slice::<SignedDoc>(&record_bytes(
                &bob,
                member,
                NOW + ms,
                Some(NOW + DAY_MS),
            ))
            .unwrap()
        };
        let mut records = SeenRecords {
            dropped_at: None,
            records: vec![
                signed(0, tip_jar()),
                signed(2, tip_jar()),
                signed(1, json!({})),
                signed(2, json!({})),
            ],
            unkept_at: None,
        };
        let (view, held) = records.view(&bob.id(), NOW + 2).unwrap();
        assert!(view.in_conflict());
        assert_eq!(view.used().unwrap().updated_at(), NOW + 1);

        let conflicting = AppRecord::verify(&signed(1, tip_jar()), &bob.id()).unwrap();
        records.keep(&conflicting, held, NOW + 1).unwrap();
        let times: Vec<_> = records
            .records
            .iter()
            .map(|doc| AppRecord::verify(doc, &bob.id()).unwrap().updated_at() - NOW)
            .collect();
        assert_eq!(times, [0, 1, 1, 2, 2]);
    }

    #[test]
    fn test_app_records_compaction_drops_whole_conflicting_timestamp() {
        let (bob, mut seen) = discovery_records();
        let make = |i, member| {
            let bytes = record_bytes(&bob, member, NOW + i, Some(NOW + DAY_MS));
            read_record(&bob.id(), &bob.app_id(), &bytes).unwrap()
        };
        let mut held = vec![make(0, tip_jar()), make(0, json!({}))];
        for i in 1..(SEEN_RECORDS - 1) {
            held.push(make(i as u64, tip_jar()));
        }
        seen.keep(&make(SEEN_RECORDS as u64, tip_jar()), held, NOW + DAY_MS)
            .unwrap();
        let (_, kept) = seen.view(&bob.id(), NOW + DAY_MS).unwrap();
        assert_eq!(kept.len(), SEEN_RECORDS - 1);
        assert_eq!(kept.first().unwrap().updated_at(), NOW + 1);
        // The dropped group raises the floor to its time.
        assert_eq!(seen.dropped_at, Some(NOW));
    }

    #[test]
    fn test_app_records_merged_keeps_both_sides_and_the_unkept_bound() {
        let (bob, _) = discovery_records();
        let signed = |ms, member| {
            serde_json::from_slice::<SignedDoc>(&record_bytes(
                &bob,
                member,
                NOW + ms,
                Some(NOW + DAY_MS),
            ))
            .unwrap()
        };
        let times = |seen: &SeenRecords| -> Vec<u64> {
            let mut at: Vec<_> = seen
                .records
                .iter()
                .map(|doc| AppRecord::verify(doc, &bob.id()).unwrap().updated_at() - NOW)
                .collect();
            at.sort_unstable();
            at
        };
        let seen = |records, unkept_at| SeenRecords {
            records,
            unkept_at,
            dropped_at: None,
        };
        // Each side of a conflict, and a record both hold, kept once.
        let first = seen(vec![signed(0, tip_jar()), signed(1, tip_jar())], None);
        let second = seen(vec![signed(0, tip_jar()), signed(1, json!({}))], None);
        let merged = first.merged(&second, &bob.id()).unwrap();
        assert_eq!(times(&merged), [0, 1, 1]);
        assert!(merged.view(&bob.id(), NOW + 1).unwrap().0.in_conflict());
        assert!(!first.view(&bob.id(), NOW + 1).unwrap().0.in_conflict());

        // A group one side couldn't keep drops the older records the other side has: none
        // of them is used again.
        let held = seen(Vec::new(), Some(NOW + 5));
        let merged = held.merged(&first, &bob.id()).unwrap();
        assert_eq!(merged.unkept_at, Some(NOW + 5));
        assert_eq!(merged.dropped_at, Some(NOW + 5));
        assert!(times(&merged).is_empty());
        // A merge never lifts it, also beside a later record, which stays kept.
        let later = seen(vec![signed(6, tip_jar())], None);
        let merged = held.merged(&later, &bob.id()).unwrap();
        assert_eq!(merged.unkept_at, Some(NOW + 5));
        assert_eq!(times(&merged), [6]);
        // A group too large to keep leaves its time alone.
        let crowd = seen(
            (0..=SEEN_RECORDS)
                .map(|i| signed(9, json!({ "n": i })))
                .collect(),
            None,
        );
        let merged = crowd.merged(&first, &bob.id()).unwrap();
        assert_eq!(merged.unkept_at, Some(NOW + 9));
        assert_eq!(merged.dropped_at, Some(NOW + 9));
        assert!(times(&merged).is_empty());

        // A record of another identity refuses the merge.
        assert!(first.merged(&second, &[9; 32]).is_none());
    }

    #[test]
    fn test_app_records_floor_keeps_a_dropped_record_out_of_a_merge_and_a_read() {
        let (bob, _) = discovery_records();
        let signed = |ms, member| {
            serde_json::from_slice::<SignedDoc>(&record_bytes(
                &bob,
                member,
                NOW + ms,
                Some(NOW + DAY_MS),
            ))
            .unwrap()
        };
        let record = |doc: &SignedDoc| AppRecord::verify(doc, &bob.id()).unwrap();
        let seen = |records, dropped_at| SeenRecords {
            records,
            unkept_at: None,
            dropped_at,
        };
        // One side holds E0's record; the other dropped the withdrawal after it and holds a
        // conflict. Either way round, the merge never brings E0's record back as the
        // fallback under the conflict.
        let withdrawn = seen(vec![signed(0, tip_jar())], None);
        let conflicted = seen(
            vec![signed(2, json!({})), signed(2, json!({ "x": 1 }))],
            Some(NOW + 1),
        );
        for merged in [
            withdrawn.merged(&conflicted, &bob.id()).unwrap(),
            conflicted.merged(&withdrawn, &bob.id()).unwrap(),
        ] {
            let (view, kept) = merged.view(&bob.id(), NOW + 2).unwrap();
            assert!(view.in_conflict());
            assert!(view.used().is_none());
            assert_eq!(kept.len(), 2);
            assert_eq!(merged.dropped_at, Some(NOW + 1));
        }
        // A record at exactly the floor is at or before it: dropped by a merge, and never
        // kept at a read; one past it is kept.
        let at_floor = seen(vec![signed(1, tip_jar())], None);
        let mut merged = at_floor.merged(&conflicted, &bob.id()).unwrap();
        assert_eq!(merged.records.len(), 2);
        let (_, held) = merged.view(&bob.id(), NOW + 2).unwrap();
        let again = record(&signed(1, json!({ "y": 1 })));
        assert!(merged.keep(&again, held, NOW + 2).is_none());
        assert_eq!(merged.records.len(), 2);
        assert!(!merged.admits(&record(&signed(1, tip_jar()))));
        assert!(merged.admits(&record(&signed(2, tip_jar()))));
        // A merge that drops nothing uses the record it used before.
        let older = seen(vec![signed(0, tip_jar())], None);
        let newer = seen(vec![signed(0, tip_jar()), signed(1, json!({}))], None);
        let merged = older.merged(&newer, &bob.id()).unwrap();
        assert_eq!(merged.dropped_at, None);
        let (view, _) = merged.view(&bob.id(), NOW + 1).unwrap();
        assert_eq!(view.used().unwrap().updated_at(), NOW + 1);
        // A restored value holding a floor past all it keeps is refused; one at the newest
        // record kept too; one before it verifies.
        assert!(!seen(Vec::new(), Some(u64::MAX)).verifies(&bob.id(), &bob.app_id()));
        assert!(!seen(vec![signed(1, tip_jar())], Some(NOW + 1)).verifies(&bob.id(), &bob.app_id()));
        assert!(seen(vec![signed(1, tip_jar())], Some(NOW)).verifies(&bob.id(), &bob.app_id()));
        // The floor holds whatever the clock: ahead of it, at it and past it, a record at or
        // before it is never kept, and one after it is once it is no longer ahead.
        let current = record(&signed(1, tip_jar()));
        for now in [NOW, NOW + 1, NOW + DAY_MS] {
            let mut far = seen(Vec::new(), Some(NOW + 1 + CLOCK_TOLERANCE_MS));
            assert!(!far.admits(&current));
            assert!(far.keep(&current, Vec::new(), now).is_none());
            assert!(far.records.is_empty());
        }
        let after = record(&signed(2 + CLOCK_TOLERANCE_MS, tip_jar()));
        let mut far = seen(Vec::new(), Some(NOW + 1 + CLOCK_TOLERANCE_MS));
        assert!(far.keep(&after, Vec::new(), NOW + 2).is_some());
        // A record at or before the floor held from before plays no part in the view, until
        // the next record kept drops it.
        let mut kept = seen(Vec::new(), Some(NOW + 1));
        kept.records = vec![
            SignedDoc::from(current.clone()),
            SignedDoc::from(after.clone()),
        ];
        assert!(kept.verifies(&bob.id(), &bob.app_id()));
        let (view, held) = kept.view(&bob.id(), NOW + CLOCK_TOLERANCE_MS).unwrap();
        assert_eq!(
            view.used().unwrap().updated_at(),
            NOW + 2 + CLOCK_TOLERANCE_MS
        );
        assert_eq!(held.len(), 2);
        let next = record(&signed(3 + CLOCK_TOLERANCE_MS, tip_jar()));
        kept.keep(&next, held, NOW + 3).unwrap();
        assert_eq!(kept.records.len(), 2);
        assert_eq!(kept.dropped_at, Some(NOW + 1));
        // A served group too large to keep raises the floor to its time.
        let mut crowded = seen(vec![signed(5, tip_jar())], None);
        let (_, held) = crowded.view(&bob.id(), NOW + 5).unwrap();
        let wide = (0..=SEEN_RECORDS)
            .map(|i| record(&signed(6, json!({ "n": i }))))
            .collect::<Vec<_>>();
        let mut held = held;
        held.extend(wide[..SEEN_RECORDS].iter().cloned());
        assert!(crowded.keep(&wide[SEEN_RECORDS], held, NOW + 6).is_none());
        assert_eq!(crowded.unkept_at, Some(NOW + 6));
        assert_eq!(crowded.dropped_at, Some(NOW + 6));
    }

    #[test]
    fn test_discovery_state_records_unknown_member() {
        let (_, records) = discovery_records();
        let mut value = serde_json::to_value(records).unwrap();
        value["extra"] = json!(true);
        assert!(serde_json::from_value::<SeenRecords>(value).is_err());
    }

    #[test]
    fn test_discovery_state_records_empty_is_not_persisted() {
        let (bob, _) = discovery_records();
        let records: SeenRecords =
            serde_json::from_value(json!({"records": [], "unkept_at": null, "dropped_at": null}))
                .unwrap();
        assert!(!records.verifies(&bob.id(), &bob.app_id()));
        // A group too large to keep is kept as its time alone, with the floor at it.
        let held: SeenRecords =
            serde_json::from_value(json!({"records": [], "unkept_at": 5, "dropped_at": 5}))
                .unwrap();
        assert!(held.verifies(&bob.id(), &bob.app_id()));
        // A floor past everything kept, or at the newest record kept, or below a group too
        // large to keep, is no value a reader writes.
        for value in [
            json!({"records": [], "unkept_at": 5, "dropped_at": null}),
            json!({"records": [], "unkept_at": 5, "dropped_at": 4}),
            json!({"records": [], "unkept_at": null, "dropped_at": 5}),
            json!({"records": [], "unkept_at": 5, "dropped_at": 6}),
            json!({"records": [], "unkept_at": null, "dropped_at": u64::MAX}),
        ] {
            let held: SeenRecords = serde_json::from_value(value).unwrap();
            assert!(!held.verifies(&bob.id(), &bob.app_id()));
        }
        for value in [
            json!({"records": []}),
            json!({"records": [], "unkept_at": 5}),
            json!({"records": [], "dropped_at": 5}),
        ] {
            assert!(serde_json::from_value::<SeenRecords>(value).is_err());
        }
    }

    #[test]
    fn test_discovery_state_group_ahead_of_the_clock_holds_nothing() {
        let now = 1_000_000_000;
        let held = |at: u64| SeenRecords {
            dropped_at: None,
            records: Vec::new(),
            unkept_at: Some(at),
        };
        // A group up to the clock tolerance ahead holds what is at or before it.
        let near = held(now + CLOCK_TOLERANCE_MS);
        assert!(near.before_unkept(Some(now), now));
        assert!(near.before_unkept(None, now));
        assert!(!near.before_unkept(Some(now + CLOCK_TOLERANCE_MS + 1), now));
        // One further ahead, such as a restored value no record set, holds nothing.
        for far in [now + CLOCK_TOLERANCE_MS + 1, u64::MAX] {
            assert!(!held(far).before_unkept(Some(now), now));
            assert!(!held(far).before_unkept(None, now));
        }
    }

    #[test]
    fn test_discovery_state_records_current_structure() {
        let (bob, records) = discovery_records();
        let bytes = serde_json::to_vec(&records).unwrap();
        let read: SeenRecords = serde_json::from_slice(&bytes).unwrap();
        assert!(read.verifies(&bob.id(), &bob.app_id()));
        assert!(!read.verifies(&[9; 32], &bob.app_id()));
        assert!(!read.verifies(&bob.id(), &[9; 16]));
        assert!(SeenRecords::default()
            .view(&bob.id(), NOW)
            .unwrap()
            .0
            .used()
            .is_none());
        for value in [
            json!({}),
            json!({"records": null}),
            json!({"records": false}),
        ] {
            assert!(serde_json::from_value::<SeenRecords>(value).is_err());
        }
        let raw = String::from_utf8(bytes)
            .unwrap()
            .replacen("{", "{\"records\":[],", 1);
        assert!(serde_json::from_str::<SeenRecords>(&raw).is_err());
    }

    /// Why the record served at `app`'s path, read and verified, isn't used.
    fn why_not(
        app: &Party,
        bytes: &[u8],
        doc: &IdentityDoc,
        now: u64,
    ) -> Option<PublicAppFailureReason> {
        let record = read_record(&app.id(), &app.app_id(), bytes).unwrap();
        usable(&app.app_id(), &record, doc, device(now)).err()
    }

    #[test]
    fn test_public_read_unusable_record_named_refused_or_expired() {
        let bob = Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let doc = bob.doc(&[&bob]);
        let expired = |reason| matches!(reason, Some(PublicAppFailureReason::Expired(_)));
        let refused = |reason| matches!(reason, Some(PublicAppFailureReason::Refused(_)));
        let good = record_bytes(&bob, tip_jar(), NOW, Some(NOW + DAY_MS));
        assert_eq!(why_not(&bob, &good, &doc, NOW + 1), None);
        // Past its expires_at, past the record age limit, and ahead of the clock: expired.
        assert!(expired(why_not(&bob, &good, &doc, NOW + DAY_MS)));
        let far = record_bytes(&bob, tip_jar(), NOW, Some(NOW + 365 * DAY_MS));
        assert!(expired(why_not(&bob, &far, &doc, NOW + 90 * DAY_MS)));
        let ahead = record_bytes(&bob, tip_jar(), NOW + 10 * 60_000, Some(NOW + DAY_MS));
        assert!(expired(why_not(&bob, &ahead, &doc, NOW)));
        // An app not current, or a member that doesn't read: refused.
        assert!(refused(why_not(&bob, &good, &bob.doc(&[]), NOW + 1)));
        let bad = record_bytes(
            &bob,
            json!({ "public_endpoints": { "btc-lightning-bolt12": 7 } }),
            NOW,
            Some(NOW + DAY_MS),
        );
        assert!(refused(why_not(&bob, &bad, &doc, NOW + 1)));
        // A certificate without `paykit_request`: refused.
        let wallet = Party::new("bob", "wallet", &["paykit_pay", "paykit_contacts"]);
        let bytes = record_bytes(&wallet, tip_jar(), NOW, Some(NOW + DAY_MS));
        assert!(refused(why_not(
            &wallet,
            &bytes,
            &bob.doc(&[&wallet]),
            NOW + 1
        )));
    }

    /// A member of `count` endpoints with payloads of `len` bytes.
    fn member_of(count: usize, len: usize) -> PaykitMember {
        let mut member = PaykitMember::default();
        for i in 0..count {
            member.public_endpoints.insert(
                PaymentEndpointIdentifier::new(&format!("btc-e{i}")).unwrap(),
                PaymentEndpointPayload::new(&"x".repeat(len)).unwrap(),
            );
        }
        member
    }

    #[test]
    fn test_public_read_room_takes_whole_sets_within_the_bound() {
        let mut room = Room::new();
        assert!(room.take(&member_of(MAX_PUBLIC_ENDPOINTS - 1, 1)));
        // Two don't fit in the one left, and nothing is taken of them.
        assert!(!room.take(&member_of(2, 1)));
        assert!(room.take(&member_of(1, 1)));
        assert!(!room.take(&member_of(1, 1)));
        let mut room = Room::new();
        assert!(room.take(&member_of(1, MAX_PUBLIC_PAYLOAD_BYTES - 10)));
        assert!(!room.take(&member_of(1, 11)));
        assert!(room.take(&member_of(1, 10)));
        assert!(!room.take(&member_of(1, 1)));
    }
}
