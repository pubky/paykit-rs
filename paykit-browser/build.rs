//! Gives this crate's wasm32 integration test targets (`tests/`) a 2 MiB stack instead of the
//! linker's 1 MiB default. `rustc-link-arg-tests` does not reach the library's unit-test binary,
//! which keeps the 1 MiB default.
//!
//! The network flow in `tests/dispatch_flow/` is the deepest of the test targets measured; the
//! store targets were not measured. Measured with rustc 1.100.1 and `-zstack-size`, in
//! Chromium, Firefox and WebKit, in a page and in a dedicated worker, in steps of 64 KiB: its
//! debug test build passes at 640 KiB and fails at 576 KiB, and those of the flows in
//! `tests/request_flow/` and `tests/pay_flow/` pass at 576 KiB and fail at 512 KiB
//! (`--release`, in steps of 32 KiB: each passes at 192 KiB and fails at 160 KiB). That fits
//! the default with about 37 percent to spare; 2 MiB is more than three times the largest need
//! measured, so a test path a little deeper than these does not trap. The setting is for the
//! test binaries only: a web app that links Paykit into its own WebAssembly module sets that
//! module's stack size itself.
//!
//! This linker argument comes after those of `RUSTFLAGS`, so it wins over them, as the initial
//! value of `__stack_pointer` in the measurement binaries showed. To measure again, edit the
//! `TEST_STACK_BYTES` const below to each size and build.

/// The stack size of the wasm32 integration test binaries, in bytes.
const TEST_STACK_BYTES: u32 = 2 * 1024 * 1024;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("wasm32") {
        println!("cargo:rustc-link-arg-tests=-zstack-size={TEST_STACK_BYTES}");
    }
}
