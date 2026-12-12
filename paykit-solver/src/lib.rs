//! # paykit-solver
//!
//! Paykit's route solver: given the routes a wallet can pay a Payee by, it ranks them in the
//! user's preference mode, `cheapest`, `fastest` or `most_private`, as
//! `specs/solver/solver-modes.md` specifies.
//!
//! - [`rank`] orders candidates by the facts adapters supply ([`Candidate`]); it knows no provider
//!   by name. The same function pre-ranks candidates before quoting, from indicative prices.
//! - [`bitcoin`] holds the Bitcoin rail checks and the direct and service-leg candidates moved
//!   from bitkit-core's `paykit_route` module, so a wallet gets the same routing from Paykit.
//! - [`token`] holds the direct and service-leg candidates for other assets, such as USDT on
//!   Arbitrum, the rest of that module's routing. When every candidate compared spends one
//!   asset, they compare in it with no rate; otherwise a debit in another asset is priced by the
//!   host's reference rates (solver-modes Section 2.1).
//!
//! It does no I/O and reads no clock: every function that depends on time takes it as an
//! argument. `paykit-lib` and `paykit-sdk` don't depend on it; routing is a layer above them
//! (`specs/v0.2/capabilities-and-routing.md` Section 1).

#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub mod bitcoin;
mod destination;
mod math;
mod rank;
pub mod token;

pub use rank::{
    ends_discovery, fits_deadline, rank, route_id, Atomicity, AtomicityFloor, Candidate, EtaBucket,
    Group, Mode, Policy, SolverError, TrustPolicy,
};
