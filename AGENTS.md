# Repository Guidelines (Paykit v0.2)

## Branch, Specs and Vocabulary
- `master` holds the Paykit v0.2 code and the Paykit v0.2 spec. Paykit v0.1 is no longer on it; it is kept under the `v0.1.*` tags. Work on feature branches cut from `master`, with PRs into `master`.
- **Paykit v0.2 is one protocol on the Pubky Dispatch.** Two specs define it:
  - **The Pubky Dispatch spec**, in `pubky/pubky-dispatch` under `spec/`: identities and `identity.json`, app certificates and records, receive keys, Shared Data Keys and key bundles, envelopes and the signed message frame, admission, the feed and the chain, claims and shared records, the HTTP API, push, export and import, and identity management. It knows nothing of payments.
  - **The Paykit spec**, in `specs/v0.2/`: what Paykit adds on the Dispatch. That is its scopes and the Dispatch permissions each needs, its message kinds and bodies, its collections and their policies, the payment flows, Allowances, recurring requests and labelled selling scopes.
  - In each, the spec decides behaviour, the wire format decides bytes, and the vectors are normative: every implementation reproduces every file of its set byte for byte. Paykit's set is `specs/v0.2/vectors/`; the Dispatch's set is `spec/vectors/` in `pubky/pubky-dispatch`, and is tested there.
- **Paykit never redefines the Dispatch's formats.** Where Paykit relies on a Dispatch rule, cite it and use the Dispatch crates; don't restate or re-implement it here.
- **The spec wins.** Where the code and a spec disagree, the spec is right: fix the code, or stop and raise a spec change. Never diverge from either spec silently.
- **Spec changes come first.** A spec change goes in its own PR, before any code that depends on it: to `spec/` in `pubky/pubky-dispatch` for the Dispatch, or to `specs/v0.2/` for Paykit. Vectors are regenerated only through such a change.
- `./THESAURUS.md` is the authority for Paykit domain language and says which terms are the Dispatch's. Use it before naming public APIs, docs sections, files, types, fields, endpoints, events or components.

## Project Structure & Module Organization
- The workspace root `Cargo.toml` pins resolver `2`, registers the members and holds the shared package metadata in `[workspace.package]`. `vendor/` holds the workspace's crate patch.
- **`paykit-lib`** holds Paykit's formats and rules, on `pubky-dispatch-core`. It is pure: no I/O, no clock, no global state, no async; time is always passed in. It covers:
  - Paykit's scopes, and the table of the Dispatch permissions each needs;
  - checking an app's own certificate, and the scopes each use of another app's certificate needs;
  - Paykit's labels and derivations;
  - its message kinds and their bodies;
  - its collections, their policies and their binding rules;
  - obligations, amounts and the payment rules.
- **`paykit-sdk`** holds Paykit's payment flows and their state, on `pubky-dispatch-client` and `pubky-dispatch-signer`. It covers:
  - requests, acceptance, rejection, cancellation, proofs and receipts;
  - attempts on claims, and recurring requests;
  - Allowances and the ledger;
  - Private Payment Lists, and labelled selling scopes;
  - receiving and re-sends;
  - the Paykit side of approval: the scopes an app asks for, and the permissions `paykit-lib` derives from them, which the signer signs.
- **`paykit-router`** plans, ranks and executes payment routes for a wallet. It is a layer above `paykit-lib` and `paykit-sdk`: neither depends on it.
- **`paykit-browser`** holds the `wasm32-unknown-unknown` build support (the browser random number backends), the first browser host pieces (a clock, a timer, a `Send` bridge, a panic hook, and a `fetch` transport and a durable store on the Origin Private File System, sealed under a data key kept wrapped in IndexedDB, for the Dispatch client, Rust items on wasm32 only, not exported to JavaScript), and the tests that run Paykit in browser engines. It is `publish = false`. It depends on `paykit-lib` and `paykit-sdk`, never the reverse. The `Browser` workflow checks it: a dependency of either crate that does not build for wasm32 fails it, and so do a native networking or TLS crate in their wasm32 dependency graph (the list in `paykit-browser/rig/check-wasm-deps.sh`) and a std clock that panics on wasm32 in their code (the list in `paykit-browser/rig/wasm-clippy/clippy.toml`). Its test harness bundle, the workspace member `paykit-browser/rig/harness` (`paykit-browser-harness`, also `publish = false`), is test rig code: empty on every target but `wasm32-unknown-unknown`, it runs Paykit in a dedicated worker of a page served under a strict Content Security Policy.
- **`paykit-browser-js`** is the Rust half of the browser package: the binding crate for JavaScript in a browser, on `paykit-browser` and `paykit-sdk`, never the reverse. It is `publish = false`. `src/exports` is all that JavaScript calls: the tables under "Calls" in its README list it, `src/calls.rs` checks that they do, and "What is missing" there lists what isn't exported yet. An export only reads its arguments, makes one call and gives its answer as a plain value; its crate docs list the modules that hold the rules. Code that JavaScript calls or that calls JavaScript compiles on `wasm32-unknown-unknown` only; everything else compiles and is tested natively. Its errors keep the cases and codes of `paykit-ffi`: `tests/errors.rs` compares the two and the host guide's "Wallet errors" table, so a change of one is made in both. No identity secret enters it, and it never turns on `paykit-lib`'s `signer` feature. The `Browser` workflow checks its wasm32 build as it does that of `paykit-browser`.
- **`paykit-browser-npm`** is the npm package for browsers, `@synonymdev/paykit-browser`, on the WebAssembly module of `paykit-browser-js`. `src/worker.ts` runs the module in a worker with the payment method's rules that answer at once, `src/client.ts` makes the page's calls there, `src/bridge` holds what the two tell each other, and `src/homeserver.ts` is an optional Homeserver reader. What may have been paid or sent never reads as not done: a call under way when the worker ends rejects as `OutcomeUnknown`, and the package never repeats a call and never makes up a `null` or a `NotSubmitted`. Nothing of the user's goes to the console or into an error that the package makes. It is `"private": true`, has no runtime dependency, and pins its development dependencies to exact versions. The types are written by hand. A change of what crosses in `paykit-browser-js` changes them, and their docs, in the same PR: the tests of that crate write samples of it, and the checks of the package hold the types to them. Nothing compares the answer and the argument types of each call, or the types of what the host gives a wallet: compare those by hand, as the package's README says. The TypeScript examples in that README are compiled by `npm run pack:check`. Never edit `src/calls.gen.ts`, `test/answers.gen.ts` and `test/inputs.gen.ts` by hand: those tests write them (see the commands below). The `Browser` workflow builds the package and checks it. No test runs it in a real browser yet.
- **The Dispatch crates** live in `pubky/pubky-dispatch`:
  - `pubky-dispatch-core`: the stateless Dispatch formats and checks;
  - `pubky-dispatch-client`: the app side of the Dispatch, with its `StateStore`;
  - `pubky-dispatch-signer`: identity management.

  Depend on them as git dependencies pinned to a commit (`rev`). Never vendor or copy them into this repository.
- **Dependencies point one way:** Paykit depends on the Dispatch, never the reverse. `paykit-sdk` builds on `paykit-lib`; `paykit-lib` depends on no Paykit crate. Something that a protocol other than payments would also need belongs in the Dispatch, through a Dispatch spec change, not here.
- In each crate, `src/lib.rs` is the public re-export facade and feature modules under `src/` hold the implementation. Name modules after protocol sections (`scopes`, `kinds`, `collections`, `allowances`).
- The language bindings are built on the SDK: `paykit-ffi` for Swift and Kotlin, and `paykit-react-native`, generated from `paykit-ffi`. Keep the SDK API easy to bind: plain owned types, no lifetimes in public structs, async only at the edges, and explicit structs and enums rather than loosely typed maps.

## Build, Test, and Development Commands
- `cargo fmt --all` : required before submitting changes.
- `cargo clippy --workspace --all-targets --all-features -- -D warnings` : warnings are errors; fix them, or allow one locally with a comment that justifies it.
- `cargo test --workspace --all-features` : unit, integration and doc tests; use `cargo test -p <crate> mod_name::case` for focused runs.
- `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features` : public API docs must build without warnings.
- `npm ci --ignore-scripts`, `npm run typecheck`, `npm run lint` and `npm test`, in `paykit-browser-npm` : the checks of the npm package for browsers that need no build.
- `npm run build`, `npm run module:check` and `npm run pack:check`, there too : build the package with its WebAssembly module, check it against that module, and check what npm would pack. They need `jq` and `wasm-bindgen` at the version in `Cargo.lock`, as the package's README says. Never run `npm publish`.
- `PAYKIT_BROWSER_WRITE_SHAPES=1 cargo test --locked -p paykit-browser-js --lib` : writes the samples and the table of calls in `paykit-browser-npm` again, after a change of what crosses to JavaScript. Without the variable the same tests only compare them.
- The tests that run against the Dispatch service need PostgreSQL: set `PUBKY_DISPATCH_TEST_DATABASE_URL`. Without it they are skipped, and the scripted Dispatch tests still run. CI also sets `PUBKY_DISPATCH_REQUIRE_DB=1`, so that a missing database fails them.

## Coding Style & Naming Conventions
- Follow Rust 2021 defaults: four-space indentation, snake_case for functions and modules, UpperCamelCase for types and traits, SCREAMING_SNAKE_CASE for consts.
- Every public item has `///` docs; each crate sets `#![deny(missing_docs)]` and `#![forbid(unsafe_code)]`.
- Keep files ASCII. Copy Paykit vocabulary spellings from `THESAURUS.md`, and wire names (`paykit.payment_request`, `payer_activity`, `paykit_allowance_execute`) exactly as the wire formats spell them.
- Cite the rule a piece of code enforces by its section, naming the spec: `(Paykit spec 3.1)`, `(Paykit wire 4.5)`, `(Dispatch spec 3.5)` or `(Dispatch wire 7.4)`.

## Backends
- Paykit v0.2 has two backends and no others: the **Pubky Homeserver** and the **Pubky Dispatch**. Do not add generic transport traits, feature-gated transport adapters or alternate-backend seams. The one exception is the `local-dispatch` feature, for local development: it may send to one Dispatch on the developer's own machine, and no published build enables it.
- **The Pubky Dispatch** is reached only through `pubky-dispatch-client`: its request signing, response checks, operation batches, feed, `StateStore` and admission. Paykit adds no HTTP client of its own for the Dispatch.
- **The Homeserver** holds long-term public data. Homeserver calls take concrete Pubky SDK handles (`pubky::PubkySession` for authenticated writes, `pubky::PublicStorage` for unauthenticated reads), and a missing file reads as `None`. Payers read public Payment Endpoints from app records on the Homeserver (Paykit spec 4).
- Session creation, capability scope and key storage remain the caller's responsibility; document that on each API that takes a session or a key. Transport timeouts are configured by the caller on the HTTP or Pubky client. The protocol's own deadlines, such as claim deadlines and `server_time_in` conditions, come from the specs and use service time.

## Paths and Labels
- The Dispatch's paths are the Dispatch's (Dispatch spec 4.1): `identity.json`, app records and app backups live under `/pub/pubky-dispatch/v1/` and `/priv/pubky-dispatch/v1/`. Take them from the Dispatch crates; never build them here.
- Paykit uses the Dispatch app record and optional backup paths. Each app manages its own contact details (Paykit spec 2, 3.4, 17.10).
- Paykit's own files at the Homeserver live in Paykit's own folders under `/priv/paykit/v1/`, never in the Dispatch's. An app asks for the folders of its scopes at approval (Paykit spec 3.4); take them from `PaykitScope::homeserver_folder`.
- Paykit's own signed formats and derivations use labels under `paykit/v1/`, such as `paykit/v1/executor-grant` and `paykit/v1/obligation` (Paykit spec 10, Paykit wire 1.5). Never sign or derive a Paykit format under a `pubky-dispatch/v1/` label (Dispatch spec 1).

## Messages and Shared State
- Sealing, opening, the message frame and the common message checks are the Dispatch's (Dispatch wire 4 and 5.1), and come from `pubky-dispatch-core`. A receiving app runs those checks, then Paykit's, before acting on a message; a message that fails a check is dropped as that check says, and is never partly applied.
- Paykit's kinds are `paykit.<name>`, plus extension kinds `<prefix>.<name>` under a `paykit_ext:<prefix>` scope, which carry no Paykit payment semantics (Paykit spec 3.3 and 5). Which scope sends and which receives each kind is the table of Paykit spec 3.3; a payer's replies are narrowed by label (Paykit spec 3.4). Bodies are Paykit wire 4.
- A kind stored in an activity record is at most 16 KiB (Paykit spec 5). Envelope sizes are the Dispatch's.
- Paykit's collections use the fixed policies of Paykit spec 6; apps ignore a record whose policy or label doesn't match. Destinations come only from the payee: no own app can redirect a payment by writing shared state (Paykit spec 6).
- The record write a received message causes and the cursor move past it go in one batch (Dispatch spec 8.2). Every payment follows the paying order of Paykit spec 7.2.

## Error Handling
- **No panics on network input.** Data from the network, from decrypted plaintext or from the state store is never `unwrap`ped, `expect`ed or indexed unchecked; arithmetic on it is checked. Amounts are exact scaled integers (Paykit wire 1.2) and fail closed on overflow.
- **`paykit-lib`** has one error type for Paykit's rules. Its messages name the Paykit section of the rule that failed. A failure from `pubky-dispatch-core` is carried as the Dispatch's error, not re-described. Any exhaustive `match` covers every variant.
- **`paykit-sdk`** has its own error type. It separates:
  - Dispatch failures from `pubky-dispatch-client`, carried as that crate reports them, error codes and retry rules included;
  - Homeserver failures, state store failures and rail failures;
  - local refusals under Paykit's rules, such as a destination from an app that isn't current, an expired list or an Allowance limit;
  - a conflict the caller resolves by re-reading and recomputing.
- Distinguish caller-supplied input that fails structural checks from network data that turns out to be malformed, so callers can tell a bug in their own input from a misbehaving counterparty or service.
- Error text never quotes decrypted plaintext, secret keys or the body of a document that failed to parse; name the member and the rule instead.

## Testing Guidelines
- Rely on the standard Rust test harness; embed minimal examples in doc comments so `cargo test` exercises them.
- Name tests `test_<feature>_<case>()`, for example `test_scopes_reject_request_with_label`.
- **Every rule gets a positive and a failure-path test.**
- **Vectors:** `paykit-lib` has one test per file of Paykit's set in `specs/v0.2/vectors/`, reading the file from that folder rather than copying it. Every deterministic value is rebuilt byte for byte, and every rejection case is refused for its stated rule. The Dispatch's set is tested in `pubky/pubky-dispatch`.
- **Test-only code stays test-only:** fault injection, the fake rail and any fixed randomness the vectors need go behind `cfg(test)` or a test-only feature that no production build enables.
- **End-to-end tests** run the Paykit flows on `pubky-dispatch-harness`, against its scripted Dispatch and, with a database, the Dispatch service (see above). Tests that need something CI can't start yet are `#[ignore]`d with a reason, so CI skips them, and are turned on once it is available. No service code is committed here for them.
- Aim for full coverage of serialization, parsing and signature paths: they handle network data.
- **Request counts:** `paykit-sdk/tests/request_counts` counts the requests and rounds of each user action, against its committed files under `observed/` and the Paykit spec 14 targets in `targets.rs`; its `README.md` explains both. Run `cargo test -p paykit-sdk --test request_counts` before opening a PR that touches `paykit-sdk` or moves the pinned `pubky-dispatch` commit. Never write the observed counts again, or edit a target or a known gap, to make CI pass. A target changes only with Paykit spec 14, or when a known gap closes or shrinks. `GROWTH_GAPS` (`growth.rs`) records how an action's store work grows with the wallet's history: that growth may only shrink. The fixed part, which is the same at both history sizes, is recorded like any observed count, with the reason for a change under `Performance impact`.

## Comments, Docs and Public Material
These rules apply to everything that goes into this repository: code, comments, docs, test names and commit messages.
- **The reference prototype stays private.** It is shared separately. Port code from it with production error handling and docs; never commit, vendor, push or publish it, or any part of it, including its service or test harness.
- **No internal identifiers or process words.** Do not carry over review or work identifiers (short letter-and-number tags such as `F54` or `G107`), process words such as "PLAN", "phase", "finding" or "prototype only", or reviewers' names. Cite spec and wire sections instead.
- Keep earlier material out: no v0.1 security details and no references to older internal PRs.

## Commit & Pull Request Guidelines
- Use imperative, present-tense commit titles of at most 72 characters (e.g., `Add the Paykit scope and permission table`).
- Each PR describes its motivation, lists its protocol impact, and cites the Paykit and Dispatch sections it implements; include the `cargo fmt`, `cargo clippy` and `cargo test` results, or say what was skipped.
- Highlight changes to public structs, enums, error codes or scope strings, so the language bindings can follow.
- A PR that moves the pinned `pubky-dispatch` commit says why, and what changed in the Dispatch crates it uses.
- A PR that changes a file under `paykit-sdk/tests/request_counts/observed/` or the targets table (`paykit-sdk/tests/request_counts/targets.rs`) has a `Performance impact` entry: which action changed, by how many requests and rounds, and why.

## Security & Configuration Tips
- Never commit real keys or secrets; stub them with env vars or fixture files ignored by git. Test keys come from the vector sets.
- Treat certificate and scope checks, message checks, claims, Allowance evaluation and destination checks as sensitive: add comments describing assumptions about encryption, access control and durability to aid auditing.
- Secret keys never appear in `Debug` output, logs or error text, and are zeroized when dropped. Key storage is the Dispatch's rule (Dispatch spec 3.1), behind the host app's `StateStore`.
- Identity management is the Dispatch's, in `pubky-dispatch-signer`. Paykit gives the signer only its side of approval: the scopes an app asks for and the permissions they need (Paykit spec 3.2). An app refuses its own certificate when a permission or a required scope is missing; a reader of another app's certificate checks only the scopes that use names.
- Payment rails are outside Paykit. The SDK uses a narrow rail interface (pay an endpoint with an idempotency key; read the verified payment time) and never interprets Payment Endpoint Payloads.
- Identifiers are validated at construction and keep their inner field private, with no escape hatch that bypasses validation. A Payment Endpoint Identifier is ASCII letters and digits, `-`, `_` and `.`, at most 64 characters, and never `.`, `..` or `private` (Paykit wire 1.4).
