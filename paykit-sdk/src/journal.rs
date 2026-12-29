//! The payment journal (Paykit spec 2, 7.2): one entry per payment, recorded before its
//! `attempt` is written, and moved through the paying order one committed stage at a time,
//! so that a crash at any point is resumed without a second payment.
//!
//! Crash rules (Paykit spec 7.2):
//!
//! - **Before paying** (`Recorded`, `Attempted`): no money moved. An own attempt still open is
//!   written `failed`.
//! - **Paying**: the payment may have been submitted. It is resolved from the payment
//!   method's history, never carried out again unless the method is idempotent on the
//!   attempt ID, the claim still shows the attempt open, and every check before a first
//!   handoff passes again; otherwise it stays open, "may be paid".
//! - **After paying** (`RailPaid`, `RailFailed`): the outcome, the activity record and the
//!   proof go in one batch, which also moves the entry to `Finished` once applied.
//! - **A restored journal** may predate a payment made after its backup, so its open attempts
//!   are resolved from a history that survives a restore, or left "may be paid" (Pubky Dispatch
//!   spec, Section 12.4).
//!
//! Sensitive: an entry holds the destination's payload, the message carrying it and the
//! rail's proof.

use paykit_lib::bodies::{Body, Conversion};
use paykit_lib::derive::{natural_key, payment_obligation_blinded, request_obligation_blinded};
use paykit_lib::periods::PeriodRef;
use paykit_lib::records::{DestinationSource, StoredMessage};
use paykit_lib::{
    Asset, AttemptId, Decimal, Label, ListVersion, PaymentAmount, PaymentEndpointIdentifier,
    PaymentEndpointPayload, PaymentReference, Rate,
};
use pubky_dispatch_client::app::Initiator;
use pubky_dispatch_core::chain::TransitionProof;
use pubky_dispatch_core::enc::{serde_b64, serde_b64_vec};
use pubky_dispatch_core::message::MessagePlaintext;
use pubky_dispatch_core::records::{AppCert, AppRecord, AppRecordBody};
use pubky_dispatch_core::sig::SignedDoc;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::conversion::{PricedPayment, RateSource};
use crate::destination::{Carrier, ReadLimits};
use crate::error::{PaykitError, Result};
use crate::rail::ShownProof;
use crate::records::KeptMessage;
use crate::requests::RequestRef;

/// An optional byte string as base64url, or null.
mod serde_b64_opt {
    use pubky_dispatch_core::enc::{b64, unb64};
    use serde::{Deserialize, Deserializer, Serializer};

    pub(crate) fn serialize<S: Serializer>(
        value: &Option<Vec<u8>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(bytes) => serializer.serialize_some(&b64(bytes)),
            None => serializer.serialize_none(),
        }
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Vec<u8>>, D::Error> {
        Option::<String>::deserialize(deserializer)?
            .map(|text| unb64(&text).map_err(serde::de::Error::custom))
            .transpose()
    }
}

/// Where a payment stands in the paying order (Paykit spec 7.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Stage {
    /// Recorded before the attempt write.
    Recorded,
    /// The attempt is written and its proof checked; no money moved.
    Attempted,
    /// Recorded just before the payment method's call: from here on it may be paid.
    Paying,
    /// The method reports it paid.
    RailPaid,
    /// The method reports a definitive failure.
    RailFailed,
    /// The outcome, the activity record and the proof were written in one batch, but the
    /// acceptance the payment owes isn't in the record yet: not queued, or queued
    /// (`acceptance_released`) and not yet placed. A resume queues it if it isn't, places it
    /// in the record, and finishes the entry (Paykit spec 7.2 steps 2, 3).
    AcceptanceOwed,
    /// Finished: the outcome, the activity record and, for a payment, the proof were written
    /// in one batch; or the failure was written before money could move.
    Finished,
    /// Given up before any money could move: the attempt wasn't written.
    Abandoned,
}

/// Where a payment goes, and where the destination came from (Paykit spec 7.2, Paykit wire
/// 5.3). Its `Debug` shows no payload.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Destination {
    #[serde(with = "serde_b64")]
    pub(crate) app_id: [u8; 16],
    pub(crate) endpoint_id: String,
    pub(crate) payload: String,
    pub(crate) source: String,
    pub(crate) list_version: Option<ListVersion>,
    pub(crate) single_use: bool,
}

impl std::fmt::Debug for Destination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Destination({}, {})", self.endpoint_id, self.source)
    }
}

impl Destination {
    pub(crate) fn new(
        app_id: [u8; 16],
        endpoint_id: &PaymentEndpointIdentifier,
        payload: &PaymentEndpointPayload,
        source: DestinationSource,
        list_version: Option<ListVersion>,
        single_use: bool,
    ) -> Self {
        Self {
            app_id,
            endpoint_id: endpoint_id.as_str().to_owned(),
            payload: payload.as_str().to_owned(),
            source: match source {
                DestinationSource::Request => "request",
                DestinationSource::List => "list",
                DestinationSource::Public => "public",
            }
            .to_owned(),
            list_version,
            single_use,
        }
    }

    pub(crate) fn endpoint_id(&self) -> Result<PaymentEndpointIdentifier> {
        Ok(PaymentEndpointIdentifier::parse(&self.endpoint_id)?)
    }

    pub(crate) fn payload(&self) -> Result<PaymentEndpointPayload> {
        Ok(PaymentEndpointPayload::parse(&self.payload)?)
    }

    /// Where the destination came from; a kept value other than the three written is a
    /// corrupt store, never taken as one of them.
    pub(crate) fn source(&self) -> Result<DestinationSource> {
        match self.source.as_str() {
            "request" => Ok(DestinationSource::Request),
            "list" => Ok(DestinationSource::List),
            "public" => Ok(DestinationSource::Public),
            _ => Err(PaykitError::corrupt()),
        }
    }

    /// The destination's members read, and agree: a list version and a single-use mark only
    /// for a Private Payment List's endpoint.
    fn check(&self) -> Result<()> {
        self.endpoint_id()?;
        self.payload()?;
        let list = self.source()? == DestinationSource::List;
        if list != self.list_version.is_some() || (self.single_use && !list) {
            return Err(PaykitError::corrupt());
        }
        Ok(())
    }
}

/// The transfer an attempt may make (Paykit spec 7.2 step 1), as its planning allowed it:
/// the rule the final payment check holds the method's transfer to again, just before each
/// call, a repeat's included, so no call transfers more than the first was allowed to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum TransferBound {
    /// What the user asked for: exactly the amount paid.
    Asked {},
    /// The selected transfer the user confirmed: its amount remains bound for every
    /// handoff.
    Confirmed {
        /// The amount confirmed; `None` for one the method couldn't tell.
        amount: Option<KeptAmount>,
    },
}

impl TransferBound {
    /// The exact amount this bound permits, excluding fees, or no amount when the user
    /// explicitly chose a transfer the payment method could not quantify.
    pub(crate) fn paid_amount(
        &self,
        payment_amount: &PaymentAmount,
    ) -> Result<Option<PaymentAmount>> {
        match self {
            Self::Asked { .. } => Ok(Some(payment_amount.clone())),
            Self::Confirmed { amount, .. } => amount.as_ref().map(KeptAmount::amount).transpose(),
        }
    }
}

/// The price of a payment priced by a rate, as its host authorized it (Paykit spec 7.2 step 1,
/// 8.2): the rate the call amount ([`JournalEntry::payment_amount`]) was computed by, with where the
/// rate comes from.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct KeptPrice {
    /// The rate's asset selector, bare or rail-qualified.
    pub(crate) rate_asset: String,
    /// The rate's value, as a decimal.
    pub(crate) rate_value: String,
    /// Where the rate comes from.
    pub(crate) source: KeptRateSource,
}

/// Where a kept price's rate comes from ([`crate::RateSource`]).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum KeptRateSource {
    /// The request's fixed rates.
    Request,
    /// The rates of the period details with this `msg_id`.
    PeriodDetails {
        /// The period details' `msg_id`.
        msg_id: String,
        /// The signed rate source, kept for handoff, its proof and a later restore.
        details: Box<KeptMessage>,
    },
}

impl KeptPrice {
    /// The price of `shown`, as kept.
    pub(crate) fn of(shown: &PricedPayment, details: Option<&StoredMessage>) -> Self {
        let source = match details {
            Some(signed) => KeptRateSource::PeriodDetails {
                msg_id: signed.message().msg_id.clone(),
                details: Box::new(KeptMessage::of(signed)),
            },
            None => KeptRateSource::Request,
        };
        Self {
            rate_asset: shown.rate.asset().as_str().to_owned(),
            rate_value: shown.rate.value().as_str().to_owned(),
            source,
        }
    }

    /// The rate kept; a corrupt store for one that doesn't read.
    pub(crate) fn rate(&self) -> Result<Rate> {
        let asset = Asset::parse(&self.rate_asset).map_err(|_| PaykitError::corrupt())?;
        let value = Decimal::parse(&self.rate_value).map_err(|_| PaykitError::corrupt())?;
        Rate::new(asset, value).map_err(|_| PaykitError::corrupt())
    }

    /// Where the rate comes from.
    pub(crate) fn source(&self) -> RateSource {
        match &self.source {
            KeptRateSource::Request => RateSource::Request,
            KeptRateSource::PeriodDetails { msg_id, .. } => RateSource::PeriodDetails {
                msg_id: msg_id.clone(),
            },
        }
    }
}

/// An amount as kept.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct KeptAmount {
    pub(crate) value: String,
    pub(crate) asset: String,
}

impl KeptAmount {
    pub(crate) fn of(amount: &PaymentAmount) -> Self {
        Self {
            value: amount.value.as_str().to_owned(),
            asset: amount.asset.as_str().to_owned(),
        }
    }

    pub(crate) fn amount(&self) -> Result<PaymentAmount> {
        Ok(PaymentAmount {
            value: Decimal::parse(&self.value)?,
            asset: Asset::parse(&self.asset)?,
        })
    }
}

/// A Billing Period as kept: its start and end, Unix milliseconds (Paykit wire 4.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeptPeriod {
    pub(crate) starts_at: u64,
    pub(crate) ends_at: u64,
}

impl KeptPeriod {
    pub(crate) fn of(period: &PeriodRef) -> Self {
        Self {
            starts_at: period.starts_at,
            ends_at: period.ends_at,
        }
    }

    /// The period kept, which ends after it starts; one that doesn't is a corrupt store.
    pub(crate) fn period(self) -> Result<PeriodRef> {
        if self.ends_at <= self.starts_at {
            return Err(PaykitError::corrupt());
        }
        Ok(PeriodRef {
            starts_at: self.starts_at,
            ends_at: self.ends_at,
        })
    }
}

/// One payment in the journal (`p/j/<attempt_id>`). Sensitive.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct JournalEntry {
    /// The user started the original attempt. Its occurrence's manual-only mark keeps an
    /// automatic attempt from repeating, but permits this user's idempotent repeat (Paykit spec 8.3).
    pub(crate) user_started: bool,
    /// The original executor grant that authorized this attempt's reservation.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) allowance: Option<crate::executor::JournalAllowance>,
    /// The `expires_at` of the Allowance terms the reservation was made under, set with
    /// `allowance`: no first handoff goes once it has passed, while a repeat of a handoff
    /// that may have gone still reconciles (Paykit spec 8.3).
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) allowance_expires_at_ms: Option<u64>,
    pub(crate) attempt_id: String,
    #[serde(with = "serde_b64")]
    pub(crate) obligation: [u8; 32],
    #[serde(with = "serde_b64")]
    pub(crate) payee: [u8; 32],
    /// The paid request, `None` for a payment without one.
    pub(crate) request_hash: Option<String>,
    /// The natural key of the payer's activity record.
    #[serde(with = "serde_b64_vec")]
    pub(crate) natural_key: Vec<u8>,
    pub(crate) amount: KeptAmount,
    /// The amount passed to the payment method: the request's computed amount or the
    /// amount of a payment without a request. TransferBound carries any actual override.
    pub(crate) payment_amount: KeptAmount,
    pub(crate) destination: Destination,
    pub(crate) deadline: Option<u64>,
    pub(crate) stage: Stage,
    /// The claim's step after the attempt, once written.
    pub(crate) step: Option<u64>,
    /// The request's label, which the payer's replies copy.
    pub(crate) label: Option<String>,
    pub(crate) payment_reference: Option<String>,
    /// The acceptance is owed with the payment (Paykit spec 7.2 step 2).
    pub(crate) acceptance_owed: bool,
    pub(crate) acceptance_msg_id: Option<String>,
    /// The acceptance's signed plaintext, for its stored copy in the request record, which
    /// the outcome's batch writes (Paykit spec 7.2 step 3).
    #[serde(with = "serde_b64_opt")]
    pub(crate) acceptance_plaintext: Option<Vec<u8>>,
    /// The app's own certificate the acceptance was signed under, kept with it: the
    /// acceptance is checked and placed under it, never under a later renewal, which may no
    /// longer hold `paykit_pay` (Paykit spec 3.2, Dispatch wire 3.8). Set and cleared with
    /// `acceptance_plaintext`.
    pub(crate) acceptance_cert: Option<SignedDoc>,
    /// The acceptance went into the outbox, sendable: only once the payment method's call
    /// was made, or a resume found the payment in the method's history (Paykit spec 7.2
    /// step 2). Until then it is journaled only, never sent and never placed in a record.
    pub(crate) acceptance_released: bool,
    /// A restore held this released acceptance and withdrew it, telling its delivery as
    /// unknown: it is never signed again, and the payment finishes on its proof, which
    /// carries what the payee needs (Paykit spec 7.2; conformance, "Restored delivery
    /// origin"). Only on a restored entry whose acceptance went out.
    pub(crate) acceptance_withdrawn: bool,
    /// The rail's proof, once paid.
    pub(crate) rail_proof: Option<Map<String, Value>>,
    pub(crate) paid_at_ms: Option<u64>,
    pub(crate) proof_msg_id: Option<String>,
    /// Recording a public payment made without the payer's Dispatch (Paykit spec 8.4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) offline: Option<OfflineRecording>,
    /// A staged provider commit ran (or started) after this attempt was verified and left
    /// the attempt awaiting commit resolution without releasing acceptance or calling the
    /// payment method yet (Paykit spec 7.2). `resume_payments` keeps the attempt open
    /// rather than failing it as unsubmitted until the host calls
    /// [`crate::Paykit::fund_staged_attempt`] or [`crate::Paykit::fail_staged_attempt`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) commit_pending: bool,
    /// The user explicitly confirmed paying a blocked payee for this staged attempt
    /// (Paykit spec 8.1); retained only while `commit_pending` is true.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) staged_blocked_confirmed: bool,
    /// The payee `identity.json` version, by its hash in base64, over whose unconfirmed
    /// lookup the user explicitly confirmed paying this staged attempt: the confirmation
    /// covers that exact version only (Paykit spec 7.2 step 1). Retained only while
    /// `commit_pending` is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) staged_unconfirmed_identity: Option<String>,
    /// The earlier attempts of the obligation, by their IDs, whose payment the user confirmed
    /// may still be made when this attempt was opened: those still pending at the payment
    /// method, other own apps' failures and those the claim showed `unknown` (Paykit spec
    /// 7.1). A doubt a staged attempt's renewed view, or a repeat's check of the earlier
    /// attempts, finds beyond them was never confirmed. Only on a user's payment, and
    /// retained while the attempt is open before or at its handoff (`Attempted` or
    /// `Paying`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) staged_doubt_confirmed: Vec<String>,
    /// The attempt waited before its handoff (`commit_pending`) and ended there, with no
    /// call to the payment method: written `failed`, or found ended on its claim. Set with
    /// the stage that leaves the wait, so an entry holding it was never handed off (Paykit
    /// spec 7.2, "Waiting before the handoff"). An entry without it shows nothing of this.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) ended_unfunded: bool,
    /// The entry came back from a backup.
    pub(crate) restored: bool,
    /// A reconcile rebuilt this entry, which stays `restored` (never handed off again), for an
    /// attempt no restore left in doubt: the method's history vouches for it as for an entry
    /// not restored ([`JournalEntry::restored_for_history`]). Only with `restored`; a restore
    /// clears it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) history_vouched: bool,
    /// Device time when journaled: the earliest a handoff could start.
    pub(crate) journaled_at_ms: u64,
    /// The verified message carrying the destination, for the destination check before a
    /// repeat (Paykit spec 7.2 step 1). Exactly one of it and `carrier_record` is kept: the
    /// carrier is journaled before the entry is first saved.
    pub(crate) carrier: Option<KeptMessage>,
    /// The signed app record carrying a public endpoint, for the same check.
    pub(crate) carrier_record: Option<SignedDoc>,
    /// For `carrier_record`, the limits of its app's records read again since, judged with
    /// its own at every later check (Paykit spec 4, 7.2). None while no record read again
    /// brought a deadline sooner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) read_limits: Option<ReadLimits>,
    /// The payment method reported the handoff failed, and `failed` was written on it: the
    /// method's history is asked again within its retention, and a payment that completed
    /// after all is reported with its proof (Paykit spec 7.2, "What a payment method
    /// declares").
    pub(crate) failed_by_method: bool,
    /// The entry finished without a proof or a failure from the payment method even though it
    /// may have been handed off: the method's history is still asked within its retention
    /// (and, for a restored entry, when history survives a restore), continuing after a failed
    /// or empty answer until a proof comes or the history window closes (Paykit spec 7.2,
    /// "What a payment method declares"). Always written: an entry without it doesn't read.
    pub(crate) ask_method: bool,
    /// This device ended the Allowance attempt before entering the payment method.
    /// Restore clears the evidence because the original device may have continued.
    pub(crate) never_dispatched: bool,
    /// This handoff was paid while no claim showed it, on the user's word, whose `done` went
    /// on no claim, or on the payee's receipt (Paykit spec 7.2, 8.4): no payment of its
    /// obligation goes again while it is journaled, as `done` on a claim would settle it. Set
    /// as the entry finishes ([`JournalEntry::finish`]).
    pub(crate) user_paid: bool,
    /// The attempt's transition proof, for the service and generation it was written at
    /// (Paykit spec 4, "Fresh before paying"). An entry without one is never handed off again.
    pub(crate) attempt_proof: Option<SignedDoc>,
    /// The request paid, as the payer's request record stored it: with the acceptance and
    /// the proof, what rebuilds that record should it be gone by the outcome, so `done`
    /// never goes without it (Paykit spec 7.2 step 3). Kept for every payment of a request,
    /// absent in a payment without a request.
    pub(crate) request: Option<KeptMessage>,
    /// The outcome of a payment made waits: the payer's activity record holds a value that
    /// doesn't read, which the SDK doesn't overwrite unasked, so neither `done` nor the
    /// proof is written. The attempt stays open, and nothing pays again. A durable notice
    /// for the host ([`PaymentView::record_held`]), until the record reads again or
    /// [`crate::Paykit::repair_activity_record`] writes it again.
    pub(crate) record_held: bool,
    /// The payment was found made once its activity record had been moved, or may have been:
    /// no record this app can write shows it. The entry and its proof are all this app has to
    /// show the payment by, so they stay (Paykit spec 6.1, "A late message or payment").
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) record_not_here: bool,
    /// The transfer the attempt may make, as its planning allowed it. `None` only in an
    /// entry a reconcile rebuilt from its claim (`restored`), which is never handed off
    /// again.
    pub(crate) transfer_bound: Option<TransferBound>,
    /// The price its user confirmed, for a payment priced by a rate: the rate `paid` was
    /// computed by, and `amount` stays the request's. `None` for a payment no rate prices,
    /// and in an entry a reconcile rebuilt, which is never handed off again.
    pub(crate) price: Option<KeptPrice>,
    /// The payment method reported the handoff failed, `failed` was written on the claim,
    /// and the method's history later showed it paid: its proof went, and `failed` stands on
    /// the claim until the payee's receipt settles it by evidence. A receipt that comes once
    /// the claim is gone raises [`crate::NoticeKind::PaidAfterFailed`] (Paykit spec 7.2,
    /// "What a payment method declares").
    pub(crate) failed_on_claim: bool,
    /// No payment started for this attempt (Paykit spec 7.2): this app wrote `failed` on the
    /// claim while it was still before the payment method's call, the user resolved it there
    /// as `failed` or `unknown`, or the method refused its first call, which says nothing was
    /// and nothing will be submitted. Set in the journal copy the outcome's own batch carries,
    /// so the entry holds it however that batch came to apply, and on the `RailFailed` entry a
    /// refusal leaves.
    pub(crate) failed_before_call: bool,
    /// How the user resolved this attempt ([`crate::Resolution`]), on its claim or, for a
    /// handoff no claim shows, off it (Paykit spec 7.3). Set in the journal copy the
    /// resolution's batch carries, so the entry holds it however that batch came to apply.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) user_resolved: Option<UserResolution>,
    /// The Billing Period paid, for a recurring request (Paykit spec 8.2): the obligation is
    /// the period's, the record the outcome writes is the payer's period record, and the
    /// proof names the period. `None` for a one-time request and a payment without one.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) billing_period: Option<KeptPeriod>,
}

/// The user's resolution of an attempt, as its journal entry keeps it
/// ([`crate::Resolution`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UserResolution {
    /// The user confirmed it was paid.
    Done,
    /// The user couldn't tell.
    Unknown,
    /// The user confirmed it wasn't paid.
    Failed,
}

/// Where this installation first saw an attempt's payment made, of its own journal or not:
/// read first wherever whether the attempt was paid is decided, and never taken back by a
/// later read that no longer shows it (Paykit spec 7.2, 8.3). Only a strong source is kept
/// ([`PaidSource::is_strong`]); the weak ones still read, as records kept before hold them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", deny_unknown_fields)]
pub(crate) enum PaidSource {
    /// The payment method's proof, journaled with the entry.
    MethodProof,
    /// The method's account history lists it paid.
    PaidHistory,
    /// A payer proof: on a dated write of the current payer record, or a copy held without
    /// one. Only a dated one is still kept; an undated one reads from records kept before,
    /// and counts for nothing.
    PayerProof {
        /// The proof was on a dated write of the current record.
        dated: bool,
    },
    /// A signed `done` on the claim, verified.
    SignedDone,
    /// A claim read showing `done`, unsigned. No longer kept: it reads from records kept
    /// before, and counts for nothing.
    ClaimShowsDone,
}

impl PaidSource {
    /// Whether this source shows the payment made strongly enough to stand against a
    /// failure: the method's proof, its history listing the attempt paid, a signed `done`,
    /// or a payer proof on a dated write of the current record. Only a strong sighting
    /// stops a `failed` from being written, refuses the user's `failed` and keeps a failed
    /// attempt counted once its evidence is gone (Paykit spec 7.2, "Failed means
    /// definitively not paid"; 8.3, `failed` releases). A claim read showing `done` without a
    /// signature, which a faulty, divergent or rebuilt view can show, and a copy of a proof
    /// held without a dated write, are weak: what they show counts while a read shows it,
    /// and nothing of them is kept.
    pub(crate) fn is_strong(self) -> bool {
        match self {
            Self::MethodProof
            | Self::PaidHistory
            | Self::SignedDone
            | Self::PayerProof { dated: true } => true,
            Self::ClaimShowsDone | Self::PayerProof { dated: false } => false,
        }
    }

    /// Which of two sightings of one attempt stands: a weak one below the method's proof,
    /// and the method's proof below a strong source independent of it, which only that kind
    /// replaces. The independent one keeps the attempt's facts while the Allowance ledger may
    /// still list the attempt; the method's proof as a sighting, written beside the proof
    /// where the obligation is named paid after a failure, keeps them only with its entry or
    /// the record that names it ([`AttemptFacts::keeps_sighting`]). So a history or claim
    /// read that shows the payment after the proof was learned still keeps it counted once
    /// both are gone (Paykit spec 8.3, `failed` releases).
    pub(crate) fn standing(self) -> u8 {
        match self {
            _ if !self.is_strong() => 0,
            Self::MethodProof => 1,
            _ => 2,
        }
    }
}

/// The first sighting of an attempt's payment made ([`AttemptFacts::paid_seen`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PaidSeen {
    /// Where it was seen.
    pub(crate) source: PaidSource,
    /// The obligation the sighting was for.
    #[serde(with = "serde_b64")]
    pub(crate) obligation: [u8; 32],
    /// When, on the device clock.
    pub(crate) first_seen_ms: u64,
}

impl PaidSeen {
    /// Whether `next` may stand where this sighting is: the same one, or a sighting of the
    /// same obligation that stands above it ([`PaidSource::standing`]): a strong one in place
    /// of a weak one a record kept from before holds, or one independent of the method's
    /// proof in place of that proof. A sighting independent of the proof is never replaced.
    fn grows_to(&self, next: &Self) -> bool {
        self == next
            || (next.source.standing() > self.source.standing()
                && next.obligation == self.obligation)
    }
}

/// What this app knows of one attempt beside its journal entry (`jf/<attempt_id>`): what the
/// payment method said of it. No batch carries it. A batch kept from before carries the
/// entry's journal copy as it was when the batch was built, and applying it replaces the
/// entry, so the method's word could not survive in the entry alone. Here only local commits
/// that read the facts first write them, and they only grow ([`AttemptFacts::grows_to`]):
/// [`Paykit::learn`], beside the entry; [`Paykit::saw_paid`], with or without one; and
/// [`Paykit::ledger_dropped`], in the commit that accepts an Allowance ledger read that no
/// longer lists the attempt. Every read of an entry lays it over the entry
/// ([`JournalEntry::with_facts`]). It names its attempt, as the entry does, and is read only
/// at that attempt's key. It also keeps where the payment was first seen made, which an
/// attempt this installation didn't journal can hold too, and which outlives the entry.
/// Facts holding a running payment's doubt are never pruned by age, and outlive their entry:
/// the doubt goes only once nothing can read it ([`AttemptFacts::running_seen`]). Otherwise
/// deleted with its entry; holding a strong sighting, once the entry is gone, the
/// Allowance ledger no longer lists the attempt and no record of its obligation seen paid
/// names it (Paykit spec 7.1, 7.2, 8.3).
///
/// [`Paykit::learn`]: crate::Paykit
/// [`Paykit::saw_paid`]: crate::Paykit
/// [`Paykit::ledger_dropped`]: crate::Paykit
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AttemptFacts {
    /// The attempt these facts are of, as the entry names it.
    pub(crate) attempt_id: String,
    /// The method's proof that the payment was made. Never removed or replaced.
    pub(crate) proof: Option<Map<String, Value>>,
    /// The method's time of that payment, kept with the proof.
    pub(crate) paid_at_ms: Option<u64>,
    /// The `msg_id` of the proof sent to the payee, recorded once the outcome that queued it
    /// was written, in a commit after it, and kept with the proof: an older copy of the entry
    /// then reads finished, and that proof is not signed again. A crash between the two
    /// commits leaves it unrecorded, as before this record. Never changed once set.
    pub(crate) proof_msg_id: Option<String>,
    /// The method said the payment failed. Never cleared: a proof that comes later says the
    /// payment was made after all, and the proof decides.
    pub(crate) method_failed: bool,
    /// The claim showed the attempt `failed` when the method's proof was learned, so the
    /// payee's receipt settles it by evidence, or tells the user once the claim is gone
    /// (Paykit spec 7.2, What a payment method declares). Kept with the proof, and never
    /// cleared: a copy of the entry from before the proof takes it from here, while a copy
    /// holding the proof keeps its own flag, which the receipt clears.
    pub(crate) failed_on_claim: bool,
    /// The outcome that sent the proof found the payment's record moved
    /// ([`JournalEntry::record_not_here`]). Kept with the `msg_id`, and never cleared, so an
    /// older copy of the entry that a restore puts back is kept as long as the entry was.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) record_not_here: bool,
    /// The recheck asks the method's history about that failure again, while the history
    /// keeps it. Only the recheck clears it.
    pub(crate) ask_again: bool,
    /// Where the payment was first seen made. Never changed once set, but by a sighting that
    /// stands above it ([`PaidSource::standing`]): a weak one a record kept from before holds
    /// gives way to the first strong one, and the method's proof to the first source
    /// independent of it.
    pub(crate) paid_seen: Option<PaidSeen>,
    /// An Allowance ledger read this installation accepted no longer lists the attempt: the
    /// sighting is needed no more once the entry goes. Set in the commit that accepts that
    /// read, never by a batch. Never cleared.
    pub(crate) ledger_dropped: bool,
    /// The method showed this app's payment still running, or made on a record that
    /// couldn't vouch for it after a restore, before any word that it failed: a doubt only
    /// the method's history, showing the handoff failed, ends (Paykit spec 7.2, 7.3), which
    /// is kept beside it ([`RunningSeen::settled`]), or the method's proof
    /// ([`AttemptFacts::running_doubt`]). It names the claim of the attempt's obligation.
    ///
    /// Who reads it, each through the verdict ([`crate::Paykit`]'s `verdict`), and only for
    /// an attempt this app made:
    /// - the steps of the attempt's journal entry, while the entry is held: the resume's
    ///   journal and own steps, the offline and reduced-scope steps, the recheck of failures
    ///   and the check before a `failed` over `unknown`;
    /// - the reconcile, for an attempt no entry holds that the claim shows open or
    ///   `unknown`;
    /// - the check before a new payment of the obligation, for an attempt the claim shows
    ///   `failed`, entry or not; and, without asking the method, the list of the requests and
    ///   a preview.
    ///
    /// No reader is left once the claim is settled (a claim read, or the settled mark this
    /// app keeps), or no longer lists the attempt, or is gone: no new payment of a settled
    /// obligation is made, and an attempt no claim lists is judged by nobody. Those are the
    /// only ends (`Paykit::retire_doubts`): never age, never the attempt showing `failed` on
    /// a claim not settled, which is when the check before a new payment needs it most. A
    /// claim the Dispatch keeps for as long as an attempt on it is open or `unknown`
    /// (Dispatch spec 6.3), so one such record is kept per own attempt shown running whose
    /// claim the Dispatch still keeps and has not settled. Retiring it clears it; the facts
    /// then go if nothing else in them guards the attempt. Another app's attempt keeps none:
    /// only its maker's history answers for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) running_seen: Option<RunningSeen>,
    /// The method's history itself listed this app's attempt (failed, running or made),
    /// whichever answer stood: the attempt is resolved from that record and never handed off
    /// again, idempotent method or not, even once the history no longer lists it and the
    /// method's own answer is lost (Paykit spec 7.2, No second execution). Read only before a
    /// repeat, which only an entry makes, so it goes with the entry. Never cleared.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) history_listed: bool,
}

/// The doubt a running payment left ([`AttemptFacts::running_seen`]), with the claim it is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RunningSeen {
    /// The claim key of the attempt's obligation.
    #[serde(with = "serde_b64")]
    pub(crate) obligation: [u8; 32],
    /// The method's history showed the handoff failed after it was last shown running, while
    /// it vouched for it: that ended the doubt, which a restore doesn't bring back (Paykit
    /// spec 7.2, 7.3). Taken back when the history shows the payment running again
    /// ([`AttemptFacts::see_running`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) settled: bool,
}

/// Combine two optional immutable values: equal or one-sided values merge, while unequal
/// present values are a corrupt store.
fn merge_immutable<T: PartialEq>(left: Option<T>, right: Option<T>) -> Result<Option<T>> {
    match (left, right) {
        (Some(a), Some(b)) if a != b => Err(PaykitError::corrupt()),
        (Some(a), _) => Ok(Some(a)),
        (None, right) => Ok(right),
    }
}

impl AttemptFacts {
    /// No facts yet of `attempt`.
    pub(crate) fn of(attempt: &AttemptId) -> Self {
        Self {
            attempt_id: attempt.to_text(),
            ..Self::default()
        }
    }

    /// Keep what the method's history showed of this attempt's payment on `obligation`: the
    /// doubt of one it showed running (`running`), or that a doubt kept is settled, as it then
    /// showed the handoff failed ([`AttemptFacts::running_seen`]). Beside a proof nothing
    /// changes: the payment was made. A doubt kept on another obligation is a corrupt store,
    /// as two copies of it are ([`AttemptFacts::merged`]).
    pub(crate) fn see_running(&mut self, obligation: &[u8; 32], running: bool) -> Result<()> {
        match &mut self.running_seen {
            Some(seen) if seen.obligation != *obligation => return Err(PaykitError::corrupt()),
            _ if self.proof.is_some() => {}
            Some(seen) => seen.settled = !running,
            None if running => {
                self.running_seen = Some(RunningSeen {
                    obligation: *obligation,
                    settled: false,
                });
            }
            None => {}
        }
        Ok(())
    }

    /// The obligation these facts leave in doubt: the method showed the payment running, and
    /// its history hasn't settled that since ([`AttemptFacts::running_seen`]). An attempt with
    /// a settled doubt is judged as one never seen running, and one with a proof was made.
    pub(crate) fn running_doubt(&self) -> Option<[u8; 32]> {
        let seen = self.running_seen.filter(|seen| !seen.settled)?;
        self.proof.is_none().then_some(seen.obligation)
    }

    /// Whether these facts outlive their journal entry: they hold a strong sighting of the
    /// payment independent of the method's proof ([`PaidSource::standing`]), and the
    /// Allowance ledger may still list the attempt (Paykit spec 8.3). A weak one counts for
    /// nothing, so it is kept no longer. Nor is the method's proof as a sighting, written
    /// beside the proof where the obligation is named paid after a failure: the entry holds
    /// the proof, and the facts go with the entry or the record, whichever goes last
    /// (`Paykit::prune_journal`), unless an independent source shows the payment too, which
    /// takes its place.
    pub(crate) fn keeps_sighting(&self) -> bool {
        self.paid_seen
            .is_some_and(|seen| seen.source.standing() == 2)
            && !self.ledger_dropped
    }

    /// Whether these facts still guard the attempt with no journal entry to go with: a strong
    /// sighting the Allowance ledger may still list ([`AttemptFacts::keeps_sighting`]), or
    /// the doubt a running payment left ([`AttemptFacts::running_seen`]), which stops a
    /// `failed` from the history's silence or the method's own `Failed` (Paykit spec 7.2).
    /// What a restore writes back without an entry, what the end of the `ps/` record naming
    /// them leaves, and what retiring the doubt leaves; the doubt goes only by its own ends
    /// (`Paykit::retire_doubts`).
    pub(crate) fn guards_without_entry(&self) -> bool {
        self.keeps_sighting() || self.running_seen.is_some()
    }

    /// Whether `next` keeps everything `self` holds: the same attempt, the same proof, its
    /// time and the `msg_id` it was sent under once each is held, and the method's failure
    /// once said, and the sighting, which only a strong one may replace where a weak one is
    /// held ([`PaidSeen`]). Only the recheck's own flag may go, and whether a running payment's
    /// doubt is settled may change both ways ([`AttemptFacts::see_running`]). A write that
    /// would lose any of them is refused.
    pub(crate) fn grows_to(&self, next: &Self) -> bool {
        next.attempt_id == self.attempt_id
            && (self.proof.is_none() || next.proof == self.proof)
            && (self.paid_at_ms.is_none() || next.paid_at_ms == self.paid_at_ms)
            && (self.proof_msg_id.is_none() || next.proof_msg_id == self.proof_msg_id)
            && (!self.method_failed || next.method_failed)
            && (!self.failed_on_claim || next.failed_on_claim)
            && (!self.record_not_here || next.record_not_here)
            && match (&self.paid_seen, &next.paid_seen) {
                (None, _) => true,
                (Some(held), Some(next)) => held.grows_to(next),
                (Some(_), None) => false,
            }
            && (!self.ledger_dropped || next.ledger_dropped)
            && self.running_seen.is_none_or(|held| {
                next.running_seen
                    .is_some_and(|next| next.obligation == held.obligation)
            })
            && (!self.history_listed || next.history_listed)
    }

    /// The facts both copies of one attempt hold, for an in-place restore: the proof and its
    /// payment time where either copy holds them (Paykit spec 7.2), and the method's failure
    /// where either says it. The recheck asks again where either still asks and no proof
    /// answers it. Where both hold a sighting of the payment, which must be of the same
    /// obligation, the one that stands above the other, else the earlier
    /// ([`PaidSource::standing`]). Copies of two attempts, malformed facts, unequal present
    /// values for the proof or payment time, or two sightings of different obligations are a
    /// corrupt store. When the proofs agree, `proof_msg_id` is an installation's send record
    /// rather than the method's word, so two healthy stores of one wallet can hold different
    /// `msg_id`s for the same payment proof; `other.proof_msg_id` takes precedence over
    /// `self.proof_msg_id`, keeping the installation's send record during
    /// `backup.merged(kept)` (Dispatch spec 12.4).
    pub(crate) fn merged(self, other: Self) -> Result<Self> {
        self.check()?;
        other.check()?;
        if self.attempt_id != other.attempt_id {
            return Err(PaykitError::corrupt());
        }
        // Settled only as every copy that holds the doubt says: which of them the history
        // answered last isn't known.
        let running_seen = match (self.running_seen, other.running_seen) {
            (Some(a), Some(b)) if a.obligation != b.obligation => {
                return Err(PaykitError::corrupt())
            }
            (Some(a), Some(b)) => Some(RunningSeen {
                settled: a.settled && b.settled,
                ..a
            }),
            (a, b) => a.or(b),
        };
        let paid_seen = match (self.paid_seen, other.paid_seen) {
            (Some(a), Some(b)) if a.obligation != b.obligation => {
                return Err(PaykitError::corrupt())
            }
            (Some(a), Some(b)) => Some(match a.source.standing().cmp(&b.source.standing()) {
                std::cmp::Ordering::Greater => a,
                std::cmp::Ordering::Less => b,
                _ if b.first_seen_ms < a.first_seen_ms => b,
                _ => a,
            }),
            (a, b) => a.or(b),
        };
        let proof = merge_immutable(self.proof, other.proof)?;
        let paid_at_ms = merge_immutable(self.paid_at_ms, other.paid_at_ms)?;
        let proof_msg_id = other.proof_msg_id.or(self.proof_msg_id);
        Ok(Self {
            attempt_id: self.attempt_id,
            ask_again: (self.ask_again || other.ask_again) && proof.is_none(),
            proof,
            paid_at_ms,
            proof_msg_id,
            method_failed: self.method_failed || other.method_failed,
            failed_on_claim: self.failed_on_claim || other.failed_on_claim,
            record_not_here: self.record_not_here || other.record_not_here,
            paid_seen,
            ledger_dropped: self.ledger_dropped || other.ledger_dropped,
            running_seen,
            history_listed: self.history_listed || other.history_listed,
        })
    }

    /// Whether these facts can be held: of an attempt; a time, a `msg_id` and the claim's
    /// failure only with a proof; a record not here only with the `msg_id` of the proof its
    /// outcome sent; and the recheck asking only while no proof answers it.
    pub(crate) fn check(&self) -> Result<()> {
        if AttemptId::parse(&self.attempt_id).is_err()
            || (self.paid_at_ms.is_some() && self.proof.is_none())
            || (self.proof_msg_id.is_some() && self.proof.is_none())
            || (self.failed_on_claim && self.proof.is_none())
            || (self.record_not_here && self.proof_msg_id.is_none())
            || (self.ask_again && self.proof.is_some())
        {
            return Err(PaykitError::corrupt());
        }
        Ok(())
    }
}

impl JournalEntry {
    /// The entry as the method's word says it stands ([`AttemptFacts`]): the one read every
    /// entry goes through. An entry that doesn't hold the method's proof the facts hold gets
    /// it: an older copy a kept batch put back, the user's resolution or another app's
    /// included, never ends a payment the method made. What the payment still owes is the
    /// record's to say, since the entry may be any older copy: a proof whose message is not
    /// recorded is still to deliver, so the entry stands paid with its outcome to write
    /// (`RailPaid`), whatever stage the copy has; one whose message is recorded was
    /// delivered with its outcome, so the entry stands finished, or owing the acceptance the
    /// copy still owes. The user's word beside it stays. An older copy from before the
    /// method's failure stands at `RailFailed`, its failure to write. The recheck asks about
    /// that failure only where no proof answers it and the entry can hold it: never over one
    /// abandoned before its attempt reached the claim, which stays abandoned, nothing paid.
    /// A payment the method's word says reached the method is never one that ended before
    /// its call. An entry that ended its wait unfunded ([`JournalEntry::ended_unfunded`])
    /// was handed off by no copy, since only the journal that ended it could have funded it
    /// and a restored copy never funds a wait: facts that only ask the method again, such as
    /// a restored copy's, leave that end standing and ask nothing, while the method's proof
    /// or failure clears it. Whatever the entry and the facts, the entry read holds the
    /// journal's state rules ([`JournalEntry::state_holds`]).
    ///
    /// Returns a corrupt store if `facts` is malformed, names another attempt, or disagrees
    /// with a proof or payment time already present on the entry; compatible missing metadata
    /// on the entry is filled from `facts`. When the proofs agree, `facts.proof_msg_id` takes
    /// precedence over the entry's `proof_msg_id`, matching [`AttemptFacts::merged`] so an
    /// in-place restore of a backup from another healthy store keeps the installation's send
    /// record.
    pub(crate) fn with_facts(mut self, facts: Option<&AttemptFacts>) -> Result<Self> {
        let Some(facts) = facts else {
            return Ok(self);
        };
        facts.check()?;
        if facts.attempt_id != self.attempt_id {
            return Err(PaykitError::corrupt());
        }
        if let Some(proof) = &facts.proof {
            let had_proof = self.rail_proof.is_some();
            let had_msg_id = self.proof_msg_id.is_some();
            self.rail_proof = merge_immutable(self.rail_proof, Some(proof.clone()))?;
            self.paid_at_ms = merge_immutable(self.paid_at_ms, facts.paid_at_ms)?;
            self.proof_msg_id = facts.proof_msg_id.clone().or(self.proof_msg_id);
            if !had_proof {
                // Its outcome is built again on what the claim and the record show now,
                // with the claim's failure the proof was learned with.
                self.step = None;
                self.failed_on_claim |= facts.failed_on_claim;
                self.stage = if self.proof_msg_id.is_none() {
                    Stage::RailPaid
                } else if self.stage == Stage::AcceptanceOwed || self.owes_acceptance()? {
                    Stage::AcceptanceOwed
                } else {
                    Stage::Finished
                };
            } else if !had_msg_id && self.proof_msg_id.is_some() && self.stage == Stage::RailPaid {
                self.record_sent()?;
            }
            // With the send recorded the entry is past `RailPaid` here, where it can hold this.
            self.record_not_here |= facts.record_not_here;
        } else if facts.method_failed
            && matches!(
                self.stage,
                Stage::Recorded | Stage::Attempted | Stage::Paying
            )
        {
            self.stage = Stage::RailFailed;
        }
        self.failed_by_method = facts.method_failed
            && facts.ask_again
            && self.rail_proof.is_none()
            && self.stage != Stage::Abandoned;
        if facts.proof.is_some() || facts.method_failed {
            self.never_dispatched = false;
            self.failed_before_call = false;
            self.ended_unfunded = false;
        }
        self.ask_method = !facts.method_failed
            && facts.ask_again
            && self.stage == Stage::Finished
            && self.rail_proof.is_none()
            && !self.failed_before_call
            && !self.never_dispatched
            && !self.ended_unfunded;
        self.enter_stage(self.stage);
        Ok(self)
    }

    /// The members whose values only go together as the journal's writers leave them
    /// ([`members_hold`]).
    pub(crate) fn members(&self) -> EntryMembers {
        EntryMembers {
            stage: Some(self.stage),
            proof: self.rail_proof.is_some(),
            proof_sent: self.proof_msg_id.is_some(),
            failed_by_method: self.failed_by_method,
            ask_method: self.ask_method,
            failed_before_call: self.failed_before_call,
            failed_on_claim: self.failed_on_claim,
            record_held: self.record_held,
            record_not_here: self.record_not_here,
            user_resolved: self.user_resolved,
            user_paid: self.user_paid,
        }
    }

    /// Keep another copy's record of the proof's send when this copy lacks it. The entries
    /// must name one attempt and hold compatible proofs and payment times; no stage or other
    /// member of the other entry is adopted (Paykit spec 7.2).
    pub(crate) fn with_send_record(mut self, other: &Self) -> Result<Self> {
        if self.proof_msg_id.is_some() || other.proof_msg_id.is_none() {
            return Ok(self);
        }
        if self.attempt_id != other.attempt_id {
            return Err(PaykitError::corrupt());
        }
        merge_immutable(self.rail_proof.as_ref(), other.rail_proof.as_ref())?;
        merge_immutable(self.paid_at_ms, other.paid_at_ms)?;
        self.proof_msg_id = other.proof_msg_id.clone();
        self.record_not_here = other.record_not_here;
        if self.stage == Stage::RailPaid {
            self.record_sent()?;
        }
        Ok(self)
    }

    /// Finish a copy whose proof's send is now recorded, as its outcome left it.
    fn record_sent(&mut self) -> Result<()> {
        self.step = None;
        self.record_held = false;
        let stage = if self.owes_acceptance()? {
            Stage::AcceptanceOwed
        } else {
            Stage::Finished
        };
        self.enter_stage(stage);
        Ok(())
    }
}

/// The members of a journal entry whose values only go together as the journal's writers
/// leave them ([`members_hold`]).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct EntryMembers {
    pub(crate) stage: Option<Stage>,
    pub(crate) proof: bool,
    pub(crate) proof_sent: bool,
    pub(crate) failed_by_method: bool,
    pub(crate) ask_method: bool,
    pub(crate) failed_before_call: bool,
    pub(crate) failed_on_claim: bool,
    pub(crate) record_held: bool,
    pub(crate) record_not_here: bool,
    pub(crate) user_resolved: Option<UserResolution>,
    pub(crate) user_paid: bool,
}

/// Whether an entry holds these members together, as the journal's writers leave them
/// ([`JournalEntry::check`]). Anything else is a corrupt store.
///
/// 1. The method's proof only at `RailPaid`, `AcceptanceOwed` or `Finished`, and always at
///    the first two: it is journaled with `RailPaid`, and the outcome moves it on. Its message
///    only beside it at the last two: the outcome that moves the entry on sends it.
/// 2. The method's failure only at `RailFailed` or `Finished`, never beside its proof: the
///    recheck clears it before it journals a proof.
/// 3. "No payment started" ([`JournalEntry::failed_before_call`]) only at `RailFailed`, as a
///    refused first call leaves it, or `Finished`, as this app's own `failed` or the user's
///    resolution before the method's call does; never with a proof or the method's failure.
/// 4. A failure on the claim only beside a proof; a record held only beside a proof, at
///    `RailPaid`, where the outcome waits for it; a record not here only beside the proof's
///    message, which the outcome that found it so sent.
/// 5. The user's resolution ([`JournalEntry::user_resolved`]), and a payment made off the
///    claim ([`JournalEntry::user_paid`]), only at `Finished`, as each finishes the entry
///    (Paykit spec 7.2, 7.3), or beside the method's proof. One writer leaves it there: the
///    recheck of a payment the method reported failed, which opens the entry again at
///    `RailPaid` with the proof once the method's history shows the payment made after all,
///    the user's resolution kept beside it (Paykit spec 7.2, "What a payment method
///    declares"). Never on an open entry without a proof, which would finish reported
///    resolved over what the method said.
/// 6. A payment made off the claim ([`JournalEntry::user_paid`]) never beside the user's
///    resolution as failed or unknown: the user's own writes it as done, and the payee's
///    receipt finishes an entry the user hasn't resolved.
pub(crate) fn members_hold(m: &EntryMembers) -> bool {
    let Some(stage) = m.stage else {
        return false;
    };
    let proof_placed = if m.proof {
        matches!(
            stage,
            Stage::RailPaid | Stage::AcceptanceOwed | Stage::Finished
        )
    } else {
        !matches!(stage, Stage::RailPaid | Stage::AcceptanceOwed)
    };
    let sent_placed =
        !m.proof_sent || m.proof && matches!(stage, Stage::AcceptanceOwed | Stage::Finished);
    let failure_placed =
        !m.failed_by_method || matches!(stage, Stage::RailFailed | Stage::Finished) && !m.proof;
    let ask_method_placed = !m.ask_method
        || stage == Stage::Finished && !m.proof && !m.failed_by_method && !m.failed_before_call;
    let no_payment_started_placed = !m.failed_before_call
        || matches!(stage, Stage::RailFailed | Stage::Finished) && !m.proof && !m.failed_by_method;
    let claim_failure_placed = !m.failed_on_claim || m.proof;
    let record_held_placed = !m.record_held || m.proof && stage == Stage::RailPaid;
    let not_here_placed = !m.record_not_here || m.proof_sent;
    let resolution_placed =
        m.user_resolved.is_none() && !m.user_paid || stage == Stage::Finished || m.proof;
    let user_paid_placed =
        !m.user_paid || matches!(m.user_resolved, None | Some(UserResolution::Done));
    proof_placed
        && sent_placed
        && failure_placed
        && ask_method_placed
        && no_payment_started_placed
        && claim_failure_placed
        && record_held_placed
        && not_here_placed
        && resolution_placed
        && user_paid_placed
}

impl std::fmt::Debug for JournalEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "JournalEntry({:?})", self.stage)
    }
}

/// An offline payment starts without a shared attempt. A restored copy of any state
/// may predate a submission by the original device (Paykit spec 8.4), whereas an entry
/// carried forward from this uninterrupted installation during an in-place restore with no
/// submitted batch marker still proves no recording batch was submitted.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum OfflineRecording {
    AwaitingRecording,
    /// Carried forward from this uninterrupted installation during an in-place restore
    /// with no submitted recording batch (Paykit spec 8.4).
    AwaitingRecordingUninterrupted,
    Applied,
}

impl JournalEntry {
    /// Who started this payment.
    pub(crate) fn started_by(&self) -> Initiator {
        if self.user_started {
            Initiator::User
        } else {
            Initiator::Automatic
        }
    }

    /// Clear the staged-commit pending marker and any staged manual confirmations bound to it.
    pub(crate) fn clear_staged_commit(&mut self) {
        self.commit_pending = false;
        self.staged_blocked_confirmed = false;
        self.staged_unconfirmed_identity = None;
        self.staged_doubt_confirmed = Vec::new();
    }

    /// Move the entry to `stage`, dropping the staged marks that stage can't hold
    /// ([`JournalEntry::state_holds`]). Every change of stage goes through here, so none
    /// leaves an entry the journal refuses: an attempt before its handoff (`Attempted`) keeps
    /// them all; one handed off (`Paying`) keeps only the doubt the user confirmed when it was
    /// opened, which a repeat of the handoff is judged by (Paykit spec 7.1, No automatic
    /// payment of doubtful claims); any other stage keeps none.
    pub(crate) fn enter_stage(&mut self, stage: Stage) {
        self.stage = stage;
        match stage {
            Stage::Attempted => {}
            Stage::Paying => {
                let confirmed = std::mem::take(&mut self.staged_doubt_confirmed);
                self.clear_staged_commit();
                self.staged_doubt_confirmed = confirmed;
            }
            Stage::Recorded
            | Stage::RailPaid
            | Stage::RailFailed
            | Stage::AcceptanceOwed
            | Stage::Finished
            | Stage::Abandoned => self.clear_staged_commit(),
        }
    }

    /// Finish the entry. `paid_off_claim` says that its payment was made though no claim shows
    /// the attempt, as the user or the payee's receipt told: the entry then keeps that itself
    /// ([`JournalEntry::user_paid`]), in the commit that finishes it, since nothing else this
    /// app keeps may show the obligation paid (Paykit spec 7.1, No new attempt once paid). An
    /// attempt the claim shows `done` needs no such mark: the claim's is kept as it is read
    /// ([`crate::state::SettledObligation`]), or written with the `done`.
    pub(crate) fn finish(&mut self, paid_off_claim: bool) {
        self.user_paid |= paid_off_claim;
        self.enter_stage(Stage::Finished);
    }

    /// Whether the entry's stage and flags hold together as the journal's writers leave
    /// them: the part of [`JournalEntry::check`] that a read's overlay of the method's word
    /// ([`JournalEntry::with_facts`]) can change, so it is checked on its own as well.
    ///
    /// - an acceptance's message and plaintext go together, only when owed; a released one
    ///   has its message; a withdrawn one is released and restored;
    /// - a payment time only with the proof; `AcceptanceOwed` only when owed;
    /// - `never_dispatched`, `commit_pending` and `ended_unfunded` only as their writers leave
    ///   them ([`JournalEntry::ended_unfunded_holds`]); staged confirmations only on a user's
    ///   waiting payment, and a confirmed doubt only on a user's payment open before or at
    ///   its handoff;
    /// - the member rules ([`members_hold`]);
    /// - no transfer bound only on a reconcile's rebuilt entry, never handed off again;
    /// - `history_vouched` only on a restored entry.
    pub(crate) fn state_holds(&self) -> bool {
        let acceptance = self.acceptance_msg_id.is_some() == self.acceptance_plaintext.is_some()
            && (self.acceptance_msg_id.is_none() || self.acceptance_owed)
            && (!self.acceptance_released || self.acceptance_msg_id.is_some())
            && (!self.acceptance_withdrawn || self.acceptance_released && self.restored);
        let never_dispatched = !self.never_dispatched
            || self.allowance.is_some()
                && !self.restored
                && matches!(self.stage, Stage::Finished | Stage::Abandoned)
                && !self.acceptance_released
                && !self.failed_by_method
                && !self.ask_method
                && self.rail_proof.is_none();
        let waiting = !self.commit_pending
            || self.stage == Stage::Attempted
                && !self.acceptance_released
                && !self.failed_by_method
                && !self.failed_before_call
                && self.rail_proof.is_none();
        let staged = !(self.staged_blocked_confirmed || self.staged_unconfirmed_identity.is_some())
            || self.commit_pending && self.user_started;
        let doubt_confirmed = self.staged_doubt_confirmed.is_empty()
            || self.user_started && matches!(self.stage, Stage::Attempted | Stage::Paying);
        // Only a reconcile's rebuilt entry, never handed off again, has no transfer bound. It
        // starts at `Paying`, since its claim shows the attempt made, and holds no attempt
        // proof there, as each entry this device handed off does.
        let bound = self.transfer_bound.is_some()
            || self.restored
                && match self.stage {
                    Stage::Recorded | Stage::Attempted | Stage::Abandoned => false,
                    Stage::Paying => self.attempt_proof.is_none(),
                    Stage::RailPaid
                    | Stage::RailFailed
                    | Stage::AcceptanceOwed
                    | Stage::Finished => true,
                };
        acceptance
            && (self.paid_at_ms.is_none() || self.rail_proof.is_some())
            && (self.stage != Stage::AcceptanceOwed || self.acceptance_owed)
            && never_dispatched
            && waiting
            && self.ended_unfunded_holds()
            && staged
            && doubt_confirmed
            && members_hold(&self.members())
            && bound
            && (!self.history_vouched || self.restored)
    }

    /// Whether a restore left this entry's handoff in doubt for the method's history (Paykit
    /// spec 7.2; Dispatch spec 12.4): a restored entry, unless a reconcile rebuilt it for an
    /// attempt no restore left in doubt ([`JournalEntry::history_vouched`]). The verdict on the
    /// method's answer judges by this; everything else by `restored`.
    pub(crate) fn restored_for_history(&self) -> bool {
        self.restored && !self.history_vouched
    }

    /// When this installation journaled the attempt before its handoff, for the method's
    /// retentions (Paykit spec 7.2, "What a payment method declares"): `None` for an entry a
    /// reconcile rebuilt from a claim, whose `journaled_at_ms` is only when it was rebuilt,
    /// after the handoff, so a silent history decides nothing for it. Only such an entry has
    /// no transfer bound ([`JournalEntry::state_holds`]), and nothing clears or sets one later, so
    /// a save, a backup and a restore keep the difference. The verdict judges by this.
    pub(crate) fn handoff_journaled_at(&self) -> Option<u64> {
        self.transfer_bound
            .is_some()
            .then_some(self.journaled_at_ms)
    }

    /// Whether [`JournalEntry::ended_unfunded`] holds with the rest of the entry, as its
    /// writers leave it. An attempt that ended its wait before the handoff was never handed
    /// off: it no longer waits (`commit_pending`), stands ended (`RailFailed`, `Finished` or
    /// `Abandoned`), and holds nothing a handoff leaves: no proof, no failure by the method,
    /// no question to the method and no released acceptance. Anything else would let a
    /// staged call read a handed-off attempt unfunded, or fund one marked ended (Paykit spec
    /// 7.2, "Waiting before the handoff").
    pub(crate) fn ended_unfunded_holds(&self) -> bool {
        !self.ended_unfunded
            || !self.commit_pending
                && matches!(
                    self.stage,
                    Stage::RailFailed | Stage::Finished | Stage::Abandoned
                )
                && !self.ask_method
                && !self.acceptance_released
                && !self.failed_by_method
                && self.rail_proof.is_none()
    }

    /// Mark an entry that still waits before its handoff as ended there
    /// ([`JournalEntry::ended_unfunded`]); any other entry is left as it is.
    pub(crate) fn end_unfunded(&mut self) {
        if self.stage == Stage::Attempted && self.commit_pending && !self.restored {
            self.ended_unfunded = true;
        }
    }

    /// The payee `identity.json` version the user's staged confirmation was given for
    /// ([`JournalEntry::staged_unconfirmed_identity`]).
    pub(crate) fn staged_identity_confirmed(&self) -> Result<Option<[u8; 32]>> {
        self.staged_unconfirmed_identity
            .as_deref()
            .map(|h| {
                pubky_dispatch_core::enc::unb64_array::<32>(h).map_err(|_| PaykitError::corrupt())
            })
            .transpose()
    }

    /// The earlier attempts whose doubt the user confirmed
    /// ([`JournalEntry::staged_doubt_confirmed`]), each an attempt ID, or a corrupt store.
    pub(crate) fn doubt_confirmed(&self) -> Result<Vec<paykit_lib::AttemptId>> {
        self.staged_doubt_confirmed
            .iter()
            .map(|id| paykit_lib::AttemptId::parse(id).map_err(|_| PaykitError::corrupt()))
            .collect()
    }

    /// Keep the original device's evidence when ending a reservation (Paykit spec 8.3).
    pub(crate) fn end_before_the_call(&mut self) {
        if self.allowance.is_some()
            && !self.restored
            && matches!(self.stage, Stage::Recorded | Stage::Attempted)
        {
            self.never_dispatched = true;
        }
    }

    /// Whether the attempt ended under an Allowance with no proof of a payment, one that ended
    /// before its handoff included, and one whose claim was gone when it was next read
    /// (`Abandoned`): the batch that opened it may have written it into the Allowance ledger,
    /// which outlives the claim. The ledger may list it as not `done` for good, and only an
    /// attempt this journal still holds is released once the payment method doesn't know it,
    /// so the entry is never pruned (Paykit spec 8.3, Own lookups outside a restore). An entry
    /// a restore brought back releases nothing, so it goes with the others.
    pub(crate) fn unpaid_under_allowance(&self) -> bool {
        self.allowance.is_some()
            && !self.restored
            && matches!(self.stage, Stage::Finished | Stage::Abandoned)
            && self.rail_proof.is_none()
    }

    /// The amount passed to the payment method, computed and bound before handoff.
    pub(crate) fn call_amount(&self) -> Result<PaymentAmount> {
        self.payment_amount.amount()
    }

    /// Exact transfer evidence bound before handoff, excluding fees. A method whose
    /// transfer was unknown and an outcome-only reconstruction supply no numeric amount.
    pub(crate) fn paid_amount(&self) -> Result<Option<PaymentAmount>> {
        self.transfer_bound
            .as_ref()
            .map(|bound| bound.paid_amount(&self.call_amount()?))
            .transpose()
            .map(Option::flatten)
    }

    /// The amount the record and the proof of a payment without a request state (Paykit wire
    /// 4.10, 5.3): what the method transfers, so the payee's own method can confirm it. Where
    /// the user confirmed another transfer than the amount asked, it is that one; where the
    /// method couldn't tell what it would transfer, the amount asked. In the normalized
    /// spelling, whatever the method's.
    pub(crate) fn stated_amount(&self) -> Result<PaymentAmount> {
        let mut stated = match self.paid_amount()? {
            Some(paid) => paid,
            None => self.amount.amount()?,
        };
        stated.value = Decimal::from_scaled(stated.value.scaled());
        Ok(stated)
    }

    /// The signed rates carried by this period's selected details (Paykit wire 4.9).
    /// Verify the occurrence, its payee, and the rate for the exact paid endpoint.
    pub(crate) fn selected_rate_details(&self, own: &[u8; 32]) -> Result<Option<StoredMessage>> {
        let Some(price) = &self.price else {
            return Ok(None);
        };
        let KeptRateSource::PeriodDetails { msg_id, details } = &price.source else {
            return Ok(None);
        };
        let signed = details.stored(own)?;
        let request = self
            .request
            .as_ref()
            .ok_or_else(PaykitError::corrupt)?
            .stored(own)?;
        let (Body::PaymentRequest(parent), Body::PaymentPeriodDetails(body)) =
            (request.body(), signed.body())
        else {
            return Err(PaykitError::corrupt());
        };
        let endpoint = self.destination.endpoint_id()?;
        let rates = body.rates.as_deref().ok_or_else(PaykitError::corrupt)?;
        let rate =
            paykit_lib::rate_for_endpoint(rates, &endpoint).map_err(|_| PaykitError::corrupt())?;
        if request.sender() != self.payee
            || Some(request.hash()) != self.request_hash()?
            || signed.sender() != self.payee
            || &signed.message().msg_id != msg_id
            || signed.message().refs != [request.hash()]
            || Some(body.billing_period) != self.period()?
            || body.check_against(parent).is_err()
            || signed.check_payee_sender(parent).is_err()
            || rate != Some(&price.rate()?)
        {
            return Err(PaykitError::corrupt());
        }
        Ok(Some(signed))
    }

    /// The single details message named by this occurrence's proof. A later
    /// destination and any per-period rate must come from that same signed message.
    pub(crate) fn selected_period_details(&self, own: &[u8; 32]) -> Result<Option<StoredMessage>> {
        let rates = self.selected_rate_details(own)?;
        let carrier = self.kept_carrier(own)?;
        let destination = match carrier {
            Carrier::Message(message)
                if matches!(message.body(), Body::PaymentPeriodDetails(_)) =>
            {
                Some(*message)
            }
            _ => None,
        };
        let Some(period) = self.period()? else {
            return if destination.is_none() {
                Ok(rates)
            } else {
                Err(PaykitError::corrupt())
            };
        };
        let request = self
            .request
            .as_ref()
            .ok_or_else(PaykitError::corrupt)?
            .stored(own)?;
        let Body::PaymentRequest(parent) = request.body() else {
            return Err(PaykitError::corrupt());
        };
        let first = parent
            .recurrence
            .as_ref()
            .ok_or_else(PaykitError::corrupt)?
            .first()?;
        if !parent.per_period_endpoints || period == PeriodRef::from(first) {
            return if destination.is_none() {
                Ok(rates)
            } else {
                Err(PaykitError::corrupt())
            };
        }
        let signed = destination.ok_or_else(PaykitError::corrupt)?;
        let Body::PaymentPeriodDetails(details) = signed.body() else {
            return Err(PaykitError::corrupt());
        };
        let endpoint = self.destination.endpoint_id()?;
        if Some(request.hash()) != self.request_hash()?
            || request.sender() != self.payee
            || signed.sender() != self.payee
            || signed.message().refs != [request.hash()]
            || signed.cert().app_id() != self.destination.app_id
            || details.billing_period != period
            || details.check_against(parent).is_err()
            || signed.check_payee_sender(parent).is_err()
            || self.destination.source()? != DestinationSource::Request
            || !crate::destination::period_endpoint_matches(details, &self.destination)
            || matches!(&parent.destination, paykit_lib::bodies::RequestDestination::RequiredApp(app) if *app != self.destination.app_id)
            || parent
                .accepted_payment_endpoint_identifiers
                .as_ref()
                .is_some_and(|ids| !ids.contains(&endpoint))
            || rates
                .as_ref()
                .is_some_and(|source| source.hash() != signed.hash())
        {
            return Err(PaykitError::corrupt());
        }
        Ok(Some(signed))
    }

    /// The originally authorized quote from the kept attempt and verified rate details.
    pub(crate) fn priced_payment(
        &self,
        selected: Option<&StoredMessage>,
    ) -> Result<Option<PricedPayment>> {
        let Some(price) = &self.price else {
            return Ok(None);
        };
        let Some(request_hash) = self.request_hash()? else {
            return Err(PaykitError::corrupt());
        };
        let payload = self.destination.payload()?;
        Ok(Some(PricedPayment {
            request: RequestRef {
                payee: self.payee,
                request_hash,
            },
            billing_period: self.period()?,
            rate_source_hash: selected.map_or(request_hash, StoredMessage::hash),
            app_id: self.destination.app_id,
            endpoint_id: self.destination.endpoint_id()?,
            payload_hash: pubky_dispatch_core::enc::hash(payload.as_str().as_bytes()),
            requested: self.amount.amount()?,
            source: price.source(),
            rate: price.rate()?,
            amount: self.payment_amount.amount()?,
        }))
    }

    pub(crate) fn attempt(&self) -> Result<AttemptId> {
        AttemptId::parse(&self.attempt_id).map_err(|_| PaykitError::corrupt())
    }

    pub(crate) fn request_hash(&self) -> Result<Option<[u8; 32]>> {
        self.request_hash
            .as_deref()
            .map(|h| {
                pubky_dispatch_core::enc::unb64_array::<32>(h).map_err(|_| PaykitError::corrupt())
            })
            .transpose()
    }

    /// The Billing Period paid, read as kept: `None` for a payment of no period.
    pub(crate) fn period(&self) -> Result<Option<PeriodRef>> {
        self.billing_period.map(KeptPeriod::period).transpose()
    }

    /// The start of the Billing Period paid in Unix seconds, as obligation IDs name it
    /// (Paykit wire 1.5); 0 for a one-time request.
    pub(crate) fn period_start_secs(&self) -> Result<u64> {
        Ok(self.period()?.map_or(0, |period| period.start_secs()))
    }

    /// The natural key of the payer's request record of the request paid, which the attempt
    /// is conditioned on and a cancellation stops (Paykit spec 7.2, 8.2): the record the
    /// outcome writes for a one-time request, the request record beside the period record
    /// for a Billing Period. `None` for a payment without a request.
    pub(crate) fn request_record(&self) -> Result<Option<Vec<u8>>> {
        Ok(self
            .request_hash()?
            .map(|hash| natural_key::request_record(&self.payee, &hash)))
    }

    /// The label kept, read as written: one that doesn't read is a corrupt store.
    pub(crate) fn label(&self) -> Result<Option<Label>> {
        self.label
            .as_deref()
            .map(Label::parse)
            .transpose()
            .map_err(|_| PaykitError::corrupt())
    }

    /// Check an entry read back from the store or a backup: every member reads, and they
    /// agree (Paykit spec 7.2). A malformed entry is refused as a corrupt store, never taken
    /// with a member defaulted: a damaged label or destination would send a payment's
    /// evidence where it doesn't belong.
    ///
    /// - the attempt ID, the request hash, the amount, the label and the payment reference
    ///   read; the destination's members read and agree;
    /// - a payment of a request has its payment reference, and its record's natural key is
    ///   the request's, or, for a Billing Period, the period's, which owes no acceptance; a
    ///   payment without a request has neither, nor a period, and owes no acceptance (its
    ///   claim key, blinded, is checked by [`JournalEntry::check_bound`]);
    /// - an acceptance is kept with its plaintext, which reads, and only when owed;
    /// - the method's proof is kept from `RailPaid` on, and before any payment time or
    ///   proof message; a `Finished` entry marked failed by the method holds no proof;
    /// - at most one carrier, which reads, a record as the payee's, and read limits only
    ///   beside a record, never looser than its own; the attempt's proof, when kept, reads;
    /// - an entry that ended its wait before the handoff no longer waits, stands at
    ///   `RailFailed`, `Finished` or `Abandoned`, and holds no proof, no failure by the
    ///   method, no question to the method and no released acceptance;
    /// - a kept request only in a payment of a request, and it reads; an outcome held for
    ///   its record, and a payment made after `failed` was written, only once paid by the
    ///   method.
    ///
    /// No signature is verified here: what the kept messages and the kept record say counts
    /// only once [`JournalEntry::check_restored`] verified them.
    pub(crate) fn check(&self) -> Result<()> {
        let bad = || Err(PaykitError::corrupt());
        self.attempt()?;
        let request_hash = self.request_hash()?;
        self.amount.amount()?;
        self.destination.check()?;
        self.label()?;
        let period = self.period()?;
        // An expiry is the reserving Allowance's, kept only with it.
        if self.allowance.is_none() && self.allowance_expires_at_ms.is_some() {
            return bad();
        }
        if self.offline.is_some()
            && (request_hash.is_some()
                || self.destination.source()? != DestinationSource::Public
                || self.destination.single_use
                || self.transfer_bound.is_none()
                || self.carrier_record.is_none())
        {
            return bad();
        }
        match (&request_hash, &self.payment_reference) {
            (Some(hash), Some(reference)) => {
                PaymentReference::parse(reference).map_err(|_| PaykitError::corrupt())?;
                let natural = match &period {
                    // A subscription is accepted before its periods are paid (Paykit spec
                    // 8.2): no acceptance goes with a period's payment.
                    Some(_) if self.acceptance_owed => return bad(),
                    Some(period) => {
                        natural_key::period_record(&self.payee, hash, period.start_secs())
                    }
                    None => natural_key::request_record(&self.payee, hash),
                };
                if self.natural_key != natural {
                    return bad();
                }
            }
            (None, None) => {
                if self.acceptance_owed
                    || period.is_some()
                    || self.destination.source()? == DestinationSource::Request
                {
                    return bad();
                }
            }
            _ => return bad(),
        }
        if let Some(bytes) = &self.acceptance_plaintext {
            MessagePlaintext::decode(bytes).map_err(|_| PaykitError::corrupt())?;
        }
        // The acceptance and the certificate it was signed under are kept, and cleared,
        // together.
        if self.acceptance_cert.is_some() != self.acceptance_plaintext.is_some() {
            return bad();
        }
        self.staged_identity_confirmed()?;
        self.doubt_confirmed()?;
        if !self.state_holds() {
            return bad();
        }
        // A payment of a request keeps the request, and only such a payment does.
        match (&self.request, request_hash) {
            (Some(kept), Some(_)) => kept.check_shape()?,
            (None, None) => {}
            _ => return bad(),
        }
        // The call amount is the amount asked, but for a payment of a request: one priced by
        // a rate, planned with a transfer bound, to an endpoint of the paid asset that the
        // rate prices; another, the amount asked rounded up, in its asset, to an endpoint of
        // that asset.
        let asked = self.amount.amount()?;
        let paid = self.payment_amount.amount()?;
        if self.price.is_none()
            && paid != asked
            && (request_hash.is_none()
                || paid.asset != asked.asset
                || paid.value < asked.value
                || self.destination.endpoint_id()?.asset_segment() != Some(paid.asset.as_str()))
        {
            return bad();
        }
        if let Some(price) = &self.price {
            let rate = price.rate()?;
            let endpoint_id = self.destination.endpoint_id()?;
            if request_hash.is_none()
                || self.paid_amount()?.as_ref() != Some(&paid)
                || self.transfer_bound.is_none()
                || endpoint_id.asset_segment() != Some(paid.asset.as_str())
                || !matches!(
                    paykit_lib::rate_for_endpoint(std::slice::from_ref(&rate), &endpoint_id),
                    Ok(Some(_))
                )
            {
                return bad();
            }
        }
        match (&self.carrier, &self.carrier_record) {
            (Some(_), Some(_)) => return bad(),
            (Some(_), None) if self.read_limits.is_some() => return bad(),
            (Some(kept), None) => kept.check_shape()?,
            (None, Some(signed)) => {
                // Read, not verified: [`JournalEntry::kept_carrier`] verifies it.
                let record: AppRecordBody = signed.peek().map_err(|_| PaykitError::corrupt())?;
                // Read limits only ever bring the kept record's own sooner (Paykit spec 4).
                if record.identity != self.payee
                    || self
                        .read_limits
                        .is_some_and(|limits| !limits.within(&record))
                {
                    return bad();
                }
            }
            (None, None) => return bad(),
        }
        if let Some(signed) = &self.attempt_proof {
            TransitionProof::peek(signed).map_err(|_| PaykitError::corrupt())?;
        }
        Ok(())
    }

    /// `entry`, read at its attempt's key, bound to `obligation`, the claim its caller looks
    /// the attempt up for: an entry of the attempt on another claim would decide this claim
    /// from another payment's state. A corrupt store, never an absent entry.
    pub(crate) fn on_claim(entry: Option<Self>, obligation: &[u8; 32]) -> Result<Option<Self>> {
        match entry {
            Some(entry) if entry.obligation != *obligation => Err(PaykitError::corrupt()),
            entry => Ok(entry),
        }
    }

    /// [`JournalEntry::check`], and the entry's claim key bound to what it pays, each input
    /// blinded by `blind` with the payer's naming key (Paykit spec 7.1, Paykit wire 1.5): for
    /// a payment of a request, the obligation of the payee, the request and the start of the
    /// Billing Period paid, in Unix seconds, 0 for a one-time request; for a payment without
    /// a request, the obligation of its attempt ID. An entry whose claim key names another
    /// obligation would read and write one claim while its record and proof name another: it
    /// is a corrupt store.
    pub(crate) fn check_bound(&self, blind: impl Fn(&[u8]) -> [u8; 32]) -> Result<()> {
        self.check()?;
        let expected = match self.request_hash()? {
            Some(hash) => request_obligation_blinded(
                &blind(&self.payee),
                &blind(&hash),
                self.period_start_secs()?,
            ),
            None => payment_obligation_blinded(&blind(&self.attempt()?.to_bytes())),
        };
        if self.obligation != expected {
            return Err(PaykitError::corrupt());
        }
        Ok(())
    }

    /// The entry as a restore takes it (Paykit spec 7.2), before anything is written:
    /// [`JournalEntry::check_bound`], and every message the entry keeps verified again for
    /// `own`, as its later use verifies it, so a restore never installs what that use would
    /// refuse.
    ///
    /// - The request another party signed: its certificate, signature and recipient, its
    ///   sender the payee, its hash the request hash the entry pays, a `payment_request`,
    ///   and its amount, payment reference and label the entry's.
    /// - The Billing Period paid: for a recurring request, one of the request's own Billing
    ///   Periods, its start and end as the request's recurrence computes them, and the
    ///   entry's deadline that period's attempt deadline; a one-time request's entry names
    ///   no period.
    /// - The destination's carrier: the list message or app record, verified again.
    /// - The acceptance this app signed: read as its own message to the payee, under the
    ///   certificate it was signed under ([`JournalEntry::acceptance_message`]), an
    ///   acceptance of that request with the `msg_id` the entry keeps.
    ///
    /// A corrupt store for any mismatch.
    pub(crate) fn check_restored(
        &self,
        own: &[u8; 32],
        own_cert: &AppCert,
        blind: impl Fn(&[u8]) -> [u8; 32],
    ) -> Result<()> {
        self.check_bound(blind)?;
        let corrupt = || Err(PaykitError::corrupt());
        let request_hash = self.request_hash()?;
        if let Some(kept) = &self.request {
            let Some(hash) = request_hash else {
                return corrupt();
            };
            let request = kept.stored(own)?;
            let Body::PaymentRequest(body) = request.body() else {
                return corrupt();
            };
            let reference = self
                .payment_reference
                .as_deref()
                .map(PaymentReference::parse)
                .transpose()
                .map_err(|_| PaykitError::corrupt())?;
            if request.hash() != hash
                || request.sender() != self.payee
                || reference.as_ref() != Some(&body.payment_reference)
                || self.amount.amount()? != body.amount
                || self.label()? != body.label
            {
                return corrupt();
            }
            // A payment of a recurring request pays one of its Billing Periods, the attempt
            // carrying that period's deadline; a payment of a one-time request pays none
            // (Paykit spec 7.1, 8.2; Paykit wire 4.4).
            match self.period()? {
                Some(period) => {
                    let Ok(billing) = body.named_period(&period) else {
                        return corrupt();
                    };
                    let deadline = body
                        .attempt_deadline(Some(&billing))
                        .map_err(|_| PaykitError::corrupt())?;
                    if self.deadline != deadline {
                        return corrupt();
                    }
                }
                None if body.is_recurring() => return corrupt(),
                None => {}
            }
            // The signed conversion terms determine whether a rate is required; omitting
            // a kept price cannot turn a priced endpoint into an unpriced one (Paykit spec 7.2).
            let endpoint_id = self.destination.endpoint_id()?;
            match (&body.conversion, &self.price) {
                (_, None) if self.transfer_bound.is_none() => {}
                (Some(Conversion::Fixed(rates)), price) => {
                    let Ok(expected) = paykit_lib::rate_for_endpoint(rates, &endpoint_id) else {
                        return corrupt();
                    };
                    match (expected, price) {
                        (Some(expected), Some(price))
                            if matches!(price.source, KeptRateSource::Request)
                                && price.rate()? == *expected => {}
                        (None, None)
                            if endpoint_id.asset_segment() == Some(body.amount.asset.as_str()) => {}
                        _ => return corrupt(),
                    }
                }
                (None, None) => {}
                (Some(Conversion::PerPeriod), Some(price))
                    if matches!(price.source, KeptRateSource::PeriodDetails { .. }) => {}
                (Some(Conversion::PerPeriod), None)
                    if endpoint_id.asset_segment() == Some(body.amount.asset.as_str()) => {}
                _ => return corrupt(),
            }
        }
        self.selected_period_details(own)?;
        if let Some(acceptance) = self
            .acceptance_message(own, own_cert)
            .map_err(|_| PaykitError::corrupt())?
        {
            let Some(hash) = request_hash else {
                return corrupt();
            };
            if !matches!(acceptance.body(), Body::PaymentRequestAcceptance(_))
                || acceptance.message().refs != [hash]
                || self.acceptance_msg_id.as_deref() != Some(acceptance.message().msg_id.as_str())
            {
                return corrupt();
            }
        }
        Ok(())
    }

    /// The acceptance this app signed, as its own message to the payee, under the certificate
    /// it was signed under ([`JournalEntry::acceptance_cert`]); `current` is this app's
    /// certificate now, whose App ID the acceptance must carry. It is read as any reader reads
    /// a stored message
    /// ([`StoredMessage::new`], Paykit wire 5.2: the certificate verified for this identity,
    /// its App ID the plaintext's, the signature, and the sender's scopes); a kept
    /// certificate must also be this app's own. So a later renewal, revocation of a scope or
    /// key-preserving change never refuses an acceptance its certificate authorized, and one
    /// no certificate of this app authorized is still refused. `None` when the entry keeps
    /// no acceptance.
    pub(crate) fn acceptance_message(
        &self,
        own: &[u8; 32],
        current: &AppCert,
    ) -> Result<Option<StoredMessage>> {
        let Some(bytes) = &self.acceptance_plaintext else {
            return Ok(None);
        };
        let plaintext = MessagePlaintext::decode(bytes).map_err(|_| PaykitError::corrupt())?;
        let cert = self
            .acceptance_cert
            .as_ref()
            .ok_or_else(PaykitError::corrupt)?;
        let stored = StoredMessage::new(*own, cert, plaintext, None, &self.payee)?;
        // Not another own app's acceptance: the plaintext names the certificate's App ID,
        // which must be this app's.
        if stored.message().from.app_id != current.app_id() {
            return Err(PaykitError::corrupt());
        }
        Ok(Some(stored))
    }

    /// Keep the destination's carrier in the entry.
    pub(crate) fn keep_carrier(&mut self, carrier: &Carrier) {
        match carrier {
            Carrier::Message(message) => self.carrier = Some(KeptMessage::of(message)),
            Carrier::Record(record) => self.carrier_record = Some(record.signed().clone()),
        }
    }

    /// The destination's carrier, verified again for `own`. An entry that keeps none is a
    /// corrupt store ([`JournalEntry::check`] refuses it).
    pub(crate) fn kept_carrier(&self, own: &[u8; 32]) -> Result<Carrier> {
        if let Some(kept) = &self.carrier {
            return Ok(Carrier::Message(Box::new(kept.stored(own)?)));
        }
        match &self.carrier_record {
            Some(signed) => AppRecord::verify(signed, &self.payee)
                .map(|record| Carrier::Record(Box::new(record)))
                .map_err(|_| PaykitError::corrupt()),
            None => Err(PaykitError::corrupt()),
        }
    }

    /// Whether the entry still has work: not finished, not abandoned.
    pub(crate) fn open(&self) -> bool {
        !matches!(
            self.stage,
            Stage::AcceptanceOwed | Stage::Finished | Stage::Abandoned
        )
    }

    /// Whether the payment is over with nothing left to ask or take, read through the method's
    /// word: abandoned, or finished with the method's proof and not asked about
    /// ([`JournalEntry::ask_method`], [`JournalEntry::failed_by_method`]).
    pub(crate) fn settled(&self) -> bool {
        match self.stage {
            Stage::Abandoned => true,
            Stage::Finished => {
                self.rail_proof.is_some() && !self.ask_method && !self.failed_by_method
            }
            _ => false,
        }
    }

    /// Whether this entry alone shows its obligation paid, whatever the claim shows (Paykit spec
    /// 7.1, No new attempt once paid; 7.2, "What a restore loses"): the user or the payee's
    /// receipt told that a handoff no claim shows was paid, or the entry holds the method's
    /// proof. Its outcome may have settled no claim, as after a provider loss where this app
    /// held none to take to the new service, so the entry counts by itself once finished, and
    /// a restored one also while its outcome is still to be written. One of this installation
    /// whose outcome is still to be written is its payment in progress.
    pub(crate) fn shows_paid(&self) -> bool {
        self.user_paid || self.rail_proof.is_some() && (self.restored || !self.open())
    }

    /// Whether the entry is an active payment that blocks another attempt. A definitive
    /// failure stays open only for outcome follow-up (Paykit spec 7.2).
    pub(crate) fn payment_in_progress(&self) -> bool {
        self.open() && self.stage != Stage::RailFailed && self.rail_proof.is_none()
    }

    /// Whether a restore left this entry's payment in doubt (Paykit spec 7.2, "What a restore
    /// loses"): restored while still in progress. One whose failure the method reported before
    /// the backup only has its outcome to write.
    pub(crate) fn left_in_doubt_by_restore(&self) -> bool {
        self.restored && self.payment_in_progress()
    }

    /// Whether the payment method's call may have been made for this entry ([`handed_off`]).
    pub(crate) fn may_have_handed_off(&self) -> bool {
        handed_off(self.stage, self.restored)
    }

    /// Whether this entry's attempt is past its wait before the handoff, so a payment the
    /// method shows running for it may be its handoff: not ended unfunded, refused before the
    /// call or never dispatched, and handed off or ended after a stage that may have handed it
    /// off. A staged attempt a host's funding record lists is none of them (Paykit spec 7.2
    /// step 1, "Waiting before the handoff"), unless a restore brought it back: the
    /// installation the backup is of may have handed it off since (Paykit spec 7.2, "What a
    /// restore loses").
    pub(crate) fn past_staging(&self) -> bool {
        let before_handoff =
            matches!(self.stage, Stage::Recorded | Stage::Attempted) && !self.restored;
        !(self.ended_unfunded
            || self.failed_before_call
            || self.never_dispatched
            || before_handoff
            || self.stage == Stage::Abandoned)
    }

    /// Whether this copy, the one of the installation a restore in place replaces, stands over
    /// `backup`, the backup's copy of the same attempt (Paykit spec 7.2, "What a restore
    /// loses"). Both are read through the method's word of both sides, so a proof or a
    /// failure it gave is in each already. What is left is an end only this copy holds:
    ///
    /// - that the payment was made with no claim to show it (`user_paid`), told by the user or
    ///   the payee's receipt, unless the backup alone records that the attempt's proof went:
    ///   it adds nothing to that then, and no second proof is signed;
    /// - over a backup that shows the attempt in progress, how the user resolved it, or that
    ///   no payment was started for it, which only the installation that made it writes.
    ///
    /// No other end is sure, such as one read from the claim: the backup's copy stays, in
    /// doubt, and the claim is read again. Nor does an end stand over a copy that contradicts
    /// it: one that may have been handed off, where this one says no payment was started; or
    /// one a restore brought back, where this one never was, since an entry stays marked
    /// restored, so the backup is another store's and may be the later one.
    pub(crate) fn stands_over(&self, backup: &Self) -> bool {
        if self.user_paid && !backup.user_paid {
            return backup.proof_msg_id.is_none() || self.proof_msg_id.is_some();
        }
        if self.payment_in_progress() || !backup.payment_in_progress() {
            return false;
        }
        if self.no_payment_started() || self.stage == Stage::Abandoned {
            return !backup.may_have_handed_off();
        }
        self.user_resolved.is_some() && (self.restored || !backup.restored)
    }

    /// Whether the entry is known to have ended with no payment started: it ended its wait
    /// before the handoff, this app ended it before the payment method's call, or the method
    /// refused its first call, and nothing the method said or proved since tells otherwise
    /// (Paykit spec 7.2).
    pub(crate) fn no_payment_started(&self) -> bool {
        (self.ended_unfunded || self.failed_before_call || self.never_dispatched)
            && self.rail_proof.is_none()
            && !self.failed_by_method
    }

    /// Whether this is an offline payment whose recording at the Dispatch still waits for the
    /// method's proof of it, and that this app is known never to have submitted (Paykit spec
    /// 8.4, Late recording): then nothing else may create its payer record meanwhile, as one
    /// found there stops the recording. A restore can hide a recording submitted since the
    /// backup, unless the installation went on uninterrupted ([`OfflineRecording`]).
    pub(crate) fn awaits_first_recording(&self) -> bool {
        match self.offline {
            Some(OfflineRecording::AwaitingRecording) => !self.restored,
            Some(OfflineRecording::AwaitingRecordingUninterrupted) => true,
            Some(OfflineRecording::Applied) | None => false,
        }
    }

    /// Whether this app knows that no payment started for this attempt: it stands before its
    /// handoff or was given up there, or it ended with none ([`JournalEntry::no_payment_started`]).
    /// A restored entry before its handoff doesn't tell: the installation the backup is of may
    /// have handed it off since ([`handed_off`]).
    pub(crate) fn never_started(&self) -> bool {
        let before_handoff = matches!(
            self.stage,
            Stage::Recorded | Stage::Attempted | Stage::Abandoned
        );
        before_handoff && !self.restored || self.no_payment_started()
    }

    /// The request's acceptance is this entry's to send and place: owed, queued or not yet
    /// (Paykit spec 7.2 step 2). Placing a released one again is a no-op.
    pub(crate) fn may_place_acceptance(&self) -> Result<bool> {
        Ok(self.acceptance_owed && self.request_hash()?.is_some())
    }

    /// Whether the entry owes an acceptance it hasn't released yet: a one-time request's,
    /// for a payment made.
    pub(crate) fn owes_acceptance(&self) -> Result<bool> {
        Ok(self.acceptance_owed && !self.acceptance_released && self.request_hash()?.is_some())
    }
}

/// A payment in the journal, as the host sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PaymentView {
    /// The attempt ID, the payment method's idempotency key.
    pub attempt_id: AttemptId,
    /// The claim key of the obligation paid.
    pub obligation: [u8; 32],
    /// The payee.
    pub payee: [u8; 32],
    /// The request paid, `None` for a payment without one.
    pub request_hash: Option<[u8; 32]>,
    /// The Billing Period paid, for a recurring request (Paykit spec 8.2); `None` for a
    /// one-time request and a payment without one.
    pub billing_period: Option<paykit_lib::periods::PeriodRef>,
    /// The record key of the Allowance this payment was made under
    /// ([`crate::AllowanceView::record`]), so the host shows it as automatic; `None` for a
    /// payment the user or the host's own policy started.
    pub allowance: Option<[u8; 32]>,
    /// The amount.
    pub amount: PaymentAmount,
    /// The identifier paid.
    pub endpoint_id: PaymentEndpointIdentifier,
    /// Where it stands.
    pub stage: Stage,
    /// Whether this verified attempt is waiting on a staged provider commit before funding
    /// handoff ([`crate::Paykit::fund_staged_attempt`] / [`crate::Paykit::fail_staged_attempt`]).
    pub commit_pending: bool,
    /// The entry came back from a backup.
    pub restored: bool,
    /// Whether the payment method reported this payment made: the journal holds its proof.
    /// At `Finished` it tells a payment made, its outcome written, from one written failed.
    /// After a resume returned a wallet-wide stop, it is how the host learns of a payment made
    /// in that call, as the call's error carries no outcome (Paykit spec 7.2).
    pub paid_by_method: bool,
    /// The proof the payment method gave of this payment, for one it reported made: an entry a
    /// restore brought back has it too. Only the method can read it.
    pub proof: Option<ShownProof>,
    /// The payment ended with no payment started: its wait on a staged commit ended before
    /// the handoff, or the method refused the call. A host that funds a swap records the swap
    /// unfunded on it (Paykit spec 7.2, "Waiting before the handoff").
    pub never_started: bool,
    /// Paid by the method, its outcome waits: the payer's activity record holds a value that
    /// doesn't read, so `done` and the proof aren't written, and the attempt stays open
    /// (Paykit spec 7.2 step 3). It settles once the record reads again, at
    /// [`crate::Paykit::resume_payments`], or when the user has the record written again
    /// with [`crate::Paykit::repair_activity_record`].
    pub record_held: bool,
    /// The exact transferred amount bound before handoff, excluding fees. `None` when
    /// the method could not quantify the selected transfer or a reconcile rebuilt the entry.
    /// The requested amount is never substituted for missing evidence.
    pub paid: Option<PaymentAmount>,
    /// The rate used for a payment priced by a rate; `None` for another payment.
    pub rate: Option<Rate>,
    /// The payee's receipt of this attempt the payer's activity record holds, if any
    /// (Paykit wire 4.11), as this app's copy shows it: for display. While the records
    /// aren't listed, after a restore or a certificate that reads more, the copy may lack a
    /// receipt the Dispatch holds; [`crate::Paykit::receipts`] is refused as not now
    /// meanwhile.
    pub receipt: Option<crate::ReceivedReceipt>,
}

impl JournalEntry {
    pub(crate) fn view(&self) -> Result<PaymentView> {
        Ok(PaymentView {
            attempt_id: self.attempt()?,
            obligation: self.obligation,
            payee: self.payee,
            request_hash: self.request_hash()?,
            billing_period: self.period()?,
            allowance: None,
            amount: self.amount.amount()?,
            paid: self.paid_amount()?,
            rate: self.price.as_ref().map(KeptPrice::rate).transpose()?,
            endpoint_id: self.destination.endpoint_id()?,
            stage: self.stage,
            commit_pending: self.commit_pending,
            restored: self.restored,
            paid_by_method: self.rail_proof.is_some(),
            proof: self.rail_proof.clone().map(ShownProof::new),
            never_started: self.ended_unfunded || self.failed_before_call,
            record_held: self.record_held,
            receipt: None,
        })
    }
}

/// Whether the payment method's call may have been made, as the acceptance's release reads
/// it (Paykit spec 7.2 step 2): at `Paying`, journaled just before the call, or for a
/// restored entry not yet past it, whose handoff the backup can't tell. Before `Paying` the
/// call is known not made; at `RailPaid` the method's history spoke (its paid branch releases
/// the acceptance), and at `RailFailed` it reported a definitive failure, so a later user's
/// `done` releases none.
pub(crate) fn handed_off(stage: Stage, restored: bool) -> bool {
    match stage {
        Stage::Paying => true,
        Stage::Recorded | Stage::Attempted => restored,
        Stage::RailPaid
        | Stage::RailFailed
        | Stage::AcceptanceOwed
        | Stage::Finished
        | Stage::Abandoned => false,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An entry paying the request `hash` of `payee`, as a payment journals it.
    pub(crate) fn paying(payee: [u8; 32], hash: [u8; 32]) -> JournalEntry {
        JournalEntry {
            payee,
            request_hash: Some(pubky_dispatch_core::enc::b64(&hash)),
            ..an_entry(Stage::Paying)
        }
    }

    /// An entry at `stage`, as a payment journals it, holding nothing the method said.
    fn an_entry(stage: Stage) -> JournalEntry {
        let amount = PaymentAmount {
            value: Decimal::new("1").unwrap(),
            asset: Asset::new("btc").unwrap(),
        };
        JournalEntry {
            user_started: true,
            allowance: None,
            attempt_id: paykit_lib::AttemptId::from_bytes([7; 16]).to_text(),
            obligation: [1; 32],
            payee: [2; 32],
            request_hash: None,
            natural_key: Vec::new(),
            amount: KeptAmount::of(&amount),
            payment_amount: KeptAmount::of(&amount),
            destination: Destination::new(
                [1; 16],
                &PaymentEndpointIdentifier::new("onchain").unwrap(),
                &PaymentEndpointPayload::new("payload").unwrap(),
                DestinationSource::Request,
                None,
                false,
            ),
            deadline: None,
            stage,
            step: None,
            label: None,
            payment_reference: None,
            acceptance_owed: false,
            acceptance_msg_id: None,
            acceptance_plaintext: None,
            acceptance_cert: None,
            acceptance_released: false,
            acceptance_withdrawn: false,
            rail_proof: None,
            paid_at_ms: None,
            proof_msg_id: None,
            offline: None,
            commit_pending: false,
            staged_blocked_confirmed: false,
            staged_unconfirmed_identity: None,
            staged_doubt_confirmed: Vec::new(),
            ended_unfunded: false,
            history_vouched: false,
            restored: false,
            journaled_at_ms: 0,
            allowance_expires_at_ms: None,
            carrier: None,
            carrier_record: None,
            read_limits: None,
            attempt_proof: None,
            failed_by_method: false,
            ask_method: false,
            never_dispatched: false,
            user_paid: false,
            request: None,
            record_held: false,
            record_not_here: false,
            transfer_bound: None,
            price: None,
            failed_on_claim: false,
            failed_before_call: false,
            user_resolved: None,
            billing_period: None,
        }
    }

    /// A named change to an entry.
    type Change = (&'static str, fn(&mut JournalEntry));

    /// An entry that ended its wait before the handoff, as `end_wait_unfunded` leaves it.
    fn ended_unfunded() -> JournalEntry {
        let mut entry = an_entry(Stage::RailFailed);
        entry.ended_unfunded = true;
        entry.failed_before_call = true;
        entry
    }

    #[test]
    fn test_journal_ended_unfunded_holds_only_as_its_writers_leave_it() {
        // Each refused combination on its own (Paykit spec 7.2, "Waiting before the
        // handoff").
        let refused: [Change; 10] = [
            ("still waiting", |e| {
                e.stage = Stage::Attempted;
                e.failed_before_call = false;
                e.commit_pending = true;
            }),
            ("waiting flag at an end", |e| e.commit_pending = true),
            ("recorded", |e| e.stage = Stage::Recorded),
            ("attempted", |e| e.stage = Stage::Attempted),
            ("paying", |e| e.stage = Stage::Paying),
            ("paid by the method", |e| e.stage = Stage::RailPaid),
            ("acceptance owed", |e| e.stage = Stage::AcceptanceOwed),
            ("asks the method", |e| {
                e.stage = Stage::Finished;
                e.failed_before_call = false;
                e.ask_method = true;
            }),
            ("acceptance released", |e| e.acceptance_released = true),
            ("failed by the method", |e| {
                e.failed_before_call = false;
                e.failed_by_method = true;
            }),
        ];
        for (case, change) in refused {
            let mut entry = ended_unfunded();
            change(&mut entry);
            assert!(!entry.ended_unfunded_holds(), "{case}");
            entry.ended_unfunded = false;
            assert!(entry.ended_unfunded_holds(), "{case}");
        }
        let mut proof = ended_unfunded();
        proof.stage = Stage::Finished;
        proof.rail_proof = Some(Map::new());
        assert!(!proof.ended_unfunded_holds());
        // Each legal combination.
        let legal: [Change; 6] = [
            ("written failed", |_| {}),
            ("reported", |e| e.stage = Stage::Finished),
            ("abandoned", |e| {
                e.stage = Stage::Abandoned;
                e.failed_before_call = false;
            }),
            ("found ended on its claim", |e| {
                e.stage = Stage::Finished;
                e.failed_before_call = false;
            }),
            ("resolved by the user", |e| {
                e.stage = Stage::Finished;
                e.user_resolved = Some(UserResolution::Failed);
            }),
            ("restored from a backup taken after", |e| {
                e.stage = Stage::Finished;
                e.restored = true;
            }),
        ];
        for (case, change) in legal {
            let mut entry = ended_unfunded();
            change(&mut entry);
            assert!(entry.ended_unfunded_holds(), "{case}");
        }
    }

    #[test]
    fn test_journal_facts_of_a_call_clear_ended_unfunded() {
        // The method's word that the attempt reached it outweighs the mark that it ended
        // before its call: the entry read holds the method's word (Paykit spec 7.2).
        let attempt = ended_unfunded().attempt().unwrap();
        let mut facts = AttemptFacts::of(&attempt);
        facts.method_failed = true;
        let entry = ended_unfunded().with_facts(Some(&facts)).unwrap();
        assert!(!entry.ended_unfunded);
        assert!(entry.ended_unfunded_holds());
        assert!(
            ended_unfunded()
                .with_facts(Some(&AttemptFacts::of(&attempt)))
                .unwrap()
                .ended_unfunded
        );
    }

    #[test]
    fn test_journal_installations_end_stands_only_where_it_is_sure() {
        // What the installation's copy says, and whether it stands over a backup's copy at
        // each stage, made there or restored there (Paykit spec 7.2, "What a restore loses").
        let ended: [Change; 8] = [
            ("wait ended", |e| {
                e.ended_unfunded = true;
                e.failed_before_call = true;
            }),
            ("call refused", |e| e.failed_before_call = true),
            ("abandoned", |e| e.stage = Stage::Abandoned),
            ("user failed", |e| {
                e.user_resolved = Some(UserResolution::Failed);
            }),
            ("user unknown, asked again", |e| {
                e.user_resolved = Some(UserResolution::Unknown);
                e.ask_method = true;
            }),
            ("seen on the claim", |_| {}),
            ("seen on the claim, asked again", |e| e.ask_method = true),
            ("still running", |e| e.stage = Stage::Paying),
        ];
        for (case, change) in ended {
            let mut here = an_entry(Stage::Finished);
            change(&mut here);
            for stage in [Stage::Recorded, Stage::Attempted, Stage::Paying] {
                for restored in [false, true] {
                    let mut backup = an_entry(stage);
                    backup.restored = restored;
                    let expected = match case {
                        "wait ended" | "call refused" | "abandoned" => {
                            !restored && stage != Stage::Paying
                        }
                        "user failed" | "user unknown, asked again" => !restored,
                        _ => false,
                    };
                    assert_eq!(
                        here.stands_over(&backup),
                        expected,
                        "{case}: {stage:?} {restored}"
                    );
                    // The user's word in a restored copy stands over a restored one too.
                    let mut again = here.clone();
                    again.restored = true;
                    assert_eq!(
                        again.stands_over(&backup),
                        expected || again.user_resolved.is_some(),
                        "{case}: {stage:?} {restored}"
                    );
                }
            }
            // A backup whose copy is over keeps it.
            for stage in [Stage::RailFailed, Stage::Finished, Stage::Abandoned] {
                assert!(!here.stands_over(&an_entry(stage)), "{case}: {stage:?}");
            }
        }
    }

    #[test]
    fn test_journal_users_done_stands_unless_the_backup_alone_records_the_proof_sent() {
        let mut here = an_entry(Stage::Finished);
        here.restored = true;
        here.user_paid = true;
        for stage in [Stage::Paying, Stage::Finished] {
            assert!(here.stands_over(&an_entry(stage)));
        }
        let mut sent = an_entry(Stage::Finished);
        sent.rail_proof = Some(Map::new());
        sent.proof_msg_id = Some("sent".into());
        assert!(!here.stands_over(&sent));
        here.rail_proof = Some(Map::new());
        here.proof_msg_id = Some("sent".into());
        assert!(here.stands_over(&sent));
        sent.user_paid = true;
        assert!(!here.stands_over(&sent));
    }

    #[test]
    fn test_journal_entry_without_ask_method_does_not_read() {
        // Always written, so an entry without it is not of this format, and is refused
        // where it is read rather than read as "not asked".
        let written = serde_json::to_value(an_entry(Stage::Finished)).unwrap();
        assert!(serde_json::from_value::<JournalEntry>(written.clone()).is_ok());
        let mut without = written;
        without
            .as_object_mut()
            .unwrap()
            .remove("ask_method")
            .unwrap();
        assert!(serde_json::from_value::<JournalEntry>(without).is_err());
    }

    #[test]
    fn test_journal_facts_outlast_every_older_copy_of_an_entry() {
        // Any copy of an entry a kept batch may write back, whatever the call that wrote it
        // knew, is read through what the method said, kept apart from every batch: no copy
        // takes that word back, and nothing has to put it back after a write.
        let attempt = paykit_lib::AttemptId::from_bytes([7; 16]);
        let none = AttemptFacts::of(&attempt);
        let proof: Map<String, Value> = serde_json::from_str(r#"{"ref":"a"}"#).unwrap();
        let paid = AttemptFacts {
            proof: Some(proof.clone()),
            paid_at_ms: Some(5),
            ..none.clone()
        };
        // A proof the history pass journaled, then a copy from before it written back by a
        // replayed batch, or after a crash by the restart's flush: the proof stands, and the
        // entry is open again to write its outcome.
        for older in [
            Stage::Attempted,
            Stage::Paying,
            Stage::RailFailed,
            Stage::Finished,
        ] {
            let mut copy = an_entry(older);
            copy.step = Some(4);
            copy.failed_by_method = true;
            copy.never_dispatched = true;
            copy.failed_before_call = older == Stage::Finished;
            copy.user_resolved = (older == Stage::Finished).then_some(UserResolution::Failed);
            let read = copy.with_facts(Some(&paid)).unwrap();
            assert_eq!(read.rail_proof.as_ref(), Some(&proof), "{older:?}");
            assert_eq!(read.paid_at_ms, Some(5));
            assert_eq!(read.stage, Stage::RailPaid, "{older:?}");
            // Its outcome built again on what the claim and the record show now.
            assert_eq!(read.step, None, "{older:?}");
            assert!(!read.failed_by_method && !read.never_dispatched && !read.failed_before_call);
        }
        // The record alone says whether the proof is still to deliver. Its message not
        // recorded: owed, so even a finished copy reads at RailPaid and the resume delivers
        // it. Its message recorded: delivered with its outcome, so a finished copy stays
        // finished, with that message, and no second proof is signed.
        let delivered = AttemptFacts {
            proof_msg_id: Some("sent".into()),
            ..paid.clone()
        };
        let mut finished = an_entry(Stage::Finished);
        finished.user_resolved = Some(UserResolution::Failed);
        let owed = finished.clone().with_facts(Some(&paid)).unwrap();
        assert_eq!(
            (owed.stage, owed.proof_msg_id.as_deref()),
            (Stage::RailPaid, None)
        );
        let done = finished.with_facts(Some(&delivered)).unwrap();
        assert_eq!(
            (done.stage, done.proof_msg_id.as_deref()),
            (Stage::Finished, Some("sent"))
        );
        // A copy holding its own proof from before its outcome was written, which the record
        // says sent that proof: finished, nothing held for it, the message kept.
        let mut unwritten = an_entry(Stage::RailPaid);
        unwritten.rail_proof = Some(proof.clone());
        unwritten.paid_at_ms = Some(5);
        unwritten.record_held = true;
        unwritten.step = Some(4);
        let read = unwritten.with_facts(Some(&delivered)).unwrap();
        assert_eq!(
            (
                read.stage,
                read.proof_msg_id.as_deref(),
                read.record_held,
                read.step
            ),
            (Stage::Finished, Some("sent"), false, None)
        );
        // Compatible missing metadata on the entry is filled from the facts without conflict,
        // and metadata present only on the entry is kept when the facts lack it.
        let mut no_time = an_entry(Stage::Finished);
        no_time.rail_proof = Some(proof.clone());
        no_time.paid_at_ms = None;
        no_time.proof_msg_id = None;
        let filled = no_time.with_facts(Some(&delivered)).unwrap();
        assert_eq!(filled.paid_at_ms, Some(5));
        assert_eq!(filled.proof_msg_id.as_deref(), Some("sent"));
        let bare_facts = AttemptFacts {
            proof: Some(proof.clone()),
            paid_at_ms: None,
            proof_msg_id: None,
            ..none.clone()
        };
        let kept = filled.with_facts(Some(&bare_facts)).unwrap();
        assert_eq!(kept.paid_at_ms, Some(5));
        assert_eq!(kept.proof_msg_id.as_deref(), Some("sent"));
        // A proof learned while the claim showed the attempt `failed`: every copy from before
        // the proof waits for the receipt as the learning copy did, and a copy holding the
        // proof keeps its own flag, which the receipt clears.
        let on_failed_claim = AttemptFacts {
            failed_on_claim: true,
            ..paid.clone()
        };
        for older in [
            Stage::Attempted,
            Stage::Paying,
            Stage::RailFailed,
            Stage::Finished,
        ] {
            let read = an_entry(older).with_facts(Some(&on_failed_claim)).unwrap();
            assert!(read.failed_on_claim, "{older:?}");
            let without = an_entry(older).with_facts(Some(&paid)).unwrap();
            assert!(!without.failed_on_claim, "{older:?}");
        }
        let mut received = an_entry(Stage::Finished);
        received.rail_proof = Some(proof.clone());
        received.paid_at_ms = Some(5);
        received.proof_msg_id = Some("sent".into());
        assert!(
            !received
                .with_facts(Some(&AttemptFacts {
                    proof_msg_id: Some("sent".into()),
                    ..on_failed_claim.clone()
                }))
                .unwrap()
                .failed_on_claim
        );
        // The user's `done` off the claim stays beside a proof laid over it.
        let mut paid_off_claim = an_entry(Stage::Finished);
        paid_off_claim.user_paid = true;
        paid_off_claim.user_resolved = Some(UserResolution::Done);
        assert!(paid_off_claim.with_facts(Some(&paid)).unwrap().user_paid);
        // A proof the recheck found after the method's failure was written: the same, from
        // the one place every read goes through, wherever in the call it was learned.
        let found = AttemptFacts {
            method_failed: true,
            ..paid.clone()
        };
        let mut failed = an_entry(Stage::Finished);
        failed.failed_by_method = true;
        let read = failed.with_facts(Some(&found)).unwrap();
        assert_eq!(read.rail_proof.as_ref(), Some(&proof));
        assert!(!read.failed_by_method);
        // The method's failure laid over a copy holding the user's `done` or `unknown` on
        // the claim keeps the user's word: the overlay never writes it.
        let asking = AttemptFacts {
            method_failed: true,
            ask_again: true,
            ..none.clone()
        };
        for resolution in [UserResolution::Done, UserResolution::Unknown] {
            let mut resolved = an_entry(Stage::Finished);
            resolved.user_resolved = Some(resolution);
            let read = resolved.with_facts(Some(&asking)).unwrap();
            assert_eq!(read.user_resolved, Some(resolution));
            assert!(read.failed_by_method);
        }
        // The recheck stopped asking once the history expired: a copy from before, still
        // asking, is read as the recheck left it, and one from before the method's word is
        // read as asking while the recheck still does.
        let past = AttemptFacts {
            ask_again: false,
            ..asking.clone()
        };
        let mut stale = an_entry(Stage::Finished);
        stale.failed_by_method = true;
        assert!(!stale.with_facts(Some(&past)).unwrap().failed_by_method);
        let mut before_the_word = an_entry(Stage::Paying);
        before_the_word.never_dispatched = true;
        let read = before_the_word.with_facts(Some(&asking)).unwrap();
        assert!(read.failed_by_method && !read.never_dispatched);
        // And stands where the method's failure is written, as its writers leave it.
        assert_eq!(read.stage, Stage::RailFailed);
        for older in [Stage::Recorded, Stage::Attempted, Stage::Paying] {
            for facts in [&asking, &past] {
                let read = an_entry(older).with_facts(Some(facts)).unwrap();
                assert_eq!(read.stage, Stage::RailFailed, "{older:?}");
                assert!(members_hold(&EntryMembers {
                    stage: Some(read.stage),
                    failed_by_method: read.failed_by_method,
                    ..EntryMembers::default()
                }));
            }
        }
        // An entry nothing was learned of reads as it was written.
        let mut plain = an_entry(Stage::Paying);
        plain.failed_by_method = true;
        assert!(plain.with_facts(None).unwrap().failed_by_method);
    }

    #[test]
    fn test_journal_with_facts_rejects_disagreement_on_immutable_values() {
        let attempt = paykit_lib::AttemptId::from_bytes([7; 16]);
        let none = AttemptFacts::of(&attempt);
        let proof_a: Map<String, Value> = serde_json::from_str(r#"{"ref":"a"}"#).unwrap();
        let proof_b: Map<String, Value> = serde_json::from_str(r#"{"ref":"b"}"#).unwrap();

        let mut base = an_entry(Stage::Finished);
        base.rail_proof = Some(proof_a.clone());
        base.paid_at_ms = Some(5);
        base.proof_msg_id = Some("sent".into());

        // Different proof, different payment time, different proof_msg_id, different attempt,
        // or malformed facts are all refused as a corrupt store.
        for (what, facts) in [
            (
                "different proof",
                AttemptFacts {
                    proof: Some(proof_b),
                    paid_at_ms: Some(5),
                    proof_msg_id: Some("sent".into()),
                    ..none.clone()
                },
            ),
            (
                "different paid_at_ms",
                AttemptFacts {
                    proof: Some(proof_a.clone()),
                    paid_at_ms: Some(9),
                    proof_msg_id: Some("sent".into()),
                    ..none.clone()
                },
            ),
            (
                "different attempt",
                AttemptFacts {
                    proof: Some(proof_a.clone()),
                    paid_at_ms: Some(5),
                    proof_msg_id: Some("sent".into()),
                    ..AttemptFacts::of(&paykit_lib::AttemptId::from_bytes([8; 16]))
                },
            ),
            (
                "malformed facts",
                AttemptFacts {
                    paid_at_ms: Some(5),
                    ..none.clone()
                },
            ),
        ] {
            let err = base.clone().with_facts(Some(&facts)).unwrap_err();
            assert!(
                err.is_corrupt_state(),
                "{what}: expected corrupt store, got {err:?}"
            );
        }
        // When proof and paid_at_ms agree, a differing `proof_msg_id` (an installation's own
        // send record) is accepted, taking `facts.proof_msg_id` when present and keeping the
        // entry's when `facts.proof_msg_id` is absent.
        let other_msg = AttemptFacts {
            proof: Some(proof_a.clone()),
            paid_at_ms: Some(5),
            proof_msg_id: Some("other".into()),
            ..none.clone()
        };
        let overlaid = base.clone().with_facts(Some(&other_msg)).unwrap();
        assert_eq!(overlaid.proof_msg_id.as_deref(), Some("other"));
        let no_msg = AttemptFacts {
            proof: Some(proof_a),
            paid_at_ms: Some(5),
            proof_msg_id: None,
            ..none
        };
        let kept = base.with_facts(Some(&no_msg)).unwrap();
        assert_eq!(kept.proof_msg_id.as_deref(), Some("sent"));
    }

    #[test]
    fn test_journal_facts_laid_over_any_entry_hold_as_the_journals_writers_leave_one() {
        // Whatever copy of an entry the store holds, and whatever compatible record says of
        // its attempt, the entry read holds as the journal's own rules require: the store
        // never refuses its own journal because of the overlay (an abandoned copy beside the
        // method's failure, a finished failed copy beside a proof, and every other pair).
        use UserResolution::{Done, Failed, Unknown};
        let proof: Map<String, Value> = serde_json::from_str(r#"{"ref":"a"}"#).unwrap();
        let mut entries = Vec::new();
        for stage in [
            Stage::Recorded,
            Stage::Attempted,
            Stage::Paying,
            Stage::RailPaid,
            Stage::RailFailed,
            Stage::AcceptanceOwed,
            Stage::Finished,
            Stage::Abandoned,
        ] {
            for bits in 0u32..(1 << 13) {
                let bit = |n: u32| bits & (1 << n) != 0;
                for user_resolved in [None, Some(Done), Some(Unknown), Some(Failed)] {
                    let members = EntryMembers {
                        stage: Some(stage),
                        proof: bit(0),
                        proof_sent: bit(12),
                        failed_by_method: bit(1),
                        ask_method: bit(10),
                        failed_before_call: bit(2),
                        failed_on_claim: bit(3),
                        record_held: bit(4),
                        record_not_here: bit(11),
                        user_resolved,
                        user_paid: bit(5),
                    };
                    if !members_hold(&members) {
                        continue;
                    }
                    let mut entry = an_entry(stage);
                    entry.rail_proof = members.proof.then(|| proof.clone());
                    entry.failed_by_method = members.failed_by_method;
                    entry.ask_method = members.ask_method;
                    entry.failed_before_call = members.failed_before_call;
                    entry.failed_on_claim = members.failed_on_claim;
                    entry.record_held = members.record_held;
                    entry.record_not_here = members.record_not_here;
                    entry.user_resolved = user_resolved;
                    entry.user_paid = members.user_paid;
                    entry.restored = bit(6);
                    // Owed by a payment of a request, at any stage; required at AcceptanceOwed.
                    entry.request_hash = bit(7).then(|| pubky_dispatch_core::enc::b64(&[3; 32]));
                    entry.acceptance_owed = stage == Stage::AcceptanceOwed || bit(8);
                    // Only an Allowance attempt ended before the method's call is
                    // `never_dispatched`; the member rule this test walks doesn't name it.
                    entry.never_dispatched = bit(9)
                        && matches!(stage, Stage::Finished | Stage::Abandoned)
                        && !members.proof
                        && !members.failed_by_method
                        && !members.ask_method;
                    if members.proof {
                        entry.paid_at_ms = Some(5);
                        entry.proof_msg_id = members.proof_sent.then(|| "sent".into());
                    } else if bit(9) && !entry.never_dispatched {
                        continue;
                    }
                    entry.step = Some(4);
                    entry.transfer_bound = Some(TransferBound::Asked {});
                    if entry.never_dispatched {
                        entry.allowance = Some(
                            serde_json::from_value(serde_json::json!({
                                "id": "a",
                                "generation": 1,
                                "seq": 1,
                                "item_hash": pubky_dispatch_core::enc::b64(&[4; 32]),
                            }))
                            .unwrap(),
                        );
                    }
                    // The same copy marked ended before its handoff, on every stage and
                    // member set that mark is legal beside.
                    let mut ended = entry.clone();
                    ended.ended_unfunded = true;
                    if ended.ended_unfunded_holds() {
                        entries.push(ended);
                    }
                    entries.push(entry);
                }
            }
        }
        let attempt = paykit_lib::AttemptId::from_bytes([7; 16]);
        let none = AttemptFacts::of(&attempt);
        let mut records = Vec::new();
        for proof_msg_id in [None, Some(None), Some(Some("sent"))] {
            for method_failed in [false, true] {
                for bits in 0..4 {
                    let facts = AttemptFacts {
                        proof: proof_msg_id.is_some().then(|| proof.clone()),
                        paid_at_ms: proof_msg_id.is_some().then_some(5),
                        proof_msg_id: proof_msg_id.flatten().map(Into::into),
                        method_failed,
                        ask_again: bits & 1 != 0,
                        record_not_here: bits & 2 != 0,
                        ..none.clone()
                    };
                    if facts.check().is_ok() {
                        records.push(facts);
                    }
                }
            }
        }
        assert!(
            entries.len() > 100 && records.len() == 10,
            "{} {}",
            entries.len(),
            records.len()
        );
        assert!(entries
            .iter()
            .any(|e| e.never_dispatched && e.state_holds()));
        for stage in [Stage::RailFailed, Stage::Finished, Stage::Abandoned] {
            assert!(
                entries
                    .iter()
                    .any(|e| e.ended_unfunded && e.stage == stage && e.state_holds()),
                "{stage:?}"
            );
        }
        assert!(entries
            .iter()
            .any(|e| e.ended_unfunded && e.restored && e.state_holds()));
        assert!(entries.iter().filter(|e| e.state_holds()).count() > 100);
        for entry in &entries {
            for facts in &records {
                let read = entry.clone().with_facts(Some(facts)).unwrap();
                // A copy the journal's state rules accept reads as one they accept, whatever
                // the facts: the overlay never makes the store refuse its own journal.
                assert!(
                    !entry.state_holds() || read.state_holds(),
                    "{entry:?} under {facts:?}: {read:?}"
                );
                assert!(
                    members_hold(&read.members()),
                    "{:?} under {facts:?}: {:?}",
                    entry.members(),
                    read.members()
                );
                assert!(read.stage != Stage::AcceptanceOwed || read.acceptance_owed);
                assert!(read.record_not_here || !facts.record_not_here);
                // A payment time and a message only with a proof; never_dispatched never
                // beside the method's word; a proof laid over a copy without one rebuilds its
                // outcome (no step kept); one with its message recorded is finished or owes
                // its acceptance.
                assert!(read.paid_at_ms.is_none() || read.rail_proof.is_some());
                assert!(read.proof_msg_id.is_none() || read.rail_proof.is_some());
                assert!(
                    !read.never_dispatched || read.rail_proof.is_none() && !read.failed_by_method
                );
                if entry.rail_proof.is_none() && facts.proof.is_some() {
                    assert_eq!(read.step, None);
                    if facts.proof_msg_id.is_some() {
                        assert!(
                            matches!(read.stage, Stage::Finished | Stage::AcceptanceOwed),
                            "{:?}",
                            read.stage
                        );
                    } else {
                        assert_eq!(read.stage, Stage::RailPaid);
                    }
                }
                // An attempt abandoned before it reached the method stays so, whatever the
                // record says of a method failure: never asked about again, never counted as
                // handed off, so never as spent.
                if entry.stage == Stage::Abandoned && facts.proof.is_none() {
                    assert_eq!(read.stage, Stage::Abandoned);
                    assert!(!read.failed_by_method && !read.may_have_handed_off());
                }
            }
        }
    }

    #[test]
    fn test_journal_members_hold_only_as_their_writers_leave_them() {
        use Stage::{
            Abandoned, AcceptanceOwed, Attempted, Finished, Paying, RailFailed, RailPaid, Recorded,
        };
        use UserResolution::{Done, Failed, Unknown};
        let at = |stage| EntryMembers {
            stage: Some(stage),
            ..EntryMembers::default()
        };
        let paid = |stage| EntryMembers {
            proof: true,
            ..at(stage)
        };
        let method_failed = |stage| EntryMembers {
            failed_by_method: true,
            ..at(stage)
        };
        let no_payment_started = |stage| EntryMembers {
            failed_before_call: true,
            ..at(stage)
        };
        let resolved = |m: EntryMembers, resolution| EntryMembers {
            user_resolved: Some(resolution),
            ..m
        };
        let paid_off_claim = |m: EntryMembers, resolution| EntryMembers {
            user_paid: true,
            user_resolved: resolution,
            ..m
        };
        let rows: Vec<(&str, EntryMembers, bool)> = vec![
            // 1. The proof.
            ("an entry before the method's call", at(Recorded), true),
            ("an entry paying", at(Paying), true),
            ("a proof journaled", paid(RailPaid), true),
            (
                "a proof with its acceptance owed",
                paid(AcceptanceOwed),
                true,
            ),
            ("a proof finished", paid(Finished), true),
            ("RailPaid without a proof", at(RailPaid), false),
            (
                "an acceptance owed without a proof",
                at(AcceptanceOwed),
                false,
            ),
            ("a proof before the call", paid(Attempted), false),
            ("a proof while paying", paid(Paying), false),
            ("a proof failed", paid(RailFailed), false),
            ("a proof abandoned", paid(Abandoned), false),
            // 2. The method's failure.
            (
                "the method's failure journaled",
                method_failed(RailFailed),
                true,
            ),
            (
                "the method's failure finished",
                method_failed(Finished),
                true,
            ),
            (
                "the method's failure while paying",
                method_failed(Paying),
                false,
            ),
            (
                "the method's failure beside a proof",
                EntryMembers {
                    proof: true,
                    ..method_failed(Finished)
                },
                false,
            ),
            // 3. No payment started.
            ("a refused first call", no_payment_started(RailFailed), true),
            ("this app's own failure", no_payment_started(Finished), true),
            (
                "no payment started before the call",
                no_payment_started(Attempted),
                false,
            ),
            (
                "no payment started beside a proof",
                EntryMembers {
                    proof: true,
                    ..no_payment_started(Finished)
                },
                false,
            ),
            (
                "no payment started beside the method's failure",
                EntryMembers {
                    failed_by_method: true,
                    ..no_payment_started(Finished)
                },
                false,
            ),
            // 4. The claim's failure and a held record.
            (
                "a failure on the claim beside a proof the recheck found",
                EntryMembers {
                    failed_on_claim: true,
                    ..paid(RailPaid)
                },
                true,
            ),
            (
                "a failure on the claim without a proof",
                EntryMembers {
                    failed_on_claim: true,
                    ..at(Finished)
                },
                false,
            ),
            (
                "a record held for a paid outcome",
                EntryMembers {
                    record_held: true,
                    ..paid(RailPaid)
                },
                true,
            ),
            (
                "a record held once finished",
                EntryMembers {
                    record_held: true,
                    ..paid(Finished)
                },
                false,
            ),
            (
                "a record held without a proof",
                EntryMembers {
                    record_held: true,
                    ..at(RailFailed)
                },
                false,
            ),
            (
                "a record not here once its proof went",
                EntryMembers {
                    record_not_here: true,
                    proof_sent: true,
                    ..paid(Finished)
                },
                true,
            ),
            (
                "a record not here whose proof didn't go",
                EntryMembers {
                    record_not_here: true,
                    ..paid(Finished)
                },
                false,
            ),
            (
                "a proof sent once the acceptance is owed",
                EntryMembers {
                    proof_sent: true,
                    ..paid(AcceptanceOwed)
                },
                true,
            ),
            (
                "a proof sent before the outcome",
                EntryMembers {
                    proof_sent: true,
                    ..paid(RailPaid)
                },
                false,
            ),
            (
                "a proof sent that isn't there",
                EntryMembers {
                    proof_sent: true,
                    ..at(Finished)
                },
                false,
            ),
            // 5. The user's resolution.
            ("the user's done", resolved(at(Finished), Done), true),
            ("the user's unknown", resolved(at(Finished), Unknown), true),
            ("the user's failed", resolved(at(Finished), Failed), true),
            (
                "the user's done over the method's failure",
                resolved(method_failed(Finished), Done),
                true,
            ),
            (
                "the user's failed over a refused call",
                resolved(no_payment_started(Finished), Failed),
                true,
            ),
            (
                "the user's failed beside a proof the recheck found",
                resolved(paid(RailPaid), Failed),
                true,
            ),
            (
                "the user's done open beside the method's failure",
                resolved(method_failed(RailFailed), Done),
                false,
            ),
            (
                "the user's failed while paying",
                resolved(at(Paying), Failed),
                false,
            ),
            // 6. The user's done off the claim.
            (
                "the user's done off the claim",
                paid_off_claim(at(Finished), Some(Done)),
                true,
            ),
            (
                "the user's done off the claim beside a proof the recheck found",
                paid_off_claim(paid(RailPaid), Some(Done)),
                true,
            ),
            (
                "paid off the claim and resolved failed",
                paid_off_claim(at(Finished), Some(Failed)),
                false,
            ),
            (
                "paid off the claim and resolved unknown",
                paid_off_claim(at(Finished), Some(Unknown)),
                false,
            ),
            // No writer leaves it, and it only withholds a payment.
            (
                "paid off the claim with no resolution",
                paid_off_claim(at(Finished), None),
                true,
            ),
            (
                "paid off the claim on an open entry without a proof",
                paid_off_claim(at(RailFailed), None),
                false,
            ),
        ];
        for (what, members, holds) in rows {
            assert_eq!(members_hold(&members), holds, "{what}: {members:?}");
        }
    }

    #[test]
    fn test_journal_transfer_bound_refuses_a_fee_from_earlier_builds() {
        let read = |v: serde_json::Value| serde_json::from_value::<TransferBound>(v);
        assert_eq!(
            read(serde_json::json!({ "kind": "asked" })).unwrap(),
            TransferBound::Asked {}
        );
        assert!(read(serde_json::json!({ "kind": "confirmed", "amount": null })).is_ok());
        // A cap or a fee is no member of the bound: an entry holding one is refused.
        for earlier in [
            serde_json::json!({ "kind": "asked", "cap": null }),
            serde_json::json!({ "kind": "confirmed", "cap": "1", "amount": null, "max_fee": null }),
        ] {
            assert!(read(earlier).is_err());
        }
    }

    #[test]
    fn test_journal_handed_off_only_at_paying_or_restored_before_an_outcome() {
        let stages = [
            (Stage::Recorded, false, true),
            (Stage::Attempted, false, true),
            (Stage::Paying, true, true),
            (Stage::RailPaid, false, false),
            (Stage::RailFailed, false, false),
            (Stage::AcceptanceOwed, false, false),
            (Stage::Finished, false, false),
            (Stage::Abandoned, false, false),
        ];
        for (stage, fresh, restored) in stages {
            assert_eq!(handed_off(stage, false), fresh, "{stage:?}");
            assert_eq!(handed_off(stage, true), restored, "{stage:?} restored");
        }
    }

    #[test]
    fn test_journal_restore_leaves_only_a_payment_in_progress_in_doubt() {
        // Money may have moved for a restored payment that hadn't ended. One the method
        // reported failed only has its outcome to write, and one never restored is this
        // installation's own (Paykit spec 7.2).
        for (stage, doubt) in [
            (Stage::Recorded, true),
            (Stage::Attempted, true),
            (Stage::Paying, true),
            (Stage::RailFailed, false),
            (Stage::AcceptanceOwed, false),
            (Stage::Finished, false),
            (Stage::Abandoned, false),
        ] {
            let mut entry = an_entry(stage);
            entry.restored = true;
            assert_eq!(entry.left_in_doubt_by_restore(), doubt, "{stage:?}");
            entry.restored = false;
            assert!(!entry.left_in_doubt_by_restore(), "{stage:?}");
        }
    }

    #[test]
    fn test_journal_destination_debug_hides_the_payload() {
        let destination = Destination::new(
            [1; 16],
            &PaymentEndpointIdentifier::new("btc-lightning-bolt11").unwrap(),
            &PaymentEndpointPayload::new("lnbc-secret").unwrap(),
            DestinationSource::Request,
            None,
            false,
        );
        let text = format!("{destination:?}");
        assert!(!text.contains("secret"), "{text}");
        assert_eq!(destination.source().unwrap(), DestinationSource::Request);
        // A source other than the three written isn't taken as one of them.
        let mut unknown = destination.clone();
        unknown.source = "elsewhere".into();
        assert!(unknown.source().is_err());
        assert!(unknown.check().is_err());
        assert_eq!(destination.payload().unwrap().as_str(), "lnbc-secret");
    }

    #[test]
    fn test_journal_amount_round_trips_and_refuses_garbage() {
        let amount = PaymentAmount {
            value: Decimal::new("0.00025").unwrap(),
            asset: Asset::new("btc").unwrap(),
        };
        assert_eq!(KeptAmount::of(&amount).amount().unwrap(), amount);
        let bad = KeptAmount {
            value: "-1".into(),
            asset: "btc".into(),
        };
        assert!(bad.amount().is_err());
    }

    /// The doubt a running payment leaves ([`AttemptFacts::running_seen`]) only grows: a
    /// write that would clear it is refused, and one that sets it is a growth.
    #[test]
    fn test_journal_facts_running_seen_never_cleared() {
        let attempt = paykit_lib::AttemptId::from_bytes([7; 16]);
        let none = AttemptFacts::of(&attempt);
        let seen = AttemptFacts {
            running_seen: Some(RunningSeen {
                obligation: [3; 32],
                settled: false,
            }),
            ..AttemptFacts::of(&attempt)
        };
        assert!(none.grows_to(&seen));
        assert!(!seen.grows_to(&none));
        assert!(seen.grows_to(&seen));
        // The doubt names its claim, which a write never changes.
        let elsewhere = AttemptFacts {
            running_seen: Some(RunningSeen {
                obligation: [4; 32],
                settled: false,
            }),
            ..AttemptFacts::of(&attempt)
        };
        assert!(!seen.grows_to(&elsewhere));
        seen.check().unwrap();
    }

    /// A doubt kept is settled when the history shows the handoff failed and raised again when
    /// it shows the payment running once more, neither losing the claim it is on. Nothing is
    /// settled where no doubt is kept, and none is kept beside a proof.
    #[test]
    fn test_journal_facts_running_seen_settled_and_raised_again() {
        let attempt = paykit_lib::AttemptId::from_bytes([7; 16]);
        let mut facts = AttemptFacts::of(&attempt);
        facts.see_running(&[3; 32], false).unwrap();
        assert_eq!(facts.running_seen, None);
        facts.see_running(&[3; 32], true).unwrap();
        assert_eq!(facts.running_doubt(), Some([3; 32]));
        let raised = facts.clone();
        facts.see_running(&[3; 32], false).unwrap();
        assert_eq!(facts.running_doubt(), None);
        assert!(facts.running_seen.is_some());
        assert!(raised.grows_to(&facts) && facts.grows_to(&raised));
        facts.see_running(&[3; 32], true).unwrap();
        assert_eq!(facts, raised);
        let mut proved = AttemptFacts {
            proof: Some(serde_json::Map::new()),
            ..AttemptFacts::of(&attempt)
        };
        proved.see_running(&[3; 32], true).unwrap();
        assert_eq!(proved.running_seen, None);
    }

    /// A doubt kept before the method's proof came is none any more, and nothing the history
    /// shows after it changes what is kept.
    #[test]
    fn test_journal_facts_running_seen_ends_with_the_proof() {
        for settled in [false, true] {
            let mut facts = AttemptFacts::of(&paykit_lib::AttemptId::from_bytes([7; 16]));
            facts.see_running(&[3; 32], true).unwrap();
            facts.see_running(&[3; 32], !settled).unwrap();
            facts.proof = Some(serde_json::Map::new());
            let kept = facts.clone();
            for running in [true, false] {
                facts.see_running(&[3; 32], running).unwrap();
                assert_eq!(facts, kept);
                assert_eq!(facts.running_doubt(), None);
            }
        }
    }

    /// The doubt kept is of one obligation: what the history shows of another is a corrupt
    /// store, and leaves the doubt as it is.
    #[test]
    fn test_journal_facts_running_seen_of_another_obligation_refused() {
        for proof in [None, Some(serde_json::Map::new())] {
            let mut facts = AttemptFacts::of(&paykit_lib::AttemptId::from_bytes([7; 16]));
            facts.see_running(&[3; 32], true).unwrap();
            facts.proof = proof;
            let kept = facts.clone();
            for running in [true, false] {
                facts.see_running(&[4; 32], running).unwrap_err();
                assert_eq!(facts, kept);
            }
        }
    }

    /// An in-place restore keeps a doubt settled only as each copy that holds it says.
    #[test]
    fn test_journal_facts_running_seen_settled_in_every_copy_holding_it() {
        let attempt = paykit_lib::AttemptId::from_bytes([7; 16]);
        let none = AttemptFacts::of(&attempt);
        let mut raised = none.clone();
        raised.see_running(&[3; 32], true).unwrap();
        let mut settled = raised.clone();
        settled.see_running(&[3; 32], false).unwrap();
        for (backup, kept, doubt) in [
            (&settled, &settled, None),
            (&settled, &none, None),
            (&none, &settled, None),
            (&settled, &raised, Some([3; 32])),
            (&raised, &settled, Some([3; 32])),
        ] {
            let merged = backup.clone().merged(kept.clone()).unwrap();
            assert_eq!(merged.running_doubt(), doubt);
        }
    }

    /// That the history listed the attempt ([`AttemptFacts::history_listed`]) only grows, and
    /// an in-place restore keeps it where either copy holds it; it is no reason to keep the
    /// facts without their entry.
    #[test]
    fn test_journal_facts_history_listed_never_cleared() {
        let attempt = paykit_lib::AttemptId::from_bytes([7; 16]);
        let none = AttemptFacts::of(&attempt);
        let listed = AttemptFacts {
            history_listed: true,
            ..AttemptFacts::of(&attempt)
        };
        assert!(none.grows_to(&listed));
        assert!(!listed.grows_to(&none));
        assert!(listed.clone().merged(none.clone()).unwrap().history_listed);
        assert!(none.merged(listed.clone()).unwrap().history_listed);
        assert!(!listed.guards_without_entry());
        listed.check().unwrap();
    }

    /// An in-place restore keeps it where either copy holds it, and an older copy of the entry
    /// reads with it.
    #[test]
    fn test_journal_facts_record_not_here_never_cleared() {
        let attempt = paykit_lib::AttemptId::from_bytes([7; 16]);
        let sent = AttemptFacts {
            proof: Some(serde_json::from_str(r#"{"ref":"a"}"#).unwrap()),
            paid_at_ms: Some(5),
            proof_msg_id: Some("sent".into()),
            ..AttemptFacts::of(&attempt)
        };
        let not_here = AttemptFacts {
            record_not_here: true,
            ..sent.clone()
        };
        assert!(sent.grows_to(&not_here));
        assert!(!not_here.grows_to(&sent));
        for merged in [
            sent.clone().merged(not_here.clone()),
            not_here.clone().merged(sent.clone()),
            AttemptFacts::of(&attempt).merged(not_here.clone()),
        ] {
            assert!(merged.unwrap().record_not_here);
        }
        let written = serde_json::to_value(&sent).unwrap();
        assert!(written.get("record_not_here").is_none(), "{written}");
        let bytes = serde_json::to_vec(&not_here).unwrap();
        let read: AttemptFacts = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(read, not_here);
        // Of an outcome that sent the proof alone.
        let unsent = AttemptFacts {
            proof_msg_id: None,
            ..not_here.clone()
        };
        assert!(unsent.check().is_err());
        for older in [Stage::Paying, Stage::Finished] {
            for (facts, kept) in [(&sent, false), (&not_here, true)] {
                let read = an_entry(older).with_facts(Some(facts)).unwrap();
                assert_eq!(read.stage, Stage::Finished);
                assert_eq!(read.record_not_here, kept);
            }
        }
    }

    /// An in-place restore takes over that the record wasn't here with the send, whatever stage
    /// the backup's copy is at.
    #[test]
    fn test_journal_send_record_brings_the_record_not_here() {
        let proof: Map<String, Value> = serde_json::from_str(r#"{"ref":"a"}"#).unwrap();
        let paid = |stage| {
            let mut entry = an_entry(stage);
            entry.transfer_bound = Some(TransferBound::Asked {});
            entry.rail_proof = Some(proof.clone());
            entry
        };
        for not_here in [false, true] {
            let mut installed = paid(Stage::Finished);
            installed.proof_msg_id = Some("sent".into());
            installed.record_not_here = not_here;
            assert!(installed.state_holds());
            for stage in [Stage::RailPaid, Stage::Finished] {
                let kept = paid(stage).with_send_record(&installed).unwrap();
                assert_eq!(kept.record_not_here, not_here, "{stage:?}");
                assert_eq!(kept.stage, Stage::Finished);
                assert!(kept.state_holds());
            }
        }
    }

    /// An in-place restore keeps the doubt where either copy holds it.
    #[test]
    fn test_journal_facts_running_seen_merged_from_either_copy() {
        let attempt = paykit_lib::AttemptId::from_bytes([7; 16]);
        let none = AttemptFacts::of(&attempt);
        let seen = AttemptFacts {
            running_seen: Some(RunningSeen {
                obligation: [3; 32],
                settled: false,
            }),
            ..AttemptFacts::of(&attempt)
        };
        assert_eq!(
            none.clone().merged(seen.clone()).unwrap().running_seen,
            seen.running_seen
        );
        assert_eq!(
            seen.clone().merged(none.clone()).unwrap().running_seen,
            seen.running_seen
        );
        assert!(none.clone().merged(none).unwrap().running_seen.is_none());
        // Two copies naming different claims for one attempt are a corrupt store.
        let elsewhere = AttemptFacts {
            running_seen: Some(RunningSeen {
                obligation: [4; 32],
                settled: false,
            }),
            ..AttemptFacts::of(&attempt)
        };
        assert!(seen.merged(elsewhere).is_err());
    }

    /// The doubt is written only where held, so facts without it read and write as before
    /// it existed, and facts holding it survive a backup's bytes and a restore's read.
    #[test]
    fn test_journal_facts_running_seen_survives_serialization() {
        let attempt = paykit_lib::AttemptId::from_bytes([7; 16]);
        let none = AttemptFacts::of(&attempt);
        let written = serde_json::to_value(&none).unwrap();
        assert!(written.get("running_seen").is_none(), "{written}");
        let read: AttemptFacts = serde_json::from_value(written).unwrap();
        assert!(read.running_seen.is_none());
        let seen = AttemptFacts {
            running_seen: Some(RunningSeen {
                obligation: [3; 32],
                settled: false,
            }),
            ..AttemptFacts::of(&attempt)
        };
        let bytes = serde_json::to_vec(&seen).unwrap();
        let read: AttemptFacts = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(read, seen);
        read.check().unwrap();
    }

    /// A payment in progress without its transfer bound is only one a reconcile rebuilt: a
    /// restored entry with no attempt proof, which is never handed off again. One this device
    /// handed off that lost its bound is a corrupt store.
    #[test]
    fn test_journal_payment_in_progress_without_a_bound_only_as_a_reconcile_rebuilds_it() {
        let mut rebuilt = an_entry(Stage::Paying);
        rebuilt.restored = true;
        assert!(rebuilt.state_holds());
        for stage in [Stage::Recorded, Stage::Attempted, Stage::Abandoned] {
            let mut entry = rebuilt.clone();
            entry.stage = stage;
            assert!(!entry.state_holds(), "{stage:?}");
        }
        let mut made_here = rebuilt.clone();
        made_here.restored = false;
        assert!(!made_here.state_holds());
        let mut handed_off = rebuilt;
        handed_off.attempt_proof = Some(SignedDoc {
            body: String::new(),
            sig: String::new(),
        });
        assert!(!handed_off.state_holds());
        handed_off.transfer_bound = Some(TransferBound::Asked {});
        assert!(handed_off.state_holds());
    }

    /// The doubt the user confirmed is held only on a user's payment open before or at its
    /// handoff, and only as attempt IDs: any other entry holding it is a corrupt store.
    #[test]
    fn test_journal_confirmed_doubt_only_on_a_users_open_payment() {
        let confirmed = vec![paykit_lib::AttemptId::from_bytes([9; 16]).to_text()];
        let mut entry = an_entry(Stage::Paying);
        entry.transfer_bound = Some(TransferBound::Asked {});
        assert!(entry.state_holds());
        entry.staged_doubt_confirmed = confirmed.clone();
        assert!(entry.state_holds());
        entry.user_started = false;
        assert!(!entry.state_holds());
        for stage in [Stage::RailFailed, Stage::Finished, Stage::Abandoned] {
            let mut entry = an_entry(stage);
            entry.transfer_bound = Some(TransferBound::Asked {});
            assert!(entry.state_holds(), "{stage:?}");
            entry.staged_doubt_confirmed = confirmed.clone();
            assert!(!entry.state_holds(), "{stage:?}");
        }
    }

    /// Whatever stage an entry waiting before its handoff moves to, it is one the journal
    /// accepts: the staged marks go but for the confirmed doubt, which a payment handed off
    /// keeps for its repeat.
    #[test]
    fn test_journal_enter_stage_keeps_what_the_stage_holds() {
        let confirmed = vec![paykit_lib::AttemptId::from_bytes([9; 16]).to_text()];
        for stage in [
            Stage::Recorded,
            Stage::Attempted,
            Stage::Paying,
            Stage::RailPaid,
            Stage::RailFailed,
            Stage::AcceptanceOwed,
            Stage::Finished,
            Stage::Abandoned,
        ] {
            let mut entry = an_entry(Stage::Attempted);
            entry.transfer_bound = Some(TransferBound::Asked {});
            entry.acceptance_owed = stage == Stage::AcceptanceOwed;
            entry.commit_pending = true;
            entry.staged_blocked_confirmed = true;
            entry.staged_unconfirmed_identity = Some("identity".into());
            entry.staged_doubt_confirmed = confirmed.clone();
            assert!(entry.state_holds(), "{stage:?}");
            entry.enter_stage(stage);
            assert_eq!(entry.stage, stage);
            // The proof both of these stages stand on, which none of the staged marks is.
            if matches!(stage, Stage::RailPaid | Stage::AcceptanceOwed) {
                entry.rail_proof = Some(Map::new());
            }
            assert!(entry.state_holds(), "{stage:?}");
            assert_eq!(entry.commit_pending, stage == Stage::Attempted, "{stage:?}");
            let kept = matches!(stage, Stage::Attempted | Stage::Paying);
            assert_eq!(
                entry.staged_doubt_confirmed,
                if kept { confirmed.clone() } else { Vec::new() },
                "{stage:?}"
            );
        }
    }

    /// A payment the method lists as running may be the handoff of an attempt journaled
    /// before one only where another installation may have made it: a restored entry, waiting
    /// or not, never one this installation still holds back or ended before its handoff.
    #[test]
    fn test_journal_past_staging_of_a_waiting_entry_only_once_restored() {
        for commit_pending in [false, true] {
            let mut entry = an_entry(Stage::Attempted);
            entry.commit_pending = commit_pending;
            assert!(!entry.past_staging(), "{commit_pending}");
            entry.restored = true;
            assert!(entry.past_staging(), "{commit_pending}");
            entry.enter_stage(Stage::Finished);
            entry.ended_unfunded = true;
            assert!(!entry.past_staging(), "{commit_pending}");
        }
        assert!(an_entry(Stage::Paying).past_staging());
    }

    /// A confirmed doubt that doesn't name an attempt ID refuses the entry as corrupt.
    #[test]
    fn test_journal_confirmed_doubt_refused_unless_attempt_ids() {
        let attempt = paykit_lib::AttemptId::from_bytes([9; 16]);
        let mut entry = an_entry(Stage::Paying);
        entry.staged_doubt_confirmed = vec![attempt.to_text()];
        assert_eq!(entry.doubt_confirmed().unwrap(), [attempt]);
        entry.staged_doubt_confirmed = vec!["not an attempt".into()];
        assert!(entry.doubt_confirmed().is_err());
    }

    /// A rebuilt entry vouched for by the method's history stays restored for everything but
    /// the verdict, and only a restored entry holds the mark.
    #[test]
    fn test_journal_history_vouched_only_on_a_restored_entry() {
        let mut entry = an_entry(Stage::Finished);
        entry.restored = true;
        let restored_holds = entry.state_holds();
        assert!(entry.restored_for_history());
        entry.history_vouched = true;
        assert!(!entry.restored_for_history());
        assert!(entry.restored);
        assert_eq!(entry.state_holds(), restored_holds);
        // Not restored, with a transfer bound as each entry handed off here: only the mark
        // makes it wrong.
        entry.restored = false;
        entry.history_vouched = false;
        entry.transfer_bound = Some(TransferBound::Asked {});
        assert!(entry.state_holds());
        assert!(!entry.restored_for_history());
        entry.history_vouched = true;
        assert!(!entry.state_holds());
    }
}
