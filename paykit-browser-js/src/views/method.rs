//! What the host's payment method is given: the endpoints to choose from, a payment to make, and a proof
//! to check.

use paykit_sdk::rail::ProofCheck;
use paykit_sdk::{EndpointSource, PaidFor, PaymentEndpointCandidate, RailPayment};
use serde::Serialize;

use super::{case_names, json_text, AmountView};
use crate::input::{bytes_text, pubky_id_text};

/// An endpoint that a payment may take.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EndpointCandidateView {
    /// Its ID in this call.
    pub id: u32,
    /// The Payment Endpoint Identifier.
    pub identifier: String,
    /// The Payment Endpoint Payload.
    pub payload: String,
    /// Where it comes from ([`EndpointSource`]).
    pub source: &'static str,
    /// What the payment is for ([`PaidFor`]).
    pub paid_for: &'static str,
}

impl From<&PaymentEndpointCandidate> for EndpointCandidateView {
    fn from(candidate: &PaymentEndpointCandidate) -> Self {
        Self {
            id: candidate.id.get(),
            identifier: candidate.endpoint_id.as_str().to_owned(),
            payload: candidate.payload.as_str().to_owned(),
            source: endpoint_source(candidate.source),
            paid_for: paid_for(candidate.paid_for),
        }
    }
}

case_names! {
    fn endpoint_source(EndpointSource) in ENDPOINT_SOURCES {
        Request,
        PeriodDetails,
        PrivatePaymentList,
        Public,
    }
}

case_names! {
    fn paid_for(PaidFor) in PAID_FOR {
        Request,
        BillingPeriod,
        Unrequested,
    }
}

/// A payment to make.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MethodPaymentView {
    /// The payer's Pubky ID, which is the user's own.
    pub payer: String,
    /// The payee's Pubky ID.
    pub payee: String,
    /// The Payment Endpoint Identifier to pay.
    pub identifier: String,
    /// The Payment Endpoint Payload.
    pub payload: String,
    /// The amount to pay.
    pub amount: AmountView,
    /// The idempotency key.
    pub attempt_id: String,
    /// The request's Payment Reference.
    pub payment_reference: Option<String>,
    /// Whether the user started the attempt, also on a later call for it.
    pub user_started: bool,
    /// The key of the Allowance it is made under.
    pub allowance_record_key: Option<String>,
}

impl From<RailPayment> for MethodPaymentView {
    fn from(payment: RailPayment) -> Self {
        Self {
            payer: pubky_id_text(&payment.payer),
            payee: pubky_id_text(&payment.payee),
            identifier: payment.endpoint_id.as_str().to_owned(),
            payload: payment.payload.as_str().to_owned(),
            amount: (&payment.amount).into(),
            attempt_id: payment.idempotency_key.to_text(),
            payment_reference: payment.payment_reference,
            user_started: payment.user_started,
            allowance_record_key: payment.allowance_record_key.map(|key| bytes_text(&key)),
        }
    }
}

/// A proof of a payment to check.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MethodProofView {
    /// The Pubky ID of who sent the proof.
    pub payer: String,
    /// The payee's Pubky ID, which is the user's own.
    pub payee: String,
    /// The Payment Endpoint Identifier that was paid.
    pub identifier: String,
    /// The payload the payment must have been made to, `null` where the wallet knows none.
    pub payload: Option<String>,
    /// The amount expected.
    pub amount: AmountView,
    /// What the payment is for ([`PaidFor`]).
    pub paid_for: &'static str,
    /// The attempt that the proof reports.
    pub attempt_id: String,
    /// The payer's proof, as the text of a JSON object. Anything may be in it.
    pub proof_json: String,
}

impl From<ProofCheck> for MethodProofView {
    fn from(check: ProofCheck) -> Self {
        Self {
            payer: pubky_id_text(&check.payer),
            payee: pubky_id_text(&check.payee),
            identifier: check.endpoint_id.as_str().to_owned(),
            payload: check.payload.map(|payload| payload.as_str().to_owned()),
            amount: (&check.amount).into(),
            paid_for: paid_for(check.paid_for),
            attempt_id: check.attempt_id.to_text(),
            proof_json: json_text(check.proof),
        }
    }
}
