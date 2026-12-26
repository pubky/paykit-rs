//! What a reader keeps of an activity record it saw (Paykit wire 5.3 "Seen roles", "Seen
//! Allowance" and "Seen marks"; Dispatch spec 8.2).

use std::collections::BTreeMap;

use pubky_dispatch_core::enc::{app_id, serde_b64};
use pubky_dispatch_core::records::AppCert;
use serde::{Deserialize, Serialize};

use super::{
    ensure, paid_periods, ActivityRecord, ActivitySide, Body, Error, OccurrenceKind, RecordBinding,
    RecordedSettlement, Result, StoredMessage, EARLIER_DETAILS,
};
use crate::derive::natural_key;
use crate::scopes::REQUEST;

const SEEN: &str = "Paykit wire 5.3: what was seen of an activity record";

/// The hash of a stored message.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
struct MessageHash(#[serde(with = "serde_b64")] [u8; 32]);

/// The settlement a payee's record named.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SeenSettlement {
    Named(String),
    NoneNamed,
}

/// Everything a later write of an activity record is checked against: which record it is, the
/// hash of each message it held, and the unsigned members a later write keeps. Beside it, for a
/// payee's record of a request under a label, which app sent it. [`ActivityRecord::seen`] makes it,
/// and every check of a later write goes through it, so a reader that kept only this judges a
/// write as one that holds the record whole.
///
/// It is the reader's own and no wire format: only the app that wrote it reads it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeenActivity {
    /// A `payer_activity` record, else a `payee_activity` one.
    payer: bool,
    #[serde(with = "serde_b64")]
    counterparty: [u8; 32],
    /// The request the record is of; none for a payment without a request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    request_hash: Option<MessageHash>,
    /// The Billing Period the record is of, its start and end in Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    billing_period: Option<(u64, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    attempt_id: Option<String>,
    /// The messages held, by role, but for the period details.
    roles: BTreeMap<String, MessageHash>,
    /// Every period details held.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    details: Vec<MessageHash>,
    /// The response held is an acceptance.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    accepted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    allowance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settlement: Option<SeenSettlement>,
    /// Each reassociation's Allowance and `from_period`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reassociations: Vec<(String, u64)>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    manual_only: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    attempted_periods: Vec<u64>,
    /// Each run of the Billing Periods noted as paid, its first and last start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    paid_periods: Vec<(u64, u64)>,
    /// The label of a payee's labelled request and the App ID that sent it. No later write is
    /// checked against them: the request's hash fixes both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sent_under: Option<(String, String)>,
}

impl std::fmt::Debug for SeenActivity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SeenActivity(..)")
    }
}

impl SeenActivity {
    /// What `record`, which passed the reader's rules, shows.
    fn of(record: &ActivityRecord) -> Result<Self> {
        let hash = |message: &StoredMessage| MessageHash(message.hash());
        let (request_hash, billing_period) = match record.binding()? {
            RecordBinding::Request { request_hash } => (Some(request_hash), None),
            RecordBinding::Period {
                request_hash,
                billing_period,
            } => (
                Some(request_hash),
                Some((billing_period.starts_at, billing_period.ends_at)),
            ),
            RecordBinding::Unrequested => (None, None),
        };
        let sent = record.request.as_ref().and_then(|request| {
            let label = request.body().label()?.as_str().to_owned();
            Some((label, request.message().from.app_id_text()))
        });
        Ok(Self {
            payer: record.side == ActivitySide::Payer,
            counterparty: record.counterparty,
            request_hash: request_hash.map(MessageHash),
            billing_period,
            attempt_id: record.attempt_id.map(|id| id.to_text()),
            roles: record
                .stored()
                .into_iter()
                .filter(|(role, _)| *role != "period_details" && *role != EARLIER_DETAILS.0)
                .map(|(role, message)| (role.to_owned(), hash(message)))
                .collect(),
            details: record.details().into_iter().map(hash).collect(),
            accepted: record
                .response
                .as_ref()
                .is_some_and(|r| matches!(r.body(), Body::PaymentRequestAcceptance(_))),
            allowance_id: record.allowance_id.as_ref().map(ToString::to_string),
            settlement: record
                .settlement
                .as_ref()
                .map(|settlement| match settlement {
                    RecordedSettlement::Named(id) => SeenSettlement::Named(id.to_text()),
                    RecordedSettlement::NoneNamed => SeenSettlement::NoneNamed,
                }),
            reassociations: record
                .reassociations
                .iter()
                .map(|r| (r.allowance_id.to_string(), r.from_period))
                .collect(),
            manual_only: record.manual_only,
            attempted_periods: record.attempted_periods.clone(),
            paid_periods: record.paid_periods.runs(),
            sent_under: sent.filter(|_| record.side == ActivitySide::Payee),
        })
    }

    /// The bytes [`SeenActivity::read`] reads back.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] if they can't be written.
    pub fn to_json(&self) -> Result<Vec<u8>> {
        serde_json::to_vec(self).map_err(|_| Error::Invalid(format!("{SEEN}: can't be written")))
    }

    /// Read what [`SeenActivity::to_json`] wrote.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for other bytes.
    pub fn read(json: &[u8]) -> Result<Self> {
        serde_json::from_slice(json).map_err(|_| Error::Invalid(format!("{SEEN}: doesn't read")))
    }

    /// Whether the record is the payer's own of a payment to, or a request from, `payee`.
    pub fn is_payer_record_with(&self, payee: &[u8; 32]) -> bool {
        self.payer && self.counterparty == *payee
    }

    /// The hash of the request a payee's record is of, or of the one its Billing Period belongs
    /// to; none for a payer's record or a payment without a request.
    pub fn payee_request(&self) -> Option<[u8; 32]> {
        self.request_hash.filter(|_| !self.payer).map(|hash| hash.0)
    }

    /// The occurrence a payee's record of a request is of, as the mark of the settlement
    /// credited to it names it (Paykit wire 5.7): its kind, and the natural key of the record,
    /// which `payee` holds; none as for [`SeenActivity::payee_request`].
    pub fn payee_occurrence(&self, payee: &[u8; 32]) -> Option<(OccurrenceKind, Vec<u8>)> {
        let request = self.payee_request()?;
        Some(match self.billing_period {
            None => (
                OccurrenceKind::OneTimeRequest,
                natural_key::request_record(payee, &request),
            ),
            Some((starts_at, _)) => (
                OccurrenceKind::BillingPeriod,
                natural_key::period_record(payee, &request, starts_at / 1000),
            ),
        })
    }

    /// Whether the record is the payee's of a request that another app than that of `own` sent,
    /// under a label `own` doesn't name (Paykit spec 3.1 "Labelled selling scopes"). A Billing
    /// Period's record doesn't say: [`SeenActivity::payee_request`] names the request that does.
    pub fn sent_by_another_app(&self, own: &AppCert) -> bool {
        self.sent_under.as_ref().is_some_and(|(label, app)| {
            *app != app_id(&own.signing_key())
                && !own.scopes().contains(&format!("{REQUEST}:{label}"))
        })
    }

    /// Whether the record held the user's own acceptance: one that names no Allowance. An
    /// executor's acceptance under an Allowance doesn't show the user accepted it.
    pub fn accepted_by_user(&self) -> bool {
        self.accepted && self.allowance_id.is_none()
    }

    /// The start, in Unix seconds, of each Billing Period the record listed as attempted.
    pub fn attempted_periods(&self) -> &[u64] {
        &self.attempted_periods
    }

    /// [`ActivityRecord::check_later_write`], for a reader that kept only this of the record.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] naming the rule `later` breaks.
    pub fn check_later_write(&self, later: &ActivityRecord) -> Result<()> {
        self.check_later(&later.seen()?)
    }

    /// [`ActivityRecord::check_later_write_built_on`], for a reader that kept only this of
    /// the record.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] naming the rule `later` breaks.
    pub fn check_later_write_built_on(&self, later: &ActivityRecord) -> Result<()> {
        let later = later.seen()?;
        self.check_later(&later)?;
        let added = later.reassociations.get(self.reassociations.len()..);
        ensure(
            added.into_iter().flatten().all(|(_, from_period)| {
                self.attempted_periods
                    .iter()
                    .all(|start| from_period > start)
            }),
            "Paykit wire 5.3: a later write adds a reassociation at or before an attempted period",
        )
    }

    fn check_later(&self, later: &Self) -> Result<()> {
        self.check_same_record(later)?;
        ensure(
            self.roles
                .iter()
                .all(|(role, seen)| later.roles.get(role) == Some(seen)),
            "Paykit wire 5.3: a later write drops or replaces a message in a role seen",
        )?;
        // Paykit wire 4.9: each details stays valid until its own expiry, so none replaces
        // another. Other details as late as those seen, an equivocation, can't come beside
        // them: a valid record holds no two details as late as each other.
        ensure(
            self.details.iter().all(|seen| later.details.contains(seen)),
            "Paykit wire 5.3: a later write drops period details seen",
        )?;
        // Where period_details may move follows: a valid record holds the latest details in
        // it unless its proof names others, and a later write keeps every details seen, so
        // only the write that stores a proof naming earlier details moves it back.
        ensure(
            self.allowance_id.is_none() || later.allowance_id == self.allowance_id,
            "Paykit wire 5.3: a later write changes or drops the allowance_id seen",
        )?;
        ensure(
            self.settlement.is_none() || later.settlement == self.settlement,
            "Paykit wire 5.3: a later write changes or drops the settlement_id seen",
        )?;
        // Entries only follow those seen: the list is strictly ascending, so an entry added
        // after them is after the last one seen.
        ensure(
            later.reassociations.starts_with(&self.reassociations),
            "Paykit wire 5.3: a later write changes or drops a reassociation seen",
        )?;
        ensure(
            paid_periods::keep(&later.paid_periods, &self.paid_periods),
            "Paykit wire 5.3: a later write drops a paid period seen",
        )?;
        ensure(
            !self.manual_only || later.manual_only,
            "Paykit wire 5.3: a later write drops the manual_only seen",
        )
    }

    /// Two versions of one activity record (Paykit wire 5.3): the same collection and
    /// counterparty, the same binding (request, Billing Period, or a payment without a
    /// request), and, for a payment without a request, the `attempt_id` held.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for another record.
    pub(super) fn check_same_record(&self, later: &Self) -> Result<()> {
        ensure(
            self.payer == later.payer
                && self.counterparty == later.counterparty
                && self.request_hash == later.request_hash
                && self.billing_period == later.billing_period
                && (self.attempt_id.is_none() || later.attempt_id == self.attempt_id),
            "Paykit wire 5.3: a later write is another record's",
        )
    }
}

impl ActivityRecord {
    /// What a reader that saw this record keeps of it, to check a later write of it by
    /// (Paykit wire 5.3 "Seen roles"; Dispatch spec 8.2).
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a record built in code that breaks a rule of Paykit wire 5.3:
    /// it is held to the reader's rules first.
    pub fn seen(&self) -> Result<SeenActivity> {
        self.check()?;
        SeenActivity::of(self)
    }
}
