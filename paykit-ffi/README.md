# Paykit wallets for Kotlin and Swift

`WalletEnrollment` prepares a wallet application for the signer and keeps the selected approval on the device. Both languages use the same native implementation. The Kotlin package is `com.synonym.paykit`. The Swift module is `Paykit`.

React Native hosts use [`paykit-react-native/`](../paykit-react-native/), the `@synonymdev/react-native-paykit` npm package. It is generated from this same crate, so it has the same calls and the same host traits: the store, the Homeserver and the payment method.

Use a host-owned, protected store with process-wide and cross-process writer exclusion for each physical namespace. Implement key reads and an atomic, durable commit that verifies the exact owner in the same transaction. Report an unknown outcome when a commit may have applied. If acquisition may have applied before its answer was lost, report an unknown outcome. A release can be retried with the original token. It must leave a newer owner intact. A process exit must release its ownership. Keep signing material and the protected approval out of system backups and logs.

No production `WalletStore` ships for Kotlin or Swift: the host writes one that meets the duties above. `EnrollmentStore` in `tests/hosts/WalletConsumer.kt` and `tests/hosts/WalletConsumer.swift` is an in-memory test double. It shows the calls, but it gives no durability, no protection and no cross-process exclusion. `DeviceStore` in `src/tests/storage.rs` is Rust test code: a SQLite file with a file lock per namespace for writer ownership, and no encryption.

1. Save a random 16-byte enrollment reference, then call `beginEnrollment` with a nonempty `WalletScopes` for the wallet's App ID and the Homeserver `capabilities` its sign-in asks for.
2. Call `prepareEnrollment` with the original Pubky authentication request, secret and the same `WalletScopes`. For a payer, use `WalletScopes(pay = true)` in Kotlin or `WalletScopes(pay: true)` in Swift. Set `swap` as well for a wallet that swaps: it adds the owner's `swap` scope (`specs/swap/spec.md` Section 2), and an approval without it is refused. The SDK adds required scopes, including contacts for a payer. Choose either `request` for all sales or `requestLabels` for labelled sales. Use prefixes such as `paykit-cap` in `extensions`. A retry with a different effective scope set returns `EnrollmentConflict` (Paykit spec 3.1, 3.2). Give the returned signed app request to the signer.
3. Call `acceptApproval` with the user's selected identity and the original signed companion claim. It verifies the identity, the request, certificate and scope keys before committing the original result. An interrupted host reopens the same reference.

### Receive the approval from a separate signer app

The approval of a separate signer app comes back through the relay of the wallet's own Pubky sign-in ([Dispatch app approvals](../specs/pubky-auth-companion-claims.md#dispatch-app-approvals)). The host starts that sign-in with its Pubky SDK, receives the grant once and keeps the session. The calls below carry only the approval: none of them starts, reads or repeats the grant.

1. **Attach, then save the link.** Call `dispatchAuthUrl(grantUrl, signedRequest, dispatchOrigin)` with the sign-in link and the `signedRequest` of step 2 above. The sign-in's relay must be an HTTPS inbox: with any other, this call and the two below throw `InvalidInbox`, and trying again doesn't help. The link that comes back carries the sign-in's secret. Save it in protected storage with the enrollment reference, apart from the pending sign-in, and only then open the signer with it.
2. **Wait.** Call `dispatchAwaitApproval(authUrl, timeoutSecs)` with the saved link until it returns an approval. No result means the approval isn't complete yet, and the relay may end a wait earlier than asked. Reading deletes nothing: after an error, a wait the host stopped, a suspension or a restart, call again with the same link. After `Server` with a `retryAfterMs`, wait that long first. A relay keeps the messages for a limited time, five minutes by default.
3. **Accept, then save the receipt.** Verify the session's issuer and client first, and that its capabilities name the app's record. A further path that they lack was declined: go on without it. Then call `acceptApproval(reference, identity, claim)` with that issuer as the `identity`, never one taken from the link or the claim. Once it returns, the approval is in the wallet's store. Record the acceptance and the approval's `receipt` in one protected, durable write bound to the link. If the app stopped before that write, read the approval and accept it again: the same approval is accepted again.
4. **Acknowledge last.** Only after that write, call `dispatchAckApproval(authUrl, receipt)`, one call at a time. It deletes the approval from the relay. On `Complete`, delete the link and the receipt. On `Incomplete`, save the `receipt` it returns in place of the earlier one, then call again, but not before its `retryAtMs`, also after a restart. If the call throws `Unavailable`, keep the saved receipt and call again later. A failed acknowledgment never undoes the acceptance: don't repeat the enrollment or the sign-in for it. When the relay's time for the messages is over, stop and delete the link and the receipt.

If the messages expire before the approval was accepted, the user approves again: delete the link, offer to revoke the approved app in the signer, and start with a new enrollment reference, which makes new app keys. Never log the link, the signed request, the claim or the receipt.

## Enroll with the user's identity key

Use this path when the host holds the user's Pubky identity secret key itself. There is then no external signer, and no Pubky auth request to copy values from. The host approves its own request (Paykit spec 3.1, 3.2, Dispatch spec 12.1).

1. Save a random 16-byte enrollment reference. Call `beginEnrollment(reference, scopes)` for the App ID and the `capabilities` to ask for.
2. Make the four auth values below and keep them with the reference. Call `prepareEnrollment(reference, clientId, clientKey, capabilities, authSecret, scopes)`. It returns an `EnrollmentRequest`. Pass its `signedRequest` to step 3.
3. Create the `WalletHost`. Call its `approveOwnEnrollment(identitySecret, dispatchOrigin, signedRequest, clientId, clientKey, capabilities, authSecret)`. It returns a `SelfEnrollmentApproval`.
4. Call `acceptApproval(reference, identity, claim)` on the `WalletEnrollment` of steps 1 and 2, with the approval's `identity` and `claim`.
5. Call `completeEnrollment(reference)` on the `WalletHost`.

`SelfEnrollmentApproval` has four fields. `identity` is the 32-byte Ed25519 public key of the identity that approved. `claim` is the approval claim to pass to `acceptApproval`. `caps` is the Homeserver capabilities the approval granted (Dispatch spec 12.1). `signerId` is this installation's signer ID, which the wallet saves in its backup ("When the identity already has a signer" below).

### The auth values

An external signer reads `clientId`, `clientKey`, `capabilities` and `authSecret` from the Pubky auth request (Dispatch wire 3.9). A self-enrolling host makes them itself. Keep them with the enrollment reference: `prepareEnrollment`, `approveOwnEnrollment` and every retry must get the same four. A retry of `prepareEnrollment` with other values returns `EnrollmentConflict`. `approveOwnEnrollment` with values that the signed request doesn't bind returns `ApprovalRefused`.

- `clientId` is a string that names the app. Dispatch wire 3.9 defines it as the auth request's client ID.
- `clientKey` is exactly 32 bytes. Dispatch wire 3.9 defines it as the auth request's client key. The bindings check only its length: another length is `InvalidInput` with field `auth client key`.
- `capabilities`: pass those `beginEnrollment` returned, as the test hosts do. They name the app's record and the folder of each role its scopes give it, where the identity's apps keep the history of its payments, each as `path:rw` (Paykit spec 3.4). After them the value may name the app's backup folder the same way, and further files and folders of the user's Homeserver that the app needs, as `path:rw` or `path:r`. Join them by `,` and name each once. None may lie in the Dispatch's own folders or cover another one (Dispatch wire 3.9 step 3). On its first call for a reference, `prepareEnrollment` refuses any other value with `InvalidInput`, field `capabilities`. The [host guide](../docs/paykit-host-guide.md#open-a-wallet-and-pay-a-one-time-request) says how to ask for further paths and how to see which were granted.
- `authSecret` is 32 fresh bytes from the platform's secure random generator. Another length is `InvalidInput` with field `auth secret`. `prepareEnrollment` keeps it in the store with the pending request.

### The identity secret and the Dispatch origin

`identitySecret` is the user's 32-byte Pubky identity secret key. Another length is `InvalidInput` with field `identity secret`. Paykit clears its own copy when the call ends. It never stores the key, logs it or puts it in an error. Some copies stay uncleared. The bindings' generated code copies the key into a transfer buffer in Paykit's native memory, and frees that buffer without clearing it: neither Paykit nor the host can clear it. Paykit doesn't clear the `ByteArray` or `Data` the host passed, or any copy the platform made of it: those are the host's. Clear them and keep them out of logs. The signer's records go in the host's `WalletStore`.

`dispatchOrigin` has the form `https://host[:port]`, with no path, query, fragment, user information or trailing slash (Dispatch wire 3.3). Any other value is `InvalidInput` with field `dispatch origin`. Paykit sets no default origin. On first use for an identity, the call enrolls the identity at that Dispatch. It publishes the identity's `identity.json` and signer backup before it approves. A first use that stopped at a wrong address, or at a Dispatch that is gone, goes on at the origin the next call names. Once the identity is set up, its own Dispatch counts, whichever origin the call names.

After a crash or a failure, repeat the call with the same `signedRequest`. It resumes an unfinished step and returns the original claim. A first enrollment that failed, on an answer that can't be checked, such as a proxy's error page, or on a refusal, goes on the same way, and so does one whose request expired: each call sends it once and returns the service's own failure while it lasts.

### When the identity already has a signer

Each installation that signs has a signer ID, 16 random bytes that `identity.json` names (Dispatch spec 4.3). `approveOwnEnrollment` returns it as `signerId`, and so do the two calls below. Save it in the wallet's own backup, beside the identity key, as soon as the call returns, in place of the one saved before. Until a call returns a new one, keep the old one. `resumeAppApprovals`, which the wallet calls at each start, returns it too: save it if it differs. It isn't a secret.

`approveOwnEnrollment` returns `SignerRestoreRequired` when this installation holds no signer records for an identity that already has a Dispatch account, when another installation finished the identity's first enrollment before this one, or when its records are behind a newer version it signed itself or no longer read or verify. A wallet that holds the identity key and a saved signer ID then calls `restoreOwnSigner(identitySecret, signerId)` by itself, once per enrollment attempt, and calls `approveOwnEnrollment` again (Dispatch spec 12.8). It restores only while the `identity.json` at the Dispatch names the saved signer or this installation. Otherwise it changes nothing and returns `NotSigner`.

Ask the user nothing for it, and show a failed restore as a failure with a retry. Retry with the same `signerId`, or call `approveOwnEnrollment`: either finishes a restore that had started. Only `restoreOwnSigner` and `takeOverSigning` return `cutOff` and `recordsReplaced`, so prefer the retry: once `approveOwnEnrollment` has succeeded in its place, no later call tells them. Either also finishes a take-over the user had started with `takeOverSigning` (below), which the user asked for then. The [host guide](../docs/paykit-host-guide.md#replacing-the-signer) says what each error means and what the `LocalSigner` tells beside the new `signerId`. After the restore this installation signs. One that signed before stops signing, and its app goes on working.

`NotSigner`, from any of these calls, means that another installation signs, for example after the user moved signing to Pubky Ring. Show it as a status: this device doesn't sign for the identity, and an app already enrolled here goes on working. The error can't say which app or device signs: `identity.json` names the signer only by its random ID. Offer `takeOverSigning(identitySecret)` there, as an action the user may start, and never call it automatically, or two devices take the role from each other in turns. It takes over whichever installation signs now. A wallet with no saved signer ID has this call only.

`identitySecret` follows the same rules as above in both calls.

### When the Dispatch lost the account's data

`NativeWallet.accountLoss()` answers whether the identity's account has to start again: the Dispatch said that its data stays lost, or the wallet stopped over data that contradicts its own. It sends no request; ask it after `load` and after each `receive`. An outage is never a loss. While it answers one, the app that signs offers the start, and the user's tap calls `startAccountAgain(identitySecret, signerId, dispatchOrigin, loss)`, which returns a `LocalSigner` as the two calls above do. Called again after a failure, it finishes what it began. `NotSigner` means that another installation signs: the user starts the account again there.

While the calls that sign answer `stopped`, this device's signer can't go on by itself. `WalletHost.surveyAccountStart(identitySecret, signerId, dispatchOrigin)` answers an `AccountStart`: the `loss` to pass to `startAccountAgain` once the user confirmed, and the apps that have to connect again. It reads only.

Where that installation is gone, as with a lost phone, the button to manage the pubky on this device calls `startAccountAgain` with no `signerId` and no `loss`. It asks the Dispatch: while that serves the account, it takes over signing as `takeOverSigning` does, and on a signed answer that the account is gone for good it starts the account again and signs here. The [host guide](../docs/paykit-host-guide.md#starting-the-account-again-after-a-provider-loss) has the steps, the recommended wording and what the user can do with payments from before the loss.

### The Homeserver session

The `WalletHomeserver` given to that `WalletHost` must act with a session of the identity. That session must read and write `/pub/pubky-dispatch/v1/` and `/priv/pubky-dispatch/v1/signer-backup.json`. An app's grant never covers `identity.json` or the signer backup (Dispatch spec 3.4, Dispatch wire 3.9 step 3), so this is the identity's own session. Creating and keeping that session is the host's duty.

### Other apps of the identity

A wallet that is its identity's signer can review another app's request to join (`reviewApp`) and approve it (`ReviewedApp.approve`), list the identity's apps (`apps`) and revoke one (`revokeApp`). `resumeAppApprovals`, called at every start of the app and when it comes to the front, finishes interrupted approvals and does the signer's periodic work. They use the same `identitySecret` and Homeserver session. `readAppRequest` reads which app asks from the link alone, for a wallet that isn't the signer. The `link` of both holds the sign-in secret, so treat it as `identitySecret`: Paykit can't clear every copy, and the host clears its own and keeps them out of logs. The host implements `GrantApprover`, which makes an approved app's Homeserver grant with the host's own Pubky client. The host guide's "Other apps of the identity" says what to show, what each answer means and what the host does after a revocation.

## Threads, waiting and the payment method

Every wallet call runs on Paykit's own threads. The thread that calls only waits for the answer, so any thread can call, the main thread included. An open wallet runs its calls one at a time, in the order they arrive. A read waits behind a call that is running. A payment holds nobody up while the host's `pay` runs: once another call waits, the wallet goes on, and only the payment's own call waits for `pay`. Likewise, `receive` ends after the message in hand while another call waits, and its report says `more`: after days away, a tap waits for one message and not for all of them. It also goes between two contacts whose Private Payment Lists `receive` brings up to date. `appId` and `identity` are the exception: they don't wait, and answer after the wallet is closed too. Cancelling a Kotlin coroutine stops its wait. A cancelled Swift task keeps waiting for the answer. Neither stops the call: it runs to its end, and its result is in the store for the next read. The exceptions are `feedWait`, `dispatchAwaitApproval`, `swapOffers` and `swapQuote`, which change nothing, a call for many contacts (`keepPeers`, `removePeers`, `queueLists`), which leaves undone what it hasn't begun, a push registration (`registerPush`, `reregisterPush`, `rotatePushKey`), which ends after the step under way, a `receive` that hasn't begun to read because it first asks whether the user's Dispatch answers again, and a call that asks a payee's servers for the first time, before it has written anything (a payment isn't in `payments` yet): a stopped Kotlin wait ends these. Later such a call runs to its end. Cancelling a Swift task ends none of them: a payment goes on and money can move. So a cancelled call isn't proof either way: see [what the host drives](../docs/paykit-host-guide.md#sending-queued-messages). A commit in progress keeps the store's writer until it finishes.

Paykit calls the host's store, Homeserver and payment method from its own threads, never the main thread. Do not move a callback to the main thread and wait for it there. Never call the wallet from inside a callback. A synchronous callback that calls the wallet on its own thread gets `Reentrant`. A callback that waits on another thread that calls the wallet hangs the wallet, because that call waits for the callback. Store calls and the method's synchronous calls (`selectEndpoints`, `transfer`, `settlementId`) must answer at local speed, with no network and no user interface. A synchronous call that throws never crashes the wallet: a thrown `selectEndpoints` pays no endpoint of that request, a thrown `transfer` reads as an amount the method can't tell before paying, which the user confirms, and a thrown `settlementId` as a method that can't say now. A requested proof is credited by nothing until the method answers. A proof of a payment that names no request waits on an endpoint declared with `statesPayer`; on any other, nothing is kept of it and the method isn't asked. Return null from `settlementId` only for a proof that names no settlement: a proof of a payment that names no request then goes with no notice, and a requested proof skips the duplicate checks. If the method confirms that payment, Paykit returns `maybe_credited` (see [Sell and credit a payment](#sell-and-credit-a-payment)). Paykit waits at most 10 seconds for a lookup (`payment`, `allowanceHistory`, `verify`, `paidBy`); after that the lookup counts as not available now. It also waits at most 10 seconds for a Homeserver call; a write past that limit has an unknown outcome, as for any transport timeout. It waits less than a minute for `GrantApprover.approveGrant`, whose outcome is unknown after that too.

Paykit never cancels a call into the host. An async callback goes on to its end after Paykit stopped waiting for it, and also after the wallet closed, and a late answer other than `pay`'s is thrown away. Answer a callback only when its request is really over: limit the request itself, never only the waiting for it. It may take longer than Paykit waits. Every request still needs some limit of its own: Paykit doesn't end a call that never answers, and it stays in memory until the process ends. A callback must expect that the wallet it was called for is closed by the time it finishes. `pay` differs only in that its late answer is recorded, as the paragraph on `pay` below says.

On Kotlin, a callback that throws something other than its declared error, an `Error` such as `AssertionError` included, answers Paykit as a failure whose outcome is unknown: the store's and the payment method's unknown failures, for `pay` a possibly sent payment, and for `approveGrant` a grant that may have been made. Only a fixed text crosses to Paykit for it. A `WalletHomeserver` callback is the exception: what it throws other than a `HomeserverException`, an `Error` included, answers Paykit as `Unavailable`, which means nothing was sent (see "Answer the Homeserver callbacks" below). A declared error is the host's own answer and goes as it is: a `MethodException` carries its reason to Paykit, and `NotSubmitted` from `pay` records the payment failed, which lets a replacement be paid. An `Error` is then thrown on, so the platform reports it as before: JNA's callback exception handler for a synchronous callback, which can't undo Paykit's answer even if it throws, and the thread's uncaught exception handler for an async one, which on Android ends the process. An async callback's cancellation cancels its call and reaches no handler. An `Error` that leaves the runtime unable to go on, such as an `OutOfMemoryError` or a `StackOverflowError`, can stop the answer itself: the call then waits out its limit, as a callback that never answers does. On Swift a callback throws only `Error` values, and a trap stops the process.

`pay` saves the attempt ID durably, submits the payment with that ID as its idempotency key, and answers. If the payment is not settled yet, answer `Pending`; never wait for settlement. Answer with a refusal only if nothing was submitted and nothing will be. A thrown error counts as possibly sent. Paykit waits at most 30 seconds for `pay`, a fixed limit for now. After that it stops waiting and records the payment as possibly sent, and the attempt stays open. Other wallet calls don't wait for `pay`: when one comes, the wallet records the payment as possibly sent at once and goes on, and `payments()` shows it as `Paying`. The payment's call still waits for your answer up to the 30 seconds and returns the payment's outcome, `PaidUnreported` when the wallet couldn't record it yet. Your `pay` keeps running to its end. When it answers, the wallet that is open for that store resumes its payments by itself. A paid or failed answer, or a refusal (`NotSubmitted`) of a payment's first `pay`, is kept and recorded by that resume, or by the next wallet opened in the same process if none is open, and the resume is retried until it records it; the host calls nothing, and reads `payments()` again to see it. An answer for a payment that a restore from an older backup lost is recorded by the next `reconcile` instead, also once the user marked that payment failed; one that comes after a `reconcile` that found `pay` still running is recorded by a resume, as above. Until then, and where `reconcile` can't tell which destination was paid, it only keeps the request from being paid again. If the process ends before that `reconcile`, the answer is lost: a payment that the user marked failed, and that the method's history doesn't show either, can then be made a second time. After any other answer that resume asks `payment`. If the process ended first, the next `resumePayments` asks `payment` with the attempt ID. While `pay` runs, Paykit doesn't ask `payment` about that attempt; a `pay` that hasn't answered after four times the limit no longer counts as running, and Paykit asks `payment` again. A kept answer, with its proof, and the record of a `pay` that never answers stay in memory until a wallet of that app opens and records it, or the process ends. `leaveDispatch` drops a kept answer too.

`payment` answers for every attempt ID that `pay` was called with, after a restart too. Answer `Pending`, never null, from the moment `pay` starts until the payment has settled. Null means `pay` was never called with that ID. Paykit reads null as never sent, so the payment can be made again. The one exception is a `pay` call of this process that hasn't returned, such as one the system froze together with the app before you saved the attempt ID: until it returns, Paykit reads null as no answer, and the payment stays open. So a `pay` that never returns, for an ID you answer null, keeps that payment open until the process ends. After a restart null counts again. A method whose declaration has no history can't look a payment up: opening, reading, receiving, backing up and reconciling still work, and paying is refused with `PaymentMethodWithoutLookup`.

## Install and reopen the approved payer

Create a `WalletHost` with the same protected store, the user's authenticated Homeserver session, the host's payment method, the method's `MethodDeclaration` and the endpoints it pays, each an `EndpointSupport` with its Payment Endpoint Identifier, the fractional digits it supports for that endpoint's transfer amount (needed for payments of a request; a payment without a request states its own amount) and, as `statesPayer`, whether the method can state who paid a payment to it. The declaration and endpoints are given once: a method whose guarantees change is given to a new `WalletHost`. The store also provides ordered key scans and conditional deletes for the installed Dispatch app. Call `completeEnrollment` with the original enrollment reference. If the process stops during installation, use the same reference again. After installation, `load` opens the same App ID and keys. Shut down the existing writer before opening another handle for the same physical store. Keep the wallet's store and the app's enrollment data while the user is signed in, also when they delete their profile: the same identity then loads again and needs no restore. Delete them when the user signs out, after `leaveDispatch`, and when the wallet is wiped.

The optional `config` argument to `WalletHost` applies to enrollment, load and restore. Omit it for the SDK defaults. In `WalletConfig`, `orphanAfterS` sets the orphan age in seconds (the default is the rail's floor), `sellingLabel` selects the label for outgoing requests, and `resendBudget` sets the daily message budget per requester. List each extension kind the host handles in `extensionKinds`, such as `paykit-cap.offer`. Its prefix must be approved for the app to receive it. Set `publishesRecord` to true to publish the app record through the host's authenticated Homeserver session. Adding a public Payment Endpoint also requires the unlabelled request scope (Paykit spec 3.1, 3.3, 4, 7.2, 9, Dispatch spec 4.2).

If an install or load fails after acquiring its writer, the call waits for release before returning the original failure. A release that cannot be confirmed returns a storage error, and the next opener retries that exact owner. An enrollment still waiting for approval only reads its enrollment reference.

`payments` reads the original attempts and their stored stages. `resumePayments` uses the SDK's paying order and the method's lookup of the original attempt ID, including after a lost result. The method must keep that same ID as its idempotency key. Return a definitive refusal only when submission was excluded. Persist a method outcome before returning it. `requestReceipts` reads the original seller's signed receipt references. `receipts` reads every receipt the identity's payment records hold, those of payments without a request included, also after `payments` no longer shows the payment and in another of the identity's wallets.

Use `backup` to export the installed wallet's SDK backup. The first one after a load needs the network: it asks the Dispatch whether another copy of the app took over, and answers `RetryLater` until the Dispatch answers. Store its bytes and App ID together in protected storage. The bytes are UTF-8 text in every version, so a host whose own document is JSON can store them as a string in it, which takes less room than Base64. Give `restore` exactly the same bytes, and don't read or change what the text says. Use `load` to reopen the installed state on the same device. When the user signs out, call `leaveDispatch`; the host guide's "When the user signs out" gives the steps. For a retained grant, `reconcileAllowance` reports usage from the original authority and the method's complete account-wide history, or, for an executor never restored that may use them, the method's `payment` lookups of the ledger's attempts (see `allowanceHistory`). An unknown result leaves spending held.

A failed operation says what to do next by its error case, and each of the six cases below carries a `WalletFailure` with a stable `code` to branch on and a `context` for logs. The context is fixed text, the code and what its case means, so it never carries what the service, the network, the payment method or the store said:

- For `NeedsUser`, show a status on the affected item unless the host handles the code silently. Ask only when the [host guide](../docs/paykit-host-guide.md#wallet-errors) says that code requires a user decision on that call. For a held, may-be-paid, transfer or rate refusal the user confirms, pass the same `failure.refusal()` back in `confirmedRefusals`. For a blocked contact, offer to unblock them.
- `RetryLater`: try again later, after `retryAfterMs` when it is set. The network, the service or a rule that can't be met now.
- `OutcomeUnknown`: the call may have taken effect. Reconcile before trying again; `keptBatch` names a Dispatch batch kept for this call, which the wallet sends again by itself.
- `NotSent`: no payment was made and no message went out, so the call is safe to make again once its cause is fixed. An attempt's own writes may have happened: an `attempt_failed` stores its attempt, closed as failed, and may mark a single-use endpoint used, which a retry then leaves out.
- `Permanent`: the answer is final, such as a rejected, cancelled or already paid request. Trying again gives the same answer.
- `Recovery`: the wallet as a whole stopped, for an alarm, a recovery notice, another copy of the app, a refused certificate or its authority. Show it and follow the recovery steps. A hold on one record comes as `NeedsUser`, never as `Recovery`.

The enrollment, restore and store failures keep their own cases, and so do four that carry no `WalletFailure`: `Closed` (the wallet was shut down), `Reentrant` (a callback called the wallet), `PaymentMethodWithoutLookup` (the method can't look up a payment) and `RuntimeUnavailable` (the bindings' runtime couldn't start). Codes are fixed with the first packaged release; a code a host doesn't know is handled by its case. The "Wallet errors" table of the [host guide](../docs/paykit-host-guide.md#wallet-errors) lists every code, where it comes from, its case and what the host does.

Log a wallet error by matching its case (`when` in Kotlin, `switch` in Swift). Its generated description is redacted whatever the case: in Kotlin, `toString()` and `message` give `WalletException(<redacted>)`, and in Swift, `description` and `debugDescription` give `WalletError(<redacted>)`. For the six cases above, log `failure.code()` and `failure.context()`. For `InvalidInput`, log `field`: the field's name, never its contents. For `Storage`, log the case of `failure`, as below. For the other cases, log a name the host writes itself. The descriptions of `HomeserverException` and `StorageException` (`HomeserverError` and `StorageError` in Swift) aren't redacted. In Swift, log a `StorageError` or `HomeserverError` as it is: its description isn't renamed. On Android, don't log class names: a shrinker such as R8 can rename them. That includes a `StorageException` or `HomeserverException` logged as it is: its `toString()` starts with its class name, and the bindings' `consumer-rules.pro` doesn't keep those classes. Match its case with `when` instead, and log a name the host writes, with `size` and `cap` for `StorageException.TooLarge` and `limit` for `HomeserverException.TooLarge`.

A failure from the payment rules carries a `PaymentRefusal`, returned by `failure.refusal()`. Use `kind()` for its data. `reason()` is fixed text, the refusal's code and what its case means: the SDK's own refusal text can quote what the Dispatch or the network said, so it never leaves the bindings. For example, `IdentityUnavailable` means the wallet needs a fresh identity before it can resume a payment. A `Divergent` refusal identifies the affected records and versions. `attemptedFailure()` exposes the original refusal when an attempt failed before handoff. A failure from the Dispatch client can also carry a typed `dispatchRefusal`, including the generation requiring recovery. `KeptBatchesAhead` identifies the earlier batch and its answer window. With no `keptBatch`, it means that batch's resend failed first and the Dispatch client kept and sent nothing of this call: the failure comes as `NotSent`, unless its case is `Recovery`, under the code of what the resend met, and the case governs. Call `receive`, then make the call again if it is still needed. A pay that failed this way can leave its attempt open in the journal: call `resumePayments` after `receive` and before paying again. Until then, a pay of the same request or Billing Period is refused with `payment_in_progress`; a payment without a request is not refused and starts a new attempt. The separate `keptBatch` field identifies a batch retained for this call. A refusal the bindings don't recognize has the code `unknown` and comes as `Permanent`: show it, and never retry or confirm it.

## Answer the Homeserver callbacks

`WalletHomeserver` has five calls: `get`, `put`, `delete`, `list` and `sessionIsCurrent`. Each gets an `identity`; the first three also get a `path`, and `list` a `folder`.

- `identity` is the 32-byte Ed25519 public key of the Pubky identity whose Homeserver the call is for. The host's Pubky client finds that Homeserver; Paykit doesn't.
- `path` is the absolute path on that Homeserver. It starts with `/pub/` or `/priv/`. Pass it on as it is.
- `folder` is such a path that ends with `/`.

`get` also gets `limit_ms`, a number of milliseconds up to 10,000. End the request itself after that long, for example with the HTTP client's own timeout, and answer `Timeout`. Paykit asks the servers of only so many contacts at once. A read that goes on after its limit keeps its place until it ends, or until Paykit's 10 seconds are over, and other contacts can wait for that place.

Use that identity's authenticated session for every `put`, every `delete`, every `list` and every `get` under `/priv/`. A `get` under `/pub/` may read publicly, and must when the session is refused for it, for that identity's own files too: a signer that removes this app usually revokes its session as well, and only `identity.json` then shows the removal (`app_removed`).

Answer `get` with null only when the Homeserver confirmed that the file is absent (HTTP 404). Answer every other failure with a `HomeserverException` (`HomeserverError` in Swift), never with null:

- `Refused` is for HTTP 403 alone: the user's approval doesn't cover the path. Asking again doesn't help, and Paykit goes on without the file or folder.
- A session that has to be opened again (401), too many requests (429) and a full Homeserver (507) are `Unavailable`. Paykit asks again later. As `Refused`, they would end a wait that still makes sense.
- No answer in time is `Timeout`.
- A Homeserver that could not be reached is `Unavailable` too.
- A body over the host's byte limit is `TooLarge`, with that limit.
- Any other failure is an error too, never null.

Paykit starts a `put` or a `delete` only once every earlier one of the same identity and path has ended, also one it stopped waiting for, so a late write never lands over a newer one. This works only if the callback answers when its request is really over. Limit the request itself, for example with the HTTP client's own timeout, never only the waiting for it: a request that goes on after the callback answered can still land over a newer write. A request may take longer than Paykit's 10 seconds: Paykit then treats the outcome as unknown, and later writes of that file wait for it. But every request needs some limit: a write that never ends blocks every later write of that file until the app restarts. Those count as timed out, and your callback isn't called for them.

`put` replaces what is at the path. Answer it only once the write is durable. A `delete` of a file that isn't there succeeds. Answer `delete` only once the delete is durable.

Answer `list` with the names of all files directly in the folder: the last part of each file's path, from every page of the Homeserver's listing. A folder that isn't there is an empty list. Any failure is an error as for `get`, also when only a later page failed: from a shorter list Paykit would take it that a payment was never moved, and the user could pay it twice (Paykit spec 6.1).

Answer `sessionIsCurrent` with whether the session is at the Homeserver that the identity names now. Look the Homeserver up past every cache of the Pubky client: after the user moved to another Homeserver, a session at the old one can go on answering. When it can't be looked up, answer with an error, never with a guess. Paykit asks each time it listed that folder or read its index there, and where a file there didn't come.

Paykit takes `Unavailable` and `Refused` to mean that nothing was sent. For a `put` or a `delete`, answer one of them only when the write did not take effect. Answer `Timeout` when it may have.

Catch what the Pubky client throws and choose the case. Paykit takes anything else a callback throws as `Unavailable`, which means nothing was sent. So never let another exception escape a write that may have applied. The limit on how long Paykit waits for a Homeserver call is in "Threads, waiting and the payment method" above.

A Homeserver failure reaches the wallet's caller in one of four ways. None of them is a `transport` code of the "Wallet errors" table in the [host guide](../docs/paykit-host-guide.md#wallet-errors): those codes come from the wallet's own HTTPS transport.

- From `approveOwnEnrollment`, `restoreOwnSigner`, `takeOverSigning` and `startAccountAgain`, a Homeserver failure, `Refused` included, comes as `RetryLater` with code `homeserver`. A `homeserver` failure there that persists can mean that the session lacks the paths in "The Homeserver session" above.
- In a public-mode payment, a failed read of a payee app's record is that app's failure only. The app comes in the result's `publicFailures` with kind `Homeserver`, and the payment can still use the other apps' endpoints. When no app is usable, the payment fails as `NotSent` with code `no_destination` (Paykit spec 4).
- A failed read or write while publishing the wallet's own app record fails no call. `setPublicEndpoint`, `removePublicEndpoint`, `setPublicEndpoints` and `updateOwnRecord` return `PublicationState.Owed` when the write failed, or when the read that checks the Homeserver copy failed while a write was owed. They return `PublicationState.Unchecked` when only that read failed. Its `error` is `connect` for `Unavailable`, `refused` for `Refused`, `timeout` for `Timeout` and `too_large` for `TooLarge`. `Owed` also comes as the event `AccountEvent.RecordPublishFailed`. A `receive` that meets such a failure goes on. The next `receive` or `updateOwnRecord` tries the write again.
- A failed read of an `identity.json` fails a call only where the call needs that copy:
  - For a counterparty's `identity.json`, the call uses the copy the wallet holds. With none held, a payment fails as `RetryLater` with code `identity_unavailable`, and `proposeAllowance` with role `Allowee`, for one, fails as `RetryLater` with code `client_not_now`.
  - A payment needs the wallet's own `identity.json` confirmed in the last 60 seconds (Paykit spec 4). When the Homeserver can't be read and no confirmation is that recent, the payment fails as `RetryLater` with code `identity_unavailable`. After a restore, the first `receive` fails the same way until a read confirms the wallet's own copy. `recoveryMembers` fails as `RetryLater` with code `read_again` when a read can't confirm it.
  - A payment that has already written its attempt can fail as `attempt_failed` instead, still `RetryLater`, with the `identity_unavailable` refusal in `attemptedFailure()`.
  - The Dispatch client's other reads of an `identity.json`, such as the check of a feed entry's sender, never fail a call with a Homeserver failure.

## Restore the wallet from a protected backup

The restore asks nothing about the previous device; when the user says that device is lost or stolen, the host doesn't restore but has the signer revoke that app and approve a new one. Pass the original App ID and backup bytes to `restore` (Dispatch spec 12.4). If a storage commit has an unknown result, use `load` on that store to learn what was installed.

1. Run the normal foreground `receive`. Follow additional pages and handle its recovery or availability notices. `restoreState` reports the current cursor verdict and whether reconciliation continues. After interruption, load the same App ID and read this state again.
2. The restore takes the receive keys the app registered since the backup as its own and asks nothing about them (Dispatch spec 12.4). `AccountEvent.RegisteredElsewhere` tells of them once: tell the user that another device uses this app, and that they can remove it in their signer if that wasn't them.
   The copy of the app left on the other device pauses: there every call that pays, sends, receives or backs up is refused with the code `paused`, and `paused()` answers a `WalletPause`, right after a load too. Show it as a status, with no question. The user takes that device back only by their own choice, with one call: `restore` with the app's newest backup, over the same store. The [host guide](../docs/paykit-host-guide.md#when-another-copy-of-this-app-takes-over) has the details.

   A receive can also report `AccountEvent.RecordBaseUnread`: the read couldn't take the record the Dispatch holds for the app, and the app's record isn't changed or published until one does (Dispatch spec 4.2). Each later `receive` looks again, and over an entry that doesn't verify goes on by itself from the record this device holds. Acknowledge the event and ask nothing; until then a change of the public endpoints is a wait (`RetryLater`).
3. Call `finishReconciliation` after each `receive`, always, also once it has answered `Done` and in a wallet that was never restored. Ask the user nothing. With nothing due it sends no request and writes nothing. In a wallet that runs `swap`, also call `finishSwapReconciliation` after the swap steps below, until it answers `Done`.

   Before `finishSwapReconciliation`, a wallet that runs `swap` must read `swap.swaps` again (`swapReadRecord` for each of `swapRecords().records`) and ask each provider of a swap in progress for its status (`specs/swap/spec.md` Section 9.3).

   Show that a payment in doubt may already have gone through. Don't prompt the user. Offer to resolve it only when they open the payment. If they choose paid, failed or unknown, pass the same attempt handle to `resolveConfirmedAttempt` with their answer. An absent receipt alone cannot establish failure. If `payerSkipped` is set, the payer pass still needs the proper certificate and record coverage.

   A provider loss can leave a payment in doubt with an empty attempt list. With `paykit_recovery`, call `recoveryMembers()` to see the original apps, verified reports and removals for that loss. Deciding the payment still requires evidence for the obligation (Paykit spec 7.3).

   When Paykit ran reconciliation, `Done` carries its `report`. Payments in doubt stay held from automatic payment until resolved. A one-time request's row shows its doubt (`RequestStatus` `MayBePaid`), and so does a Billing Period (`PeriodView.mayBePaid` without `beingPaidHere`); `reconcile` lists the ones in doubt again, after the finish too, with the `attemptId()` to show. `Later` means only this wallet's next receives are missing. The finish calls never make them, so call again after the next `receive`; nothing ended, though `finishReconciliation` may have reconciled already, which is safe to repeat. A `RetryLater` error means those reads may not be enough, as while the signer still has to store a scope key, or where no read the wallet owes explains the refusal: nothing ended and there is nothing to ask, so call again after a later `receive`. Nothing is asked of the user, also in a wallet that read nothing for more than 30 days and can't verify its history. A failure stays an error, never `Later`, and so does the refusal of a stopped wallet, such as one removed from the identity. Call `finishSwapReconciliation` until it has answered `Done`: it ends the swap's part, then settles the messages the restore held, and a call stopped between the two settles them the next time. `finishReconciliation` goes on after `Done`, since a payment record sealed under a scope key the wallet didn't hold can open at any later `receive`: a payment only that record names is reported, and its proof sent, by the call after it, not by the `receive` or a resume. Until its key comes, such a record holds only its own payment (`value_awaits_key`).

   The swap's finish withdraws each swap status or list request from the backup that the swap no longer keeps open and leaves the others to the next `flush`, which sends each, with the provider's reply grant written first only where a record read then shows a swap that still needs it. The restore has already withdrawn each swap commit made before it, and one stopped before that leaves it to the next load. A swap request made while the wallet reconciles after a restore gets that grant on the same evidence, or, for `swapRequestList`, on the user's own choice to ask the provider (`userChose`). Reopen and check `restoreState` when interrupted: while `reconciling` is set, call the finishes again. A request may still be held because the seller could have cancelled it since the backup. Show that request and its `heldAfterRestore` refusal before passing the user's confirmation to `payRequest`.

## Receive and acknowledge

Call `receive` on startup and after a feed wake. It returns one bounded report. Other calls, such as an outgoing one after a restore, can read the feed too, and their events come only with the next `receive`: if the app ends first, all but the duty events are lost, so call `receive` before that (the host guide's "Receive events the host acts on"). While it says `more`, call `receive` again at once. No automatic payment goes out, and `resumePayments` repeats none, until a `receive` has read the feed to its end; one that says neither `more` nor `stopped` has. If `stopped` is set, inspect the reported event. Persist or show each duty before acknowledging its ID with `acknowledgeEvents`. This acknowledges the processed prefix for Paykit, and for `swap` in a wallet that runs it, in one commit.

The calls that send one message, such as `sendRequest` or `acceptSubscription`, return as soon as its batch is accepted, with `delivery` at `Queued`, or `Kept` while the batch waits. `messageDeliveryAfterTry` waits for the message's try and answers its delivery, so a screen can go from "Queued" to "Sent" without polling. It has no time limit: a contact's servers can take long ([sending queued messages](../docs/paykit-host-guide.md#sending-queued-messages)).

`messageDelivery` can return no entry after retention expires or after a restore. A `Failed` delivery can follow a refused retry when the recipient accepted an earlier try and its answer was lost. Check the request or record before sending a replacement (Dispatch spec 11, 12.4).

After an interruption, `unacknowledgedEvents` lists surviving duties in order, Paykit's and, in a wallet that runs `swap`, swap's. A cancelled Kotlin `receive` loses its report (a cancelled Swift task still gets it), so after one, as after a failed receive, read and show those events before the next acknowledgement ([why](../docs/paykit-host-guide.md#notices-and-errors)). Keep them and wait for a successful `receive`. Then acknowledge up to the last duty among those you listed before that `receive` and those in its report, also when the report has none: the listed ones come back at every start until they are acknowledged. `recoveryRequired` returns the current signed service notice across reopen even after acknowledging delivery. A clearance event names the generation that was held. The receive cursor can already be in the next generation.

## Pay a one-time request

After reading the feed, show the request from the `entries` of `requests` with its payee, amount, payment reference, selling label and status. Pass its original `RequestId` to `payRequest` when the user chooses to pay. The result includes the method outcome or typed failure and any failures for individual public Payment Endpoints.

Check the result's `decision` for `PaymentDecision.Outcome` or `PaymentDecision.Error` in Kotlin, or `.outcome` or `.error` in Swift. For example, if Paykit can't read the history needed to rule out an earlier payment, the decision can carry a `MayBePaid` refusal. Don't retry automatically. For `may_be_paid_reconcile`, [reconcile the attempts](../docs/paykit-host-guide.md#wallet-errors) instead of asking the user to pay again. The call can also throw, for example for invalid input, a closed wallet or `PaymentMethodWithoutLookup`.

Inspect `refusal.kind()` to show a quote, earlier payment doubt, or other confirmation. Pass back the same refusal only after the user confirms it. For a payment already started, pass a `held_after_restore` refusal to `confirmPossiblyCancelled`, then call `resumePayments`, or `swapFundPayment` again.

To pay a contact without a request, call `contactDestinationPreview` first, with `publicEndpointsConfirmed` false, and again with it true when the private preview finds nothing to pay. It lists every destination the payment method can pay, in its order, each with its amount and `confirmations`. Show the recipient, the amount and what its `confirmations` say, such as a blocked contact, in one review. Whether it says that the destination is private or public is the host's choice. When the user taps Pay, call `payWithoutRequest` with the same options, `publicEndpointsConfirmed` included, with `listApp`, `endpoint`, `expectedPayloadHash` and `expectedAmount` set from the `ShownDestination` chosen, and its `confirmations` added to `confirmedRefusals`: only that destination is paid, and only that amount (Paykit spec 8.1, 8.4). `requestDestinationPreview` does the same for `payRequest`, and `periodDestinationPreview` for `payPeriod`, also before the user accepts the subscription: once they approve, call `acceptSubscription`, then `payPeriod`. A Billing Period that hasn't started is refused with `period_not_started`; if the user chooses to pay it early, set `earlyPaymentConfirmed` in the options of both calls.

Every `payWithoutRequest` call starts a new payment: see the [host guide](../docs/paykit-host-guide.md#open-a-wallet-and-pay-a-one-time-request) before calling it again.

For a divergent request, show the original record, collection, version and warnings returned by the refusal or `divergentRecords`. After the user confirms that observation, call `confirmDivergent` with its `observation`. Run `receive` until its waiting writes are drained before trying the payment again. If the write changed, show the new observation and ask again.

A one-time request or a Billing Period can appear in `reconcile` with a provider-loss boundary and an empty attempt list. Don't ask whether it was paid before the loss. When the user tries to pay, show the `may_be_paid` warning that another wallet may already have paid it at the old service, or the payee cancelled it. For a Billing Period the warning also says that later periods may already have been paid early and that paying goes on with the subscription: that payment is the confirmation, and periods that start after the loss's window are paid as usual from then on. A one-time request, or a period that started earlier, is confirmed each time. Other attempt uncertainties still require their original outcomes.

After an interrupted payment, shut down the old handle, reopen the same App ID and use `resumePayments` to look up the original attempt. Use `reconcile` for obligations with an unknown outcome and show the remaining doubt before any user-confirmed resolution. Every payment outcome stays durably readable via `paymentOutcomes` (and returned by `resumePayments` and `reconcile`) across background settles, cancelled calls and restarts until the host passes that exact outcome to `acknowledgePaymentOutcome`; once acknowledged, no later call reports that same outcome again unless a more conclusive outcome supersedes it. `requestReceipts` has the signed seller receipt among its `entries` after it arrives. On a newly restored store it has what the backup kept, with `complete` false until a `receive` has listed the records. `notices` and the payee deletion notices each have their own acknowledgement, separate from feed duties, whose `WalletEventData` variants are grouped into domain families (`InboxEvent`, `DeliveryEvent`, `RecordEvent`, `KeyEvent`, `AccountEvent`, `RecoveryEvent`).

## Sell and credit a payment

A selling app holds `request` or `requestLabels` in its `WalletScopes`. An app that holds more than one label, and not `request`, sets `sellingLabel` in `WalletConfig` to the label it sends under; otherwise `sendRequest` fails with `label`. A label belongs to one app of the identity at a time: while another connected app holds it, the identity's signer refuses it, in these bindings with the code `label_taken`.

Write the order to the host's own store, then call `sendRequest` with the payer and a `RequestDraft`. It signs the request, writes its record in the batch that queues it, and returns a `SentRequest`: store its `request?.requestHash` on the order (`request` is optional, though `sendRequest` always sets it). `payeeActivity` answers `entries`, each a `PayeeRequest` with its `record`, payer, request hash, Payment Reference, destination, amount, label and `status`, and the request's other signed terms: its creation time, proposal expiry, payment deadline, accepted endpoint identifiers, conversion terms, recurrence and `metadataJson`. `acceptanceCreatedAtMs` is when the payer accepted it, by the payer app's clock. `stopReason` is the reason the payer gave when it rejected or cancelled the request, if any: free text from the payer, never proof of a payment. A recurring request lists its Billing Periods in `periods`, each with its own `record`.

When a `receive` shows a record with the `ProofReceived` status, call `confirmPayment` with its `record` and no `ReceiptDetails` to credit it, or `verifyPayment` to check it without a receipt. A recurring request's own record stays `Accepted` after its Billing Periods are paid, since each period's proof goes into that period's own record: credit each `periods` entry whose `paid` is true and `credited` is false by calling `confirmPayment` or `verifyPayment` with that period's own `record`. The same failures apply. `confirmPayment` runs every check `verifyPayment` runs, so either can fail with `maybe_credited`, `settlement_bucket_full` and `record_unreadable` (`NeedsUser`) and `payment_time_outside` (`Permanent`). Either fails with `dispatch_unavailable` (`RetryLater`) while the settlement's bucket can't be read for now: nothing is credited, whatever `ReceiptDetails` confirms, and no notice is raised, so keep the order open and call again once the Dispatch answers. `confirmPayment` can also fail with `divergent` (`NeedsUser`) while this record, or another of the same payer, is held as divergent (for a payment without a request it returns no ID instead, with nothing to confirm), with `settlement_bucket_full` when the Dispatch refuses the bucket's write for its size, and with `conflict` (`NotSent`). A quota refusal of that write credits nothing and keeps no batch: the call then fails with `dispatch_quota_full` (`NeedsUser`), or with `settlement_warning_unsaved` (`NeedsUser`) when the warning for a new bucket can't be saved. Call it again once there is room. A time from `verifyPayment` doesn't promise that `confirmPayment` will credit the record.

For `maybe_credited` or `settlement_bucket_full`, a wallet shows the payment as received but unconfirmed and asks the user nothing. Only a shop operator should credit it by hand. After the operator explicitly confirms the risk, retry `confirmPayment` with the corresponding `ReceiptDetails` flag (`maybeCreditedConfirmed` for `maybe_credited`, `unmarkedCreditConfirmed` for `settlement_bucket_full`). Each flag lifts a different double-credit check. Keep each flag the operator has confirmed for the same record, since one credit can need both when the bucket is full and an earlier credit can't be ruled out. `verifyPayment` can't carry that confirmation. A payment method whose `settlementId` gives no settlement ID for a proof makes every requested payment it confirms fail with `maybe_credited` until the operator confirms the credit. So does a proof that arrives for an old request or Billing Period whose record another of the user's apps may have moved to the Homeserver.

Both calls can raise settlement notices, which `notices` lists and `acknowledgeNotice` acknowledges. A `CreditNeedsUser` notice carries its subject in `WalletNotice.settlement`. `NoticeSubject.RequestedProof` names the record and the proof's hash. `NoticeSubject.Tag` is a blinded settlement tag that names no record, and the wallet raises it once per settlement, so match it to records through the calls that failed with `maybe_credited`. The two don't match one to one: a `maybe_credited` failure can come with no new notice, and a call with `maybeCreditedConfirmed` set can raise a notice and not fail. Its `counterparty` is the payer whose proof first raised it, and its `attemptId`, `messageId` and `requestHash` are null.

`cancelSentRequest` cancels a sent request and returns the cancellation's message ID. It fails with `cancelled` when the record holds a cancellation already, from either side. A proof that crosses the cancellation still counts as payment. A cancelled request still waiting to be delivered never goes, and `messageDelivery` returns null for the cancellation when nothing had to be sent. `retainedPayeeReceipts` lists the signed receipts this app keeps, each once, including those recovered from a previous installation.

`requests`, `recurringRequests`, `payeeActivity`, `receipts` and `requestReceipts` each return `entries`, `leftOut`, the number of records the wallet holds that can't be opened or bound, and `complete`, which is false while the wallet hasn't listed its records, as right after a restore or a provider loss, all from one read. `requestLists` returns what `requests` and `recurringRequests` do, both from one read: use it where both lists are wanted. Decide nothing by a list that isn't complete. To show or refresh one received request, call `request` with its ID for a one-time request or `recurringRequest` for a recurring one: each returns the entry the list gives, and fails with `not_found` for the other kind and for a request the wallet can't show. To read one payment, such as the one of an outcome, call `payment` with its attempt ID instead of `payments`. `stoppedBy` on a `OneTimeRequest`, a `RecurringRequest` or a `PayeeRequest` says which side rejected or cancelled the request, not which of its apps. A request stays `Requested` after its proposal expiry, because a payment started before then can still be credited when the payment method dates it by the payment deadline, even when its proof arrives after that deadline. Give each order a Payment Reference of its own: after a crash between `sendRequest` and storing its request hash, the record with that `paymentReference` is the order's. A replacement for a cancelled request needs a fresh reference, saved on the order before `sendRequest`; keep the first request's hash for a late proof. Send the request again only after a `receive` since reopening that succeeded with `more` and `stopped` both false and reported no `KeptBatchesWaiting` event, and only while `payeeActivity` still shows no such record in its `entries`, its `complete` is true and its `leftOut`, the number of records they leave out, is zero. A `sendRequest` that fails left no request and may be made again, except with the code `maybe_sent`, after which the same steps apply. The "Selling with a request" section of the [host guide](../docs/paykit-host-guide.md#selling-with-a-request) gives the rules for each of these.

A payment without a request is credited only to a sender its payment method states paid it (Paykit spec 8.4, "Who paid"). The user is never asked who paid. `EndpointSupport.statesPayer` declares, for each endpoint, whether the method can state it. On an endpoint that doesn't, or that the host didn't list, the wallet keeps nothing of a proof of a payment without a request: no record, receipt or notice.

On an endpoint that does, the wallet calls `paidBy(proof, sender)` once `verify` has confirmed the payment. Return true when the sender paid: the payment's record then opens at that `receive`, and `confirmPayment` credits it. Return false only when the method knows that the sender didn't pay: the wallet drops a proof that waits for its record for good, with no notice, and doesn't ask again. A record that is already open stays without a credit, and the wallet may ask again. `sender` is always the proof's `payer`. When the method can't say now, throw: the proof waits, and the wallet asks again after a later `receive`, for at most 30 days. An answer that takes more than 10 seconds counts as one that threw.

## Share a Private Payment List

`publishListTo(recipient, endpoints)` sets one counterparty's Private Payment List to `endpoints` and queues it; no other counterparty's list changes, and the same endpoints again send nothing new. The next `flush` sends it, as it sends what `withdrawListFrom` and `sendListAgain` queue, so call `flush` after the last of these calls. Call it when adding a counterparty, when its address or invoice was used or the invoice nears expiry, at every start and after a restore, and for each counterparty when the shared details change. For many counterparties, call `queueLists` once with a `ListCall` for each: every one gets its own answer, with the `msgId` that `messageDelivery` takes. No endpoints is `InvalidInput` naming `endpoints`: `withdrawListFrom` removes a counterparty and erases its endpoints. Set `singleUse` on a `PrivateListEndpoint` whose payload is reserved for this counterparty, such as an address or an invoice. Every changed list needs a new payload for each of them; one that a list the app holds now already has is refused as `endpoint_reused`, naming its identifier. After each `receive`, `listsWaitingForEndpoints()` names the counterparties whose single-use list needs new endpoints; give each its next ones with `publishListTo`. Blocking needs no call. The "Sharing a Private Payment List" section of the [host guide](../docs/paykit-host-guide.md#sharing-a-private-payment-list) gives the rules.

## Sign a statement of the host's own protocol

A host's own service sometimes needs proof that a wallet belongs to an identity whose key the wallet doesn't hold, because another app signs for that identity. `signStatement(label, fields)` signs with the wallet app's own key and returns the 64-byte Ed25519 `signature` and the app's `certificate`. Paykit gives the statement no meaning: the host defines the label, the fields and the checks (Dispatch spec 13.2).

The signed bytes are the label and then each field in order, each after its own length (Dispatch wire 1.4, 2.1):

```text
u32_be(length of label) || label as UTF-8 || u32_be(length of field 1) || field 1 || ... || u32_be(length of field n) || field n
```

They are at most 16 KiB in all; more is `InvalidInput` naming `fields`, or `label` when the label alone is too long. Choose a label under a name of your own with a version, such as `example/v1/link`, and a fixed number and order of fields for each label. An empty label, or one that starts with `pubky-dispatch/`, `paykit/` or `swap/`, is `InvalidInput` naming `label`. A wallet that stopped or was removed fails with `Recovery`.

The signature has no expiry and names no recipient. Put both in the fields: the service the statement is for, an expiry, and a one-time value the service issued and takes once.

`certificate` is the app certificate exactly as the identity key signed it, in its signed document bytes (Dispatch wire 2.2):

```text
u32_be(length of body) || body || u32_be(64) || 64-byte signature
```

To split them, read a 4-byte big-endian length, that many bytes of body (the certificate's JSON), a 4-byte big-endian length that must be 64, and the signature; refuse bytes that end early or go on after it. The certificate hash that `identity.json` lists is `hash`, BLAKE3 with a 32-byte output, over the whole of `certificate`, both lengths included, so a verifier compares it without decoding any JSON.

The verifier checks, in this order, with the `pubky-dispatch-core` rules, and stops at the first check that fails. Everything it can check from the statement alone comes before it fetches `identity.json`: certificates are public, so a fetch any earlier would let anyone make the service send requests with a certificate they copied and a signature they made up.

1. The certificate verifies for the identity it expects, never one taken from the certificate (Dispatch wire 3.1). `AppCert::verify` in `pubky-dispatch-core` does this. A verifier in another language refuses a body over 2,614 bytes before anything else, verifies the signature with the key of that identity, and then checks every rule of that section, among them that the body's `identity` is that identity and that its `app_id` is the App ID derived from its `signing_key`. The certificate also hasn't expired.
2. The signature verifies with the certificate's `signing_key` over the bytes above, rebuilt with the label the service expects and the fields it was given (Dispatch wire 2.1).
3. The certificate holds a scope that only the intended app holds. Nothing else in the certificate counts: a later version may add scopes and permissions the service doesn't know (Paykit spec 3.2). Any app of the identity can sign a statement, a hosted selling server included, so a listed certificate alone doesn't show that the user's wallet signed. For a wallet that sells, require the plain `paykit_request` and never accept a labelled `paykit_request:<label>` in its place: otherwise a server the user approved for one shop could speak for the user's wallet at another (Paykit spec 3.4).
4. The fields name this service, the expiry hasn't passed, and the one-time value is one the service issued and nobody has used. This only looks the value up; it doesn't use it yet.
5. The identity's current `identity.json`, verified, lists the certificate's hash for its App ID (Dispatch wire 3.3, 3.8). This is what refuses a removed app: such a wallet still signs until one of its calls finds the removal; from then on signing fails with the code `app_removed`. The service reads the document fresh from the identity's Homeserver. A service that has just been approved as an app of the same identity may instead use the document its own approval carries, the newest one when the signer approved, if that approval answers a request the service made a short time ago. For any later statement it reads the document again. During a certificate renewal the listed hash can already be the new one; Dispatch wire 3.8 says when the earlier one still counts.

Only then does the service use up the one-time value, in one step that fails if another request used it first, and accept the statement. A statement refused at any check leaves the value unused.

## Generate both languages

From the workspace root, build the generator and native library from this same checkout. Set `OUT` to a scratch directory. The commands below use the standard Cargo target directory. Substitute your configured target directory when it differs.

```sh
cargo build --locked --release -p paykit-ffi --features bindgen
paykit-ffi/generate-bindings.sh target/release/paykit-bindgen \
    target/release/libpaykit.dylib "$OUT"
```

Generate into a fresh `OUT` folder whenever the generated names change: the Swift commands below compile `"$OUT"/swift/*.swift`, and an older generated file left beside the new one would be compiled with it. Otherwise pass `Paykit.swift` and `WalletRedaction.swift` explicitly. On Linux use `libpaykit.so` for generation. Use the generated Swift support files and Kotlin source together with their matching native library. Default descriptions redact approval requests, protected store values, payment journal entries, their related payment data and wallet errors. Read typed fields explicitly when displaying a payment to the user.

### Android

The Kotlin bindings require Android API 28 or later (`minSdk = 28`). Build each ABI required by the host with the Android NDK and `cargo-ndk`. For an arm64 wallet targeting API 28 and above, run the following command. It builds for size, as `build_android.sh` does: the `release-smaller` profile, and only the cdylib, since Cargo runs no LTO for a library that is also a lib.

```sh
cargo ndk -t arm64-v8a -p 28 -o "$OUT/jniLibs" rustc --locked --profile release-smaller -p paykit-ffi --lib --crate-type cdylib
```

Add `$OUT/kotlin` to a Kotlin Android library's sources and `$OUT/jniLibs` to its main JNI library sources. Keep the library name `paykit`. The enrollment and typed-error consumer in `tests/hosts/WalletConsumer.kt` uses these same Kotlin calls on the JVM.

The library module compiles the generated Kotlin, so it declares JNA and Kotlin coroutines itself:

```kotlin
dependencies {
    api("net.java.dev.jna:jna:5.17.0@aar")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.10.2")
}
```

Use JNA's `@aar` artifact: it carries JNA's Android native library, `libjnidispatch.so`, and the plain jar does not. JNA is an `api` dependency because public constructors of the generated classes take a JNA `Pointer`. The generated Kotlin uses coroutines internally, so an application whose own code uses coroutines declares `kotlinx-coroutines-android` as well.

JNA's AAR carries `libjnidispatch.so` for more ABIs than a host usually builds `libpaykit.so` for. Without an ABI filter, the application can install on a device whose ABI has no `libpaykit.so`, and then fail when it loads the library. In the application module, set `abiFilters` to exactly the ABIs in `$OUT/jniLibs`:

```kotlin
android {
    defaultConfig {
        ndk {
            abiFilters += listOf("arm64-v8a")
        }
    }
}
```

JNA finds native functions, callback methods and structure fields by name, and its AAR ships no keep rules. If the host minifies with R8 or ProGuard, copy [`bindings/android/lib/consumer-rules.pro`](bindings/android/lib/consumer-rules.pro) into the host's project. Name the copy in `consumerProguardFiles` in a library module, or in `proguardFiles` in an application module. No check in this repository runs a minified build, so these rules are not exercised here. Before releasing the application, run its minified build and exercise the wallet's callbacks.

A host can use the packaged AAR instead of building the bindings. A release publishes it as `com.synonym:paykit-android:<version>` to GitHub Packages at `https://maven.pkg.github.com/pubky/paykit-rs`, as [RELEASE.md](RELEASE.md) describes, together with matching unstripped DWARF symbols at `com.synonym:paykit-android:<version>:native-debug-symbols@zip`. Replace `<version>` with a published v0.2 release. GitHub Packages requires credentials even to read a package: a GitHub user name and a token with the `read:packages` scope. Keep the token out of source control. The AAR requires API 28 or later (`minSdk = 28`), carries stripped `libpaykit.so` for arm64-v8a, armeabi-v7a and x86_64, carries the rules in `consumer-rules.pro`, and brings JNA as a compile dependency. Set the application's `abiFilters` to those ABIs or a subset of them. The AAR's POM gives `kotlinx-coroutines-android` runtime scope, so an application whose own code uses coroutines declares that dependency itself.

### Apple

The Swift package requires iOS 15 or later. Build arm64 device and simulator archives from the same checkout. Use a fresh destination for the local Swift package.

```sh
cargo build --locked --release -p paykit-ffi --lib --target aarch64-apple-ios
cargo build --locked --release -p paykit-ffi --lib --target aarch64-apple-ios-sim
paykit-ffi/package-apple.sh "$OUT" \
    target/aarch64-apple-ios/release/libpaykit.a \
    target/aarch64-apple-ios-sim/release/libpaykit.a "$OUT/apple"
```

Add the resulting local package to Xcode and import `Paykit`. The generated UniFFI module builds in Swift 5 language mode and can be imported from a Swift 6 host. `tests/hosts/WalletConsumer.swift` exercises that combination.

The native enrollment cases use the actual signer, SQLite-backed device storage, Scripted and PostgreSQL. Set the Dispatch harness PostgreSQL environment to require the service case.

### Run against a Dispatch on your own machine

A wallet sends its Dispatch requests over public HTTPS only. To develop against a Dispatch on your own machine, which has no public name or TLS certificate, build the bindings with the `local-dispatch` feature. It is off by default and adds one constructor, `WalletHost.newLocalDevelopment`, which sends over plain HTTP. Never ship a build that has it. `build_ios.sh` and `build_android.sh` refuse one.

Configure the Dispatch with a `localhost` origin, and have it listen on the loopback address. Nothing has to terminate TLS:

```toml
[server]
origin = "https://localhost"
listen = "127.0.0.1:<port>"
```

The origin has no port, whatever port the Dispatch listens on. It is the name identities give the Dispatch and requests are signed for, so spell it the same everywhere, also as the `dispatchOrigin` of `approveOwnEnrollment` and `dispatchAuthUrl`. Leave `allow_insecure_origin` off: the origin stays `https://`.

An origin with a port, such as `https://localhost:8080`, works for everything but sign-in links, which take no port other than 443. With such an origin, leave it out of the link: give `dispatchAuthUrl` no `dispatchOrigin` (`null` in Kotlin, `nil` in Swift).

Use the commands above with the feature added, for the generator and for every target:

- Generator: `--features bindgen,local-dispatch`.
- Android and Apple libraries: `--features local-dispatch`.

Then create the host with the new constructor. It takes the arguments of `WalletHost`, the Dispatch's origin and the port it listens on. In Swift:

```swift
let host = try WalletHost.newLocalDevelopment(
    store: store, homeserver: homeserver, method: method,
    declaration: declaration, endpoints: endpoints,
    dispatchOrigin: "https://localhost", listenerPort: 8080)
```

In Kotlin:

```kotlin
val host = WalletHost.newLocalDevelopment(
    store, homeserver, method, declaration, endpoints,
    dispatchOrigin = "https://localhost", listenerPort = 8080u,
)
```

An origin other than `https://localhost`, with or without a port, is `InvalidInput` with field `dispatch origin`. Port 0 is `InvalidInput` with field `dispatch listener port`.

What such a host reaches:

- **Its one local Dispatch.** Requests to any other Dispatch are refused before anything is sent, so every contact has to be on the same local Dispatch. Requests to a push relay on any other origin are refused too.
- **Public HTTPS only, as always,** for the relays of sign-in links and the providers of swap quotes. They can't be on your machine.
- **The Homeserver the host gives it.** `WalletHomeserver` is the host's own, so the host chooses where that runs.

The wallet connects to `127.0.0.1` on the device the app runs on:

- An iOS simulator shares that address with its Mac, so it needs no set-up.
- An Android emulator, or an Android device on USB, needs `adb reverse tcp:<port> tcp:<port>` first.
- A physical iPhone is not supported: it can't reach the Dispatch on your machine.

### Run the generated-language consumers

The test issuer and enrolled checkout use Scripted by default. Set `PUBKY_DISPATCH_REQUIRE_DB=1` and `PUBKY_DISPATCH_TEST_DATABASE_URL` to run the signer, checkout, paid-wallet and recovery fixtures against the PostgreSQL-backed service.

On macOS, use the host library and the sources generated above. Set `LIB` to the absolute directory containing `libpaykit.dylib`, and use an absolute `OUT` path. The Kotlin consumer runs with a local Gradle installation. The Swift consumer imports the generated module from a host compiled in Swift 6 mode.

```sh
cargo build --locked -p paykit-ffi --example wallet-test-issuer
export PAYKIT_TEST_ISSUER="$LIB/examples/wallet-test-issuer"
gradle -p paykit-ffi/tests/hosts -Pbindings="$OUT/kotlin" -PnativeLibraryDir="$LIB" run

swiftc -swift-version 5 -I "$OUT/swift" -Xcc "-fmodule-map-file=$OUT/swift/PaykitFFI.modulemap" \
    -emit-library -emit-module -module-name Paykit "$OUT"/swift/*.swift \
    -emit-module-path "$OUT/Paykit.swiftmodule" -o "$OUT/libPaykitSwift.dylib" -L "$LIB" -lpaykit
swiftc -swift-version 6 -parse-as-library -I "$OUT" -I "$OUT/swift" \
    -Xcc "-fmodule-map-file=$OUT/swift/PaykitFFI.modulemap" \
    paykit-ffi/tests/hosts/WalletConsumer.swift -L "$OUT" -lPaykitSwift -L "$LIB" -lpaykit \
    -o "$OUT/wallet-consumer"
DYLD_LIBRARY_PATH="$OUT:$LIB" "$OUT/wallet-consumer"
```

To exercise a full checkout from the host, build the host library with `--features bindgen,test-wallet` and regenerate the bindings. Supply `-PcheckoutTest=true` to the Kotlin command. For the Swift 6 command, add `-D PAYKIT_CHECKOUT_TEST`, `paykit-ffi/tests/hosts/CheckoutConsumer.swift`, `paykit-ffi/tests/hosts/ConsumerWallet.swift` and the ten group callers `paykit-ffi/tests/hosts/{Inbox,Payer,Payee,Lists,Public,Periods,Allowance,Executor,Push,Approval}Consumer.swift`. After the checkouts, the same run hands one enrolled wallet to each group's caller, and the last one enrolls a wallet with its identity's key, which approves another app. Both consumers enroll with a local shop, acknowledge a recovery notice across reopen, and stop waiting for the payment call after the host method has durably charged it. The payment is recorded when the method answers, and the reopened wallet uses the original attempt to obtain the signed seller receipt. The same programs also exercise a divergent request with a held receipt and a payment whose only doubt is a provider loss.

Run either checkout consumer with `PAYKIT_TEST_RESTORE=confirm` to restore a backup into a fresh store, be told of a registration made since the backup, and pay the original held request after confirmation. Use `refuse` to see the first copy refused as paused and then taken back with the newest backup, or `doubt` to close the wallet while the method's charge is still running and reconcile that possibly sent attempt. The test checkout waits 2 seconds for `pay` instead of 30.
