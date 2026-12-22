//! Paykit's flows on the client's scripted dispatches: two identities, each on its own Dispatch,
//! with Paykit apps joined from approvals and a fake rail.

#![recursion_limit = "256"]
// The helpers set up fixed test state, where a failure is a test failure.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod allowance_executor;
mod allowances;
mod answer_state;
mod blocked;
mod blocked_return;
mod certificate;
mod common;
mod contact_destination;
mod conversion;
mod crash;
mod custom_rail;
mod destinations;
mod discovery_state;
mod divergent;
mod doubtful_retry;
mod erasure;
mod extensions;
mod final_check;
mod finish_reconcile;
mod held_back;
mod hold_confirmation;
mod labels;
mod list_reads;
mod list_renewals;
mod local_state;
mod local_version;
mod message_size;
mod mixed_protocols;
mod mixed_versions;
mod notices;
mod offline_public;
mod one_time;
mod open_requests;
mod other_app_failed;
mod outcome_record;
mod own_record;
mod paid_after_failure;
mod payment_time;
mod period_credit;
mod period_payments;
mod periods;
mod protected_records;
mod protocols;
mod provider_loss;
mod pruning;
mod public;
mod public_read;
mod publishing;
mod receipts;
mod receive_faults;
mod recovery;
mod recovery_reports;
mod recovery_state;
mod recurring;
mod replies;
mod request_destination;
mod resend;
mod restore;
mod restore_first_read;
mod restore_held;
mod restore_hold;
mod resume;
mod retained_receipts;
mod routed_seams;
mod single_use_lists;
mod spam;
mod stored;
mod unrequested;
mod unrequested_claim;
mod waiting_proofs;
mod wallets;
