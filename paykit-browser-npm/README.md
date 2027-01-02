# @synonymdev/paykit-browser

A Paykit wallet for a web page, in TypeScript. The wallet runs as WebAssembly in a worker of your page.
The package starts it, makes your calls there, and brings its questions back to your page.

**It isn't published yet, and `"private": true` in `package.json` makes npm refuse to publish it.** To try
it, [build it](#build-and-check-it) and install the file that `npm pack` makes. Know these limits first:

- It hasn't had a security review. **Don't use it for real funds** before that.
- It works only while your page is open. Nothing is received or sent after that.
- The browser may delete the store, with the app's keys, unless your page was granted persistent storage
  (`navigator.storage.persist()`). A deleted store
  [opens as a new one](../paykit-browser/README.md#durable-store), with no error.
- Every script of your origin is trusted. One that an attacker runs there can do all that the wallet can.
- No test runs the package in a real browser, opens its durable store, or uses a bundler. The tests run
  under Node, which has no such store.
- Not every part of Paykit is there, such as recurring requests. See
  [what is missing](../paykit-browser-js/README.md#what-is-missing).

## Set it up

Your code is in two places:

| Where | What is there |
| --- | --- |
| The worker | the wallet with its keys and its store, and the three functions of your payment method that answer at once |
| The page | the client that you call, the rest of your payment method, and the reads of Homeservers |

The worker needs a script of its own. `selectEndpoints`, `transfer` and `settlementId` are yours, as the
docs of `PaymentRules` in [`src/types/host.ts`](src/types/host.ts) describe them:

```ts
// paykit.worker.ts
import { servePaykit } from "@synonymdev/paykit-browser/worker";
import { selectEndpoints, settlementId, transfer } from "./payment-rules.js";

servePaykit({ selectEndpoints, transfer, settlementId });
```

The page starts that worker and connects to it. Here `paymentMethod` is your `PaymentMethod`, which the
same file describes, and `storeEvents` keeps what the events of the wallet say:

```ts
// wallet.ts
import {
  connectPaykit,
  type Paykit,
  type WalletCalls,
  type WalletHost,
} from "@synonymdev/paykit-browser";
import { pubkyHomeserver } from "@synonymdev/paykit-browser/homeserver";
import { Pubky, resolvePubky } from "@synonymdev/pubky";
import { paymentMethod, storeEvents } from "./app.js";

export const host: WalletHost = {
  storeName: "wallet",
  wrappingKey: "origin",
  homeserver: pubkyHomeserver({ client: new Pubky().client, resolvePubky }),
  paymentMethod,
};

/** Start a worker. Its wallets come from `completeEnrollment(host, ...)` and `openWallet(host, ...)`. */
export function startPaykit(): Promise<Paykit> {
  return connectPaykit(
    new Worker(new URL("./paykit.worker.js", import.meta.url), { type: "module" }),
  );
}

/** Bring `wallet` up to date. Do this each time you opened it. */
export async function catchUp(wallet: WalletCalls): Promise<void> {
  await storeEvents(await wallet.unacknowledgedEvents());
  let more = true;
  while (more) {
    const report = await wallet.receive();
    await storeEvents(report.events);
    more = report.more;
  }
  await wallet.flush();
  await wallet.resumePayments();
}
```

The example acknowledges no event and no outcome of a payment, so the wallet lists each again at the next
start. "Events" in the docs of `WalletCalls` says which events you may acknowledge, and when. After `catchUp`,
go on with `followFeed`, and with `flush` when its docs say.

All calls are in [`src/calls.ts`](src/calls.ts), and their docs say what your page must do around each. The
docs of `Paykit` in [`src/client.ts`](src/client.ts) are on the worker itself. Call `close` on a wallet you
no longer need: the worker keeps it open until then.

## Serve it

- **Use HTTPS**, or `localhost`. The store exists only in a secure context.
- **Send the Content Security Policy on the worker script's response too.** A worker goes by the policy of
  its own response, not by that of the page. This is the least that the package needs:

  ```text
  script-src 'self' 'wasm-unsafe-eval'; worker-src 'self'; connect-src 'self' https:
  ```

  The worker compiles WebAssembly, and so does `@synonymdev/pubky` on the page. `https:` is there because
  the wallet asks the Dispatches and Homeservers of everyone the user deals with. The package needs no
  `'unsafe-eval'` and no `blob:` worker.
- **Serve the `.wasm` file as `application/wasm`.** With another type it loads more slowly.

[Hosting](../paykit-browser/README.md#the-policy) explains the policy, which is tested there without this
package.

**On a plain page**, serve the folder `dist` as it is. An import map doesn't apply in a worker, so its script
imports the package by a URL, such as `./paykit-browser/worker.js`.

**With a bundler**, keep `new Worker(new URL(...))` in one expression, as above, with the file name that your
bundler expects. It has to find the worker's script, and the `.wasm` file that
`new URL("paykit_bg.wasm", import.meta.url)` names in the package. If it misses the second, serve that file
yourself and pass its URL to `servePaykit` as `wasmUrl`. With Vite, exclude the package from the pre-bundling
of dependencies (`optimizeDeps.exclude`), which can break such URLs.

## Connect the user's identity

`beginEnrollment`, `prepareEnrollment`, `acceptApproval` and `completeEnrollment` make your app one of the
user's apps, which their signer approves. Before the first one, store a `reference` of 16 random bytes. After
any failure, go on with the same one. [Enrollment](../paykit-browser-js/README.md#enrollment) has the steps.
Keep the App ID that `beginEnrollment` gives: once `completeEnrollment` gave you the wallet, `openWallet` opens
it again by that ID.

## Pay and ask for payments

Read [Paying a request](../paykit-browser-js/README.md#paying-a-request) and
[Asking for a payment](../paykit-browser-js/README.md#asking-for-a-payment) before you use these calls. The
rules that keep a payment from being made twice are:

- Call `payRequest` once for each approval of the user. Offer to pay again only when the `paid` of its
  `outcome` is `"No"`, with a new preview.
- Call `sendRequest` once for each order, which you saved first. Once it resolved, never send another.
  After the code `maybe_sent` or `worker_ended`, first find out whether it was made, as its docs say.
- A `null` of `confirmPayment` doesn't say that nothing was paid.

## When the worker ends

An error in the worker ends it. Each call under way then rejects with the code `worker_ended`, and **may have
had its effect**. The package repeats no call and starts no new worker. Connect a new worker, and then:

| The call | What to do |
| --- | --- |
| of an enrollment | Make it again with the same `reference`. |
| `payRequest` | **Don't make it again.** Open the wallet and bring it up to date, as `catchUp` does: `resumePayments` tells what became of the payment. |
| `sendRequest` | **Don't make it again.** Follow the steps in its docs, which tell whether the request was made. |
| any other | Open the wallet and bring it up to date. Then look at how things stand before you make the call again. |

A browser can also end a worker without telling the page. Then a promise stays open, and `terminate` ends the
wait. The docs of `Paykit` have the whole rule, and `isPaykitError` tells the package's errors from others.

## Answer the wallet

The docs in [`src/types/host.ts`](src/types/host.ts) say what each of your functions must do. For all of them:

- **The three functions in the worker answer at once**, never with a promise. The wallet waits for nothing
  while it asks them, and a message to the page would take a wait. The others may return a promise.
- **`null` is an answer, and never a failure.** From `payment` it says that `pay` was never called with that
  ID, and the wallet may then make the payment. From `get` it says that there is no such file. If you can't
  tell, throw. `undefined` counts as a failure.
- **The wallet waits 30 seconds for `pay`, and 10 for `get`, `payment`, `verify` and `paidBy`.** That
  includes the way to the page and back, so a busy page takes from it. Your function isn't cancelled: a `pay`
  that goes on may still make the payment, and its answer counts when it comes.
- **Don't wait for a call of the wallet in `get`, `payment`, `verify` or `paidBy`.** The wallet waits for
  them, so that call gets no turn. `pay` may wait for one after its first `await`, and `onRead` at any time.

## Read its values

- Amounts are decimal text. Never turn one into a number.
- A time or a count is a `WholeNumber`: a number, or its decimal text above 2^53 - 1. `BigInt` reads both.
- An answer can name people and amounts. Never log one whole, nor an error: the docs of `WalletError` in
  [`src/types/errors.ts`](src/types/errors.ts) say what of it you may log.

## Read Homeservers

`pubkyHomeserver` is optional. It reads with your own copy of `@synonymdev/pubky`, and is made for version
0.20.0. Its docs in [`src/homeserver.ts`](src/homeserver.ts) say whom it asks, and how old an answer can be.
In its place you can give any object with a `get`, as the docs of `WalletHomeserver` describe it.

## Keep the types right

The types are written by hand, and the Rust tests of `paykit-browser-js` hold them to the crate:

- They write samples of every object that the crate gives to `test/answers.gen.ts`, and of those that a
  page passes to a call to `test/inputs.gen.ts`. The compiler checks that the types allow each sample,
  and nothing that no sample has. It doesn't find a name that a page passes, such as a `kind`, whose type
  became any text.
- They write the names of the calls that the crate exports, and of their arguments, to
  `src/calls.gen.ts`. The compiler checks only that the interfaces in `src/calls.ts` have the same calls,
  each with as many arguments.
- Of what the host gives a wallet, and of a sign-in's `AuthRequest`, they compare only the names: those
  in `src/types` with those the crate reads.

`npm run module:check` also compares the names of the calls, and how many arguments each has, with the
module that was built, and `src/wasm/paykit.d.ts` with it.

Nothing else is compared, so compare these by hand:

- of each call in `src/calls.ts`, the order and the types of its arguments, and its answer: which type,
  whether it is a list, and whether it can be `null`. They are in
  [`paykit-browser-js/src/exports`](../paykit-browser-js/src/exports). `test/calls.test.ts` names the
  answers that can be `null`, also by hand;
- the types of the members that the host gives and of those of an `AuthRequest`, and the arguments and
  answers of the host's functions. They are in
  [`paykit-browser-js/src/host`](../paykit-browser-js/src/host) and
  [`src/input`](../paykit-browser-js/src/input);
- the size of a file in `src/limits.ts` and the time of a read in `src/homeserver.ts`. They are in
  [`host/homeserver.rs`](../paykit-browser-js/src/host/homeserver.rs) and
  [`runtime.rs`](../paykit-browser-js/src/runtime.rs).

Never edit the three files by hand. After a change of what crosses, the Rust tests fail until the files
are written again. From the root of the repository:

```bash
PAYKIT_BROWSER_WRITE_SHAPES=1 cargo test --locked -p paykit-browser-js --lib
```

Then run the checks below, and change the types and their docs until they pass.

## Build and check it

The build needs Rust with the target `wasm32-unknown-unknown`, `jq`, and `wasm-bindgen` at exactly the version
in `Cargo.lock`, on `PATH` or named in `WASM_BINDGEN`. From the root of the repository:

```bash
rustup target add wasm32-unknown-unknown
cargo install --locked wasm-bindgen-cli --version "$(paykit-browser/rig/wasm-bindgen-version.sh)"
```

Then, with the Node version in `.nvmrc`, in this folder:

```bash
npm ci --ignore-scripts
npm run typecheck
npm run lint
npm test
npm run build
npm run module:check
npm run pack:check
```

Only the last three need Rust. `build` writes `dist`. `module:check` runs it against the real WebAssembly
module, up to where a store would open. `pack:check` checks what npm would pack, and compiles the examples
above against it.

The `Browser` workflow (`.github/workflows/browser.yml`) runs the same. The Rust tests run with
`cargo test --locked -p paykit-browser-js`.
