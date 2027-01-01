//! # paykit-browser-js
//!
//! The start of Paykit's package for JavaScript in a browser: the binding crate between the
//! SDK and a page's dedicated worker. It exports nothing to JavaScript yet. It holds the parts
//! that need no browser, which build and are tested on every target:
//!
//! - [`error`]: what a failed call means for the host, by the same cases and codes as the Swift
//!   and Kotlin bindings (`paykit-ffi`);
//! - [`input`]: how IDs, amounts and whole numbers are written in JavaScript;
//! - [`enrollment`]: an app's request, its approval and its join, kept in the host's store.
//!
//! The browser host pieces, such as the durable store and the `fetch` transport, are in
//! `paykit-browser`. The identity's signer stays outside the page: no identity secret enters
//! this crate.

#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

// A dependency for the browser random number backends its Cargo.toml selects in a wasm32 build.
use paykit_browser as _;

pub mod enrollment;
pub mod error;
pub mod input;
