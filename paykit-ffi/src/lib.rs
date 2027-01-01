//! Protected Paykit enrollment and wallet recovery for Kotlin and Swift.
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
#![recursion_limit = "512"]
mod account_loss;
mod allowances;
mod app_approval;
mod approval;
#[cfg(feature = "test-wallet")]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[path = "../tests/hosts/checkout.rs"]
mod checkout;
mod config;
mod contacts;
mod dispatch_refusal;
mod enrollment;
mod environment;
mod error;
mod events;
mod executor;
mod extensions;
#[cfg(any(test, feature = "test-wallet"))]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[path = "../tests/hosts/relay.rs"]
mod fixture_relay;
#[cfg(feature = "test-wallet")]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[path = "../tests/hosts/service.rs"]
mod fixture_service;
#[cfg(any(test, feature = "test-wallet"))]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[path = "../tests/hosts/signer.rs"]
mod fixture_signer;
mod flights;
mod history;
mod link_approval;
mod lists;
#[cfg(feature = "local-dispatch")]
mod local_dispatch;
mod method;
mod notices;
mod opaque;
mod own_dispatch;
mod payee;
mod payer;
mod payments;
mod periods;
mod public;
mod push;
mod receive;
mod reconcile;
mod relay;
mod requests;
mod restore;
mod review;
mod runtime;
mod self_enroll;
mod senders;
mod statement;
mod store;
mod swap;
mod swap_claim;
mod swap_outcome;
mod swap_payment;
mod swap_quotes;
mod swap_requests;
mod wallet;
pub use account_loss::*;
// A group's module may export nothing yet; the allow stays, so binding a group never edits this file.
#[allow(unused_imports)]
pub use allowances::*;
pub use app_approval::*;
pub use approval::*;
#[cfg(feature = "test-wallet")]
pub use checkout::{enrolled_test_checkout, AppApprovalFixture, CheckoutFixture};
pub use config::*;
pub use contacts::*;
pub use enrollment::*;
pub use environment::*;
pub use error::*;
pub use events::*;
// A group's module may export nothing yet; the allow stays, so binding a group never edits this file.
#[allow(unused_imports)]
pub use executor::*;
// A group's module may export nothing yet; the allow stays, so binding a group never edits this file.
#[allow(unused_imports)]
pub use extensions::*;
pub use link_approval::*;
// A group's module may export nothing yet; the allow stays, so binding a group never edits this file.
#[allow(unused_imports)]
pub use lists::*;
pub use method::*;
pub use notices::*;
// A group's module may export nothing yet; the allow stays, so binding a group never edits this file.
#[allow(unused_imports)]
pub use payee::*;
// A group's module may export nothing yet; the allow stays, so binding a group never edits this file.
#[allow(unused_imports)]
pub use payer::*;
pub use payments::*;
// A group's module may export nothing yet; the allow stays, so binding a group never edits this file.
#[allow(unused_imports)]
pub use periods::*;
// A group's module may export nothing yet; the allow stays, so binding a group never edits this file.
pub use dispatch_refusal::*;
#[allow(unused_imports)]
pub use public::*;
pub use push::*;
pub use receive::*;
pub use reconcile::*;
pub use requests::*;
pub use restore::*;
pub use review::*;
pub use self_enroll::*;
pub use statement::*;
pub use store::*;
pub use swap::*;
pub use swap_claim::{
    SwapClaimClosed, SwapClaimEnd, SwapClaimRead, SwapClaimState, SwapClaimTaken,
};
pub use swap_outcome::*;
pub use swap_payment::*;
pub use swap_quotes::*;
pub use wallet::*;
uniffi::setup_scaffolding!();
#[cfg(test)]
mod tests;
