//! A payment refusal, with what the user is shown before they confirm it.

use paykit_sdk::{PayOptions, PaymentDoubt, RateSource, Refusal};
use serde::Serialize;

use super::receive::DivergenceView;
use super::{AmountView, BillingPeriodView, RequestIdView};
use crate::error::PaymentRefusal;
use crate::input::{bytes_text, pubky_id_text, WholeNumber};
use crate::refusals::Refusals;

/// What was refused. Only a refusal whose `ref` isn't `null` can be confirmed, whatever its `code`
/// or `evidence`, with three exceptions. They always have the `ref` `null`, and the user confirms
/// them by an option of the call:
///
/// - `identity_unconfirmed` by `unconfirmedIdentity` of a preview and of a payment;
/// - `maybe_credited` by `maybeCreditedConfirmed` of a credit, and `settlement_bucket_full` by its
///   `unmarkedCreditConfirmed` ([`receipt_options`](crate::input::receipt_options)).
///
/// A page logs only its `code`. The `evidence` names people, requests and amounts, and the `ref`
/// confirms it.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RefusalView {
    /// What the page passes back once the user confirmed exactly this refusal
    /// ([`Refusals::get`]). `null` for every refusal that can't be confirmed, and for the three
    /// that an option confirms. It may also be `null` for one that usually has it: the user then
    /// can't confirm this one.
    #[serde(rename = "ref")]
    pub reference: Option<String>,
    /// What was refused, as a stable name.
    pub code: &'static str,
    /// The code and what its case means, in fixed words.
    pub reason: String,
    /// Whether an attempt was written and then failed, with nothing paid. The rest of this view is
    /// then the refusal that failed it, which is also the one to confirm.
    pub attempt_failed: bool,
    /// What to show the user about it, `null` if there is nothing. It only describes: it may come
    /// for any refusal, also one that can't be confirmed.
    pub evidence: Option<EvidenceView>,
}

impl RefusalView {
    /// The view of `refusal`, which `refusals` keeps if a user may confirm it.
    pub fn new(refusal: &PaymentRefusal, refusals: &mut Refusals) -> Self {
        Self::kept_by(refusal, |refusal| refusals.keep(refusal))
    }

    /// As [`Self::new`], with what keeps the refusal and gives its reference.
    pub(super) fn kept_by(
        refusal: &PaymentRefusal,
        keep: impl FnOnce(&Refusal) -> Option<String>,
    ) -> Self {
        let cause = refusal.attempted_failure();
        let shown = cause.as_ref().unwrap_or(refusal);
        let evidence = EvidenceView::of(shown.sdk());
        // Of one without evidence, the user couldn't be shown what they confirm.
        let confirmable = evidence.is_some() && PayOptions::default().confirm_refusal(shown.sdk());
        Self {
            reference: confirmable.then(|| keep(shown.sdk())).flatten(),
            code: shown.code(),
            reason: shown.reason(),
            attempt_failed: cause.is_some(),
            evidence,
        }
    }
}

/// What a refusal is about. Of one the user may confirm, it is what they must see to do so.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all_fields = "camelCase")]
pub enum EvidenceView {
    /// The payee may have cancelled the request while messages could be missed.
    HeldAfterRestore {
        /// The key of the held activity record.
        record: String,
    },
    /// The user blocks the payee.
    Blocked {
        /// The payee's Pubky ID.
        payee: String,
        /// The request paid, `null` for a payment without one.
        request: Option<RequestIdView>,
        /// The Billing Period paid, for a recurring request.
        period: Option<BillingPeriodView>,
        /// The amount to be paid.
        amount: AmountView,
    },
    /// An earlier attempt may have paid already.
    MayBePaid {
        /// What the user may pay over.
        doubt: Box<DoubtView>,
    },
    /// The payment method would transfer another amount than the one requested, or can't tell.
    Transfer {
        /// The payee's Pubky ID.
        payee: String,
        /// The App ID of the payee's app whose endpoint it is.
        app_id: String,
        /// The Payment Endpoint Identifier.
        endpoint: String,
        /// The hash of the endpoint's payload.
        payload_hash: String,
        /// The amount requested, or chosen for a payment without a request.
        requested: AmountView,
        /// What the method would transfer, if known.
        amount: Option<AmountView>,
    },
    /// The amount was computed with a rate the payee gave.
    PricedByRate {
        /// The request paid.
        request: RequestIdView,
        /// The Billing Period paid, for a recurring request.
        period: Option<BillingPeriodView>,
        /// The hash of the signed message that gives the rate.
        source_hash: String,
        /// The App ID of the payee's app whose endpoint it is.
        app_id: String,
        /// The Payment Endpoint Identifier.
        endpoint: String,
        /// The hash of the endpoint's payload.
        payload_hash: String,
        /// The amount requested, in its own asset.
        requested: AmountView,
        /// The message ID of the period details that gave the rate, `null` if the request did.
        detail_message_id: Option<String>,
        /// The rate: how much of the asset paid one unit of the requested asset costs.
        rate: AmountView,
        /// The amount to be paid.
        amount: AmountView,
    },
    /// The wallet has two versions of a record it needs.
    Divergent {
        /// The records.
        records: Vec<DivergenceView>,
    },
    /// The signer didn't give the app a scope that the call needs.
    ScopeMissing {
        /// The scope.
        scope: String,
    },
    /// The user's credits that fall in one bucket have filled it, so this one can't be marked.
    SettlementBucketFull {
        /// The bucket's number.
        bucket: u16,
    },
    /// A list offers a payload twice, or one that a list held offers, where either is single-use.
    EndpointReused {
        /// The Payment Endpoint Identifier that needs a new payload.
        identifier: String,
    },
}

impl EvidenceView {
    /// The evidence of `refusal`, `None` if it has none here.
    fn of(refusal: &Refusal) -> Option<Self> {
        Some(match refusal {
            Refusal::HeldAfterRestore { held } => Self::HeldAfterRestore {
                record: bytes_text(&held.record()),
            },
            Refusal::Blocked { payment } => Self::Blocked {
                payee: pubky_id_text(&payment.payee),
                request: payment.request.map(Into::into),
                period: payment.period.map(Into::into),
                amount: (&payment.amount).into(),
            },
            Refusal::MayBePaid {
                doubt: Some(doubt), ..
            } => Self::MayBePaid {
                doubt: Box::new(DoubtView::from(&**doubt)),
            },
            Refusal::Transfer { quote, .. } => Self::Transfer {
                payee: pubky_id_text(&quote.payee),
                app_id: bytes_text(&quote.app_id),
                endpoint: quote.endpoint_id.as_str().to_owned(),
                payload_hash: bytes_text(&quote.payload_hash),
                requested: (&quote.amount).into(),
                amount: quote.transfer.amount.as_ref().map(Into::into),
            },
            Refusal::PricedByRate { payment } => Self::PricedByRate {
                request: payment.request.into(),
                period: payment.billing_period.map(Into::into),
                source_hash: bytes_text(&payment.rate_source_hash),
                app_id: bytes_text(&payment.app_id),
                endpoint: payment.endpoint_id.as_str().to_owned(),
                payload_hash: bytes_text(&payment.payload_hash),
                requested: (&payment.requested).into(),
                detail_message_id: match &payment.source {
                    RateSource::Request => None,
                    RateSource::PeriodDetails { msg_id } => Some(msg_id.clone()),
                    // The user can't be shown where the rate comes from.
                    _ => return None,
                },
                rate: (&payment.rate).into(),
                amount: (&payment.amount).into(),
            },
            Refusal::Divergent { records } => Self::Divergent {
                records: records.iter().cloned().map(Into::into).collect(),
            },
            Refusal::ScopeMissing(scope) => Self::ScopeMissing {
                scope: scope.clone(),
            },
            Refusal::SettlementBucketFull { bucket } => {
                Self::SettlementBucketFull { bucket: *bucket }
            }
            Refusal::EndpointReused { identifier } => Self::EndpointReused {
                identifier: identifier.as_str().to_owned(),
            },
            _ => return None,
        })
    }
}

/// Why an earlier attempt may have paid an obligation already.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DoubtView {
    /// The obligation whose attempts are in doubt.
    pub obligation: String,
    /// The claim step that was checked, if there was one.
    pub step: Option<WholeNumber>,
    /// Restored attempts whose outcome still matters.
    pub restored: Vec<String>,
    /// Attempts with an unknown outcome.
    pub unknown: Vec<String>,
    /// Attempts whose claim or journal entry is incomplete.
    pub orphaned: Vec<String>,
    /// Whether the next payment could be a duplicate.
    pub next_possibly_duplicate: bool,
    /// Attempts recorded as failed that the payment method still reports pending: their money may
    /// still move.
    pub pending_at_method: Vec<String>,
    /// Attempts recorded as failed that another of the user's apps made. Only that app's payment
    /// method can say whether their money moved.
    pub other_app_failed: Vec<String>,
    /// Whether the activity record or its history diverges.
    pub divergent: bool,
    /// Whether the evidence is from after the time an app is no longer trusted from.
    pub after_distrust: bool,
    /// Whether the claim's pin needs the user's look first.
    pub early_pin: bool,
    /// The provider loss the attempts are from before, if any.
    pub before_loss: Option<LossView>,
    /// Whether the history may have a gap.
    pub unverified_history: bool,
    /// Whether the record may have moved to the user's Homeserver with a payment in it.
    pub may_be_moved: bool,
    /// Whether the Dispatch may have deleted an earlier claim for its age.
    pub claim_deleted_by_age: bool,
}

impl From<&PaymentDoubt> for DoubtView {
    fn from(doubt: &PaymentDoubt) -> Self {
        let texts = |attempts: &[paykit_sdk::AttemptId]| -> Vec<String> {
            attempts.iter().map(|attempt| attempt.to_text()).collect()
        };
        Self {
            obligation: bytes_text(&doubt.obligation),
            step: doubt.step.map(Into::into),
            restored: texts(&doubt.restored),
            unknown: texts(&doubt.unknown),
            orphaned: texts(&doubt.orphaned),
            next_possibly_duplicate: doubt.next_possibly_duplicate,
            pending_at_method: texts(&doubt.pending_at_method),
            other_app_failed: texts(&doubt.other_app_failed),
            divergent: doubt.divergent,
            after_distrust: doubt.after_distrust,
            early_pin: doubt.early_pin,
            before_loss: doubt.before_loss.map(|loss| LossView {
                generation: loss.generation().into(),
                declared_at_ms: loss.declared_at_ms().into(),
                uncertain_until_ms: loss.uncertain_until_ms().into(),
            }),
            unverified_history: doubt.unverified_history,
            may_be_moved: doubt.may_be_moved,
            claim_deleted_by_age: doubt.claim_deleted_by_age,
        }
    }
}

/// The provider loss that decides a doubt (Paykit spec 7.3).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LossView {
    /// The generation the account recovered at.
    pub generation: WholeNumber,
    /// When the loss was declared, in Unix milliseconds of the service; 0 if not known yet.
    pub declared_at_ms: WholeNumber,
    /// Until when the old service could have authorized an attempt.
    pub uncertain_until_ms: WholeNumber,
}
