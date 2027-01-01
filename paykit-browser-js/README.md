# paykit-browser-js

`paykit-browser-js` is the start of Paykit's browser package: the Rust binding crate between
[`paykit-sdk`](../paykit-sdk) and JavaScript in a browser. It is not published yet, and it
exports nothing to JavaScript so far.

The crate docs in [`src/lib.rs`](src/lib.rs) list its modules. Only `host`, which calls the host's
JavaScript, is for `wasm32-unknown-unknown` alone. The rest builds and is tested on every target.

The browser host pieces, such as the durable store and the `fetch` transport, are in
[`paykit-browser`](../paykit-browser/README.md).

## Values

| Value | In JavaScript |
| --- | --- |
| A Pubky ID | its z-base-32 string |
| Any other ID, hash, key or byte string | a base64url string without padding |
| An amount | the SDK's decimal string, such as `"0.001"` |
| A time in Unix milliseconds, a count or another whole number | a number, refused above 2^53 - 1 and never rounded |

An input error names the field and never repeats its contents.

## Errors

`WalletError` has the cases and codes of the Swift and Kotlin bindings, which the
[host guide](../docs/paykit-host-guide.md#wallet-errors) lists. A failure's `context` is its code
and fixed words. No text an error shows comes from the SDK, the
network, the payment method or the store. Of the Dispatch service, only its error code is passed
on, as `service_code`. A failure the crate doesn't know is `OutcomeUnknown`, so a host reconciles
before it pays again.

## Enrollment

An enrollment goes from pending to approved to joined, under a random 16-byte reference the host
keeps. Each state is in the host's store before the step that relies on it, so a page that
closes at any point goes on with the same reference:

1. `begin` makes the app's keys and gives its App ID and the capabilities to ask for.
2. `prepare` signs the app request, bound to the user's sign-in.
3. `accept_approval` takes the identity the host verified at the sign-in and the bytes of the
   signer's claim. The same two again are fine; another identity or claim is a conflict.
4. `complete` loads the app, and joins it only if the store has none.

The store holds the app's own keys. The identity's keys stay with its signer: no call takes an
identity secret.

## The wallet in its worker

`Driver` owns the SDK's `Paykit`, which takes one call at a time:

- Calls run one after the other, in the order they were made. A read of the feed ends early when
  another call waits, and the next read goes on from there.
- The wallet waits for the payment method's `pay` only while no other call waits. Then it goes on,
  and the call that pays waits outside the wallet for the rest of the 30 seconds. If the method
  answers in that time, the call reads the outcome once the wallet had its turn to record it.
  Otherwise the payment stays pending, as after any `pay` that takes longer.
- A call made before a host callback has returned is refused as `Reentrant`: the wallet waits
  for that callback. What the callback goes on with later is an ordinary call, which waits for its
  turn. So the promise of `pay` may await one, but that of another callback may not: the wallet
  waits for it up to its limit.
- Closing answers every waiting call with `Closed`. The call under way ends first, without waiting
  for the payment method, and then the store is released.

The driver doesn't yet make the requests that the SDK leaves to its host (`Paykit::work_due`), so
messages a call queues aren't sent, and senders a received message waits for aren't looked up.

## Store

The host chooses a store's name and its wrapping key. Neither has a default.

- The browser keeps the name readable, so it must never contain the identity, the App ID or
  anything derived from them.
- The wrapping key is `"origin"`, for a key the browser keeps for the origin, or the host's own
  `CryptoKey`. A store opens only with the choice it was made with.
- While another tab or worker has the store open, opening it is tried again for about ten
  seconds. Then it fails with `InUse`.

## Host callbacks

A callback may return a promise or a plain value, except where its docs say that it answers at
once. `undefined` is never read as `null`. Of an error it throws, only the `code` is read.

The docs of `host_rail` in [`src/host/method.rs`](src/host/method.rs) list what a payment method
declares, its functions, their time limits and its error codes. Those of `JsHomeserver` in
[`src/host/homeserver.rs`](src/host/homeserver.rs) do so for the Homeserver reader.

The `proofJson` of a payment is decoded before it is signed, so a number can lose its spelling,
and a large one its value: `1.50` is signed as `1.5`, and an integer above 2^64 changes. It isn't
refused for that, because the money has already moved. Write any number that must survive exactly
as a string, such as `{"fee":"1.50"}`. The
[host guide](../docs/paykit-host-guide.md#the-payment-methods-proof) has the other limits of a
proof.

**A payment is never made twice** (Paykit spec 7.2). The wallet makes a payment again only once
the method's history has nothing of it, so:

- `payment` answers `null` only when `pay` was never called with the ID, also before the page was
  last loaded. If it can't tell, it throws.
- While a `pay` may still submit, its attempt isn't handed off again, and a history that has
  nothing of it counts as no answer.
- An answer that comes after the wallet stopped waiting is the method's answer to that handoff,
  never its history. The driver records it in its turn, and keeps it until the wallet's journal
  holds it.

The record of running calls is in the worker's memory. After the worker ends, the method's history
alone answers.

## Tests

```bash
cargo test --locked -p paykit-browser-js
CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER=wasm-bindgen-test-runner \
  cargo test --locked --target wasm32-unknown-unknown -p paykit-browser-js --lib
```

The second command runs the tests of `host` under Node, with the `wasm-bindgen-cli` version in
`Cargo.lock`. Opening a durable store needs a browser, and isn't tested here.

`tests/errors.rs` maps the same SDK errors through this crate and through `paykit-ffi`, and
compares them with each other and with the host guide's table. The `Browser` workflow
(`.github/workflows/browser.yml`) checks the `wasm32-unknown-unknown` build.
