//! # paykit-browser-js
//!
//! The start of Paykit's package for JavaScript in a browser: the binding crate between the
//! SDK and a page's dedicated worker. These parts need no browser, and build and are tested on every
//! target:
//!
//! - [`error`]: what a failed call means for the host, by the same cases and codes as the Swift
//!   and Kotlin bindings (`paykit-ffi`);
//! - [`input`]: how IDs, amounts and whole numbers are written in JavaScript, the options of a
//!   payment and of its preview, and what a payee passes: a request, a credit's options, a list;
//! - [`views`]: the shapes of what a page and its payment method get, such as a request or an error;
//! - [`refusals`]: the refusals a page was shown, kept for the user to confirm;
//! - [`enrollment`]: an app's request, its approval and its join, kept in the host's store;
//! - [`driver`]: the one owner of a wallet, which runs the page's calls in their order, and its
//!   requests to other people's servers in tasks beside them;
//! - [`feed`]: the loop that waits on the feed beside the calls, and hands the host what it reads;
//! - [`own_dispatch`]: whether the user's own Dispatch answers, which that loop goes by;
//! - [`method`]: the host's payment method as the SDK's `Rail`, which never lets a payment that
//!   may still be made be made again;
//! - [`payment`]: what a call that pays answers;
//! - [`store`]: waiting for a store that another tab or worker still holds;
//! - [`runtime`]: the worker's timer, clock and tasks, and how long a call to the host may take.
//!
//! Once a wallet has a driver, its messages are sent and its senders looked up with no further call.
//! The host runs [`Driver::follow_feed`](driver::Driver::follow_feed) to receive. It stores the
//! events of each read, and acknowledges them when the docs there say: the loop never does.
//!
//! Two parts are for `wasm32-unknown-unknown` only. `exports` is what JavaScript calls: enrollment,
//! and the calls of an open wallet. What it lacks is under "What is missing" in the crate's
//! README. `host` joins the rest to what the host gives in JavaScript: its Homeserver reader,
//! its payment method, its choice of wrapping key and the callback that takes what the feed loop
//! reads.
//!
//! The browser host pieces, such as the durable store and the `fetch` transport, are in
//! `paykit-browser`. The identity's signer stays outside the page: no identity secret enters
//! this crate.

#![forbid(unsafe_code)]
#![deny(missing_docs)]
// The compiler checks that the SDK's nested futures are `Send`, deeper than its default limit.
#![recursion_limit = "256"]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

#[cfg(all(test, not(target_arch = "wasm32")))]
mod calls;
pub mod driver;
pub mod enrollment;
pub mod error;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub mod exports;
pub mod feed;
mod flights;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub mod host;
pub mod input;
pub mod method;
pub mod own_dispatch;
pub mod payment;
mod peer_work;
pub mod refusals;
pub mod runtime;
pub mod store;
#[cfg(test)]
mod test_world;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod testing;
pub mod views;
