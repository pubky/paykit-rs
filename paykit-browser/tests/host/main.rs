//! The browser host pieces of `paykit-browser`, run in a browser, and a native check that the
//! fetch transport's defaults are still those of the native transport.
//!
//! The host pieces exist only on `wasm32-unknown-unknown`. There, wasm-bindgen-test runs this
//! test binary in a browser page or in a dedicated worker; the runner's environment picks the
//! browser and the context (`rig/runner.mjs`), so one test binary runs in both. Natively the
//! binary holds only the check in `native.rs`; on other wasm32 targets it is empty.

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod clock;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod fetch;
#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod send;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod support;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod timer;
