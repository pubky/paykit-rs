# paykit-browser-js

`paykit-browser-js` is the Rust half of Paykit's browser package: the binding crate between
[`paykit-sdk`](../paykit-sdk) and JavaScript in a browser. It enrolls an app, opens its wallet and
receives with it. It pays one-time Payment Requests, sends them and credits their payments, and
shares Private Payment Lists. It isn't published, and [what is missing](#what-is-missing) is
below.

A page uses this crate through the npm package
[`paykit-browser-npm`](../paykit-browser-npm/README.md), which runs it in a worker and has the same calls.
This README is on the crate itself. Through the package, this is different:

- `selectEndpoints`, `transfer` and `settlementId` of the payment method are in the worker's script, and the
  host's other functions are on the page;
- a wallet stays open until the page closes it, also when nothing on the page refers to it;
- a call under way when the worker ends rejects with the code `worker_ended`. **It may have had its effect,
  whatever this README says of other errors.** The
  [README of the package](../paykit-browser-npm/README.md#when-the-worker-ends) says what to do then.

The crate docs in [`src/lib.rs`](src/lib.rs) list its modules. Only `exports`, which is what
JavaScript calls, and `host`, which calls the host's JavaScript, are for `wasm32-unknown-unknown`
alone. The rest builds and is tested on every target.

The browser host pieces, such as the durable store and the `fetch` transport, are in
[`paykit-browser`](../paykit-browser/README.md).

## Calls

Everything runs in the page's dedicated worker. These functions give a wallet, and take `host`, an
object with `storeName` and `wrappingKey` ([Store](#store)). The two that open a wallet also need its
`homeserver` and `paymentMethod` ([Host callbacks](#host-callbacks)), and take `extraPorts`, the
ports other than 443 a Dispatch may use.

| Function | Resolves with |
| --- | --- |
| `beginEnrollment(host, reference, scopes)` | `{ appId, capabilities }` |
| `prepareEnrollment(host, reference, authRequest, scopes)` | `{ appId, requestHash, signedRequest }` |
| `acceptApproval(host, reference, identity, claim)` | `undefined` |
| `completeEnrollment(host, reference)` | a `Wallet` |
| `openWallet(host, appId)` | a `Wallet`, of an app that joined |

`scopes` names the Paykit scopes to ask for, such as `{ pay: true, manageContacts: true }`. The
others are `request`, `allowance`, `allowanceExecute`, `contacts` and `recovery`, and the lists
`requestLabels` and `extensions`. `authRequest` is `{ clientId, clientKey, capabilities, secret }` of
the user's sign-in.

**Each time it opened a wallet, the page calls `receive` or `followFeed`, and from then on `flush` as
[When to call `flush`](#when-to-call-flush) says.** Otherwise what an earlier page left isn't sent, such
as a request that was `Kept` ([Asking for a payment](#asking-for-a-payment)).

A `Wallet` has these calls:

| Call | What it does |
| --- | --- |
| `close()` | closes the wallet and releases its store |
| `keepPeer(peer)`, `removeKeptPeer(peer)`, `removeReply(peer)` | adds a contact, removes one, or removes the grant to reply |
| `keepPeers(peers)`, `removePeers(peers)` | the same for many, with `{ peer, error }` for each |
| `allowList()`, `keptPeer(peer)` | lists who may write to the user, and tells whether one is a contact |
| `block(peer)`, `unblock(peer)`, `blockedCounterparties()` | blocks, unblocks and lists |
| `receive()` | reads the feed once |
| `followFeed(onRead, signal)` | reads the feed whenever it shows something ([Following the feed](#following-the-feed)) |
| `unacknowledgedEvents()`, `acknowledgeEvents(id)` | lists the events the host still has to acknowledge, and acknowledges up to one |
| `notices()`, `acknowledgeNotice(id)` | lists what the user should see, and ends one |
| `flush()` | has every queued message tried once |
| `messageDelivery(id)`, `messageDeliveryAfterTry(id)` | tells where a message stands, now or after its try |
| `requests()`, `request(id)` | lists the one-time Payment Requests the user received, and reads one |
| `requestDestinationPreview(id, options)` | shows where a request can be paid to, for the user to approve |
| `payRequest(id, options)` | pays what the user approved ([Paying a request](#paying-a-request)) |
| `confirmPossiblyCancelled(id, ref)` | lets a payment that was started go on, though the payee may have cancelled its request |
| `rejectRequest(id, reason)`, `cancelRequest(id, reason)` | dismisses a request, or ends one that may be accepted already |
| `resumePayments()` | brings every open payment up to date with the payment method |
| `paymentOutcomes()`, `acknowledgePaymentOutcome(outcome)` | lists the outcomes the host still has to acknowledge, and acknowledges one |
| `payments()`, `payment(attemptId)` | lists the payments in the wallet's journal, and reads one |
| `receipts()`, `requestReceipts(id)` | lists the receipts of the payees, all or those for one request |
| `sendRequest(to, draft)` | asks someone for a payment ([Asking for a payment](#asking-for-a-payment)) |
| `cancelSentRequest(record, reason)` | cancels a one-time request the user sent |
| `payeeActivity()` | lists the one-time requests the user sent, and the payments they received without one |
| `verifyPayment(record)` | tells when a payment was made, and credits nothing |
| `confirmPayment(record, options)` | credits a payment, and sends the payer a receipt |
| `retainedPayeeReceipts()` | lists the receipts the user issued |
| `publishListTo(recipient, endpoints)`, `withdrawListFrom(recipient)` | shares a Private Payment List with one contact, or ends that ([Sharing a Private Payment List](#sharing-a-private-payment-list)) |

- Each returns a promise. It rejects with an error's plain object ([Errors](#errors)), and none
  throws.
- Everything that crosses can be copied by `postMessage`, except the host's callbacks, its
  `AbortSignal` and the `Wallet`.
- Hold on to a `Wallet` while it is in use. One that nothing refers to closes once JavaScript
  collects it. Don't count on that while `followFeed` runs: the loop holds `onRead`, and through it
  mostly the wallet. Only `close`, the signal, an answer that isn't `true` or the app's removal ends
  it then.

## Values

| Value | In JavaScript |
| --- | --- |
| A Pubky ID | its z-base-32 string |
| Any other ID, hash, key or byte string | a base64url string without padding |
| An amount | the SDK's decimal string, such as `"0.001"` |
| A time in Unix milliseconds, a count or another whole number | a number, never rounded. Above 2^53 - 1, one from the page is refused, and one from the wallet comes as its decimal text |

An input error names the argument or its member in `field`, and never repeats its contents.

## Errors

An error has the cases and codes of the Swift and Kotlin bindings, which the
[host guide](../docs/paykit-host-guide.md#wallet-errors) lists: the case in `kind`, and the code of a
failure in `code`. A failure's `context` is its code
and fixed words. No text an error shows comes from the SDK, the
network, the payment method or the store. Of the Dispatch service, only its error code is passed
on, as `serviceCode`. A failure the crate doesn't know is `OutcomeUnknown`, so a host reconciles
before it pays again.

## Enrollment

An enrollment goes from pending to approved to joined, under a random 16-byte reference the host
keeps. Each state is in the host's store before the step that relies on it, so a page that
closes at any point goes on with the same reference:

1. `beginEnrollment` makes the app's keys and gives its App ID and the capabilities to ask for.
2. `prepareEnrollment` signs the app request, bound to the user's sign-in.
3. `acceptApproval` takes the identity the host verified at the sign-in and the bytes of the
   signer's claim. The same two again are fine; another identity or claim is a conflict.
4. `completeEnrollment` opens the app's wallet, and joins the app only if the store has none.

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
  waits for it up to its limit. The `onRead` of `followFeed` may call the wallet and await that at any
  time, since the wallet doesn't wait for it.
- Closing answers every waiting call with `Closed`. The call under way ends first, without waiting
  for the payment method, and then the store is released.
- Once the identity's signer removed the app, a call that needs its approval answers `app_removed`.
  The calls that only read or acknowledge what the wallet holds still run, so the app can show that,
  and store and acknowledge its events.

### Messages and look-ups

A call only queues its messages. Tasks beside the calls send them with no further call, one task
for each contact, so a contact that can't be reached holds up nobody else. The same tasks look up the
senders that received messages wait for.

- `flush` has every queued message tried once, also those whose contact couldn't be reached
  before, and waits for that.
- `messageDeliveryAfterTry` tells where one message stands after its try.

#### When to call `flush`

- After a read of the feed, by `receive` or `followFeed`, whose report shows another `generation` or
  `sequence` than the report before it. The first report after the wallet was opened counts as one.
- When the network is back.
- Before the page goes away.

Only a `flush` sends what a `receive` queues by itself, such as the renewal of a Private Payment List or
a list that a failed call kept. That moves the `sequence`, so the next report asks for the `flush`.
Don't call it after a read that brought nothing: each `flush` asks again for every contact that can't be
reached.

### Paying a request

1. Show the user a destination of `requestDestinationPreview(id, {})`, with its `amount` and each
   refusal in its `confirmations`.
2. Once the user approved it, call `payRequest(id, { destination, confirmed })` with that destination,
   unchanged, and the `ref` of each refusal the user confirmed. The `confirmations` inside the
   destination confirm nothing. If what was shown changed since, nothing is paid. The call rejects
   with `destination_changed`, or with `public_endpoint_changed` if the payee replaced a public
   endpoint, and the page previews again.
3. Look at the `outcome` of what it resolves with. **The page offers to pay again only when
   `outcome.paid` is `"No"`, with a new preview.** With `"Yes"` it is paid, with `"Maybe"` it may be,
   and `outcome.kind` says what to show.
4. Store the outcome, then acknowledge it by passing it back exactly as it came.

One refusal has no `ref`: the user confirms `identity_unconfirmed` by the option
`unconfirmedIdentity: true` of the preview and of the payment.

A promise that rejects says that this call paid nothing, except with the npm package's code `worker_ended`:
then this call may have paid. An earlier attempt may also have paid, which the error's `code` says. The
package never calls `payRequest` by itself, and the page calls it only when the user approved a payment.

Call `resumePayments` each time the wallet was opened, once a read of the feed has no `more`. It
settles the payments that a closed page left open. While the request of one is `held`, it doesn't give
the method that payment again, because the payee may have cancelled the request unseen. Ask the user,
and after their yes call `confirmPossiblyCancelled` with the `ref` in `held`, then `resumePayments`
again. A payment that wasn't started yet takes the same `ref` in `confirmed`.

The docs of `payRequest` in
[`src/exports/wallet/payments.rs`](src/exports/wallet/payments.rs) list each outcome. What the page
does when a call rejects is there, and in the docs of `requestDestinationPreview`.

### Asking for a payment

1. Save the order with a Payment Reference of its own, which no other order has. Take a payment
   endpoint of its own too: where two payers can pay one address, one of them can claim the other's
   payment.
2. Call `sendRequest(to, draft)` once, where `draft` is such as
   `{ amount: { asset: "btc", value: "0.001" }, paymentReference, destination: { kind: "Endpoints",
   endpoints: [{ identifier, payload }] } }`. Once it resolved, the request is made. Store the
   `requestHash` of its `request` on the order, and never send a second one, whatever its `delivery`
   says: the payer could pay both. One that is `Kept` goes by itself once a `receive` succeeds.
3. After a `receive`, find the order in the `entries` of `payeeActivity` by that hash. Its `status`
   says how it stands. `ProofReceived` is only the payer's word that they paid.
4. Call `confirmPayment(record, {})` with the `record` of that entry. An ID says that the payment is
   credited and its receipt goes to the payer, and the entry becomes `Receipted`. To call it again is
   safe: one payment is credited once. `verifyPayment(record)` looks at the payment the same way, and
   credits nothing.

**If `sendRequest` rejects, no request was made and none goes out later, except with the code
`maybe_sent`, and with `worker_ended` of the npm package.** Those two don't say, and after a page that ended
during the call nobody knows either. Don't send the request again then: the docs of `sendRequest` have the
steps that tell whether it was made.

**A `null` of `confirmPayment` or `verifyPayment` never means that nothing was paid.** Where the wallet
refuses a credit as `maybe_credited` or `settlement_bucket_full`, only the user can confirm it, for
each payment by itself. The docs of `confirmPayment` say what the page shows, and how it passes that on.

`cancelSentRequest` stops no payment that the payer already started. Its proof can still come, and
counts. So before the page asks for the same order again, it waits, and takes a new Payment Reference.

Everything the payer wrote, such as a `stopReason`, is their text: show it as text, never as markup,
and keep it out of logs. The docs of each call are in
[`src/exports/wallet/payee.rs`](src/exports/wallet/payee.rs). What a draft, the options and a list
may have is in [`src/input/payee.rs`](src/input/payee.rs).

### Sharing a Private Payment List

`publishListTo(recipient, endpoints)` gives one contact their whole list, an array of
`{ identifier, payload, singleUse }`, in place of an earlier one. `singleUse` is always there, and
`true` for an address or an invoice made for one payment of this contact. Take a new one for each
list that changes, and never give one to two contacts. `endpoint_reused` refuses one that is in a list
shared now. `withdrawListFrom(recipient)` ends the sharing. After most errors of either call the wallet
can have kept the list or the withdrawal, and a later `receive` and [`flush`](#when-to-call-flush)
still send it: never tell the user that nothing will be shared, treat the endpoints as given out, and
call again with what the user wants last.

### Previews and payments in the driver

`Driver::preview` is for a call that shows where a payment can be made to, and `Driver::pay` for one
that pays. Both refuse a payment method that keeps no history. The other calls go on while the
payee's servers are asked. The call runs anew after that, and only its last run writes.

`Driver::pay` answers a `PaymentResult`. A refusal is in its `outcome`, also that of a removed app.
When the method answered `Paid` and the wallet couldn't record it yet, the outcome is
`PaidUnreported`: show the payment as made, and don't pay again. The wallet records it later.

### Events

An event is `{ id, family, kind }`, with the fields of its `kind` beside them if it has any here. Its
`kind` is the name it has in the Swift and Kotlin bindings, and `Other` is an event this version
doesn't know. A page must take a `kind` it doesn't know like `Other`: store its `id`, and acknowledge
it as usual.

### Following the feed

`followFeed(onRead, signal)` reads the feed, and then again each time it shows something, until the
host's `AbortSignal` or the wallet's closing ends it. It waits on the feed without the wallet, so the
calls go on meanwhile. One such loop runs at a time, and a second one ends at once. It gives `onRead`
each read as `{ report, error }`, one of them `null`, and reads again once that answered `true`. Any
other answer and every error of `onRead` end the loop. A failed read is handed over too, and after
`true` it is tried again once a pause is over.

While the user's own Dispatch doesn't answer, the reads leave the wallet to the other calls. After a
request without an answer, the loop and each `receive` first ask, without the wallet, whether the
Dispatch answers again. If it doesn't, `onRead` gets the error of a read without an answer, and
`receive` rejects with it. Go on reading all the same. If the account was started again at another
Dispatch, or the signer removed the app, the wallet finds that out at the user's Homeserver, where it
looks at most every ten minutes. It then follows the account, or ends with `app_removed`.

Three things still hold the wallet, up to 40 seconds for each request that they make in turn. A read
can ask for the deny list first, and then for the feed, which makes 80 seconds. A call can make more
than two requests. The three are:

- a read that is under way, or that begins without that question, for a waiting message whose sender
  was looked up;
- a read that is to follow the account, or learn that the app was removed: two at once, and then one
  every three minutes until it did;
- a call that asks the Dispatch itself, such as the first try of a new request.

After each read that succeeded, the host stores what the events say, and only then acknowledges up to
the last event with an `id` among those in that read's report and those it had listed before the read.
After a read that failed or that it didn't take, and each time it opens the wallet, it stores what
`unacknowledgedEvents` lists, and acknowledges nothing before the next read that succeeds. That read
covers the listed events, also when it brings none itself. The docs of `Wallet` in
[`src/exports/wallet.rs`](src/exports/wallet.rs) have the whole rule.

The promise of `followFeed` resolves with `"Stopped"`, `"NotTaken"` or `"AlreadyFollowed"`. It rejects
with `Closed` once the wallet closes, and with `app_removed` once the app was removed.

## What is missing

- These aren't exported yet: recurring requests and their Billing Periods, Allowances, sending a
  payment without a request (`payeeActivity` still lists those the user received), the user's
  decision on a payment that stays uncertain, public endpoints, lists for many contacts in one call
  (`queue_lists` in the SDK), asking a contact to send messages again (`request_resend`), the user's
  confirmation of divergent records (`confirm_divergent`), push, and backup and restore.
- So a credit or a payment that is refused as `divergent` stays refused here. Show a received payment as
  received and not confirmed. The user can confirm it, or pay the request, in another of their apps that
  can confirm the records. That confirmation counts only in the app where the user gave it.
- A recurring request isn't listed, and can't be sent, previewed or paid. `payeeActivity` counts those
  the user sent in `recurringLeftOut`. The calls that would end one, `rejectRequest`, `cancelRequest`
  and `cancelSentRequest`, answer `not_found` and send nothing, so the user ends it in an app that
  shows it. `confirmPossiblyCancelled` answers `not_found` too, and the request stays held.
  `verifyPayment` and `confirmPayment` don't refuse it: a notice can name the `record` of one of its
  Billing Periods, and they check and credit that payment.
- There is no test in a real browser, of this crate or of the npm package. So opening the durable store
  through these functions isn't tested yet: Node has no Origin Private File System.
- The browser can't read the payment records that moved to the user's Homeserver (Paykit spec 6.1),
  since the Homeserver reader has only `get`. Previews, payments and a payee's confirmation of a
  payment are judged without them. The lists count such payments in `notLoaded`. A request that one
  of them may have paid is refused as `may_be_paid`, with `mayBeMoved` in the refusal's `doubt`, and
  is paid only once the user confirms that. Don't confirm it in the user's place: it is what keeps a
  request from being paid twice. For the same reason `confirmPayment` can refuse a payment as
  `maybe_credited`.

## Store

The host chooses a store's name and its wrapping key. Neither has a default.

- The browser keeps the name readable, so it must never contain the identity, the App ID or
  anything derived from them.
- The wrapping key is `"origin"`, for a key the browser keeps for the origin, or the host's own
  `CryptoKey`. A store opens only with the choice it was made with.
- While another tab or worker has the store open, opening it is tried again for about ten
  seconds. Then it fails as `Storage` with the code `in_use`. An enrollment's functions each open the
  store for themselves, so call them one after the other, and with no wallet of that store open.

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

The second command runs the tests of `exports` and `host` under Node, with the `wasm-bindgen-cli`
version in `Cargo.lock`. Opening a durable store needs a browser: the tests check the arguments up to
there, and go on with a store in memory.

`src/calls.rs` compares the names in the tables under [Calls](#calls) with those the sources export.
Other tests hold the types of the npm package to this crate, and its
[README](../paykit-browser-npm/README.md#keep-the-types-right) says what to do when they fail.
`tests/errors.rs` maps the same SDK errors through this crate and through `paykit-ffi`, and
compares them with each other and with the host guide's table. The `Browser` workflow
(`.github/workflows/browser.yml`) checks the `wasm32-unknown-unknown` build, and links the
WebAssembly module in the `browser-release` profile. It also builds the npm package with that module, and
checks that the module has the calls of the package.
