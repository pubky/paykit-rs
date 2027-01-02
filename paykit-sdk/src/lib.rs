//! # paykit-sdk
//!
//! The Paykit v0.2 app SDK, for wallets and seller apps.
//!
//! This crate holds Paykit's payment flows and their state: requests and their answers,
//! proofs and receipts, attempts on claims, payments without a request, receiving and
//! re-sends, labelled selling scopes, reconciliation, and the scopes an app asks for at
//! approval. Payment rails stay outside Paykit, behind a narrow rail interface ([`Rail`]).
//!
//! It builds on `pubky-dispatch-client` for the Dispatch's side, and on `paykit-lib` for
//! Paykit's formats and rules. The protocol is defined by the Paykit spec and wire format in
//! `specs/v0.2/`.
//!
//! - [`PaykitProtocol`]: Paykit as the client's `Protocol`: scopes and kind rules, receiving
//!   (each message's record write committed with the cursor move), collections and their
//!   policies, and record marks.
//! - [`Paykit`]: one Paykit App, on the client's `App`, with Paykit's API: requests
//!   ([`Paykit::send_request`], [`Paykit::reject_request`], [`Paykit::confirm_payment`]),
//!   recurring requests' subscriptions and Billing Periods
//!   ([`Paykit::accept_subscription`], [`Paykit::send_period_details`], [`Paykit::pay_period`]),
//!   paying ([`Paykit::pay_request`], [`Paykit::pay_without_request`],
//!   [`Paykit::resume_payments`]), showing where a payment goes before it is approved
//!   ([`Paykit::request_destination_preview`], [`Paykit::period_destination_preview`],
//!   [`Paykit::contact_destination_preview`]), receiving ([`Paykit::receive`]),
//!   reconciliation ([`Paykit::reconcile`]) and Allowances ([`Paykit::propose_allowance`],
//!   [`Paykit::accept_allowance`], [`Paykit::reject_allowance`], [`Paykit::end_allowance`],
//!   [`Paykit::allowances`]).
//! - [`Rail`]: the payment method's interface; `rail::FakeRail` for tests (feature
//!   `test-support`).
//! - [`Timer`]: the host's timer, which bounds the wait for a payee's dispatch.
//! - [`AppScopes`]: Paykit's side of approval.
//! - [`app_records`]: Paykit's member of app records, and reading a payee's public
//!   endpoints from them ([`Paykit::public_endpoints`]).
//! - Divergent records after a provider loss: paused until the user confirms
//!   ([`Paykit::divergent_records`], [`Paykit::confirm_divergent`], [`DivergentRecord`]).
//!
//! Stored state and backups written by a build before the first release of v0.2 are not
//! carried across builds: a later build may refuse them, and nothing is upgraded. From the
//! first release on, every change to a stored format comes with a migration.
//!
//! The host manages scheduling and timers. It can use [`paykit_lib::periods::Recurrence::periods`]
//! to calculate the Billing Periods of a recurring request. When the user chooses a period,
//! [`Paykit::pay_period`] pays it on its own claim. A host whose policy authorizes payment
//! of an accepted subscription without an Allowance can call [`Paykit::pay_period_automatically`]
//! for the current period. A first handoff for an attempt already open finishes
//! across the payee's cancellation and sends its proof for that period.
//! The Allowance executor with its grant and ledger, and publishing Private Payment Lists,
//! build on the same parts in their own modules.

#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

mod activity;
mod allowances;
pub mod app_records;
mod approval;
mod backup_layer;
mod contact_asks;
mod contacts;
mod conversion;
mod deletions;
mod destination;
mod divergent;
mod error;
mod executor;
mod extensions;
mod feed_reads;
mod floor;
mod heap;
mod history;
mod hold;
mod journal;
mod list_senders;
mod loss;
mod marks;
mod notices;
mod open_requests;
mod outbound;
mod outcomes;
pub mod own_record;
mod pay;
mod payees;
mod paykit;
mod periods;
mod protocol;
mod publish;
pub mod rail;
mod refusal_reasons;
#[cfg(feature = "test-support")]
pub use executor::with_early_ledger_compaction;
#[cfg(feature = "test-support")]
pub use executor::with_pause_before_last_resume_read;
pub use executor::{
    AllowanceResume, AllowanceResumeOffer, AllowanceResumeToken, ResumeOutcome, ResumeUnavailable,
};
mod reading;
mod receipt_delivery;
mod receipts;
mod receive;
mod reconcile;
mod records;
mod removed_proofs;
mod reply_asks;
mod requests;
mod resend;
mod restore_held;
mod send_holds;
mod sends;
mod settlement_marks;
mod settlements;
mod short_list;
mod state;
mod stored;
#[cfg(test)]
mod testkit;
mod timer;
mod waiting;

pub use activity::Role;
pub use allowances::{
    AllowanceList, AllowanceRole, AllowanceStatus, AllowanceTotals, AllowanceView, SentAllowance,
};
pub use approval::{AppScopes, RequestedScopes};
pub use contacts::{PeerAnswer, PeersCall};
pub use conversion::{PricedPayment, RateSource};
pub use deletions::RetainedPayeeReceipt;
pub use destination::IDENTITY_GRACE_MS;
pub use divergent::DivergentRecord;
pub use error::{PaykitError, Refusal, Result};
pub use extensions::{ExtensionMessage, MAX_EXTENSION_MESSAGES, MAX_EXTENSION_MESSAGES_PER_SENDER};
pub use history::{HistoryStep, HistoryStepAnswer, HistoryWork};
pub use hold::{AllowanceHold, HeldRequest};
pub use journal::{PaymentView, Stage};
pub use loss::{LossBoundary, RecoveryMembers, RecoveryReport};
pub use marks::MAX_DROPPED_MARKS;
pub use notices::{Notice, NoticeKind, SettlementSubject, StopSubject};
pub use open_requests::{RequestCount, MAX_OPEN_REQUESTS, MAX_OPEN_REQUESTS_PER_SENDER};
pub use own_record::MAX_OWN_PUBLIC_ENDPOINTS;
pub use pay::{
    payload_hash, BlockedPayment, CommitOutcome, ExecutionMode, ExecutorContext, ExecutorDecision,
    ExecutorPayOptions, PayOptions, PayOutcome, PayResult, PaymentDoubt, PaymentMode,
    ShownDestination, StagedAttempt, TransferQuote, UnrequestedPayment, WasPaid,
    UNREQUESTED_DEADLINE_MS,
};
pub use payees::{DispatchLookUp, PayeeAsk, PayeeLookUp, PayeeTurn};
pub use paykit::{
    orphan_floor_s, HeldMessages, Paykit, PaykitBackup, PaykitConfig, ReceiveSummary,
    DEFAULT_RESEND_BUDGET, PRE_HANDOFF_BUDGET_MS,
};
pub use paykit_lib::bodies::RequestDestination;
pub use paykit_lib::{
    Asset, AttemptId, Decimal, ListVersion, PaymentAmount, PaymentEndpointIdentifier,
    PaymentEndpointPayload, PaymentReference,
};
pub use periods::{PeriodDetailsView, PeriodPrice, PeriodView};
#[cfg(feature = "test-support")]
pub use protocol::{read_backup_layer, write_backup_layer};
pub use protocol::{PaykitProtocol, HANDLED_KINDS};
pub use pubky_dispatch_client::app::{
    App, AppConfig, AppEnv, JoinRequest, Pause, PeerWork, ProtocolSet, StepAnswer, StepAsk,
    UserConfirmed, WaitingCall, WaitingCalls,
};
pub use publish::history::PublicationConflict;
pub use publish::waiting::{ListWaitReason, ListWaitingForEndpoints};
pub use publish::{ListAnswer, ListCall, ListsCall, UnknownListDelivery};
pub use rail::{
    CandidateId, EndpointSelection, EndpointSource, PaidFor, PaymentEndpointCandidate, Rail,
    RailDeclaration, RailError, RailOutcome, RailPaid, RailPayment, SettlementAnswer, ShownProof,
    Transfer, UndecidedCandidate,
};
pub use receipts::{ReceiptDetails, ReceiptsOf, ReceivedReceipt};
pub use receive::{
    HeldList, KeptPeer, KEPT_MESSAGE_MS, LISTS_REFRESH_MS, MAX_KEPT_REPLIES,
    MAX_KEPT_REPLIES_PER_SENDER,
};
pub use reconcile::{Doubtful, ReconcileFinish, ReconcileReport, Resolution};
pub use refusal_reasons::{HeldForUserReason, ListingRetry, NotNowReason, RecoveryReason};
pub use requests::{
    delivery_code, AcceptOptions, ActivityList, MessageDelivery, PayeeActivity, PayeeStatus,
    RequestDraft, RequestRef, RequestStatus, RequestView, SentMessage, SentRequest, StoppedBy,
};
pub use resend::{ResendSelection, RESEND_COOLDOWN_MS};
#[cfg(feature = "test-support")]
pub use sends::send_before_return;
pub use timer::Timer;
pub use waiting::{ProofWait, WaitingProof};

#[cfg(doctest)]
#[doc = include_str!("../../docs/paykit-host-guide.md")]
mod host_guide {}

#[cfg(test)]
mod tests {
    use paykit_lib::bodies::RequestDestination;
    use paykit_lib::{
        Asset, AttemptId, Decimal, PaymentAmount, PaymentEndpointIdentifier,
        PaymentEndpointPayload, PaymentReference,
    };
    use serde_json::{json, Map, Value};

    use crate::rail::{
        CandidateId, EndpointSelection, EndpointSource, PaymentEndpointCandidate, ProofCheck,
    };
    use crate::*;

    /// A string no `Debug` of payment data may show.
    const SECRET: &str = "s3cret-sentinel";

    fn btc() -> PaymentAmount {
        PaymentAmount {
            value: Decimal::new("1").unwrap(),
            asset: Asset::new("btc").unwrap(),
        }
    }

    fn id() -> PaymentEndpointIdentifier {
        PaymentEndpointIdentifier::new("btc-lightning-bolt11").unwrap()
    }

    fn payload() -> PaymentEndpointPayload {
        PaymentEndpointPayload::new(&format!("lnbc-{SECRET}")).unwrap()
    }

    fn proof() -> Map<String, Value> {
        json!({ "type": "x-ledger", "entry": SECRET })
            .as_object()
            .cloned()
            .unwrap()
    }

    #[test]
    fn test_debug_never_shows_payment_data() {
        let paid = RailPaid::new(proof()).with_paid_at_ms(1);
        let quote = TransferQuote {
            payee: [1; 32],
            app_id: [2; 16],
            endpoint_id: id(),
            payload_hash: pubky_dispatch_core::enc::hash(payload().as_str().as_bytes()),
            amount: btc(),
            transfer: Transfer::new(Some(btc())),
        };
        let mut endpoints = std::collections::BTreeMap::new();
        endpoints.insert(id(), payload());
        let mut metadata = Map::new();
        metadata.insert("order".into(), Value::String(SECRET.into()));
        let draft = RequestDraft::new(
            btc(),
            PaymentReference::new(SECRET).unwrap(),
            RequestDestination::Endpoints(endpoints),
        )
        .with_metadata(metadata);
        let shown = [
            format!("{paid:?}"),
            format!("{:?}", RailOutcome::Paid(paid.clone())),
            format!("{:?}", ShownProof::new(proof())),
            format!(
                "{:?}",
                RailPayment {
                    payer: [7; 32],
                    payee: [1; 32],
                    endpoint_id: id(),
                    payload: payload(),
                    amount: btc(),
                    idempotency_key: AttemptId::from_bytes([3; 16]),
                    payment_reference: Some(SECRET.into()),
                    user_started: true,
                    allowance_record_key: None,
                    first_handoff: true,
                }
            ),
            format!(
                "{:?}",
                ProofCheck {
                    payer: [7; 32],
                    payee: [1; 32],
                    endpoint_id: id(),
                    payload: Some(payload()),
                    amount: btc(),
                    paid_for: PaidFor::Request,
                    attempt_id: AttemptId::from_bytes([3; 16]),
                    proof: proof(),
                }
            ),
            format!(
                "{:?}",
                PaymentEndpointCandidate::new(
                    CandidateId::new(0),
                    id(),
                    payload(),
                    EndpointSource::Request,
                    PaidFor::Request
                )
            ),
            format!(
                "{:?}",
                EndpointSelection::new(vec![CandidateId::new(0)])
                    .with_undecided(CandidateId::new(1), RailError::Unavailable("down".into()))
            ),
            format!("{draft:?}"),
            format!(
                "{:?}",
                ReceiptDetails::new()
                    .with_metadata(proof())
                    .with_payment_reference(PaymentReference::new(SECRET).unwrap())
            ),
            format!(
                "{:?}",
                RequestView {
                    request: RequestRef {
                        payee: [1; 32],
                        request_hash: [4; 32],
                    },
                    record: [5; 32],
                    amount: btc(),
                    payment_reference: SECRET.into(),
                    label: None,
                    proposal_expires_at_ms: None,
                    created_at_ms: 0,
                    recurring: false,
                    recurrence: None,
                    destination: draft.destination.clone(),
                    per_period_endpoints: false,
                    acceptance_created_at_ms: None,
                    stop_reason: Some(SECRET.into()),
                    stopped_by: None,
                    payment_deadline: None,
                    accepted_endpoint_identifiers: None,
                    conversion: None,
                    metadata: Some(proof()),
                    status: RequestStatus::Open,
                    held: None,
                    divergent: false,
                    receipt: Some(ReceivedReceipt {
                        record: [5; 32],
                        payee: [1; 32],
                        request_hash: Some([4; 32]),
                        billing_period: None,
                        attempt_id: AttemptId::from_bytes([3; 16]),
                        msg_id: "m".into(),
                        accepted_at_ms: None,
                        metadata: Some(proof()),
                        payment_reference: Some(SECRET.into()),
                    }),
                    allowance: None,
                    proof: Some(ShownProof::new(proof())),
                    manual_only: false,
                    periods: Vec::new(),
                    payment_open: false,
                }
            ),
            format!(
                "{:?}",
                PayeeActivity {
                    record: [5; 32],
                    payer: [1; 32],
                    request_hash: Some([4; 32]),
                    payment_reference: Some(PaymentReference::new(SECRET).unwrap()),
                    destination: Some(draft.destination.clone()),
                    amount: Some(btc()),
                    label: None,
                    attempt_id: None,
                    status: PayeeStatus::Requested,
                    divergent: false,
                    recurring: false,
                    recurrence: None,
                    per_period_endpoints: false,
                    created_at_ms: Some(0),
                    proposal_expires_at_ms: None,
                    acceptance_created_at_ms: None,
                    stop_reason: Some(SECRET.into()),
                    stopped_by: None,
                    payment_deadline: None,
                    accepted_endpoint_identifiers: None,
                    conversion: None,
                    metadata: Some(proof()),
                    periods: Vec::new(),
                }
            ),
            format!(
                "{:?}",
                app_records::PublicEndpoint {
                    app_id: [2; 16],
                    endpoint_id: id(),
                    payload: payload(),
                }
            ),
            format!(
                "{:?}",
                UnrequestedPayment::new([1; 32], btc()).with_options(
                    PayOptions::default()
                        .with_endpoint(id())
                        .with_transfer_confirmed(quote.clone())
                )
            ),
            format!(
                "{:?}",
                PaykitError::from(Refusal::Transfer {
                    reason: "another amount".into(),
                    quote: Box::new(quote),
                })
            ),
            format!(
                "{:?}",
                PaykitError::from(Refusal::PricedByRate {
                    payment: Box::new(PricedPayment {
                        request: RequestRef {
                            payee: [1; 32],
                            request_hash: [4; 32],
                        },
                        billing_period: None,
                        rate_source_hash: [4; 32],
                        app_id: [2; 16],
                        endpoint_id: id(),
                        payload_hash: pubky_dispatch_core::enc::hash(payload().as_str().as_bytes()),
                        requested: btc(),
                        source: RateSource::Request,
                        rate: paykit_lib::Rate::new(
                            paykit_lib::Asset::new("btc").unwrap(),
                            paykit_lib::Decimal::new("1").unwrap(),
                        )
                        .unwrap(),
                        amount: btc(),
                    }),
                })
            ),
            format!(
                "{:?}",
                crate::journal::Destination::new(
                    [2; 16],
                    &id(),
                    &payload(),
                    paykit_lib::records::DestinationSource::List,
                    Some(paykit_lib::ListVersion::new(1, 1).unwrap()),
                    true,
                )
            ),
        ];
        for text in shown {
            assert!(!text.contains(SECRET), "{text}");
        }
    }
}
