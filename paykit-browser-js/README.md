# paykit-browser-js

`paykit-browser-js` is the start of Paykit's browser package: the Rust binding crate between
[`paykit-sdk`](../paykit-sdk) and JavaScript in a browser. It is not published yet, and it
exports nothing to JavaScript so far.

It holds the parts of the binding that need no browser, which build and are tested on every
target:

| Module | What it is |
| --- | --- |
| `error` | `WalletError`: what a failed call means for the host, with the cases and codes of the Swift and Kotlin bindings. The [host guide](../docs/paykit-host-guide.md#wallet-errors) lists them. |
| `input` | The form of each value in JavaScript (below). |
| `enrollment` | `Enrollment`: an app's keys and signed request, the signer's approval, and the join. |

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

A failure's `context` is its code and fixed words. No text an error shows comes from the SDK, the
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

## Tests

```bash
cargo test --locked -p paykit-browser-js
```

`tests/errors.rs` maps the same SDK errors through this crate and through `paykit-ffi`, and
compares them with each other and with the host guide's table. The `Browser` workflow
(`.github/workflows/browser.yml`) checks the `wasm32-unknown-unknown` build.
