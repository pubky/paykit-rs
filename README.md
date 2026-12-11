# Paykit v0.2

[![CI](https://github.com/pubky/paykit-rs/actions/workflows/ci.yml/badge.svg?branch=v0.2)](https://github.com/pubky/paykit-rs/actions/workflows/ci.yml?query=branch%3Av0.2)

This branch builds Paykit v0.2. The current protocol and its crates, v0.1, live on
[`master`](https://github.com/pubky/paykit-rs/tree/master).

Paykit v0.2 is a payment protocol on the Pubky Dispatch, an inbox and coordination
service for Pubky identities. Senders write sealed, signed messages to an
identity's Dispatch, and the identity's own apps coordinate through it with claims
and shared records. The Pubky Homeserver keeps the identity's long-term public
data. Paykit adds its scopes, message kinds, collections and payment flows on
top. The design is a review candidate, not yet frozen.

## Specification

- **The Paykit spec**, in [`specs/v0.2/`](specs/v0.2/): what Paykit adds on the
  Dispatch. Its spec decides behaviour, its wire format decides bytes, and its
  vectors in [`specs/v0.2/vectors/`](specs/v0.2/vectors/) are normative.
- **The Pubky Dispatch spec**, in
  [`pubky/pubky-dispatch`](https://github.com/pubky/pubky-dispatch) under `spec/`:
  identities, apps and certificates, envelopes, admission, claims, shared
  records and the HTTP API. Paykit builds on it and never redefines it.

For canonical protocol vocabulary, see [THESAURUS.md](THESAURUS.md).

## Crates

| Crate | What it is |
| --- | --- |
| `paykit-lib` | Paykit's formats and rules, on `pubky-dispatch-core`: scopes and their Dispatch permissions, message kinds and bodies, collections and policies, obligations, amounts and the payment rules. No I/O, no clock. |
| `paykit-sdk` | The app SDK for wallets and seller apps, on `pubky-dispatch-client` and `pubky-dispatch-signer`: payment requests, proofs and receipts, recurring requests, Allowances, Private Payment Lists and receiving. |
| `paykit-browser` | The `wasm32-unknown-unknown` build support (the browser random number backends), the first browser host pieces for a host written in Rust, among them a durable store on the Origin Private File System, sealed under a data key kept wrapped in IndexedDB (wasm32 only, not exported to JavaScript), and the tests that run Paykit in browser engines. Not published; it depends on `paykit-lib` and `paykit-sdk`, never the reverse. The `Browser` workflow checks it. Its test harness bundle, the workspace member `paykit-browser/rig/harness` (`paykit-browser-harness`, not published), runs Paykit in a worker of a page under a strict Content Security Policy. |

The Dispatch's own crates live in `pubky/pubky-dispatch`. The crates here are being
built; none is published yet. Language bindings come later.

See the [Paykit host guide](docs/paykit-host-guide.md) for wallet setup and SDK outcomes.

## Development

```sh
cargo fmt --all
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features
```

Contributor rules are in [AGENTS.md](AGENTS.md).

## License

MIT. See [LICENSE](LICENSE).
