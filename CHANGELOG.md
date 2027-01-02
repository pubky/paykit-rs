# Changelog

All notable changes to this project will be documented in this file.

The format roughly follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/)
and the project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased v0.2]

### Payments

- In Rust, `RailPayment::first_handoff` tells a payment method whether a call of `pay` is the
  attempt's first or a repeat on a resume. A late refusal of the first means that no payment
  started, and one of a repeat says nothing of the call before it.
- In Rust, the module `rail::handoff_cases` is for the tests of a rail over a host's payment method.
  `handoff_cases` lists what the rail must answer about a handoff in each situation, and `payment`
  makes the `RailPayment` to call its `pay` with. It needs the feature `test-support`.
- In Rust, `PayOptions::confirm_refusal` takes a refusal the user was shown and confirmed into the
  choices of a payment. It answers `false` for a refusal that can't be confirmed this way.
- In Rust, `PayOutcome::was_paid` says whether a payment was made: `WasPaid::Yes`, `Maybe` or `No`.
  Only `No` allows another payment.
- In Rust, `PayOptions::decides_destination` says whether the choices of a payment name a destination
  or confirm something of one. A preview refuses those.
- In Rust, `Paykit::request_to_answer` gives a request to a host that judges it before it rejects or
  cancels it. Unlike `Paykit::request`, it lists the records first if they aren't listed, as the
  rejection and the cancellation do.
- In Rust, `Paykit::sent_request_is_recurring` tells a host whether a request the user sent is
  recurring, before the host cancels it: that cancellation ends the whole subscription.
- In Rust, `payload_hash` gives the hash that names a Payment Endpoint Payload, as
  `ShownDestination::payload_hash` and `PayOptions::expected_payload_hash` have it.
- In Rust, the module `paykit_lib::opaque` reads the JSON text of a message's metadata and of an
  extension message's body. It refuses a repeated member, and a number that would be signed with other
  digits, as the Kotlin and Swift bindings do.
- Acknowledging a failed payment outcome whose `reason` is empty is refused as a usage error where the
  wallet would have to keep it. Before, it was stored, and then no payment outcome could be listed any
  more. In Rust, a staged payment that is refused or failed with an empty text now returns the reason
  the wallet keeps.

### Messages and events

- In Rust, `Paykit::acknowledge_events` acknowledges the duty events up to one for Paykit. Before, a
  host passed the name `"paykit"` to `App::ack_events_for`, which still works.
- Once a `receive` has returned, a host may also acknowledge the duty events it had listed before, with
  none in that receive's report. Until now the docs allowed only the report's own, so the listed ones
  came back at every start. The host guide has the rule under "Notices and errors".
- What the user sends while their Dispatch doesn't answer goes by itself once a `receive`, a
  `resume_payments` or a later write, also a refused one, has reached the Dispatch again. Before, a
  lone request with `delivery` `Kept` reached the payer only after a `flush`. An app closed before
  that still calls `flush` after its first `receive` that succeeds. A Rust host does nothing new:
  `Paykit::kept_to_send` is now `true` then, and `Paykit::send_kept` sends the messages (Paykit spec
  8.1).
- In Rust, `delivery_code` gives the stable code of the failure that `MessageDelivery::Queued` or
  `MessageDelivery::Failed` keeps as text, as the Kotlin and Swift bindings show it.

### Browser

- The new crate `paykit-browser-js` is the start of a package for JavaScript in a browser. It enrolls
  an app, opens and closes its wallet, keeps contacts and blocks, follows the feed, and lists and
  acknowledges events and notices. It lists one-time Payment Requests, previews, pays, rejects and
  cancels them, and lists payments, their outcomes and receipts. It also sends and cancels one-time
  requests, lists them with their payments, checks and credits a payment, and shares and withdraws
  Private Payment Lists. While the user's Dispatch doesn't answer, the reads of the feed leave the
  wallet to the other calls. Its README lists what is missing, such as recurring requests.
  It isn't published.
- `paykit-browser-npm` is its npm package, `@synonymdev/paykit-browser`. `servePaykit` runs the wallet in
  a worker, with the three functions of the payment method that answer at once. `connectPaykit` gives the
  page every call, with its TypeScript types, and calls the host's other functions on the page. If the
  worker ends, each call under way rejects as `OutcomeUnknown` with the code `worker_ended`: it may have had
  its effect, and no call is repeated. `pubkyHomeserver` reads Homeservers with the host's own
  `@synonymdev/pubky`. It isn't tested in a real browser yet, and isn't published either.

## [0.2.0-rc25] - 2027-01-02

Twenty-fifth published build of Paykit v0.2, for integration work. It is not the launch build.

### The wallet

- An entry by another app of the same user, such as one that was just connected, is no longer
  refused for good only because the Homeserver didn't answer. Paykit holds it back, names nobody,
  and judges it once the Homeserver answers. Nothing is paid on an entry that waits.
- After a failed read of the Homeserver, Paykit tries again at most once in ten minutes, and takes
  up to 16 such entries in one `receive`. So an entry can show some minutes after the Homeserver is
  back, and later with more of them. Entries that rc24 had already refused stay refused until they
  are written again.
- After a restore in place, Paykit no longer takes a blocked person for unblocked because of an old
  change the wallet hadn't finished taking in. The block list at the Dispatch was right.

### Stores and Dispatch

- Dispatch is pinned to `1ef2e97be878133c892bf40727bcf1e5d2213a56` on its `main` branch, and
  `pubky-swap` moves with it. The stores keep their versions. A wallet that ran this build doesn't
  go back to rc24, which doesn't know the form in which such an entry is held back. In Rust it is
  `Unopened::Unconfirmed`, with `not_taken` set and nobody flagged.
- A Dispatch address with an unusual IPv4 form, or whose host's last part starts with a digit, is
  refused when it is set.
- The service reads and checks less for many requests of an app. While an account is frozen for a
  move, it refuses an app's request for a full key bundle with `410 moved`.

## [0.2.0-rc24] - 2027-01-01

Twenty-fourth published build of Paykit v0.2, for integration work. It is not the launch build.

### The wallet

- A new wallet is ready sooner. Its first `receive` reads the lists of the account up to four at a
  time, so a full wallet needs 16 steps there and no longer 32. A Dispatch that wasn't updated yet
  still answers them one by one.

### Stores and Dispatch

- Dispatch is pinned to `1cef14508465625c806b2e92047bd2a5d8ece4cd` on its `main` branch, and
  `pubky-swap` moves with it. The stores keep their versions. Update the service to the same commit
  for the faster start. Its data stays.

### Local development

- A wallet under development can use a Dispatch on the developer's own machine, over plain HTTP.
  Built with the new `local-dispatch` feature, the Kotlin, Swift and React Native bindings have
  `WalletHost.newLocalDevelopment`, and `paykit-browser` has
  `FetchTransport::for_local_development`. Both reach that one Dispatch and refuse every other.
  The feature is off by default, no published package has it, and the package builds refuse it.

## [0.2.0-rc23] - 2027-01-01

Twenty-third published build of Paykit v0.2, for integration work. It is not the launch build.

### The wallet

- Removing many contacts in one call takes fewer requests when some of them aren't on the Dispatch's
  list any more.
- When an account is started again after a provider loss and its last save fails,
  `LocalSigner.cutOff` no longer names apps that are still connected.

## [0.2.0-rc22] - 2026-12-31

Twenty-second published build of Paykit v0.2, for integration work. It is not the launch build.

### Messages and the wallet

- A message the wallet had just read is no longer lost when the app stops while the wallet reads
  its own identity again in the middle of the feed.
- An alarm about the user's identity that comes up while the wallet looks up who wrote a record
  stops the feed at that message. The record was set aside as refused instead.

### Stores and Dispatch

- Dispatch is pinned to `0b427f61c1c81651c02dfdda1dc509b5417b13e5` on its `main` branch, and
  `pubky-swap` moves with it. The stores keep their versions, and the service needs no update.
- When a Rust host deletes the file of an open Dispatch SQLite store, the calls on it fail. They
  could go on with a new, empty file.
- In Rust, the Dispatch signer's `identity_doc`, `high_water`, `apps`, `certificates`, `review`
  and `review_link` answer with a store error while it isn't known whether the last change was
  saved.
- The address of a relay with spaces, control characters or backslashes in it is refused.

### Packages

- The Android release also publishes the debug symbols of its native libraries, as the
  `native-debug-symbols` zip of the same version. The libraries in the AAR stay stripped.

## [0.2.0-rc21] - 2026-12-31

Twenty-first published build of Paykit v0.2, for integration work. It is not the launch build.

### Payments

- After the user settled an open payment by hand and the change was sent later, `paymentOutcomes`
  says `Resolved` or `Failed`. It could go on saying `Pending`. A proof the payment method gave
  still counts for more than what the user said.
- In Rust, `Paykit::fail_staged_attempt` keeps the outcome `Failed` also where the payment's claim
  is gone. The outcome stayed `Pending`.
- An acceptance isn't sent while the payment's record waits for the user's decision about two
  versions of it. It goes out once the user decided.
- The time a payment may wait before the money can move is also counted by the Dispatch's clock,
  so a device clock that stands still no longer makes it longer.
- A payment without a connection that is interrupted while the wallet still reads its own store
  is no longer left as one that may have been handed over.
- A subscription with 16 Billing Periods whose payment isn't finished lets one of those 16 be tried
  again. It refused that too. A 17th still waits until one is finished.

### Requests and Allowances

- A one-time request whose record moved to the Homeserver, and whose cancellation the wallet knows
  but couldn't record yet, shows `Cancelled` as an open one does. It showed `MayBePaid`.
- An Allowance offer that was withdrawn, sent again and withdrawn once more closes. It stayed open.

### Messages and the wallet

- A message that meets an unexpected error of the wallet's own store or Dispatch client waits
  and is read again. It was dropped.
- When the wallet's worker ends by a fault, calls that wait for it fail with `Closed`. They could
  wait without end.
- A second `updateHistory` at the same time waits for the first instead of doing the work twice.
- A wallet that approves itself keeps the approval when only the clean-up after it fails.

### Stores and Dispatch

- Dispatch is pinned to `62b44cb34985b0c15dd628ea0d54bddbf2df2c6b`, and `pubky-swap` moves with it.
  When a service answers that it doesn't host the account, the wallet takes it for unreachable
  and reads again later. It took the claim it asked for as missing, which could raise the alarm
  about a service that went back in time. The stores keep their versions, and the service needs no
  update.

## [0.2.0-rc20] - 2026-12-31

Twentieth published build of Paykit v0.2, for integration work. It is not the launch build.

### Contacts and lists

- A call for many lists or contacts that is cut off, as by a sign-out, tells more of what it
  knows. A list that was queued keeps its message where the call ends while it takes older lists
  back, and once a turn began an entry with invalid input keeps `InvalidInput`. Before, both
  could have the error `Closed`.

### Payments

- Paying a Billing Period the wallet has no record of, as the first one of a subscription,
  waits for one round trip less before the money can move where the wallet's own Homeserver
  answers as soon as its Dispatch: 3 instead of 4 by hand, and 5 instead of 6 under an Allowance.
  The period's record, its claim and the wallet's own `identity.json` are read at the same time.
  With a slower Homeserver such a payment waits as before, and nothing it answers without the
  Homeserver waits for it.
- Such a payment ends on an alarm that the claim raises, or an `identity.json` read by then,
  before it asks the user to confirm anything. A period that its record shows paid is still told
  first.

### Messages

- After a message arrived, the wallet's wait for the feed no longer ends for what the wallet wrote
  as it took the message in. In a wallet with nothing else to catch up on, a received request
  takes one `receive` until a wait is quiet, instead of three, and 4 requests instead of 9. What
  the wallet writes later, as for a received cancellation, still ends the wait.
- `messageDeliveryAfterTry` answers sooner in a wallet with other work: the message it waits
  for goes on between two calls that save contacts, and before messages to other contacts.
  Messages to the same contact keep their order. With five contacts saved meanwhile, a first
  request to a new contact is told as accepted after 4 round trips instead of 9, and with a list
  shared with eight new contacts after 8 instead of 15. A payment, a call that takes something
  back or blocks a contact, and closing the wallet wait as before. Call `flush` after that
  answer, not before it: it can put the answer off by a request.

### Swaps

- A wallet that runs swaps takes a renewed certificate that holds more permissions than its scopes
  need, as one without swaps does. It refused the renewal, and stopped once its earlier certificate
  closed. An approval with one permission more is refused as before. A Rust host that registers
  `SwapProtocol::owner` itself asks its `check_approval` before it joins.

### Stores and Dispatch

- Dispatch is pinned to `7be7fcb1c89405598cbb043673c91939c5f94078`, and `pubky-swap` moves with it.
  The stores keep their versions, and the service needs no update.
- What rc17 or older stored of an unfinished search for the app's own renewed certificate isn't
  read any more: the next such search fails on it. Opening the wallet once with rc18 or rc19 isn't
  enough, one of them has to have gone on with the search. A test wallet left so is set up anew.

## [0.2.0-rc19] - 2026-12-30

Nineteenth published build of Paykit v0.2, for integration work. It is not the launch build.

### Contacts and lists

- Removing more than four contacts in one call as a rule reads the lists first and removes
  only what is there: 200 contacts that are there for one reason take 26 requests instead of
  50, and 51 if each is there for both. If that first read fails, nothing is removed or kept
  for later, and the host makes the call again. It also no longer meets the Dispatch's limit
  of 60 such requests a minute, which counted what a contact wasn't there for: rc18 stopped
  at about 230 contacts in a minute with `dispatch_rate_limited`.
- A call for many contacts sends up to four requests at the same time, so adding 200 waits
  for 7 round trips instead of 25, and takes 46 commits of the wallet's store instead of
  275. As a rule any other call, such as a payment, waits for one such round. Right after a
  call that was interrupted, it sends up to four of its requests again first.
- In Rust, `Paykit::peers_turn` no longer answers in the order of the contacts given: match
  each answer by its `peer`. The bindings answer in that order as before.
- A call for many lists (`queueLists`, `Paykit::lists_turn`) stores the choices of a turn
  in one commit. Sharing a list with 200 new contacts takes 102 commits instead of 277.
  If that commit fails, each list the turn changed has the error, and none of them is
  known to be stored: call again.
- A call for many lists the wallet holds already uses the listing an earlier call made since
  the wallet was opened, for ten minutes. In that time, taking lists back in calls of eight
  costs the same for each call, however many lists there are.
- The `receive` after a call for many lists stores which of them arrived, eight in one
  commit, and a call that waits goes before the rest of that look.
- As a rule `queueLists` keeps the answer of each list decided before the wallet closed or the
  call was cut off, whether that list was queued or refused. The others have the error
  `Closed`: calling again with the same choice queues nothing twice.
- A call that takes back eight lists makes about 290 store calls, instead of 550 with 10 contacts
  that have a list and 1200 with 60.
- A withdrawal sent again after a move to a service whose clock is behind is dated no earlier
  than the first one. The wallet couldn't read its lists any more in that case.

### Stores and Dispatch

- Dispatch is pinned to `f61479db53df42805841457998acb787606d90ca`, and
  `pubky-swap` moves with it. The stores keep their versions, and the service
  needs no update.

## [0.2.0-rc18] - 2026-12-30

Eighteenth published build of Paykit v0.2, for integration work. It is not the launch build.

### Payments

- A request its payee cancelled while a payment of it was still open shows
  `RequestStatus::Cancelled` as soon as the wallet has read the cancellation. It could
  show `BeingPaidHere` until the cancellation was in the request's record.

### Messages

- Of Paykit's own messages, only a Payment Request, an Allowance proposal, a cancellation
  and the end of an Allowance ask the recipient's Dispatch for a push (Paykit spec 5). Every
  message did, so a phone could show an alert for lists, acceptances, proofs and receipts
  too. An extension's message can still ask for one. A Dispatch also takes only 20 messages
  to push a minute from one sender, so after a burst of payments acceptances and proofs
  arrived up to a minute late. A message queued again from the copy a record keeps follows
  the same rule.

### Push notifications

- `registerPush`, `reregisterPush` and `rotatePushKey` no longer hold up the wallet
  while the push relay answers, up to its time limit when it doesn't: a payment made
  meanwhile goes on at once. While one of them waits for Dispatch, another call waits
  for the step under way, and no longer for the whole registration. A step is at most
  one write, with a look at the wallet's own entry right before it where it needs one.
  A payment needs the wallet more than once, so it can wait for more than one step.
  Only the first read that a restore owes is still made whole before the other call
  goes on.
- Of two push calls the later one stands, in the order the app makes them. So
  `unregisterPush`, or another registration, made while a registration waits for the
  relay goes ahead of it. The earlier call is then refused with `client_not_now`, or
  fails as the relay does: the host guide says when not to repeat it. An earlier
  registration also succeeds when a later one for the same relay, token, platform and
  APNs gateway finished first.
- Closing the wallet or signing out ends a push call that waits. A cancelled Kotlin
  coroutine now ends a registration after the step under way. A cancelled Swift task
  doesn't, and a removal goes on in both.
- If a push call was interrupted or the relay failed, and the user still wants alerts,
  call `registerPush` with the current device token. It finishes a registration and a
  rotation alike. If the user turned alerts off, call `unregisterPush` until it
  succeeds, whichever call was interrupted. After `push_relay_quota_exceeded`, call
  `rotatePushKey` instead of registering again.

### Wallet bindings

- A call made at the very moment the wallet closes always answers `Closed`. In rare
  cases it never returned. `appId` and `identity` still answer after that.

### Stores and Dispatch

- Dispatch is pinned to `62f2b373c9447728a385de23a35805c76803ef11`, and
  `pubky-swap` moves with it. The stores keep their versions, and the service
  needs no update.
- An app that was away while the signer renewed it and changed the keys, such as one
  restored from an older backup, finds its renewed certificate and goes on. In some
  cases it took nothing from its feed any more.
- An app that is removed no longer asks its Dispatch for the keys that begin with the
  removal. The request was always refused.
- The first request to the wallet's own Dispatch, or to its push relay, after the device
  slept for more than 90 seconds opens a new connection. It could wait for its whole time
  limit on one that was dead. Requests to contacts' servers don't change.
- A joining app whose first look for its keys is answered with "account not hosted"
  looks again, and doesn't go on without them. And a read that finds an erased account
  back reports it also when it then fails to read the account's keys.

## [0.2.0-rc17] - 2026-12-30

Seventeenth published build of Paykit v0.2, for integration work. It is not the launch build.

### Contacts and lists

- One call for many contacts, such as after an import or when a profile is deleted:
  `NativeWallet.keepPeers` adds them and `removePeers` removes them with their reply
  grants. In the SDK that is a `PeersCall`, made in turns with `Paykit::peers_turn`.
  Each contact gets its own answer (`PeerAnswer`), and as a rule one that fails keeps
  no other from being done. The calls for one contact stay as they are.
- One call for many lists: `NativeWallet.queueLists` (`ListsCall` and
  `Paykit::lists_turn` in the SDK) shares a Private Payment List with each contact or
  withdraws it, for one `flush` afterwards. A `ListAnswer` has the `msgId` of the list
  or withdrawal, so `messageDelivery` tells after the `flush` what is known of its
  delivery. Only `Accepted` is a sure yes. The host guide says how to read it ("When the
  user signs out").
- For 200 contacts, adding them takes 25 requests to the wallet's own Dispatch instead
  of 200, removing them 50 instead of 400, and sharing a list with each or withdrawing it
  fewer than 30 instead of 400. The `flush` still sends each contact its message. Any
  other call, such as a payment or a `receive`, waits for eight of the contacts at most.
  As a rule, a Dispatch that doesn't answer is waited for once in the whole call.
- Sending to many contacts right after they were added takes about 180 store calls for
  each of them. It took more for each, the more there were. And a `receive` that another
  call cuts short no longer looks one by one at the lists that are still on their way.

### Payments

- The last checks before a payment are read from Dispatch at the same time, no
  longer one after the other. An automatic payment under an Allowance waits for
  up to four round trips less, a Billing Period paid by hand for one less.

### Stores and Dispatch

- Dispatch is pinned to `1375e56bd70215db18ff7fc8f1a2ca943be44612`, and
  `pubky-swap` moves with it. The stores keep their versions, and the service
  needs no update.
- A `receive` that stopped for another call, such as a payment, normally goes on
  with the rest of the page it had instead of downloading it again. On a slow
  connection that was most of the wait when many requests had arrived.
- An app approved shortly before another one was removed gets the new keys as it
  joins. Before, it could neither read nor write with them until the identity's
  signer answered its request. Joining takes one more request. The signer can't
  read rc16's record of a removal or renewal of an app that is still under way, so
  finish it before updating.
- The wallet uses HTTP/2 to its own Dispatch where the server offers it.

### Wallet bindings

- `request_lists` (`requestLists` in Kotlin and Swift) answers both lists,
  `requests` and `recurring_requests`, from one read. A wallet that asked for one
  after the other read every request record twice.
- `payment` reads one payment by its attempt, as `payments` shows it, without
  reading the others.

## [0.2.0-rc16] - 2026-12-29

Sixteenth published build of Paykit v0.2, for integration work. It is not the launch build.

### Payments

- Recording a payment whose method answered after the wallet had gone on no longer
  loads the whole list of payments twice, only that payment. With many past
  payments each one took longer and held up the next. The same goes for a swap
  whose funding the method refused: it is recorded unfunded also while the list
  of payments can't be read for a moment.
- The Rust SDK reads one payment by its attempt with `Paykit::payment`.

### Stores and Dispatch

- Dispatch and `pubky-swap` stay at the revisions of rc15, and the stores keep
  their versions. State written by rc15 is read as before.

## [0.2.0-rc15] - 2026-12-29

Fifteenth published build of Paykit v0.2, for integration work. It is not the launch build.

### Payments

- `stopWaitingForDispatch` no longer ends a payment by hand, or a proposal of an
  Allowance, that only waits for its turn behind one of the wallet's own reads,
  such as `payments` or `requests`. With many past payments an app could stop a
  payment there that no server kept waiting. While either one reads from a server
  and isn't saved yet, the stop still ends it at once, also when it comes together
  with the answer. Once it is saved, a stop doesn't take it back.
  The host does nothing for it, and goes on calling it about once a second.

### Known limits

- After a provider loss, two records of a seller can both show as paid by one
  payment: when one of its apps sent a credit that got no answer before the loss,
  and another app gave the same payment to a different record and hasn't brought
  its records to the new service yet.
- After a provider loss, a Billing Period paid in advance can be paid again when
  the installation that paid it never brought its records to the new service.

### Stores and Dispatch

- Dispatch and `pubky-swap` stay at the revisions of rc14, and the stores keep
  their versions. State written by rc14 is read as before.

## [0.2.0-rc14] - 2026-12-28

Fourteenth published build of Paykit v0.2, for integration work. It is not the launch build.

### Subscriptions

- A cancelled subscription no longer goes on after the payer's app was removed
  before it read the cancellation. When the payer accepts or pays with an app
  approved since, the app that cancelled sends the cancellation again. A payment
  made until then still counts. The host does nothing for it.

### Known limits

- A request the payer's app hadn't read when it was removed doesn't show by
  itself in an app the payer approves later, and the payee isn't told. The host
  guide says what to mind before sending a replacement. A one-time request whose
  cancellation the removed app hadn't read can still be paid once.

### Stores and Dispatch

- Dispatch and `pubky-swap` stay at the revisions of rc13, and the stores keep
  their versions. State written by rc13 is read as before.

## [0.2.0-rc13] - 2026-12-28

Thirteenth published build of Paykit v0.2, for integration work. It is not the launch build.

### Push notifications

- After a wallet is restored on another device, the older device can no longer
  replace or remove the push registration of the restored one, once both run
  this build. On the older device `rotatePushKey` and `unregisterPush` answer
  `paused` when the other copy has taken over. The host guide says how to sign
  out then ("Signing out").

### Dispatch

- Dispatch is pinned to `6c61810e0f1379d5c3ad99a39a169e1ed83886a9`, and
  `pubky-swap` to `97841c93cdc63075ddb3f94a79ff2dd9fbb6c702`. A service that runs
  the revision of rc11 or rc12 needs no update. Most of the changes are
  clean-up inside the Dispatch client, signer and service.
- A step of the Dispatch client that failed or was cut off reloads the saved
  state before the next change, and queued events count as handed over only once
  the report that carries them is complete.
- The stores keep their versions. One saved value changed its form: a wallet
  that was cut off while it asked its Dispatch to replace its push key, on rc12
  or earlier, can't use push after the update, and after a later change of its
  Dispatch it can't receive either. It has to be set up again. A finished
  registration reads as before, and so does one cut off later, at the push relay.

## [0.2.0-rc12] - 2026-12-27

Twelfth published build of Paykit v0.2, for integration work. It is not the launch build.

### Waiting for the Dispatch

- The host can end the wait of an Allowance call while the user's Dispatch
  doesn't answer it. New `stopWaitingForDispatch()` for `proposeAllowance`,
  `proposeExecutableAllowance`, `acceptAllowance`, `acceptExecutableAllowance`,
  `rejectAllowance`, `endAllowance` and `confirmAllowanceResume`; for Rust hosts
  `Paykit::calls_give_way_to`. A call that only read fails at once with the new
  code `wait_ended` (`RetryLater`, `NotNowReason::WaitEnded`): it wasn't made,
  and it can be made again. A proposal that is saved already answers `Kept`, and
  an end that is kept already shows as `Ended` with `end_not_recorded` until it
  is recorded. A write of an answer that is under way isn't ended. A rejection
  or withdrawal that was ended may still have taken back an approval of
  automatic payments.
- `stopWaitingForDispatch()` also ends the wait of `payRequest`, `payPeriod` and
  `payWithoutRequest`. Before the attempt is saved the payment answers
  `wait_ended`: nothing was paid and nothing is paid later. While the payment
  method runs, it isn't ended. Once the method has answered, a payment that was
  made answers at once as paid (`PaidOutcomeUnwritten` or `PaidUnreported`), and
  `resumePayments` records it, once. Only the record of a payment made offline
  goes on once it is being sent, and the call answers after it. A payment that
  was made never answers `wait_ended`. Don't start another payment to the same
  payee while one hasn't answered: each `payWithoutRequest` is a new payment.
- For Swift and Kotlin hosts: a `switch` or `when` over `NotNowKind` needs the new
  case `waitEnded` (Kotlin `WaitEnded`), and an own implementation of
  `NativeWalletProtocol` or `NativeWalletInterface`, such as a fake, needs
  `stopWaitingForDispatch` and `keptPeer`.

### Money rules

- `payUnderAllowance`, `acceptSubscriptionUnderAllowance`,
  `payPeriodUnderAllowance` and `reconcileAllowance` answer a `RetryLater`
  error, mostly `dispatch_unavailable`, while the Allowance or its ledger can't
  be read for now (another refusal of the Dispatch is passed on). The first
  three answered `allowance_execution_held`
  (`NeedsUser`), and `reconcileAllowance` answered null. With this error nothing
  was opened or paid: make the same call again after the next `receive`. Where
  only the last check before the payment starts can't read them, the answer is
  `Pending` instead: don't call again, `resumePayments` settles it.
  `allowanceResume` answers with the same `RetryLater` error where the wallet has
  its complete payment history. This covers
  the ledger reads that rc11 left out. A record that contradicts what the wallet
  accepted is held for the user as before.
- A payment whose method answers paid just before the wallet records it as
  failed is recorded paid, with its proof. Before, `resumePayments` could report
  it `Failed` when the answer came after the method's history was read, and only
  a later resume corrected it (Paykit spec 7.1, 7.2).
- A payment without a request to a destination from the payee's Private Payment
  List, which waits before its handoff (a swap), now takes the payee's
  withdrawal of that list into account also where it was read but not yet
  applied: `swapFundPayment` then answers `Unfunded` (Rust:
  `Paykit::fund_staged_attempt` ends the attempt). Before, it was funded. Where
  the payee's servers don't answer, the payment can still go on as before
  (Paykit spec 8.1).

### Restore and provider loss

- A shop restored from a backup sends the cancellation of a subscription that it
  had signed again for a payer who missed the first one, where that one still
  waited to go. Before, the restore withdrew it and told `DeliveryUnknown` or
  `MessageUndelivered`, and the payer could pay one more Billing Period (Paykit
  spec 7.2).
- A removal or a provider loss that the identity's own `identity.json` showed
  during a payment is kept also where the claim read beside it failed in the
  store.

### Sending and contacts

- New `keptPeer` (Rust: `Paykit::kept_peer`, `KeptPeer`) says how the user keeps
  a peer, by this device's copy of the lists: `Kept`, `Blocked`, `NotKept` or
  `Unknown`. It asks no service. `admits` doesn't tell this: it can stay true
  after a contact was removed.
- When the device's store fails while a payment works through what its first read
  brought, the host still gets those events with the next `receive`. An event about
  a delivery that the store is needed to judge can be missing.

### Speed

- A stored message's signature is checked once for each `Paykit` handle, and again
  after the app's certificate is renewed or the handle's memory of them is full. The
  lists of requests and payee activity look up pauses once for each list. Reading
  a list again is faster; the first read after a start is mostly not. For Rust
  users of `paykit-lib`: `StoredMessage::read_with` and `ActivityRecord::read_with`
  take the new `records::MessageMemo` in place of `scopes::CertificateMemo`.

### Spec and vectors

- Dispatch is pinned to `74d9c24ade015d239ad3ac4b9bd1e5b16b66f922`, and
  `pubky-swap` to `084cc6c5c9bd0e092a0d1bd98f47657060a4a17a`. A service that runs
  rc11's pin, `755109b15c714f5849c176344bd854bb411c18e7`, needs no update and
  keeps its database.
- With the new Dispatch revision, a restored app sends no message to anyone until
  it knows that its certificate is still the one listed, from its first `receive`
  or a `refresh_identity`; what is sent before that stays queued. A device no
  longer writes over the only signer backup that recovers its identity when a
  lost service comes back with the earlier account. An answer about the own
  `identity.json` is no longer dropped when the claim read beside it fails.
  Reads of the records an app holds, and of the lists after a provider loss, are
  faster.
- Stores and backups keep their versions: Paykit's local version stays 11 and the
  Dispatch client's 7.
- The spec now lets a restore send a cancellation that was sent again (Paykit
  spec 7.2), no longer has a reader check which listed periods a write drops
  (Paykit wire 5.3), and has a waiting withdrawal judged before a handoff (Paykit
  spec 8.1). No vector changed.
- Removed from `paykit-lib`: `ActivityRecord::check_dropped_periods`, which only
  tests called.

## [0.2.0-rc11] - 2026-12-27

Eleventh published build of Paykit v0.2, for integration work. It is not the launch build.

### Records of finished payments

- Records of finished payments now move from the Dispatch to the user's
  Homeserver, while the app is idle (`updateHistory`, `HistoryWork::idle`). A
  payment's record moves once it is finished, at least 30 days old and once such
  records fill a file. Payments that were never made, and those whose outcome
  could still change, stay. An app without Paykit's folder on the Homeserver
  keeps its records at the Dispatch (Paykit spec 6.1).
- A paid Billing Period moves too, after its request's record notes it as paid.
  The subscription's own record stays (Paykit spec 6.1, "Paid periods").
- A move changes nothing that the lists and details show. A device that hasn't
  loaded a moved payment yet, as after a restore, counts it in `not_loaded`
  (`notLoaded`) until `updateHistory` has loaded it (Paykit spec 6.1).
- Period details no longer open a new record for a Billing Period that was noted
  as paid in the meantime (Paykit spec 6.1).
- A receipt, or the proof of a second payment, that arrives after the payment's
  record moved is taken. The payee is told of a payment made twice and credits
  nothing more (Paykit spec 6.1, "A late message or payment"). New for Rust
  hosts: `HistoryWork::before_credit`.
- The recovery backup is smaller. The receipt of a moved payment leaves it once
  the payment method has named the settlement, and an app holding plain
  `paykit_request` leaves out what the identity's other apps requested and
  credited under a label. What refuses a second credit stays in it (Paykit spec
  6, "Verified receipts").

### Restore and provider loss

- The lists of requests, payee activity, receipts and Allowances answer right
  after a restore, with the payments the backup knew. The list of Allowances is
  empty until they are listed, as no backup holds one. Each says with `complete`
  whether the app has listed its records. Paying and crediting still wait for
  that. Until a payment's record moves, the backup keeps a copy of what the
  lists show of it, about 3 KB for each payment made. Breaking: `receipts` and
  `requestReceipts` return a `ReceiptList` with `entries`, `left_out`,
  `not_loaded` and `complete`; `Paykit::receipts` returns an `ActivityList`.
- While a start of the identity's account that was cut off isn't finished, the
  calls for the identity's other apps answer `Recovery` with the code
  `account_start_unfinished`, not `ApprovalRefused`.
  `WalletHost::start_account_again` with the saved `signer_id` and no `loss`
  finishes the start. `ReviewedApp::approve` then needs a new review and a new
  yes of the user.
- A rejection or cancellation that a full limit refused is still recorded by
  itself after a restore that finds the request's record unreadable, once the
  record reads again.
- A restore in place keeps the later of two divergence marks of one record.
- An unproven payment of a request without `accepted_at` and without a deadline
  is never repeated automatically, and by hand only as one that may already be
  paid.
- In a restored app's first read, a call that waits goes on after one page.
- After a restore beside another device's older record, the receipt shows at
  once. A moved payment whose history file is missing counts as not loaded
  unless the app still has its own copy to show, and a valid proof that arrived
  for a cancelled or rejected request shows also once its record moved (Paykit
  spec 8.1, "Messages that cross").

### Money rules

- A payment made by an app the user then removed no longer stays open at the
  payee because the app's proof never arrived, or was dropped. While the payment
  has no receipt, the user's other current apps that hold `paykit_pay` each sign
  a new proof and send it once, within 30 days of the first one. Nothing is paid
  again and the payee credits the payment once (Paykit spec 7.3, "A removed
  app's proof").
- A payment or preview to a contact whose apps are all known, by their verified
  certificates, to send no Private Payment Lists is refused with
  `NoPrivateLists` (`no_private_lists`), where it waited for a list for good.
  The first payment to somebody the wallet never sent anything to still answers
  `WaitingForList` (Paykit spec 8.4).
- `resumeAllowanceExecutor` and `confirmAllowanceExecutor` answer a `RetryLater`
  error, mostly `dispatch_unavailable`, while a record they need can't be read
  for now, where they answered `allowance_execution_held` (`NeedsUser`). What
  the user approved stays. `allowanceResume` and `confirmAllowanceResume` answer
  so too after a restore. Not covered yet: the ledger's second read, once it
  moved or after a restore.

### Allowances

- A payment under an Allowance, and the list of Allowances, look up what they
  need by its key, so they no longer read every write and claim entry the app
  holds.
- An Allowance gives back the amount of a payment that another of the user's
  wallets confirmed as failed, also when that wallet has renewed its certificate
  since. Before, the amount could stay reserved. While the executor's own
  payment method still reports the payment as pending, it stays reserved as
  before.
- A pending Allowance proposal the app can't read no longer holds back every new
  one. It counts as one of the eight with every counterparty. A received
  proposal is no longer dropped when the withdrawal that made room for it came
  in the same read (Paykit spec 8.3.1). `allowances()` returns `AllowanceList`,
  with `never_open` (`neverOpen`) beside `left_out`.

### Sending and contacts

- One contact whose server doesn't answer no longer holds up the others: what
  the user sends goes at once, and what the app sends by itself takes turns, so
  that a silent server gives up its place after 2 seconds while others wait.
  After a contact's `429 rate_limited` its messages wait as long as it says.
- While the user's own Dispatch doesn't answer, a new request no longer keeps a
  further request, the cancellation of a sent request or the end of an Allowance
  waiting for its time limit. It answers `Kept` and goes again by itself, once.
  New: `stopWaitingForFirstTry()` in the bindings, and
  `Paykit::requests_give_way_to` and `SentRequest::gave_way` in the SDK.
- Two messages to one contact no longer arrive in the wrong order when the app
  had to read the deny list again before sending the first (Paykit spec 8.1).

### Bindings

- Breaking: `WalletHomeserver.get` has a third parameter, `limitMs`, after which
  the app ends the request itself. For Rust hosts the Dispatch client's
  `Transport` needs `sleep`, and `HomeserverReader::get` takes `limit_ms`.
- New `proofJson` on `OneTimeRequest`, the payer's `PeriodView` and
  `PaymentEntry` (Rust: `proof` on `RequestView`, `PeriodView` and
  `PaymentView`): the proof the payment method gave, also after a restore and
  once the record moved to the user's Homeserver. It is for the app to find the
  payment in its own wallet, not to be shown or logged.
- The bytes of `backup()` are UTF-8 text in every version, so a host may store
  them as a string.

### Spec and vectors

- Dispatch is pinned to `755109b15c714f5849c176344bd854bb411c18e7`. The Dispatch service's own code is the
  same as at `4ff5bae82e63191e6b926e127fee4a321d9c086c`, so a service that
  runs that revision, or any from it up to the new pin, needs no update and
  keeps its database.
- With the new Dispatch revision, an app whose Dispatch is gone finds the
  account started again elsewhere by itself, a message to a contact who moved
  isn't given up too early, two contradicting `identity.json` files of a contact
  hold up its messages only until a newer one is seen
  (`swap_provider_equivocated` is `RetryLater` now), and after a provider loss
  the app lists its records again.
- Stores and backups written by rc10 and earlier builds are refused: Paykit's
  local version goes from 10 to 11 and the Dispatch client's from 6 to 7. Make
  new wallets and approve sellers' apps again.
- With the new Dispatch revision, one step of the move to the Homeserver reads
  at most eight history files, a backup right after an interrupted read works
  the first time, and an upload after a provider loss keeps a rate limit's wait
  from the moment of the answer.
- The spec now lets apps move finished records (Paykit spec 6.1), has another
  own app send a removed app's proof (7.3) and says how a pending proposal that
  can't be read counts (8.3.1). No vector changed.

### Swaps

- New `swap_take_claim`, `swap_read_claim` and `swap_close_claim` in the bindings: one device of the
  user at a time claims or refunds a swap (swap spec Section 6).

## [0.2.0-rc10] - 2026-12-26

Tenth published build of Paykit v0.2, for integration work. It is not the launch build.

### Money rules

- An old Payment Request whose record has moved from the Dispatch to the user's
  Homeserver isn't paid a second time by itself. A request that reaches the
  user's Dispatch 30 days after its date or later is paid by hand only
  (`manual_only`), as are the Billing Periods of a subscription requested so.
  Before a payment by hand the wallet looks the record up: what the files show
  paid or stopped is refused, and what was never moved is paid without a
  warning. Where it can't tell, the payment is `MayBePaid` with
  `PaymentDoubt::may_be_moved` (`PriorPaymentDoubt.mayBeMoved`), and goes only
  once the user confirms that doubt. A Private Payment List older than 30 days
  whose record another own app deleted isn't paid from until a newer one comes.
  No app of this build moves a record (Paykit spec 6.1).
- A Billing Period that its subscription's record notes as paid is never paid
  again. Where the app holds nothing else of it, `PeriodView::record_unread`
  (`recordUnread`) says that its receipt and details can't be read now.
  `paykit-lib` reads and writes the note: `ActivityRecord::paid_periods`,
  `PaidPeriods`, `PaidRange` and `MAX_PAID_RANGES`. No app of this build writes
  it yet (Paykit spec 6.1).
- The user can settle a payment whose outcome stayed unknown, also one made
  offline or by a wallet that is gone: `resolve_attempt` takes `Done` or
  `Failed` for any open payment of the wallet that no claim shows, a Billing
  Period's `Done` needs no proof, and a claim that shows a payment resolved ends
  it at the next resume. `Done` on a payment that never started is refused with
  `Refusal::Usage` (Paykit spec 7.2, 7.3).
- A Payment Request or Billing Period without a deadline, whose claim may have
  been deleted by its age and that no proof shows paid, may already be paid:
  `PaymentDoubt::claim_deleted_by_age` (`claimDeletedByAge`). It is never paid
  automatically, and by hand only over that doubt (Paykit spec 7.2).
- A payment that waits before its handoff ends failed, with nothing paid, once
  the payee has withdrawn the Private Payment List it pays.
  `contact_destination_preview` leaves out a destination the payment would
  refuse for an asset name too long for its proof (Paykit spec 7.2, 8.4).
- A payment without a request from a Private Payment List, and a payment that
  waits before its handoff, first judge a waiting message of the payee. They go
  by the newer list or the withdrawal, and a cancellation ends the attempt
  before anything is paid (Paykit spec 8.1).
- A payment reads only the earlier payments of its own request, and a resume
  only those that aren't settled, so neither slows down as payments grow. A
  local payment entry that doesn't read stops the payments of its own request,
  a resume and the lists, no longer every payment (Paykit spec 7.1, 7.2).
- In the Kotlin and Swift bindings a payment method that takes long no longer
  holds up the wallet's other calls, `shutdown` and `leaveDispatch` included.
  The paying call still waits up to 30 seconds and answers the recorded
  outcome. Breaking for Rust: `Rail::handoff_answer` returns
  `Option<Result<RailOutcome, RailError>>`. New: `Paykit::payment_outcome`
  (Paykit spec 7.2).
- The bindings can do what the host guide describes: `confirmPossiblyCancelled`
  lets a payment already started go on after a `held_after_restore` hold,
  `PaymentOptions.earlyPaymentConfirmed` pays a Billing Period before it starts,
  and `receipts` reads every receipt the identity holds.
- A payment is no longer made twice when the app's `payment` answers null, or
  its `allowance_history` lacks a payment, while the `pay` of that payment
  hasn't returned or hasn't been recorded yet.
- A call of the wallet goes between two messages of a long read. `receive` then
  ends early with `more`, and the next one goes on. No automatic payment,
  acceptance under an Allowance or repeat goes out until a read since the wallet
  was opened has reached the end of the feed: a cancellation may lie there
  unread. The answer is `read_again`. Payments the user starts go on. Rust hosts
  read with `Paykit::receive_until_called` (Paykit spec 7.2, 8.1).
- An app judges its own certificate the same on every path. Nothing is paid
  under an expired certificate or one the signer closed, also while the user's
  Dispatch doesn't answer and whatever the device clock says. A renewed
  certificate that Paykit's rules refuse is never taken: the app goes on under
  the one it holds. `Paykit::block`, `unblock` and the calls that change contacts
  need the `paykit_manage_contacts` scope. Breaking: `Refusal::CertificateRefused`,
  `Paykit::certificate_refused`, `ReceiveSummary::certificate_refused`,
  `RefusalKind.certificateRefused` and the receive report's
  `certificateRefused` are removed. New: `Paykit::manage_contacts` (Paykit spec
  3.2, 7.2).
- A Payment Request with conversion rates is paid under an Allowance at an
  endpoint of the Allowance's own asset that no rate prices. Where a rate prices
  every endpoint, the refusal is `UnsupportedEndpoint`, no longer
  `NotAutomatic` (Paykit spec 7.2, 8.3).
- A user's end of an Allowance holds until it is recorded, also when its write
  is refused later or gets no answer for 30 days. Nothing is paid under it
  meanwhile, and the app records it by itself. `AllowanceView::end_not_recorded`
  (`endNotRecorded`) says so (Paykit spec 8.3).
- A rejection or cancellation refused because a limit of the Dispatch is full
  stays in force: nothing is paid automatically, and the app records and sends
  it once there is room. A credit refused so can be made again with
  `confirm_payment` (Paykit spec 8.1, 8.2; wire 5.7).
- An acceptance or rejection of an Allowance proposal that can't be sent any
  more no longer blocks the proposal for 30 days: the user answers anew. A
  proposal the user rejected or withdrew, whose acceptance still counts, pays
  nothing by itself until the user confirms it. A contradicting second answer is
  no longer lost, and the Allowance shows as conflicted (Paykit spec 8.3,
  8.3.1).
- One Allowance's trouble, after a restore, a provider change or a lost answer,
  no longer stops every `receive`, every new proposal or that Allowance's
  automatic payments (Paykit spec 8.3).
- `has_unjudged_message_from` also answers `true` while a Payment Request of the
  contact is stored that the app still means to record. A host holds back only
  that contact's new Allowance.
- Answering or withdrawing an Allowance proposal while the Dispatch gives no
  answer fails with `dispatch_unavailable` (`RetryLater`), no longer
  `held_unresolved`.
- When a Payment Request or Billing Period is paid twice, both proofs reach the
  payee, and its receipt for either is taken. The payee is told once, by
  `NoticeKind::DuplicatePaymentProof`
  (`WalletNoticeKind.duplicatePaymentProof`). Nothing more is credited (Paykit
  spec 6, 7.2).
- `confirm_payment` returns the receipt that already stands on the record, also
  on a second till whose payment method can't tell of the payment. A credit
  confirmed by hand also goes through over a settlement bucket the app can't
  use (Paykit spec 8.1).
- A payee's cancellation of a subscription that the payer never got is sent
  again when the payer's next acceptance or proof arrives, such as after a
  block. One Billing Period can still be paid before that (Paykit spec 8.1).
- A swap payment opened again with the same quote keeps one attempt and answers
  `payment_in_progress`. `swap_commit` refuses a quote that has ended, and the
  attempt of a recorded swap can always be ended, whatever its quote (swap spec
  Sections 5 and 7.1).

### Sending and contacts

- In the bindings `sendRequest`, `proposeAllowance`,
  `proposeExecutableAllowance`, `sendPeriodDetails`, `acceptSubscription` and
  `acceptSubscriptionUnderAllowance` return once the message is saved: their
  `delivery` is `Queued` or `Kept`. New: `messageDeliveryAfterTry` waits for the
  first try, if one is due.
- What the user sends while their own Dispatch doesn't answer is saved and goes
  by itself, once and in order: requests, acceptances, rejections,
  cancellations, Allowance proposals and ends. A new request needs no fresh deny
  list: only its message waits for one. Rust hosts send what was saved with
  `Paykit::send_kept` while `Paykit::kept_to_send` is true (Paykit spec 8.1).
- A request to a contact whose unblock was saved while the user's Dispatch
  didn't answer goes at once after the unblock. If the Dispatch refused the
  unblock, the request is refused. Until the deny list was read again, the
  contact counts as blocked (Paykit spec 8.1).
- While the user's own Dispatch doesn't answer, `receive` no longer holds up the
  wallet's other calls for up to 40 seconds.
- `keepPeer` (`Paykit::keep_peer`) sends a newly added contact one message in
  the background, so that the contact's app tries again what was refused (Paykit
  spec 9).
- Messages dropped before the app could handle them are asked for again, also
  after an earlier ask that may not have arrived: at most once in 24 hours for
  each contact. The host is no longer told how a `resend_request` went. A later
  unblock made on another device now holds (Paykit spec 8.1, 9).
- A Private Payment List whose publication got no answer no longer blocks that
  contact's later lists and withdrawals for good. A list that never left the app
  no longer keeps a later withdrawal open (Paykit spec 8.4).
- A queued Private Payment List that a newer version replaces is taken back if
  it never left the app, so lists no longer pile up for a contact that can't be
  reached (Paykit spec 8.4).
- Messages to one contact keep their order when the first of them waits for a
  service time. A store failure or a removed app during a contact's look-up is
  handled as such (Paykit spec 4, 8.1).
- A re-send request no longer queues messages that the app's renewed
  certificate doesn't allow it to send (Paykit spec 3.3).

### Restore and provider loss

- A backup restored in place keeps what the installation still knew: its holds
  on open requests, payment attempts that had ended, paused divergent records
  with their messages, and receipts that may not have arrived (Paykit spec 6,
  7.2).
- After a restore, one payment the method can't answer for no longer holds up
  every other. Payments made after the backup are asked about again and send
  their proofs, and `ReconcileReport::doubtful` lists each payment left in
  doubt. Hosts call `finishReconciliation` (`Paykit::finish_reconcile`) after
  every `receive`, also once it answered `Done` (Paykit spec 7.2, 7.3).
- After a provider loss, the payment method is asked about a payment a restore
  left open before the same thing is paid again (Paykit spec 7.1, 7.2).
- After a restore, the first outgoing call no longer answers `NotNow` because
  the app's certificate was renewed since the backup, and a refused block is no
  longer left counted. A restore over an installed store leaves out outcomes the
  host had acknowledged (Paykit spec 7.2).
- After a provider loss, the request for a contact's newer Private Payment List
  waits until the answer can count, about 45 minutes after the loss was
  declared, and then goes by itself (Paykit spec 6, 8.4).
- After a provider loss, the user can close a payment whose claim was lost once
  35 minutes have passed since the loss was declared. A payee's receipt ends a
  restored payment that no claim shows (Paykit spec 7.2, 7.3).
- After a provider loss, marking an attempt done by hand reads the records it
  writes over first, and confirming one divergence never covers a later one.
  Loading is faster with many diverged records (Paykit spec 6).
- A recovery backup is much smaller: a finished payment adds about 3 KB on each
  side, not 18 to 21 KB.
- A damaged key in the local store is reported as a corrupt store, instead of
  showing a stopped request or Allowance as open or missing a newer list. A
  restored wallet raises the rollback alarm also for a claim it first read
  before a provider loss (Paykit spec 7.2).
- `WalletHost::approve_own_enrollment` goes on where a first use stopped at a
  wrong address or at a Dispatch that is gone.
- New `WalletHost::survey_account_start` and `AccountStart`: where this device's
  signer answers `stopped`, the host offers to set the account up again, and
  `start_account_again` does it on the user's confirmation.
  `resume_app_approvals` renews the wallet's own certificate also after a long
  absence.
- A restore with the identity key alone, or a new start of the account, gives no
  app back a scope or a time the user had taken from it. An app given a scope
  again has its keys after its next reads (Dispatch spec 3.2, 12.8).

### Bindings

- Breaking: `WalletHomeserver` has two more calls, `list` and
  `sessionIsCurrent`, and `HomeserverError.Refused` means HTTP 403 alone. New
  `updateHistory` (`Paykit::next_history_step`, `HistoryStep::run`,
  `Paykit::finish_history_step`): call it when the app is idle, while it returns
  `true` (Paykit spec 6.1).

### Spec and vectors

- Dispatch is pinned to `4ff5bae82e63191e6b926e127fee4a321d9c086c`. The Dispatch service has to run that
  revision before apps of this build do. A block and an unblock reach it in the
  order the user made them.
- With the new Dispatch revision, a first message lets its recipient answer at
  once, a changed receive key is read again in the same send, and a message to
  someone whose Dispatch no longer hosts them stays queued instead of failing. A
  write refused for a full limit is over, and later writes go on. A call dropped
  halfway no longer loses messages.
- Stores and backups written by rc9 and earlier builds are refused: Paykit's
  local version goes from 9 to 10 and the Dispatch client's from 5 to 6. The
  signer's records written by rc9 no longer read either. Make new wallets and
  approve sellers' apps again.
- Vectors regenerated: `identifiers.json`, `periods.json` and `sealed.json`.
- Specs, not in this build yet: finished payments move to the user's Homeserver
  (Paykit spec 6.1), and a backup leaves out what another own app credited under
  its label (Paykit spec 6).

### Swaps

- `swap_offers` and `swap_quote` take a provider's app by its `swap_provide` scope alone,
  whatever else its certificate lists or lacks (swap spec Section 2).
- `swap_open_payment` and `swap_commit` refuse a quote out of the bounds `swap_quote` holds
  it to (swap spec Section 5).

## [0.2.0-rc9] - 2026-12-25

Ninth published build of Paykit v0.2, for integration work. It is not the launch build.

### Money rules

- No automatic payment goes to a contact while a message of theirs waits to be
  judged, by the app's own policy or under an Allowance, `resume_payments`
  repeats none, and a subscription isn't accepted under an Allowance. A message
  waits, for example, while its sender's Homeserver can't be reached: it may be
  a cancellation. The call answers `NotNowReason::ReadAgain` (`read_again`,
  `RetryLater` in the bindings) and opens no attempt: call `receive`, then try
  again. Payments to other contacts and payments the user starts go on (Paykit
  spec 8.1, "Messages not judged yet").
- A payment the user starts, for a request or a Billing Period, first judges a
  message of the payee that waits, going by the look-up of the payee it makes
  anyway. A cancellation that can be judged so now refuses the payment with
  `Refusal::Cancelled` instead of being paid over. A message that still can't be
  judged, as when its app is new and the payee's Homeserver doesn't answer, goes
  on waiting and doesn't stop the payment. It adds no wait and no prompt (Paykit
  spec 8.1, "Messages not judged yet").
- New `Paykit::has_unjudged_message_from`, also in the bindings: whether a
  message that names a contact as its sender waits to be judged. Ask it after
  `receive` and before starting an Allowance for them.
- A Billing Period could be paid, also automatically, and a subscription accepted
  over the payee's cancellation, when the app's write of that cancellation had
  failed before and went through with the payment. The app now decides from the
  record as it is after that write (Paykit spec 8.1).
- A stored answer or end that waits holds only the Allowance it names, not every
  Allowance with that contact. When it can't be told which one it names, it
  still holds them all. A stored message that can't be read holds only payments
  to the contact it names as its sender (Paykit spec 8.1, 8.3).
- A rejection by the user, or a cancellation of a one-time Payment Request, that
  isn't recorded yet keeps the request, and its Billing Periods, from being paid
  automatically or accepted under an Allowance. `manual_only` is set meanwhile,
  and paying, accepting or answering by hand works as before. The wallet doesn't
  send the answer again after the Dispatch refused it (Paykit spec 8.1, "An
  answer not recorded yet").
- An automatic payment that was handed to the payment method and got no answer
  isn't repeated once the user has rejected the request and no record shows it
  yet. The attempt stays open and its amount reserved, until the method, a
  receipt or the user settles it (Paykit spec 8.1, "An answer not recorded
  yet").
- A payee's cancellation, or an `allowance_end`, that was stored and is never
  processed again no longer holds back every automatic payment to that payee
  without an end. The next `receive` keeps it as the stop it is, and it then
  holds only the request or the Allowance it names. An `allowance_end` that
  stops nothing at this app no longer holds anything (Paykit spec 8.1, 8.3).
- A rejection refused with `Refusal::AlreadyAccepted` now stops an automatic
  payment that waits before its handoff, and a kept answer ends such a payment
  also while the request record can't be read. A refused rejection or
  cancellation is kept unless the app knows that the automatic payment it met
  never opened or has ended (Paykit spec 8.1, "An answer not recorded yet").
- A repeat of a handoff, and the handoff that ends a wait
  (`fund_staged_attempt`), read each of the payer's records once. A payment that
  waits for its funding stays held while a record it goes by is paused as
  divergent, until the user confirms the record (Paykit spec 6, 7.2, 8.3).
- `fund_staged_attempt` returns `Refusal::IdentityUnavailable` while the own
  identity document can't be confirmed, and the attempt goes on waiting.
  Before, it was written `failed`. `resume_payments` answers `Uncertain` for a
  repeat that the request's own records withhold.
- An automatic payment reads the payer's own records (the Allowance, the deny
  list, the request record and the block floor, or a Billing Period's two
  records) once, not four times, and makes no request to the payer's Dispatch
  between the start of the payment and the call of the payment method (Paykit
  spec 14, "Payment checks"). Only a block floor that isn't shown to be as new as
  the deny list's answer is read a second time. A block, a cancellation, a rejection, the end of
  an Allowance or a raise of the block floor that another own app writes after
  that read is too late for that payment. An automatic payment of a Billing
  Period to a payee that another own app has just blocked returns `Pending`, not
  `Blocked`, and `resume_payments` ends the attempt as `Failed`.
- An automatic payment under an Allowance no longer reads back what its own
  write just stored, so it reaches the payment method three requests sooner. If
  another own app ends the Allowance right after the attempt was written,
  nothing is paid, as before, but the call returns `Pending`, not a refusal, and
  `resume_payments` ends the attempt (Paykit spec 8.3, 14).
- A payment started by hand makes no request for the deny list between the
  journal write that starts it and the call of the payment method (Paykit spec
  8.1, 14). A copy of the list that turned 10 minutes old meanwhile is read
  again first, once. When that read fails, a one-time payment returns
  `Refusal::DispatchUnavailable` and its attempt stays open until
  `resume_payments` writes it `failed`.
- A payment under an Allowance reads the ledger in full once, before its
  reservation, also where earlier payments failed (Paykit spec 8.3, 14). A
  payment the method first called failed and later shows paid is learned at the
  next `resume_payments` or payment, no longer at the next `receive`; until then
  its request isn't paid again.
- The record and the proof of a payment without a request state the amount the
  payment method transfers, also where the payee's endpoint fixes another amount
  than the one entered and the user confirmed it. They stated the amount
  entered, so the payee couldn't confirm the payment (Paykit wire 4.10, 5.3).
- A payment from a Private Payment List that another of the user's apps used up
  or replaced meanwhile reads the list again when it is refused. The next try
  pays the next usable endpoint or the newer list, or asks for one, without a
  `receive` in between (Paykit spec 7.2).
- `pay_request`, `resume_payments`, `payments` and `requests` (`requests` and
  `recurringRequests` in the bindings) no longer verify the signatures of every
  earlier payment on each call. A damaged signature in the entry of a payment
  that is over now stops only what is done about that payment, and `payments`.
  In the entry of a payment still open it stops `requests` and
  `resume_payments` too, for every payment.
- `requests`, `allowances` and `resume_payments` read what they keep about stops
  and notices once per call, not once per record. `cancel_request` now returns a
  corrupt store that it meets while it finishes an earlier cancellation. The
  host guide says what a search of the store (`WalletStore.scan`) must cost.
- Checking and crediting a payment reads only the receipts of its settlement and
  of its record, not every payee record and receipt, so it takes about the same
  time after thousands of sales as after a few. The payment method's answer for
  a kept receipt is kept and not asked again, so the settlement ID of a known
  payment must never change (Paykit spec 8.1).
- A damaged receipt stops credits of its own settlement and record only, not
  every credit. The exception is a receipt whose settlement the payment method
  hasn't named yet: each credit reads all of those, so a damaged one stops every
  credit.
- Breaking: `Refusal::CreditHistoryLost`, its code `credit_history_lost` and
  `RefusalKind::CreditHistoryLost` are removed.
- A payer's list record keeps the used single-use endpoints of the newest list
  only, so it no longer grows with every payment to a contact and no longer
  stops taking payments to one (Paykit wire 4.13, 5.4).
- A Billing Period takes further details while its record has room for its
  proof and receipt, in place of at most eight, so a period whose prices all
  expired gets a new one (Paykit spec 8.2, wire 5.3). `MAX_PERIOD_DETAILS` is
  removed; `ActivityRecord::has_room_for_details` is new.
- Each endpoint handed to the payment method now says where it comes from
  (`source`: `Request`, `PeriodDetails`, `PrivatePaymentList` or `Public`) and
  what the payment is for (`paid_for`), so a Bitcoin method can leave out a
  public endpoint for a Payment Request. Accepting a subscription names a
  Billing Period. Breaking for code that builds `EndpointCandidate` or calls
  `PaymentEndpointCandidate::new`.

### Sending and contacts

- A contact whose Homeserver or Dispatch is slow or gone delays only what
  concerns that contact. Receiving, the messages of all other contacts and
  payments to them go on. A message from that contact is judged once their
  Homeserver answers (Dispatch spec 8.2). A restore's reconciliation answers
  `Later` until each sender whose message waits was asked once (Paykit spec 7.2,
  7.3).
- A preview, a payment, `payeePublicEndpoints` and `proposeAllowance` ask the
  payee's servers while the wallet is free, so a payee that can't be reached
  delays only the call for that payee. In Rust, a `PayeeTurn` given up while it
  still asks has paid nothing. In the bindings a stopped wait doesn't show how far
  the call came, and a cancelled Swift task doesn't stop it at all: read
  `payments` before paying again.
- Breaking: `flush` returns nothing. It returns once every message queued
  before the call was tried and every send under way has ended, with the look-ups
  that received messages wait for, unless those take more than 20 seconds. A
  payment's own look-up can go on after it. Call it once, not in a loop. It also tells the user's Dispatch how far the wallet
  has read, when a read had left that for later (Dispatch spec 8.2).
- Breaking for Rust hosts: `Paykit::send_apart`, `take_sendings`, `sending_to`,
  `send_step`, `Sending`, `SendStep` and `SendAsk` are removed. Use
  `Paykit::work_due`, `Paykit::peer_step` and `Paykit::messages_to_send`. A host
  that never asks for `work_due` sends nothing. `Paykit::flush` returns `()` and
  only notes what is owed. To keep the wallet free while a payee's servers are
  asked, run previews and payments through `Paykit::payee_turn` and make the
  requests of `Paykit::take_look_ups`.
- A payer uses a public payment endpoint only while the certificate in its app
  record makes the app current and hasn't expired. Before, a record could still
  be paid after its certificate's renewal had closed, or under an open renewal
  after its own certificate had expired (Dispatch wire 3.8).
- A payment of a request or a Billing Period reads the claim and the user's own
  `identity.json` at the same time, which saves one round before money can move.
  While the user's Homeserver doesn't answer, it is refused with
  `IdentityUnavailable` after one wait (Paykit spec 4, 14).
- `propose_allowance` answers `IdentityUnavailable` instead of `NotNow` when the
  payer can't be looked up.
- A wallet that joins, and one that was restored, lists its shared records once
  at its first start, not twice.
- Rust hosts: `Paykit::retry_delivery` asks for one queued message to be tried
  now, also one the flushes leave alone because the recipient didn't admit the
  sender. It notes the message, which goes with the host's next steps (Paykit
  spec 8.1, Dispatch spec 11). The wallet bindings don't have it.
- `lists_waiting_for_endpoints` names a contact after each confirmed payment to
  a single-use endpoint of its newest Private Payment List, however many that
  day. The limit of four new lists in 24 hours is gone. Without a confirmed
  payment, a counterparty's requests and proofs bring one newer list (Paykit
  spec 8.4). `Rail::verify` (`PaymentMethod.verify`) is also asked about
  payments without a request on endpoints where the method can't state who
  paid.
- A contact whose two newer lists didn't arrive, and who had paid an earlier
  one, no longer waits until a list is renewed for the next one (Paykit spec
  8.4, "Proofs kept for this").
- `withdraw_list_from` takes back the versions of a Private Payment List that
  are still queued, and sends no empty list to a contact when none ever left the
  app (Paykit spec 8.4, "Withdrawing a list").
- A list request naming an older version gets a newer one when the newest was
  given up without ever being accepted; before, it got no answer (Paykit spec
  8.4, "Answering a list request").
- Once the user has paid or accepted a request of a sender, that sender's
  earlier requests leave both counts of requests not yet accepted, so a shop the
  user pays is no longer held up by checkouts left unpaid (Paykit spec 8.1).
- Cancelling a subscription again, while the first cancellation still waits for
  its answer, no longer runs a `receive`, so it waits for nobody else's messages
  or servers (Paykit spec 8.2).

### Restore and provider loss

- After a provider loss, nothing is paid automatically from a Private Payment
  List from before the loss, and none of its single-use endpoints is paid, also
  not by hand. A reusable endpoint can still be paid by hand. The wallet asks
  the contact for a newer list and answers `waiting_for_list` meanwhile (Paykit
  spec 6, "A list from before a provider loss"; 8.4). A list that a removed app
  brought back answers that code too, no longer `held_from_automatic`.
- After the Dispatch dropped messages before the app read them, a later report
  with an earlier end no longer lowers the time up to which open requests are
  paid only by hand (Paykit spec 7.2).
- An attempt of another own wallet whose claim is gone no longer blocks a
  Payment Request or Billing Period in the preview. The list, the preview and
  the payment show it as `MayBePaid` with the same doubt, and once the user
  confirmed it, they go through (Paykit spec 7.1, 7.3, 8.1).
- After a provider loss, the wallet no longer stops with a rollback alarm where
  the new provider shows a claim free that the lost one is proved to have
  settled. The request stays paid (Paykit spec 7.2, "Kept proofs").
- A payee's receipt is stored on the payment when the claim it settles is no
  longer at the service after a provider loss. Before, it was refused until 30
  days after the payment's deadline (Paykit spec 7.3, Dispatch spec 12.6).
- Whether a claim was seen settled, and at which service, now decides the
  rollback alarm by itself: a free claim is no rollback where only a provider
  lost since showed it settled, and the request stays refused as already paid. A
  claim missing at the new service raises no alarm either (Paykit spec 7.2;
  Dispatch spec 6.3, 12.6).
- A reconciliation after a restore, a gap or a provider loss reads the claims of
  the payer's records together, up to 1,000 a request, instead of one request
  each. What it reports and writes is the same. The Dispatch service has to
  offer `GET /v1/{id}/claims` (Dispatch wire 7.4.8; Paykit spec 7.3).
- After a provider loss, only a stop, such as a cancellation or a rejection, is
  written over a record that an upload made divergent before the user has seen
  it. A payment to a single-use endpoint, an
  acceptance by hand or a credit is refused with `Refusal::Divergent`, and the
  record stays paused until the user confirms it (Paykit spec 6, "Divergent
  records").
- A payment to a Private Payment List that has changed answers
  `PaykitError::Conflict` with nothing sent. `confirm_divergent` answers
  `PaykitError::Conflict` or `Refusal::NotFound` for a confirmation that is out
  of date: read the divergent records again.

### Bindings

- Breaking: `beginEnrollment` takes the scopes that `prepareEnrollment` gets.
  `EnrollmentInfo.capabilities` replaces `EnrollmentInfo.appRecordPath`: pass it
  in the sign-in link, to `prepareEnrollment` and to `approveOwnEnrollment`.
  `prepareEnrollment` refuses a new request whose capabilities lack a folder of
  its scopes (`InvalidInput`, field `capabilities`) (Paykit spec 3.4).
- An app asks for its Paykit folders on the user's Homeserver when the user
  approves it, so that finished payments can move there later. Nothing is
  written in the folders yet. The user may decline one, and the app works
  without it (Paykit spec 6.1).
- Breaking: the scope `paykit_prune` is removed (Paykit spec 3.1).
- Breaking: a settlement mark carries the day of its credit, so marks take 23
  bytes and a bucket holds at most 8,500. A mark of a kind this version doesn't
  know is kept and counts as credited to another occurrence.
  `occurrenceKind` of a notice can be a number other than 1, 2 or 3 (Paykit
  wire 5.7).

### Spec and vectors

- Dispatch is pinned to its `main` at `395f2cd9d9fa62addb8c56f6039c95c64e8bd009`. The Dispatch service has
  to run that revision before apps of this build do (Dispatch #720).
- Stores and backups written by rc7 and rc8 are refused. Make new wallets and
  approve sellers' apps again. The signer's own records are unchanged. rc8
  can't open a wallet of this build.
- `leaveDispatch` answers `Pending`, not `Left`, where only this device's keys
  could be deleted although the app is still listed, as under an expired
  certificate or in a restored wallet that hasn't received yet (Dispatch #725).
  Keep the backup then.
- A wallet that goes on past a gap in the chain lists the records its other apps
  wrote meanwhile (Dispatch #729).
- Breaking for signer hosts: a signer hand-over is sealed to a one-time key that
  the app taking over makes and keeps outside its backup (Dispatch #743).
  Finish a hand-over from an earlier build, or call it off, before updating.
- A signer no longer renews a certificate written by a later version with
  `suite_keys`, and an unknown admission mode is read as `peer_list` (Dispatch
  #738).
- The Dispatch needs the read scope for every record write (Dispatch #740), and
  refuses JSON with reserved member names (Dispatch #762).
- Vectors regenerated: `identifiers.json`, `sealed.json` and `documents.json`.
- Specs: a Private Payment List from before a provider loss (Paykit spec 6,
  8.4).
- Specs, not in this build yet: a newly added contact is told that it may send
  (Paykit spec 9).
- Specs, not in this build yet: finished payments move to the user's Homeserver
  (Paykit spec 6.1, wire 5.11). This build only asks for the folders, dates
  settlement marks and drops the delete scope.

### Swaps

- New in the bindings: `swap_offers` reads what a swap provider offers, and `swap_quote` asks
  it for a quote over HTTPS and returns only one that passes the checks (swap spec Sections 3
  to 5). Nothing that existed changes.
- `swap_fail_payment` answers `swap_resolved` also for a `disputed` reverse swap that the user
  resolved and whose record shows its lockup, since the provider may have been paid.

## [0.2.0-rc8] - 2026-12-24

Eighth published build of Paykit v0.2, for integration work. It is not the launch build.

### Money rules

- After the payment method reports that a payment failed, or when no payment
  started, the same Private Payment List can be paid again at once, single-use
  endpoints included, for a Payment Request, a Billing Period and a payment
  without a request. The method is asked about the earlier attempt again first.
  The payee is asked for no newer list while the method still takes one of the
  list's endpoints, and the destination previews show the endpoint the retry
  pays. The list stays used up while the payment is open or in doubt, where only
  the user marked it failed, for an attempt of another own app, after a restore,
  and once the method shows the payment paid after all (Paykit spec 7.2, 8.4).
- `Paykit::cancel_request` (`cancelRequest` in the bindings) cancels a
  subscription also while one of its Billing Periods has an open or `unknown`
  attempt, and no longer answers `Refusal::PaymentInProgress` or
  `Refusal::MayBePaid` for one. A one-time Payment Request's cancellation is
  unchanged. No attempt planned before the cancellation applies after it. A
  payment already handed to the payment method goes on to its outcome, and its
  proof counts without reviving the subscription (Paykit spec 8.1, 8.2).
- A subscription's cancellation that gets no answer shows it as
  `RequestStatus::Cancelled` with no `stopped_by` and stops this app's payments
  of it. `receive` and `resume_payments` finish it, also when the app ended
  during the call or another own app's write made its first batch fail.
- An attempt is conditioned on the version of the request record its plan judged.
  A rejection or a cancellation that the app reads between the plan and the
  attempt now fails it with `PaykitError::Conflict` (Paykit spec 7.2 step 1).
- `PeriodView::may_be_paid` is set also while an attempt on the period is open,
  and stays set after a cancellation until the attempt's outcome.
- `Paykit::resolve_attempt` with `Resolution::Done` on a Billing Period reads the
  records again and retries when only they changed meanwhile, as a cancellation
  changes them.
- A block floor raise that a call makes on the way and that gets no answer is no
  longer named in that call's `PaykitError::kept_batch`: `Paykit::unblock` then
  answers `NotNowReason::FloorUnreadable`, and `Paykit::receive` goes on (Paykit
  wire 5.6).
- A one-time Payment Request the user pays by hand no longer reads its own
  request record three times on the way. The app judges the copy it holds, and
  the attempt applies only while that copy is the record's current version
  (Paykit spec 7.2, 14). A request rejected, cancelled or paid before the
  attempt is refused as `Rejected`, `Cancelled` or `AlreadyPaid`, where it
  answered a conflict before. A cancellation that another own app writes after
  the attempt is too late for that payment. After a provider loss the record is
  read as before.
- A Billing Period paid by hand reads its subscription record and its period
  record once each before the payment starts, not twice (Paykit spec 8.2, 14).
  When one of them can't be read, the attempt is written `failed` at once, and
  the user's next try pays instead of answering that a payment is in progress.
- A payee with many credited payments gets a credit faster: each earlier payee
  record and retained receipt is read and checked once per credit, not twice.

### Sending and contacts

- Breaking: `Paykit::receive` no longer delivers Private Payment Lists. It signs,
  records and queues each new version that is due, a renewal or an answer to a
  list request included, and `flush` sends it. Before, a receive looked up the
  `identity.json` of every contact with a queued list, one after the other, so a
  wallet with many contacts that can't be reached waited minutes in each receive.
  One case still sends from `receive`, for a Rust host without
  `Paykit::send_apart`: a list that the contact had accepted and asks for again,
  at most once an hour for each contact.
- Breaking: `Paykit::flush` and `NativeWallet::flush` return a `bool`: `true`
  while the pass over the queue has messages left that it hasn't tried. A call
  tries at most four, those never tried first. Call it again while it returns
  `true`; that ends after one pass, also with messages still queued. Swap
  requests go with the call that ends the pass.
- Breaking: in the wallet bindings, `publishListTo`, `withdrawListFrom` and
  `sendListAgain` queue the list or withdrawal and return, without a try to
  deliver it. Call `flush` after them until it returns `false`, also before the
  wallet closes at a sign-out. In Rust, `Paykit::queue_list` does the same, and
  `publish_list_to`, `withdraw_list_from` and `send_list_again` still try at
  once.
- Wallet bindings: a contact that can't be reached holds up neither other calls
  nor messages to others. A call that sends, such as a payment with its proof,
  queues its message and answers, and the wallet sends to each contact on its
  own. Only the calls that answer with the delivery of their one message wait
  for it (`sendRequest`, `proposeAllowance`, `proposeExecutableAllowance`,
  `sendPeriodDetails`, `acceptSubscription`,
  `acceptSubscriptionUnderAllowance`). `flush` waits for the sends under way
  before it returns `false`: call it until then before the app goes to the
  background. `shutdown` ends those sends, and what they would have sent stays
  queued. A Rust host gets the same with `Paykit::send_apart`,
  `Paykit::take_sendings` and `Paykit::send_step`.
- Breaking: `resume_payments`, `reconcile` and `finish_reconcile`
  (`finishReconciliation` in the wallet bindings) no longer try the messages
  queued before them, so no contact that can't be reached delays them. Call
  `flush` after them. In the bindings, the acceptances and proofs of the payments
  they finish go right after the call, with no `flush`. The re-send requests of a
  restore go with the next `receive`. For a Rust host without
  `Paykit::send_apart`, the proof of a payment whose outcome only a later resume
  could write waits for the next `flush`.
- A receive that finds nothing new and has nothing due makes the same number of
  store calls whatever the number of contacts with a delivered Private Payment
  List and the length of the history (Paykit spec 14). It visits only the lists
  something is or may be due for: changed or withdrawn, not known to have
  arrived, asked for again, or in the second half of their lifetime (Paykit
  spec 8.4).
- `Paykit::publish_list_to` with the list a contact is already known to have
  received no longer looks for a queued message to deliver. A repeat that the
  contact is owed is still sent at once.
- A message whose recipient hasn't added this identity yet is tried in every pass
  over the queue for the first 5 minutes after the first refusal, then once after
  each load and otherwise once an hour, or in the next pass once that contact
  writes, its Dispatch accepts another message, or the app's certificate is
  renewed. Before, every pass tried it. A pass that leaves it out makes no
  request and no store write for it.
- `MessageDelivery::Queued::tries` may leave out tries that found the recipient
  still out of reach.
- `Paykit::sending_to` answers `None` once the contact's `Sending` was dropped,
  until a next message to the contact or `flush` brings another.
- `dispatch_quota_full` names the limits `kept_peers` and `reply_peers`, as the
  Dispatch does. The bindings knew the earlier names `contacts` and
  `conversations`, so a full list came as `dispatch_quota_exceeded` without one.
- An app reads another app's certificate by the scopes the use in question names,
  and nothing else (Paykit spec 3.1, 3.2; wire 3.1). A certificate that a later
  version issues, with a scope or a permission this version doesn't know, no
  longer stops its messages, records, grants or payment destinations. An app
  still refuses its own certificate when a required scope or a permission its
  scopes need is missing, and now takes one with more. What a signer issues, and
  what a wallet takes at enrollment, stay exact.
- A message for a payment or Allowance record that is held as deleted is now held
  and given up after its window with a `MessageGivenUp` notice, where it was
  dropped without one (Paykit spec 6).

### Restore and provider loss

- `NativeWallet::account_loss` (`accountLoss` in the bindings) tells whether the
  identity's account has to start again: its Dispatch said that the data stays
  lost, or the wallet stopped over data that contradicts its own. It sends no
  request, and an outage is never a loss.
- `WalletHost::start_account_again` starts the account again on the user's tap,
  from whatever the device holds, a new phone included. Called again after a
  failure, it finishes the same start. With the saved signer ID, while another
  installation signs, it changes nothing and answers `NotSigner`. With no signer
  ID, for a lost phone, this device signs from then on. With no loss, the call
  asks the Dispatch, and starts only on a signed answer that the account is gone
  or went back to an earlier version.
- `restore_own_signer` and `take_over_signing` answer `RetryLater`, not
  `ApprovalRefused`, where the Dispatch answers with an `identity.json` that the
  identity key didn't sign.
- An Allowance goes on after a provider loss, once its user confirms what it has
  spent (Paykit spec 8.3). `AllowanceView::resume_needed` is set,
  `Paykit::allowance_resume` offers the figures from the executor's own state,
  and `Paykit::confirm_allowance_resume` writes its grant and ledger again. New
  requests are then paid automatically within the limits; requests from before
  the loss stay by hand. A resume is offered only where the executor still holds
  its own state from before the loss and its payment method keeps lasting
  lookups. Where none is offered, the user ends the Allowance and sets up a new
  one.
- Breaking: `HeldForUserReason::AllowanceNotResumed` is removed, with
  `HeldForUserKind::AllowanceNotResumed` and the code `allowance_not_resumed` in
  the bindings. After a provider loss a payment and the executor's grant answer
  `AllowanceNotResumedAfterRestore` (`allowance_not_resumed_after_restore`).
  `confirm_allowance_executor` no longer writes a grant again after a loss;
  `confirm_allowance_resume` does.
- A subscription from before a provider loss goes on after one payment by hand
  (Paykit spec 7.3). `Paykit::pay_period` refuses a Billing Period of it with
  `Refusal::MayBePaid` and the doubt to show (`may_be_paid` in the bindings,
  where it was `may_be_paid_reconcile`), and pays it once the host passes the
  doubt back. The first period paid that way confirms the subscription: periods
  that start after the loss's window are from then on paid as any other,
  automatically too. A period that started earlier shows the warning each time
  and is never paid automatically. A payment made while the history isn't known
  to be continuous pays its period and confirms nothing. The warning must also
  say that the subscription may have been cancelled, that later payments may
  have been made in advance, and that paying goes on with the subscription.
- When the Dispatch's answer to a record's read says nothing of the record now, a
  payment or an answer to a Payment Request or Billing Period is refused as
  `DispatchUnavailable` (`dispatch_unavailable`): try again later. It was a
  conflict, or `HeldForUserReason::RecordUnreadable`, which asks for the user.
- A Private Payment List a wallet held before a provider loss can be paid from
  again after it (Paykit spec 8.4). Before, every payment from that list ended in
  `Conflict` until the payee sent a new one. A list that another own app has used
  since still ends in `Conflict`, and is read again for the next try.
- After a provider loss, an automatic payment takes no destination from a Private
  Payment List whose record an own app removed since brought to the new service
  with nothing to date it: it is refused with
  `HeldForUserReason::HeldFromAutomatic`, and an automatic handoff isn't repeated
  either. The user can still pay by hand, and the payee's next list ends it
  (Dispatch spec 10.3, 12.2).
- After a second provider loss a payee credits payments again, also those whose
  settlement mark goes into a bucket from before the first loss (Paykit spec 6,
  8.1). Before, every try ended in `Conflict` and those payers got no receipt.
- An app restored from a backup tells its host that a receipt was possibly
  delivered also when the record came from a recovery upload (Paykit spec 7.2).
- The list of requests now agrees with the preview and the payment, before and
  after a restore (Paykit spec 7.1, 7.2). A Payment Request or Billing Period
  this app paid is `Paid` from the first read after a restore, also while its
  record doesn't show the payment yet. An own attempt that failed after the
  payment method had shown it running is `MayBePaid`, until the method's history
  shows it failed: then the request is `Open` again and can be paid without a
  question, also after a restore.
- A subscription shows every Billing Period this app paid or may have paid, also
  one whose record it can't read once a later period was attempted (Paykit spec
  8.2).
- A payment this app finished with the method's proof stays `Paid` and is never
  made again, also when neither its claim nor its record shows it any more, as
  after a provider loss (Paykit spec 7.1).
- A claim last seen before a provider loss and missing at the new service raises
  no rollback alarm any more, and neither does one deleted while the app was
  closed (Paykit spec 7.2; Dispatch spec 6.3, 12.6).
- A restore of the signer with the identity key alone keeps every app whose
  certificate the service still shows, the wallet's own included. `cutOff` names
  only the others (Dispatch spec 12.8; Dispatch wire 3.13).
- Breaking: `leave_dispatch` answers `LeaveOutcome::TakenOver` when another copy
  of the app took over on another device. It answered `Left` before. Only this
  device's keys and state are deleted, and the backup kept for the App ID is the
  other device's: the host keeps it (Dispatch spec 3.6, 12.3). A host that
  matches on `LeaveOutcome` exhaustively needs the new case.

### Bindings

- `appId()` and `identity()` answer at once, also while another call of the
  wallet runs. They still answer after `shutdown()` and `leaveDispatch()`, where
  they returned `Closed` before.
- The signer gives a selling label, `paykit_request:<label>`, to one connected
  app of the identity at a time (Paykit spec 3.1). `WalletHost.reviewApp` and
  `ReviewedApp.approve` refuse another app's request for it with the new code
  `label_taken` (`Permanent`), and so does `approveOwnEnrollment`. An approval
  still waiting when another app gets the label ends as `Dropped`.
  `WalletFailure.takenLabel()` gives the label and the App ID of the app that
  holds it. The app that holds a label renews with it as before, and several apps
  may hold plain `paykit_request`. A Rust host that uses the Dispatch signer
  itself gets `Refusal::ScopeTaken`.
- A Billing Period's view tells when this app is paying the period itself:
  `PeriodView::being_paid_here` (`beingPaidHere` in the bindings), as
  `RequestStatus::BeingPaidHere` does for a one-time Payment Request. Show a
  payment in progress then, not a doubt. `may_be_paid` keeps its meaning and is
  set then too.
- The wallet bindings read one Payment Request by its ID: `request` returns the
  `OneTimeRequest` and `recurringRequest` the `RecurringRequest` that the lists
  give for it. Each fails with `not_found` for the other kind and for a request
  the wallet can't show.
- `Paykit::request` reads a one-time Payment Request without opening the wallet's
  other request records, so it costs the same in a long history. A recurring one
  still reads them, to find its Billing Periods.
- An error code of the Dispatch that this version doesn't know is read by its
  status (Dispatch wire 7.6). The wallet bindings answer `dispatch_unknown_wait`
  (`RetryLater`) or `dispatch_unknown_refusal` (`OutcomeUnknown`), with the code
  in `serviceCode()`.
- A send, a payment and `receive` no longer read more of the store as the number
  of sent messages grows.
- Breaking: the record events `RecordJobDropped` and `RecordJobStopped` are
  removed from the bindings. No Paykit message ever raised them.
- Breaking: `paykit_lib::scopes::check_certificate` is now
  `check_own_certificate`, for the app whose certificate it is.
  `verify_certificate` runs the Dispatch's checks only, so its only error is
  `Error::Dispatch`; ask for the scope the use names after it. A verifier of a
  signed statement needs no Paykit check of the certificate beside its scope.

### Spec and vectors

- Dispatch is pinned to its `main` at `b129688`.
- Specs: sizes and wording corrections, and the paragraph on stopped record jobs
  is removed. No rule, vector or wire byte changes.
- Vectors: `documents.json` has `certificate_checks` where it had
  `certificate_rejections`, and `messages.json` one more refused sender.
- Specs, not in this build yet: while a message of a payee waits to be judged,
  no automatic payment goes to them and their recurring request isn't accepted
  automatically (Paykit spec 8.1).
- Specs, not in this build yet: a payee none of whose apps answers list requests
  is said to send no lists, a list that no contact can have received is withdrawn
  without sending an empty one, and a contact whose newest list was given up gets
  a newer one (Paykit spec 8.4).
- Specs, not in this build yet: a payee looks a settlement up among the receipts
  it keeps before a credit (Paykit spec 8.1 step 4).
- Specs, not in this build yet: a payment that the payee's method confirms always
  brings the next list, a newer list drops the marks of the older ones, and a
  Billing Period takes further details while its record has room (Paykit spec
  8.2, 8.4). This build ignores a list record written without the older marks and
  refuses a period record with more than eight details, so the apps of one
  identity, and a payee and its payers, should move to a build with these rules
  together.

### Swaps

- A swap record whose copies conflict after a provider loss no longer blocks its swap: any
  `swap_write_record` that goes through settles the copies and marks the record `disputed`,
  and only evidence of payment, the lockup's confirmed spend or the user's word then ends it
  (swap spec Section 6). The code `swap_copies_conflict` is gone.
- The host guide says how a new wallet rebuilds the open swaps of a removed one after a
  provider loss, so it can claim or refund them.
- `swap_payment_outcome` answers failed once a claim that doesn't pay the payee is confirmed,
  also where the user didn't resolve the swap, or the record lost its contract.
- `swap_fail_payment` no longer ends the payment of a `disputed` swap at its funding deadline:
  it waits until the user resolves the swap, as `swap_payment_outcome` already did.

## [0.2.0-rc7] - 2026-12-23

Seventh published build of Paykit v0.2, for integration work. It is not the launch build.

- Who paid is decided first for every kept proof of a payment without a request
  (Paykit spec 8.4). Once the payment method states that its sender didn't pay, or no
  longer declares that it can state it, the wallet keeps nothing of the proof at its
  next receive, with no notice, also while another opening is pending, its sender is
  blocked, or its record is divergent or doesn't read. A proof kept over a divergent
  record that is gone and confirmed becomes an ordinary waiting proof, and holds up no
  other payer's.
- `Paykit::confirm_payment` (`confirm_payment` in the bindings) no longer refuses a
  payment without a request with `Refusal::Divergent`. It returns `None` while a record
  of the same payer that was divergent still holds a credit, and is never credited by
  hand (Paykit spec 8.1).
- The version of Paykit's local state is 8. State or a backup of an earlier release
  candidate is refused.
- A removal of the app stays known when the store fails to keep the
  `identity.json` that shows it, and the next refused call stores it.
  `Paykit::recovery_members` answers `Refusal::AppRemoved` when its own read
  finds the removal.
- `Paykit::verify_payment` and `Paykit::confirm_payment` answer
  `Refusal::DispatchUnavailable` (`dispatch_unavailable`, `RetryLater`) while
  the settlement's bucket can't be read for now, instead of
  `Refusal::MaybeCredited` with a `CreditNeedsUser` notice. Nothing is credited
  then, whatever the user confirmed, and the same call credits the payment once
  the Dispatch answers (Paykit spec 8.1 step 4).
- `Paykit::confirm_payment_with` refuses a settlement whose mark the app first
  reads in a divergent bucket, also with `with_maybe_credited_confirmed`:
  before, that call could credit it a second time (Paykit spec 8.1 step 4).
- Wallet bindings: `shutdown()` beside `leaveDispatch` or another `shutdown()`
  returns once the store is released, and a `feedWait` that ends at the moment
  of the sign-out answers `Closed`.
- Wallet bindings: a late "paid" of the host's `pay` stays in memory until its
  proof is in the journal, also without `paykit_pay`, while the wallet waits
  for its keys, and for a payment a restore lost, which the next `reconcile`
  records. It is lost if the process ends first, and `leaveDispatch` drops it.
- `Paykit::reconcile` sends the proof of an own payment marked failed that the
  journal lacks, once the method's own answer says it was paid (Paykit spec
  7.1).
- `Paykit::resume_payments` takes a method's own late "paid" for a finished
  payment without a proof also after it stopped asking the method's history.
- `Paykit::allowances` and `Paykit::allowance` ignore a record under another
  policy that waits for its scope key (Paykit spec 6).
- `Paykit::lists_waiting_for_endpoints` names an undelivered list also when the
  one before it arrived more than 60 days ago, and a single-use list whose
  proof was stored and then opened no record (Paykit spec 8.4).
- Host guide, "When the user signs out": how a host keeps the app for a
  sign-out that the user can undo.
- Breaking: a restore asks nothing about receive keys registered since the
  backup. The restored copy takes them as its own, and the other copy of the app
  pauses (Dispatch spec 3.6, 12.4). `Paykit::confirm_restored_registrations`,
  `Paykit::refuse_restored_registrations`, `AccountEvent::RestoreQuestion` and
  `DispatchAlarm::Compromise` are removed.
- `AppEvent::AlarmEnded` says that a later generation ended an alarm, and
  `AppEvent::RegisteredElsewhere` that another copy of the app took over. Both
  stay among the unacknowledged events until the host acknowledges them.
- A claim the lost service signed a settled proof of raises no alarm when the
  next service shows it free. Its request stays refused as already paid. Without
  such a proof, or once the app saw the claim settled at the next service too,
  the alarm is raised as before.
- Breaking: `buildOnHeldRecord` and the codes `own_record_held` and
  `record_report_outdated` are removed. An edit of the app's record waits with
  `record_read_owed`, or with the new `record_renewal_refused` while the app
  refuses the renewed certificate the record is under; both are `RetryLater`.
- `Paykit::restore` of the backup its store was already restored from opens the
  wallet as `Paykit::load` does.
- Wallet bindings: the first `backup()` after a load reads the Dispatch once,
  and answers `RetryLater` offline.
- Breaking: `WalletHost::restore_own_signer` and `take_over_signing` return
  `LocalSigner` instead of the bare signer ID, which is its `signer_id`.
  `cut_off` names the apps that have to connect again, and `records_replaced`
  says whether this device's signer records were replaced. Both calls also go
  on with the identity key alone where the signer's backup is missing, damaged
  or old (Dispatch spec 12.8). A restore over records that are missing, damaged
  or behind gives a new signer ID each time, so of two copies of one
  installation the one restored last signs, and the other one answers
  `NotSigner`. `ResumedAppApprovals.signer_id` returns the present ID at each
  start. A restore that went through never fails because its note of replaced
  records couldn't be cleared: at worst a later restore says `records_replaced`
  once more.
- `WalletHost::approve_own_enrollment` sets the identity up anew over records
  of a first set-up that no longer read.
- Signer records on the device that no longer read or verify answer
  `WalletError::SignerRestoreRequired`, before `Storage`. The wallet repairs
  them by itself with `restore_own_signer`.
- `WalletError::UpdateRequired` is new: a newer version of the signer wrote this
  device's signer records, the signer's backup or `identity.json`, and the user
  has to update the app.
- `Paykit::paused` (`paused()` in the bindings) tells whether another copy of
  the app took over. Every call that would pay, send, read or back up is then
  refused with the code `paused` (`Recovery`), and nothing the wallet holds is
  lost. Only a restore on that device, which the user starts, takes it back.
- Breaking: no confirmation ends a reconciliation any more. Call
  `finishReconciliation`, and `finishSwapReconciliation` in a wallet that runs
  `swap`, after each `receive` until each answers `Done`.
  `endConfirmedReconciliation`, `endSwapReconciliation`,
  `ReconciliationFinish.NeedsUser`, `ReconciliationNeeds`,
  `ReconciliationCause`, `WalletRestoreState.registrations`,
  `RestoreQuestionOpen` and `ListingRetryKind.EndReconcile` are gone, and in the
  SDK `Paykit::end_reconcile`, `Paykit::prepare_end_reconcile` and
  `Paykit::end_reconcile_every_protocol`.
- A record sealed under a scope key the app doesn't hold stops only what it
  holds: a payment of that request is refused with `value_awaits_key`, and all
  others go on.
- `leaveDispatch` on a wallet another copy took over from ends on that device
  alone and answers `Left`. So does one under an expired certificate.
- `Paykit::restore_from_store` and `Paykit::restore_from_store_with_protocols`
  open the store of a server whose older database was put back.

## [0.2.0-rc6] - 2026-12-23

Sixth published build of Paykit v0.2, for integration work. It is not the launch build.

- An enrollment can ask for further Homeserver paths beside the app's own
  record, such as the user's public profile, in one approval (Dispatch spec
  3.4). They go into the `capabilities` of `prepare_enrollment`, as `path:rw`
  or `path:r`. `AppReviewView::grant_paths` lists them for the user of a
  reviewed app, each a `GrantPathView` with its `PathAccessKind`. The host
  guide has examples, and says how to read what was granted.
- `NativeWallet::leave_dispatch` takes the wallet's app off the Dispatch when
  the user signs out (Dispatch spec 12.3). It answers `LeaveOutcome::Left` or
  `Pending` within the limit it is given, 5 seconds at most. After any answer
  the wallet is closed and its store released: the host calls it once and then
  deletes the wallet's store, whatever it answered. After
  `Pending` the app may stay listed until the user removes it.
- Dispatch is pinned to its `main` at `d28009d`. The window after a provider
  loss, in which an attempt may still have been authorized at the lost service,
  is 35 minutes from the declaration for every app (Paykit spec 7.3; Dispatch
  spec 12.6). It was 6 minutes plus an offset each app measured. So
  `uncertain_until_ms` of a provider loss is 35 minutes after the declaration,
  and a one-time request created up to 45 minutes after it is never paid
  automatically. The approval link is less than half as long, and a link that
  an earlier build made isn't read: update the wallet and the app that shows
  the link together.
- Specs: a USDT proof for an amount of 0 is refused, and a payer's app never pays 0
  (`specs/usdt-payment-proofs.md`). Without a payload, the payee's method accepts only
  an address its own app offered. The document says what a payer can still prove at an
  address that was in use before, and that an app takes a request as paid once Paykit
  has credited it.
- Specs: an LNURL pays a request or a Billing Period only if the request, its period
  details or the payer's list gave it, and the invoice was issued for that LNURL
  (`specs/bitcoin-payment-proofs.md`). A public LNURL credits no request, since a node
  that forwards the payment learns its preimage first. The document also defines the
  payloads of BOLT11 invoices and LNURLs.
- Specs: while an app or system of the payee counts USDT transfers to an address outside
  Paykit v0.2, such as for its own checkout, v0.2 payers get a different address.
  Afterwards the payee's apps refuse the transfers counted there
  (`specs/usdt-payment-proofs.md`).
- A wallet whose app the identity's signer removed says so with one answer,
  `Refusal::AppRemoved` (bindings `RefusalKind::AppRemoved`, code `app_removed`,
  case `NeedsUser`). `receive` gives it from the first read that finds the
  removal in the identity's published `identity.json`, and so does every other
  call that needs the approval, before it signs, sends or queues anything, also
  after a restart and with no network. Calls that only read what the wallet
  holds still answer. Breaking: such a wallet answered with
  `dispatch_not_current`, a report with `stopped` set or `gone`, and `feed_wait`
  with `ReadLater`. Those stay for a Dispatch that refuses the app without that
  proof, and never mean a removal. `Paykit::app_removed`,
  `Paykit::refuse_removed` and `Paykit::confirm_removed` are new. The
  payment calls of the bindings give it inside their `PaymentResult`, like every
  other refusal of a payment. When the
  session is refused for a path under `/pub/`, a host's `WalletHomeserver::get`
  has to read it publicly, the user's own identity included: a session revoked
  with the app would hide the removal. The host guide's section
  "After the signer removed this app" has the way back.
- `Paykit::period_destination_preview` also answers for a subscription not accepted
  yet (Paykit spec 8.1), so that one approval of the user accepts it and pays the
  period: call `accept_subscription`, then `pay_period` naming what was shown. It is
  refused where accepting would be. It leaves out what needs a rate from period
  details, which arrive only after the acceptance, and is refused with
  `Refusal::NotSubscribed` when nothing else is left or the period's destination
  comes from them. Paying still needs the recorded acceptance.
- `swap_payment_outcome` is new: a payment method that funds a swap answers from the
  swap's record whether the payment completed. It says paid only on payment evidence,
  failed only on proof that nothing was funded or that nothing can pay the payee any
  more, and otherwise pending or not known now.
- Breaking: `swap_records` returns `SwapRecords` instead of a list. It tells whether it
  lists every record, and `unrecorded_attempts` names the attempts with a commit that no
  record names. `SwapRecordRead` has `service_time_ms`.
- `swap_write_record` takes the first contract of a lost record only with
  `recovered: true`, and `swap_commit` refuses a second commit for an attempt whose
  commit was already made. A swap record of another version answers `NeedsUser`.
- `swap_write_record`, `swap_fund_payment` and `swap_fail_payment` answer `NeedsUser`
  with the code `swap_copies_conflict` for a swap record whose conflicting copies no
  write settles. They answered `RetryLater`, so a host retried for good.
- Specs: a payer's app may show a subscription's first payment before the user accepts
  the subscription, so that one approval accepts it and pays the period (Paykit spec
  8.1).
- Breaking: `Paykit::payee_activity` and `Paykit::requests` return an
  `ActivityList`: the `entries`, and `left_out`, how many records the app holds
  and can't open or bind, from the same read. `payee_activity_left_out` is
  removed. In the bindings `payee_activity`, `requests` and
  `recurring_requests` return `PayeeActivityList`, `OneTimeRequestList` and
  `RecurringRequestList`.
- `stopped_by` (`StoppedBy::Payer` or `Payee`) on `RequestView` and
  `PayeeActivity`, and on `OneTimeRequest`, `RecurringRequest` and
  `PayeeRequest` in the bindings, says which side rejected or cancelled a
  request. It is absent where the record doesn't say.
- Declining a request or an Allowance that an own app accepted is refused with
  `Refusal::AlreadyAccepted` (code `already_accepted`), no longer `Usage`.
- Breaking: the code `client_not_now` is now `RetryLater`, a wait the same call
  passes later. What someone has to act on has its own code:
  `push_not_registered`, `record_report_outdated`, `device_clock_off`,
  `backup_outdated`, `own_record_held` (a change of the app's own record),
  `swap_quote_used`, `swap_not_fundable`, `swap_resolved` and
  `swap_record_unreadable`, and otherwise `dispatch_client_hold` and
  `scope_missing`. `PaykitError::is_wait` follows; `resume_payments` still
  returns the client's `NotNow`.
- `send_request` fails with `PaykitError::MaybeSent` (`OutcomeUnknown`, code
  `maybe_sent`) when the store fails and can't say whether the request is
  recorded, so it may still go out. After
  any other error no request exists and none goes out (host guide, "Selling
  with a request"). A request that is queued is reported `Queued` also when the
  store can't say how far its delivery got.
- A rejection, a cancellation, a receipt, a re-send request, a private list or
  its withdrawal, and a repeated Allowance answer that is recorded and queued is
  no failure of its call when the first try to deliver it fails.
- The bindings' `restore` refuses a backup that doesn't verify, doesn't read or
  is of another version with the code `backup_unusable` (`NeedsUser`), no longer
  `invalid_data`.
- Breaking: the amount `select_endpoints` gets is named `requested_amount`
  (Swift and Kotlin `requestedAmount`): what the payee asked for, in its own
  asset, not what an endpoint gets. `SelectedEndpoints.failures` is now
  `undecided`, of `UndecidedEndpoint` (was `EndpointFailure`): the candidates
  the method can't judge now. One it doesn't pay is in neither list. In Rust,
  `EndpointSelection::errors`, `CandidateError` and `with_error` are now
  `undecided`, `UndecidedCandidate` and `with_undecided`.
- A payment that names a destination a preview showed is refused with
  `HeldForUserReason::DestinationChanged` (code `destination_changed`) also
  when the payment method now pays nothing the payee offers, no longer with
  `Refusal::UnsupportedEndpoint`.
- Breaking: `allowances` returns the Allowances in `entries` and, in `left_out`,
  how many records and pending proposals it couldn't read or verify
  (`AllowanceList` in the bindings, `ActivityList<AllowanceView>` in Rust). One
  that can't be read no longer makes the whole list fail. While one waits for
  its scope key, the call is refused with `NotNow` (`ValueAwaitsKey`).
- `lists_waiting_for_endpoints` names a counterparty that no list reaches as
  `NotDelivered` for the first list only, no longer for each one, so it can't
  use up the wallet's addresses. It comes back later as `Requested` or
  `Expiring`.
- A single-use list whose payment proof could only be written later is named
  `Used`, so the wallet is asked for the next set.
- A backup restored more than 30 days after a cancellation that was never sent
  raises no notice that it may have been delivered.
- The preview of a subscription's payment before its acceptance answers
  `NotSubscribed` or `UnsupportedEndpoint` whatever the order of the endpoints,
  and uses no period details held before the acceptance.

## [0.2.0-rc5] - 2026-12-22

Fifth published build of Paykit v0.2, for integration work. It is not the launch build.

- Paykit's local state is at schema version 7, and the Dispatch client's own at
  3, whose records are now indexed by collection. A store or backup of another
  version, such as one release candidate 4 wrote, is refused at every way in, as
  before. Discard such a store and start from an empty one; the host guide's
  section on stores and backups of another version has the details.
- A request made after a restore isn't held for it any more (Paykit spec 7.2,
  "What a restore loses"). After a restore that isn't clean, the hold reaches up
  to the service time verified at the restore's first completed read: the
  requests accepted by then stay held whatever their date, and so does one that
  comes later but was created less than 5 minutes after that time. One created
  at least 5 minutes after it shows no `RequestView::held` and is paid by hand
  without the confirmation. It is paid or accepted automatically only if the
  inbox accepted it within 5 minutes of its `created_at`. Any other may be an
  old request dated ahead and sent again: it shows `RequestView::manual_only`,
  and an automatic payment or acceptance of it is refused with
  `Refusal::NotAutomatic`. That now applies after a `missed` item too.
- The bound of a hold is set only from a feed page of the service the own
  `identity.json` names, read again for it. While that can't be read, or names
  another service, every open request stays held. A feed gap with an unknown end
  takes its bound the same way.
- A wallet can pay a Paykit payment with a swap through the bindings.
  `swap_open_payment` opens the attempt before the commit and returns what the
  swap's record names. `swap_fund_payment` reads the record from the Dispatch,
  writes the funding evidence before its deadline and only then calls the
  payment method; past the deadline it records `unfunded` and pays nothing.
  `swap_fail_payment` ends the attempt only on proof that the swap wasn't and
  can't be funded, and answers `RetryLater` until then (Swap spec 5, 6, 11;
  Paykit spec 7.2). The new types are `SwapPayment`, `SwapOpening`,
  `SwapAttempt`, `SwapLockup` and `SwapFunding`. `PaymentEntry.commit_pending`
  says that the attempt waits for its swap's contract and nothing was paid yet. See "Paying with a
  swap" in the host guide. Payments under an Allowance can't be funded this way
  yet.
- **Breaking:** `swap_write_record` sets the deadlines itself and no longer
  takes `fence_end_ms`. `swap_commit` refuses a record that names an attempt not
  opened for its quote, or that leaves out the attempt's `claim_key`. Waits of
  `swap_write_record` and `swap_read_record` that end by themselves are
  `RetryLater`, no longer `NeedsUser`.
- `PaymentView::never_started` and `StagedAttempt::paid` are new in the SDK.
- `Paykit::blocked_counterparties` (`blocked_counterparties` in the bindings)
  lists the identities the user has blocked, sorted, from the app's own copy of
  the deny list, with no network request. It holds those for which
  `Paykit::counterparty_blocked` answers `true`: this app's own blocks and
  unblocks count at once, and another app's once a `receive` reads the list
  again. For a fresh answer use `allow_list`.
- Payment methods are handed the payer's and the payee's identity (Paykit spec
  7.2). `RailPayment` and `ProofCheck` gain `payer` and `payee`, and so do the
  bindings' `MethodPayment` and `MethodProof`, as 32 bytes each. For a payment,
  the payer is the app's own identity and the payee comes from the attempt's
  journal entry, so a resumed or repeated call names the same one. For a proof,
  the payer is the verified sender of the proof message, never an identity the
  proof states. A method can use both to bind a signed proof to one payer and one
  payee.
- The payee's method is told what a payment is for (Paykit spec 7.2). `ProofCheck`
  and the bindings' `MethodProof` gain `paid_for`, a new `PaidFor`: `Request`,
  `BillingPeriod` or `Unrequested`, as the proof message says.
- Breaking: a payment method says for each endpoint whether it can state who
  paid there (Paykit spec 7.2, 8.4, "Who paid"). `RailDeclaration::states_payer`
  and `with_states_payer`, one answer for all endpoints, are gone. A Rust `Rail`
  implements `Rail::states_payer(endpoint_id)` instead, `false` by default.
  `Rail::paid_by` answers "not now" by default instead of `false`, so a rail that
  states the payer of an endpoint without implementing it drops no proof. A rail
  that wraps another passes both on.
  Through the bindings a method can state who paid now: `EndpointSupport` gains
  the required `states_payer`, and every host implements
  `PaymentMethod::paid_by(proof, sender)`, asked once `verify` has confirmed a
  payment without a request to an endpoint declared so. `true` lets the wallet
  credit it, `false` drops the proof for good, and a failure or an answer after
  10 seconds means not now, so the proof waits. A host whose method can't state
  who paid declares `false` everywhere and is never asked.
- The Dispatch crates are pinned at `b1d14c5`. Two things change for a host that
  holds the identity key. `WalletHost::approve_own_enrollment` goes on by itself
  with a first enrollment that failed on an answer the signer couldn't check,
  such as a proxy's error page, on a refusal by the service, or because its
  request expired: each call sends it once and returns the service's own failure
  while that lasts. Before, every later call answered `EnrollmentConflict`. And
  where another installation finished the identity's first enrollment before this
  one, the call now returns `SignerRestoreRequired`, as for any identity that is
  set up already, so `take_over_signing` goes on from there; `review_app`,
  `apps` and `revoke_app` answer `NotSigner` there.
- The events `ListsUnverified` and `ListsDiffer` are for the log only: the host
  records their counts, acknowledges them and asks the user nothing. Kept peers
  they count stay in place until the user removes them.
- A wallet that is its identity's signer can approve the app it reviewed:
  `ReviewedApp::approve` in the bindings lists the app, delivers its approval
  over the link's relay and has the host's `GrantApprover` make the Homeserver
  grant, at most once for each approval. `WalletHost::resume_app_approvals`
  finishes what was interrupted, within the approval's hour, and does the
  signer's periodic work, such as renewing the apps' certificates: call it at
  every start of the app. One review is one yes of the user: a second
  `ReviewedApp::approve` of it is refused as `InvalidInput` with the field
  `review`. While the signer holds an alarm, `WalletHost::review_app` and
  `ReviewedApp::approve` answer `Recovery` with the code `stopped`.
- `WalletHost::review_app` refuses a sign-in link whose relay isn't public HTTPS,
  as `InvalidInput` with the field `sign-in link relay`. The calls that take the
  identity secret now wait up to 5 seconds for each other instead of failing at
  once.
- A payment request its payee cancelled while it still waited to be delivered,
  such as one to a payer who hadn't admitted the payee yet, no longer goes
  once it can. It was delivered ahead of its cancellation, and could look
  payable, or be paid under an Allowance, until that came. The app that owes
  the request gives it up, with its period details, when it or another own
  app cancels it, also while the batch that queues it is still unanswered
  (Paykit spec 8.1, "Cancelled before delivery"). When no try of the request
  can have reached the payer's Dispatch, its cancellation isn't sent either:
  `Paykit::cancel_sent_request` still returns its message ID, and
  `Paykit::message_delivery` answers `None` for it. The host is told nothing
  of these deliveries: receive reports leave them out, and so does the new
  `Paykit::unacknowledged_events`, to call in place of the client's.
- A settlement is credited at most once per payee identity, whatever the payment
  method can answer at that moment. A payee's record names the settlement its
  receipt is for, in the new member `settlement_id` (Paykit wire 5.3), and a
  record of a payment without a request names it from its opening. Before, while
  a method couldn't say which settlement an earlier proof names, a credit made
  without a mark could be missed, and a second request paid in the same
  settlement credited too. Records of such payments, and the receipts an app
  retained, now stay listed while the method can't answer, and the credit of a
  payment without a request no longer waits for the method to name another
  record's proof. `paykit-lib` gains `SettlementId` and `RecordedSettlement`,
  `ActivityRecord` the member `settlement`; its `natural_key` replaces
  `natural_key_with`, and `SettlementIdReader`, which `record_key` and `bind`
  took too, is removed. A settlement ID is 1 to 1,024 bytes: an empty or longer
  one is taken as an answer the method can't give now. Payee records holding a
  receipt, or of a payment without a request, that earlier builds wrote have no
  `settlement_id` and are refused.
- `Paykit::lists_waiting_for_endpoints` (`lists_waiting_for_endpoints` in the
  bindings) names each counterparty whose Private Payment List has a single-use
  endpoint and needs a new set from the host, with one reason: `Used`,
  `Expiring`, `Requested` or `NotDelivered` (Paykit spec 8.4). It reads the
  local store only. A counterparty leaves the answer once `publish_list_to`
  stored its next set; the host guide's "Single-use endpoints" has the steps.
- A payment proof naming a single-use endpoint of an app's newest list is now
  held as a list request naming that list, also where the payment method can't
  state who paid (Paykit spec 8.4, "Answering a list request"). The host's next
  set answers it, and counts within the bound of four such answers in 24 hours.
- A payment says which Allowance it was made under, so a host can label it as
  automatic. `PaymentView::allowance` has the Allowance's record key for each
  entry of `Paykit::payments` (bindings `PaymentEntry.allowance`).
  `RequestView::allowance` (bindings `OneTimeRequest.allowance`) and
  `PeriodView::allowance` have it for a paid one-time request and a paid
  Billing Period, from the stored payment proof (Paykit wire 4.10), so also
  after a restore from an older backup. It is absent for a payment by hand.
- `AllowanceView::totals`, the new `AllowanceTotals`, has the amounts `paid`
  and `reserved` that the Allowance's ledger states (Paykit wire 5.5), in the
  asset of its terms and without fees. It is absent where no amount is known,
  such as on the Allowee's side or for a ledger that can't be read, believed
  or added up.
  `paykit-lib` computes them with `Ledger::totals`.
- `Paykit::end_allowance` ends an accepted Allowance from its own record alone
  (Paykit spec 8.3, "Ending"). It was refused while any pending proposal this
  app holds couldn't be read, one of another Allowance included.
- After a confirmed resume, a complete payment history that omits another
  installation's later attempt, or lists it as failed, no longer leaves the
  doubt of a payment seen running on it (Paykit spec 7.2, 8.3). The attempt
  stays reserved as before.
- The journal entry a restore brought back of a payment that ended unpaid
  under an Allowance is pruned with the others. It was kept for good, though
  only an entry of an attempt this installation made itself releases one
  (Paykit spec 8.3, "Own lookups outside a restore").
- A proof that names a version of the checking app's own Private Payment List
  is credited only for an endpoint that version offered its sender (Paykit spec
  8.4, "Only what it offered"). The app keeps what each version offered, with
  its payloads, until 30 days after the list's expiry, in its local state and
  its backups, and hands the offered payload to the payment method in
  `ProofCheck::payload` (`MethodProof.payload` in the bindings), so a method
  needs no record of its own of the addresses and invoices given to each payer.
  A proof of an endpoint the version didn't offer, or of a version the app
  hasn't signed for that payer, isn't credited: `verify_payment` and
  `confirm_payment` return `None`, one without a request waits as
  `ProofWait::NotConfirmed`, and no notice is raised. Once the offer is gone,
  and for a list another own app shared, the method judges alone, as before.
- New: `Paykit::period_destination_preview(request, period, options)`, and the
  call of the same name on `NativeWallet`, list the destinations a payment of one
  Billing Period can be made to, as `request_destination_preview` does for a
  one-time request: those of the request, or of the period's latest signed
  details the method can pay, each with its amount and what it needs confirmed
  (Paykit spec 8.1, 8.2). `pay_period` now accepts `expected_payload_hash` and
  `expected_amount` for a period's signed details, the request's own endpoints
  and a Private Payment List, no longer only the hash for a public endpoint: it
  pays only the destination named and only that amount, or is refused with
  `HeldForUserReason::DestinationChanged` before any write.
- A Billing Period whose payment deadline has passed by the device's clock is
  refused with `Refusal::DeadlinePassed` before anything is recorded, by hand,
  automatically and under an Allowance, as a one-time request is.
- A preview for a contact leaves out a destination that turned out unusable
  while the method chose, as a preview for a request does.

## [0.2.0-rc4] - 2026-12-22

Fourth published build of Paykit v0.2, for integration work. It is not the launch build.

- The Kotlin, Swift and React Native bindings have `reject_request`, so a payer
  can dismiss a request (Paykit spec 8.1). It is recorded on the request, which
  shows `Rejected`, after a restore too. `cancel_request` is unchanged, and on a
  request not yet answered it still shows `Cancelled`.
- `Paykit::payee_activity_left_out` (`payee_activity_left_out` in the bindings)
  counts the `payee_activity` records the app holds that
  `Paykit::payee_activity` leaves out because it can't open or bind them. A
  host sends a request again only while it is zero (host guide, "Selling with a
  request"). `payee_activity` is unchanged.
- A Private Payment List can hold single-use endpoints, such as an address
  reserved for one counterparty (Paykit spec 8.4). Breaking: the endpoints
  `Paykit::publish_list_to` takes are `paykit_lib::bodies::ListEndpoint`, a
  payload with `single_use`, and the bindings' `publish_list_to` takes the new
  `PrivateListEndpoint` (`identifier`, `payload`, `single_use`). `ListEndpoint`
  in the bindings is unchanged and stays the endpoint of a request or of a
  Billing Period's details. A set with a single-use endpoint is signed once: a
  list request, a renewal, a restore or a delivery of unknown outcome never
  signs it again, and it raises no `ListDeliveryUnknown`. A changed set needs a
  new payload for each single-use endpoint. A payload that a set this app holds
  already has, or that the set offers twice, single-use in either place, is
  refused with the new `Refusal::EndpointReused` (bindings
  `RefusalKind::EndpointReused`, code `endpoint_reused`), naming its
  identifier. The host guide's section "Single-use endpoints" has the rules.
- A Private Payment List is renewed before it expires (Paykit wire 4.13,
  Renewal). Once less than half of its 30 days is left by the service's time,
  a receive sends the counterparty a newer version with the endpoints the
  host set, at most 20 renewals in one receive, the oldest lists first. A
  blocked counterparty's renewal goes after the unblock, and a list whose
  delivery is unknown still waits for the user. A list's `expires_at` is now
  30 days after the service's time instead of the device clock's. No call
  changes.
- An app answers a request for a Private Payment List only while the newest
  version is its own (Paykit spec 8.4.1). Once another copy of the app, with
  the same App ID, replaced or withdrew the list, this one drops the request:
  its answer could put back endpoints that copy had ended. A changed set or a
  withdrawal still goes.
- Paykit's local state is at schema version 6: the stored state of a Private
  Payment List says which endpoints are single-use. A store or backup holding
  Paykit state of another version, such as one release candidate 3 wrote, is
  refused at every way in, as before. Discard such a store and start from an
  empty one, or restore a backup this version made into an empty store; the
  host guide's section on stores and backups of another version has the
  details.
- A payment call never answers with an error once the payment may have been made
  (Paykit spec 7.2). Where the method paid and the wallet as a whole then
  stopped (the app is no longer current, its certificate expired, the account
  awaits a recovery, the store failed, a restore question is open, or an alarm),
  the call returned that stop as its error, in the bindings `Recovery`, `Storage`,
  `RestoreQuestionOpen` or `OutcomeUnknown` with `protocol_store`, which reads as
  "not paid". It now returns `PayOutcome::PaidUnreported` (bindings
  `PaymentOutcome.PaidUnreported`) once the journal holds the method's proof, and
  `Pending` where the method's answer, a refusal or failure included, couldn't be
  journaled, or the store failed or the payment was seen made or running after a
  journaled failure: a resume goes by the journal, so paying anew could pay twice.
  Show the first as paid, still being recorded. A stop that still stands comes with
  the next call that meets it, such as `receive`, and a resume after it records the
  payment. An outcome the store couldn't keep is told once too: acknowledging it
  keeps it. This covers every payment call: by hand and automatic, with and without
  a request, Billing Periods, under an Allowance, and staged. `payment_outcomes` now
  keeps the outcome of `fund_staged_attempt` too. `resume_payments` and `reconcile`
  return a stop as before. No API or stored shape changes.
- A payment preview lists every destination the payment can be made to, for the
  user to choose from, instead of the one the payment would take (Paykit spec
  8.1, 8.4). `Paykit::request_destination_preview` and
  `Paykit::contact_destination_preview`, and the calls of the same names on
  `NativeWallet`, now return a list of `ShownDestination`, in the payment
  method's order and never empty: with nothing to list, the preview is refused
  as the payment is. The new `ShownDestination::confirmations` says what the
  user must have confirmed before that destination is paid. Each is the refusal
  the payment gives without it: a rate (`Refusal::PricedByRate`), a transfer of
  another amount (`Refusal::Transfer`), or a blocked payee (`Refusal::Blocked`),
  which no longer refuse the preview while there is something to list. The host
  passes them back with the payment. A destination whose amount the method can't
  say isn't listed. A preview given a rate, a transfer or a blocked payee already
  confirmed is refused as a usage error (bindings: invalid input).
  In Swift, `ShownDestination` is no longer `Equatable` or `Hashable`: it now
  holds objects.
- A payment naming a shown destination, with a rate authorized that now gives
  another amount, is refused with `HeldForUserReason::DestinationChanged`
  (bindings: `destination_changed`) before any write, no longer with
  `Refusal::PricedByRate`.
- A one-time request whose payment deadline has passed by the device's clock is
  refused with `Refusal::DeadlinePassed` (bindings: `deadline_passed`) before
  anything is recorded, as one past it by the service's time (Paykit spec 7.2
  step 1). The payment used to record an attempt, use up a single-use list and
  then fail. A preview refuses it without a request to the Dispatch.
- A wallet that is its identity's signer can review another app's request to
  join the identity, list the identity's apps and revoke one:
  `WalletHost::review_app`, `apps` and `revoke_app` in the bindings. The
  review shows the scopes and permissions as typed values, and an app's
  client ID as the unverified text it is. Nothing approves another app yet.
  A revocation names the path whose Homeserver grants the host revokes, and
  is done once `identity.json` is published without the app. `apps` names
  that path too (`AppSummaryView::app_record_path`), for a revocation that is
  kept but ended with an error, unless `apps` itself returns `NotSigner` or
  `SignerRestoreRequired`.
  `WalletError::NotSigner` answers a device that isn't the identity's
  signer.
- `read_app_request` in the bindings tells which app asks to join from its
  sign-in link alone, for a wallet that isn't its identity's signer. It also
  gives the request's hash (`AppRequestView::request_hash`), so that a
  statement signed for exactly that request can be checked against it.
- A message over its recipient's size limit has a refusal of its own,
  `Refusal::MessageTooLarge`, `RefusalKind.messageTooLarge` in the bindings, as
  `NotSent` with code `message_too_large`: a request, acceptance, rejection,
  cancellation, period details or receipt over 16,384 bytes of JSON (Paykit
  wire 4.1). Such a call already failed with nothing written or sent, but as a
  library or client error (the library's is `Permanent` in the bindings), so a
  host that handled that error for an over-long input now handles the refusal. A
  Swift or Kotlin host that matches every `RefusalKind` adds the case. A payment
  without a request now spells its amount without needless zeros: before, one
  spelled long enough to take its proof over the limit was paid, and its outcome
  then couldn't be written. For the same reason one in an asset of more than 64
  bytes is refused with `Refusal::MessageTooLarge` before anything is paid.
- `stop_reason` in a request's details gives the other side's reason only for the
  rejection or cancellation that the status shows. It could give the reason of a
  cancellation while the request showed as paid.
- An accepted Allowance that waits for its conflict check
  (`AllowanceStatus::AwaitingConflictCheck`) can be ended (Paykit spec 8.3,
  Conflicted). That check may never settle, and until now it refused the user's
  end, so the Allowance could be neither used nor ended. The counterparty's end
  is now recorded meanwhile too, and an end already recorded is sent, also one a
  restored backup carried undelivered, which waited for the check until it was
  given up unsent after 30 days. If the check later establishes the conflict, the
  record holds both and the Allowance shows as conflicted. Whatever made an
  accepted Allowance conflicted, its end is no longer sent: one still queued is
  withdrawn, and one asked for again isn't sent again. A restore that isn't
  clean and a missed feed item now ask the counterparty of such an Allowance to
  send again too. Accepting or rejecting an Allowance that already ended or is
  conflicted returns `AllowanceEnded` or `AllowanceConflicted` while the check is
  pending, not `HeldForUser`.
- Swap requests renew the provider's reply grant (swap spec 4.4, 9.3). A
  `swap_request_status` or `swap_request_list` is queued offline and waits
  until the next `NativeWallet::flush` has written the grant, also when the
  wallet's copy of the lists shows one; one not delivered is checked and
  granted for again at each flush. A flush tries them for at most 20 seconds,
  the least tried first. No grant goes to a provider the user blocked, and no
  new commit or request; `swap_release` withdraws a request still queued.
  After a restore the swap's end withdraws the held requests the swap no
  longer keeps open and leaves the others to the next flush, which writes the
  grant only where a record read then shows a swap that still needs the
  provider. One goes with no grant to a provider the user blocked. A finish
  that can't read one record settles the other requests and answers
  `RetryLater`. `swap_request_list` takes `user_chose`, the choice that grants
  a listing while the wallet reconciles after a restore; `swap_take` refuses
  `Refusal`, as it does `Status`; `Paykit::counterparty_blocked`,
  `Paykit::counterparty_blocked_now` and
  `Paykit::counterparty_blocked_as_read` are new. `swap-protocol` moves to
  `cb40261`.
- An Allowance's reservation is no longer released on the payment method's
  silence about an attempt this installation didn't make (Paykit spec 8.3, Own
  lookups outside a restore). When the wallet supplies no complete history, an
  attempt the Allowance ledger lists that the method's lookup doesn't know, such
  as another installation's of the same App ID, stays reserved until it is
  `done`, its request isn't paid automatically, and the user can pay it by hand.
  Before, its room came back while the payment might still be made, so the
  Allowance could be overspent. A failed answer still releases it, and so does
  silence about an attempt this installation made, whose journal entry is now
  kept for as long as the attempt isn't paid. A failure the wallet decided for
  an attempt the method doesn't know is still recorded in the ledger, so it
  outlives the attempt's claim.


## [0.2.0-rc3] - 2026-12-22

Third published build of Paykit v0.2, for integration work. It is not the launch build.

- Wallet bindings: Paykit never cancels an async call into the host. Past its
  limit, or when nobody waits for it any more, Paykit stops waiting and the
  host's call runs to its end; a late answer other than `pay`'s is thrown away.
  Cancelling one on Paykit's own thread could abort an Android app whose
  callback was waiting inside another native library. A Homeserver `put` or
  `delete` now starts only once the earlier ones of the same file have ended,
  so a late write never lands over a newer one. Hosts answer a callback only
  when its request is really over, and give every request a limit of its own: a
  write that never ends blocks later writes of that file until the app restarts.
- Four ways a payer could pay one obligation twice are closed (Paykit spec 7.1,
  7.2, 8.3). A repeat of a handoff at a resume first asks the payment method
  about the obligation's earlier attempts, and is not made when one of them was
  paid. The obligation's SETTLED mark is kept in the same commit as the
  payment's `done`, so a restart before the next receive no longer loses it. A
  payment the method showed running is no longer forgotten when the Allowance
  ledger drops the attempt, or when only the complete payment history showed it
  running, so its reservation stays counted. A late "paid" answer to a payment
  the user marked failed is journaled with its proof, even after the method's
  history window has closed, and is still asked for while the method's call
  runs. A repeat pays over only the doubt the user confirmed when the attempt
  was opened, never one found since. The check before a new or staged payment
  also asks about this app's earlier attempts the claim no longer lists. A
  history answer showing an earlier attempt paid commits nothing before its
  proof, and a user's `done` carries the obligation's SETTLED mark in its
  batch, bound by the claim's own deadline, also for an attempt another own
  app made. An Allowance attempt handed off after the backup its payer was
  restored from keeps the doubt too, once the complete payment history shows
  it running. No public API changes. One stored member changes its meaning: a
  journal entry's `staged_doubt_confirmed` is now also set for a user's payment
  that doesn't wait, and kept through `Paying`. A store written by a build made
  since release candidate 2 that holds a payment in flight over a confirmed
  doubt reads that doubt as unconfirmed, and holds the payment's repeat until
  the method answers. The local state version stays 5.
- A payer app can show a one-time request's destination before the user
  approves the payment, and pay only that one (Paykit spec 8.1, 8.4).
  `Paykit::request_destination_preview(request, options)` and
  `NativeWallet::request_destination_preview(id, options)` return a
  `ShownDestination` (app, identifier, payload, payload hash, and the amount the
  payment moves) chosen as the payment would choose it, and refused as the
  payment would refuse it before its first write. The preview writes no payment state and calls
  the payment method only to select. A request payment to a Private Payment
  List or to the request's own endpoints may now set `expected_payload_hash`
  with `list_app` and `endpoint`, which select as before, and needs the new
  `expected_amount`, the `amount` the preview gave: the amount the payment
  method transfers. It is made only to that payload and for that amount, and
  refused with the new `HeldForUserReason::DestinationChanged` (bindings:
  `destination_changed`) before any write when that destination is no longer
  offered or the method would transfer another amount, also when the one
  offered instead needs a rate or a transfer confirmed: a confirmation counts
  only for the destination shown. A request payment to public endpoints keeps
  its own rule for a replaced payload, and may set `expected_amount` too. In the bindings, `expected_payload_hash` on `pay_request` no
  longer needs `public_endpoints_confirmed`.
- A payer app can show where a payment to a contact goes before the user
  approves it, and pay only that (Paykit spec 8.1, 8.4).
  `Paykit::contact_destination_preview(payment)` and
  `NativeWallet::contact_destination_preview(payee, amount, options)` return
  the `ShownDestination` a payment without a request would use, in private or
  in public mode, and write no payment state. A private preview never shows a
  public endpoint. `pay_without_request` to a Private Payment List may now
  set `expected_payload_hash` with `list_app`, `endpoint` and
  `expected_amount`, as a request payment may, which was refused as a usage
  error until now: it is made only to that payload and for that amount. It is
  refused with `HeldForUserReason::DestinationChanged` before any write when
  it would now use another destination or transfer another amount, and as a
  payment naming nothing is when nothing can be paid any more. A change found
  after the attempt is recorded refuses it with `Refusal::AttemptFailed`,
  nothing paid. A payment to a public endpoint may set `expected_amount` too,
  and is then refused with `DestinationChanged` when the method no longer pays
  that endpoint but would pay another. The host pays in the mode it previewed:
  a `ShownDestination` doesn't say which.
- `RequestView::created_at_ms` (bindings `OneTimeRequest.created_at_ms`)
  gives the request's signed `created_at`, and
  `AllowanceView::acceptance_created_at_ms` (bindings
  `AllowanceView.acceptance_created_at_ms`) the signed `created_at` of the
  Allowance's acceptance, `None` while the record holds none. A host can apply
  its own rule on them, such as paying automatically only requests created
  after the acceptance; the SDK compares neither.
- A restore finishes by itself: the new `Paykit::finish_reconcile` reconciles
  and ends Paykit's part of reconcile mode with no confirmation, answering
  `ReconcileFinish::Done(report)`, `Later` (only this app's next reads are
  missing; nothing ended) or `NeedsUser(ReconcileNeeds)` (the restore question,
  unverified continuity, a record sealed under a key not held, or checks only
  the user's decision ends; reconcile mode goes on). Payments in doubt don't
  hold the end: they stay held on their own obligations, and a one-time request
  whose own attempt a restore left in doubt now shows
  `RequestStatus::MayBePaid` instead of `BeingPaidHere`,
  `BeingHandledByOtherWallet`, `Open` or `Expired`.
  A Billing Period shows its doubt in the new `PeriodView::may_be_paid`
  (bindings `mayBePaid`), and the payer's view lists one that has no period
  record yet while it may be paid.
  The finish never reads the feed or lists records itself, and a stopped
  wallet gets the client's own refusal. Where the next reads may not end the
  wait, as while the own directory entry doesn't verify or a scope key isn't
  stored yet, it is `Refusal::NotNow` instead of `Later`: nothing ended, and
  the host calls again after a later receive. Each cause and its answer is
  `ReconcileWait::answer`.
  `Paykit::protocol_reconcile_held` and `Paykit::end_protocol_reconcile` let a
  host finish another protocol's part by the same judge. The wallet bindings
  add `finishReconciliation` and `finishSwapReconciliation`, returning
  `ReconciliationFinish` (`Done { report }`, `Later`, `NeedsUser`) with
  `ReconciliationNeeds`, whose `cause` says why. New public types:
  `ReconcileFinish`, `ReconcileNeeds`, `ReconcileWait`, `ReconcileAnswer`,
  `ReconciliationFinish`, `ReconciliationNeeds`, `ReconciliationCause`.
- The payment method is told who started an attempt (Paykit spec 7.2).
  `RailPayment` gains `user_started` and `allowance_record_key`, and the
  bindings' `MethodPayment` gains `userStarted` and `allowanceRecordKey`: whether
  the user started the attempt and, for an attempt made under an Allowance,
  that Allowance's record key. Both are read from the attempt's journal
  entry, so a resumed or repeated call carries the same values. They let a
  host apply its own rules to an automatic payment, such as a fee limit, and
  grant no authority. A Rust `Rail` built by hand sets both members.
- The bindings' `payUnderAllowance` and `payPeriodUnderAllowance` take an
  optional endpoint identifier. With one, the payment uses that endpoint or
  none, within the request's and the Allowance's terms; without one they
  behave as before. Existing callers pass `null`.
- Wallet bindings, breaking for Swift and Kotlin callers: a wallet that holds
  the identity key restores its signer by itself only while the identity's
  signer is still the one it had. `SelfEnrollmentApproval` has the new field
  `signer_id`, which the wallet saves in its own backup.
  `WalletHost::restore_own_signer(identity_secret, signer_id)` takes the saved
  ID and returns the new one. The new
  `WalletHost::take_over_signing(identity_secret)` takes over whichever
  installation signs now, only when the user starts it. The new
  `WalletError::NotSigner` answers when another installation signs;
  `SignerRestoreRequired` now means only that this installation's signer
  records are missing or behind its own newer version. Exhaustive matches on
  `WalletError` need the new case.
- The Dispatch crates move to `af8ce9f`, and `swap-protocol` with them.
  The client's `App::end_reconcile_for` takes no confirmation now, and refuses
  for now (`Refusal::NotNow`) while the continuity is unverified or after a
  restore whose own checks aren't done yet; there only the user's confirmation
  ends reconcile mode, for every protocol at once. In an app that runs Paykit
  alone, `Paykit::end_reconcile` still does it all. In an app that runs other
  protocols beside Paykit, it ends Paykit's part only and passes that refusal
  on; the new `Paykit::prepare_end_reconcile` (Paykit's own steps) and
  `Paykit::end_reconcile_every_protocol` (the end, the last step) let the host
  run every protocol's steps before the end. In a wallet that runs `swap`,
  `NativeWallet::end_confirmed_reconciliation` and
  `NativeWallet::end_swap_reconciliation` are now one operation, Paykit's
  steps, then the swap's, then the end: either call alone finishes both, and
  one stopped before its last write leaves reconcile mode on. Every confirmed
  end refuses while the restore question is open, also when the user ended
  reconcile mode before the restore's checks finished and a later feed page
  opened the question. The signer keeps
  removals through a recovery and an overwrite, and gains `holds_claim`.
- `PayeeActivity` (bindings `PayeeRequest`) gains `payment_reference` and
  `destination`, both from the signed request and `None` for a payment without
  one. A selling host that stopped during `send_request` finds the request by
  its reference: the host guide's section on selling with a request says how.
- The request views carry more of the request's signed terms, for display.
  `RequestView` and `PayeeActivity` gain `payment_deadline`,
  `accepted_endpoint_identifiers`, `conversion` and `metadata`, and
  `PayeeActivity` also `recurrence`, `created_at_ms` and
  `proposal_expires_at_ms`, so a selling app can rebuild its list of sent
  requests after a restore. In the bindings, `OneTimeRequest`,
  `RecurringRequest` and `PayeeRequest` gain `metadata_json`,
  `accepted_endpoint_identifiers`, `conversion` and the payment deadline
  (`payment_deadline_ms` for a one-time request, `period_deadline_s` for a
  recurring one); `RecurringRequest` also gains `created_at_ms`, and
  `PayeeRequest` the three that `PayeeActivity` gains. Metadata is untrusted
  text and never shows in `Debug`.
  `acceptance_created_at_ms` on `RequestView`, `PayeeActivity`,
  `RecurringRequest` and `PayeeRequest` is the signed `created_at` of the
  request's acceptance, `None` while the record holds none.
  `stop_reason` on `RequestView`, `PayeeActivity` and the three binding types
  is the reason the other side gave when it rejected or cancelled the request:
  free text, never proof of a payment.
  `RequestView` and `RecurringRequest` also gain `destination`, and with
  `PayeeActivity` and `PayeeRequest` `per_period_endpoints`: without that flag
  the destination serves every Billing Period, which a payer's host checks
  before the user accepts.
- A payment without a request is credited only to a sender its payment
  method states paid it (Paykit spec 8.4, "Who paid"), and the user is never
  asked who paid. A method whose declaration doesn't set
  `RailDeclaration::states_payer` leaves the payer unknown: nothing is kept
  of the proof, with no record, receipt or notice. A Kotlin, Swift or React
  Native `PaymentMethod` can't state who paid yet, so on the bindings such a
  proof is always kept nothing of. With a method that states who paid, the
  proof opens its payee record only once the method confirms the payment and
  states its sender paid it; until then it is kept, listed by
  `Paykit::waiting_proofs`, and given up after 30 days; a proof whose sender
  the method states didn't pay is kept nothing of at once. The same rule
  holds for a proof the client stored, and for the credit of a record
  already open, also one another own app opened: `confirm_payment` and
  `verify_payment` return `None` unless this app's method states, for the
  payment it confirms, that the record's payer paid it. `ProofWait` is now
  `NotConfirmed`, `MethodUnavailable`, `SenderHeld`, `Opens` or
  `OpeningPending`.
- Specs: `specs/usdt-payment-proofs.md` defines USDT payments on Arbitrum One for
  v0.2: the endpoint payload, the payment proof, its settlement ID and the payee's
  checks, with vectors in `specs/fixtures/usdt-payment-proofs.json`. A proof names
  the payer's and the payee's identity, and section 7.2 says that the payment method
  is handed both. The SDK doesn't hand them over yet.
- A payment without a request is never credited by hand and raises no
  `CreditNeedsUser` (Paykit spec 8.1 step 4): `with_maybe_credited_confirmed`
  and `with_unmarked_credit_confirmed` don't credit it, and `confirm_payment`
  returns `None` while its credit can't be made with its mark, and while a
  record of the same payer is divergent, whatever the user confirmed of it.
  Requested payments are unchanged.
- The bindings gain `NativeWallet::sign_statement` (`signStatement`): it signs a
  statement of the host's own protocol, a label and fields, with the wallet
  app's key, and returns a `SignedStatement` with the signature and the app's
  certificate, so a service can check the wallet against its identity's
  `identity.json` (Dispatch spec 13.2). It refuses labels under
  `pubky-dispatch/`, `paykit/` and `swap/`. The README of `paykit-ffi` gives
  the signed bytes and the verifier's checks.
- Removed, breaking for callers of release candidate 2: the user's pick of
  who paid. Gone from the Rust SDK: `Paykit::pick_payer`,
  `NoticeKind::PayerToPick` and `NoticeKind::PayerPickEnded`,
  `SettlementSubject::PickNeeded` and `SettlementSubject::PickEnded`,
  `ProofWait::PayerToPick` and `ProofWait::PaidByOther`, the `picked` field
  of `ProofWait::Opens`, `Refusal::OpenedForOther` and
  `HeldForUserReason::PayerToPick`. Gone from the bindings (Swift, Kotlin
  and React Native): `pickPayer`, `waitingProofs`, `WaitingProof`,
  `ProofWait`, `WalletNoticeKind.payerToPick` and `payerPickEnded`,
  `NoticeSubject.pickNeeded` and `pickEnded`, `RefusalKind.openedForOther`
  (code `opened_for_other`) and `HeldForUserKind.payerToPick` (code
  `payer_to_pick`). The local state key family `wp/` is gone; a store or
  backup that release candidate 2 wrote is refused by its schema version.
- `paykit-router`, breaking: `PROOF_BITCOIN_ONCHAIN_TXOUT` is now
  `PROOF_BITCOIN_ONCHAIN_SCRIPT`, with the value `bitcoin-onchain-script`, as
  `specs/bitcoin-payment-proofs.md` names the proof. `IdentifierTable` accepts
  that name for the on-chain identifiers and no longer the old one.
- Specs: `specs/bitcoin-payment-proofs.md` defines Bitcoin payments for v0.2,
  on-chain and over Lightning: the endpoint payload, the payment proofs, their
  settlement IDs, the payee's checks and what the payee's app ensures, with vectors
  in `specs/fixtures/bitcoin-payment-proofs.json`. An on-chain proof names the output
  script of the address paid, so it stays right when another transaction replaces the
  first. Its type is `bitcoin-onchain-script`, and the identifier table names that in
  place of `bitcoin-onchain-txout`, which no document had defined.
- Each counterparty gets a Private Payment List of its own.
  `Paykit::publish_list_to(recipient, endpoints)` sets that counterparty's
  endpoints and shares them; it changes no other counterparty's list, and an
  unchanged set sends nothing new. `Paykit::set_list_endpoints`, the one
  shared list it set, and `NativeWallet::set_list_endpoints` are removed;
  `NativeWallet::publish_list_to` takes `endpoints: Vec<ListEndpoint>` after
  `recipient`. An empty set is refused (`Refusal::Usage`; `InvalidInput`
  naming `endpoints` in the bindings): `withdraw_list_from`, unchanged,
  withdraws and erases the counterparty's endpoints. After a restore, a list
  request from a counterparty the restored state holds nothing of causes a
  withdrawal whatever other counterparties' lists the host has set (Paykit
  spec 8.4). These changes alter stored list state: a store or backup that
  release candidate 2 or an earlier build wrote is refused by its schema
  version, as the entry on version 5 says.
- Paykit's local state is at schema version 5. A store or backup holding
  Paykit state of another version, such as one release candidate 2 wrote, is
  refused at every way in, as before. Discard such a store and start from an
  empty one, or restore a backup this version made into an empty store; the
  host guide's section on stores and backups of another version has the
  details.
- Wallet bindings, breaking for Swift, Kotlin and React Native callers: `WalletHost::restore`
  no longer takes a `source_device` argument, so it is `restore(app_id, bytes)`.
  The `BackupDevice` type and the `WalletError::SourceDeviceUnaccountedFor` case
  are removed. A user who says the previous device is lost or stolen revokes
  that app in the signer and approves a new one instead of restoring.
- The bindings can receive the approval of a separate signer app over the
  wallet's own Pubky sign-in (Dispatch wire 3.10.1). `dispatchAuthUrl` attaches
  the signed enrollment request to the sign-in link, `dispatchAwaitApproval`
  waits for the approval, also one sent in pieces, and `dispatchAckApproval`
  deletes it from the relay once it is accepted. New types: `DispatchApproval`,
  `DispatchApprovalReceipt`, `DispatchAcknowledgment` and
  `DispatchApprovalError`. None of the calls starts or repeats a sign-in grant.
  The host guide says when to save, accept and acknowledge.

## [0.2.0-rc2] - 2026-12-21

Second published build of Paykit v0.2, for integration work. It is not the
launch build.

- Paykit's local state is at schema version 4. A store or backup holding
  Paykit state of another version, such as one the earlier release candidate
  wrote, is refused at every way in. `Paykit::load` and `Paykit::attach`
  answer a corrupt store (`StoreError::Corrupt`) before Paykit interprets any
  record's contents or writes any of its own state, and before anything is
  sent; the Dispatch client's own load housekeeping, such as checking stored
  deletions or settling saved record edits, may have run by then. Discard such a
  store and start from an empty one, or restore a backup this version made
  into an empty store. `Paykit::restore`, into an empty store or in place,
  answers `AppError::InvalidData` before anything is written or sent: keep
  the installation and open it as before, and use a backup this version made,
  into a separate empty store if recovery is needed. A store failure while a
  restore reads the installation now comes as that store failure
  (`AppError::Store`), not as `AppError::InvalidData`.
- Wallet bindings: `NativeWallet::allowance_resume` and
  `NativeWallet::confirm_allowance_resume` expose the Allowance resume after
  a restore, with the records `AllowanceResumeOffer`, the opaque
  `AllowanceResumeToken`, and the enums `AllowanceResume`,
  `ResumeUnavailable` and `ResumeOutcome`; `AllowanceView` gains
  `resume_needed` (Paykit spec 8.3, Resuming on confirmation).
- The Allowance resume after a restore also covers a restore that isn't
  clean: `AllowanceResumeOffer::confirms_allowance` tells the host to say the
  backup may be older than an end, and the same confirmation lifts the
  Allowance's hold (`AllowanceResumeOffer::hold`). `AllowanceView` gains
  `resume_needed`. A restored executor whose ledger moved more than one own
  write past the version it kept is offered a resume instead of being stopped
  for good, also after an earlier resume. `ResumeUnavailable::GrantChanged`
  covers any later write of the Allowance record in this release (Paykit
  spec 8.3, Resuming on confirmation; Ends reach the executor).
- An Allowance resume binds what the user saw: the confirmation is refused
  with the new offer whenever the figures, or the period they are for,
  differ; it is taken only while the terms are active, by the same rule as
  every automatic payment; and it needs the own `identity.json` confirmed by
  a read in the same call (`Refusal::IdentityUnavailable` otherwise, to retry).
  What a confirmation counted spent stays spent on every later read, also one
  with a complete history after a later restore; a `totals.failed` item it
  counted needs no claim read; and the confirmed totals stand for compactions
  this installation holds no receipt for. A payment method without lasting
  history gives no own lookups, so no resume is offered for it:
  `ResumeUnavailable::NoLastingLookups` (Paykit spec 8.3, Resuming on
  confirmation; Own lookups outside a restore).
- A resume confirmation reads the Allowance record and then the ledger, as its
  last read, and commits only when both reads are at one signed head, judging
  its figures at the service time of that read; a change landing after it is
  refused at the payment. `AllowanceView::resume_needed` is false for a payment
  method with neither lasting history nor a complete history that survives a
  restore, for which no resume is offered; a complete history beside lookups
  kept only for a time offers one. A restore in
  place over an installation that confirmed a resume keeps that confirmation
  and asks again, rather than losing the executor's state. A restored state
  that holds a confirmation asks again also where the wallet supplies a
  complete history, and a restore without one is offered a resume wherever
  the history is complete but the ledger's continuation can't be verified.
  The offer decides on one read of the wallet's history, and a history that
  can't be read offers none. `resume_needed` turns true again once a read no
  longer verifies a restore resumed without a confirmation. Counting an
  attempt spent at a confirmation affects usage only: its claim and payer
  record are still read, a `done` claim (verified, or signed without its
  opening at hand) or dated proof is copied into the ledger, and a payment
  seen made is kept as seen; an unreachable claim of it holds nothing, also
  when the ledger's latest change is its outcome. The resume read raises the rollback alarm the payment read
  raises for a ledger the service lost or one built before the kept version,
  and reads again when a write lands between its two reads, for a refusal as
  for an offer, refusing with `Refusal::NotNow` if writes keep landing. A
  ledger write after a confirmation is judged for acceptance before `NotHeld`
  is answered. No resume is offered while usage can't be established
  (`ResumeUnavailable::UsageNotEstablished`): a complete history that doesn't
  reconcile with the ledger, or a ledger write prepared before the backup that
  is neither matched nor refused; a matched one is resolved in the
  confirmation's own commit. Beside a complete history, the checkpoint a
  confirmation would keep is read on that history before the offer and the
  confirmation, so none is offered where it can't be reconciled. A claim read
  tolerates an unreachable service only for the attempts a confirmation
  counted, never for a later attempt of the same obligation. `resume_needed`
  follows the wallet's last answer on its complete history in the session,
  and turns true again when a confirmed resume falls behind the ledger. A
  restored copy merged beside a confirmed one
  passes every rule from one ledger version to the next but the step-by-step
  continuation. Another installation's later
  attempt stays reserved under a complete history too, and a rounded
  compacted payment is matched by its transfer. An attempt or obligation a confirmation counted spent is never handed off
  automatically again, whatever the payment method declares (Paykit spec
  8.3, Resuming on confirmation; Resuming the same executor; 7.2, What a
  restore loses).
- An Allowance resumes after a phone restore on one confirmation by the
  user (Paykit spec 8.3, Resuming on confirmation). Without a complete
  payment history from the wallet, a restored executor now refuses with
  `HeldForUserReason::AllowanceNotResumedAfterRestore`; the new
  `Paykit::allowance_resume` gives the figures to show
  (`AllowanceResume::Offered`), or why none is offered
  (`ResumeUnavailable`), and `Paykit::confirm_allowance_resume` takes the
  confirmation (`ResumeOutcome`). Every attempt the ledger lists that isn't
  `done`, and every `totals.failed` item, is then counted spent for good and
  its obligation is never paid automatically again, and the executor's own
  lookups answer for the attempts it makes afterwards. `paykit_lib::allowances`
  gains `resume_usage` and `unsettled_attempts`.
- `Paykit::allowance_resume` beside a complete history offers a resume only
  where the read after the confirmation establishes usage, judged at the
  service time after its last reads. Where the offer also confirms the
  Allowance, it refuses with `RecoveryReason::PayerPassOwed` until the first
  reconcile after the restore, before anything is offered or kept (Paykit
  spec 8.3, Resuming on confirmation).
- A proof of a payment without a request opens its payee record only once
  the payment method confirms the payment and who paid is settled (Paykit
  spec 8.4). Until then it is kept and listed by `waiting_proofs`, and
  given up after 30 days. When the method doesn't state who paid, the user
  picks with `pick_payer`, prompted by the new `PayerToPick` notice;
  `PayerPickEnded` tells of a pick the method overrules. New: `ProofWait`,
  `WaitingProof`, `HeldForUserReason::PayerToPick`, `Rail::paid_by` and
  `RailDeclaration::states_payer`.
- A payer app records at most 128 requests not yet accepted from one sender,
  and 512 from all senders together, in 30 days (Paykit spec 8.1, "Requests
  not yet accepted"). A request past either count is not recorded, and the
  host is told once per sender with the new `NoticeKind::RequestsNotRecorded`
  (`WalletNoticeKind::RequestsNotRecorded` in the bindings), whose new
  `request_count` and `most_counted` fields say which count was reached and,
  for all senders, who holds the most. New public items: `RequestCount`
  (`WalletRequestCount`), `MAX_OPEN_REQUESTS_PER_SENDER` and
  `MAX_OPEN_REQUESTS`. Each notice is its own, by the time it was raised, so
  acknowledging one never removes a later one. A request is refused only once
  the records the wallet holds confirm the count.
- The route solver is now the Paykit Router: the `paykit-solver` crate is
  `paykit-router` (`paykit_router`, with `RouterError` for `SolverError`), and
  its spec moved to `specs/router/router-modes.md`. Routing is unchanged.
- The Android AAR's native library is built for size (opt-level `s`,
  LTO, one codegen unit), so its arm64 library shrinks from 34.2 MB to 15.7 MB
  and its armeabi-v7a library from 24.1 MB to 12.1 MB.
- The iOS XCFramework keeps its header and module map in a `PaykitFFI`
  folder again, as 0.1 did, so an app can link it beside another static
  XCFramework whose module map sits at the top, such as bitkit-core's.
  0.2.0-rc1 put them at the top, and Xcode refused to build such an app.
- A `paykit.resend_request` is sent only by an app holding
  `paykit_contacts` (Paykit spec 3.1, Outbound authorization; 3.3). A
  recipient drops one from any other app at check 8, so it queues no answer
  and spends none of its re-send budget. `paykit_lib::kinds::Role` gains
  `Contacts`, the sender role of `Kind::ResendRequest`, and `may_send`,
  `check_sender_for_request` and `check_sender_scopes` agree on it.
- `NativeWallet.payWithoutRequest` pays a contact without a request, to the
  Private Payment List it shared or, when the user chose them, its public
  endpoints, and `NativeWallet.payeePublicEndpoints` reads a payee's public
  endpoints to offer that choice (Paykit spec 4, 8.4).
- A public payment can name the payload the user reviewed
  (`PaymentOptions.expected_payload_hash`, from `PayeePublicEndpoint.payload_hash`, with
  `list_app` and `endpoint` set), and is refused with `public_endpoint_changed` when the
  payee replaced it since, before any attempt is made, or as `attempt_failed` for
  `destination` when a later check finds the replacement (Paykit spec 7.2, 8.4).
- A request that requires one payee app refuses a `list_app` naming another, as `usage`,
  on every Billing Period too, including those paid to their own period details.
- A public endpoint whose record expires after the payment gate fails the unsubmitted
  first attempt (`attempt_failed` for `destination`) instead of leaving it pending, and a
  public endpoint replaced or withdrawn before any attempt is refused with
  `public_endpoint_changed` or `no_destination`, not `destination` (Paykit spec 7.2, 8.4).
- After a restore, a payment method's history that doesn't survive a restore
  no longer finishes a restored attempt with a `Failed` record, in the resume,
  the offline and reduced-scope lookups and the reconcile, so a stale failure
  frees no claim for a second payment and doesn't turn the user's `unknown`
  into `failed` (Paykit spec 7.2; Dispatch spec 12.4). An attempt with a
  journal entry counts as restored only when its entry does. The `Rail` trait
  gains `handoff_answer`, default `None`, which returns the method's own answer
  to the handoff, asked before any lookup of its history; the bindings return
  the late answer of the host's `pay` kept for this wallet, which still
  finishes the attempt after a restore in the same process. It also gains
  `handoff_running`, default `false`: while the handoff's own call still runs,
  the SDK doesn't ask the method's history, and beside the method's own
  `Pending` the payment reads running; the bindings report the host's `pay`
  calls in flight.
- Every lookup of a handoff's outcome follows one rule: the method's history is
  read wherever the method declares one, unless its own answer is `Paid`, and
  the stronger answer stands, `Paid` over `Pending` over `Failed` over none. A
  history that was asked and couldn't answer is no answer, whatever the own
  answer: the payment stays open. Every reader
  of the answer (the resume, the offline and reduced-scope steps, the recheck,
  the reconcile, the check before a new payment and a `failed` over `unknown`)
  then judges it by one rule: only authoritative evidence lets `failed` go,
  and once the method showed the payment running, or made on a record that
  can't vouch for it after a restore, only its history's own `Failed` does.
  That doubt is kept beside the attempt, journaled or not, and an idempotent
  method is never asked to repeat a payment under it (Paykit spec 7.2, 7.3).
- In the bindings, a late `Failed` of the host's `pay` kept for an attempt no
  longer answers for that attempt once its wallet hands it off again: the new
  call's own answer comes back or is kept in its place. A kept late `Paid`
  answers that handoff instead, with no second `pay`, and stays kept until the
  journal records it (Paykit spec 7.1, 7.2).
- A public payment keeps the time limits of every record of its payee app read again
  after it was planned that still offers the same payload, one past its deadline by then
  included: the soonest `expires_at` and the earliest `updated_at`. Only the record a
  read uses for the app binds, and only under a certificate that may speak for the
  payee, the checks of a record used but its time, and whose endpoints fit the read's
  bound; a record the read refuses or doesn't use binds nothing, and nor does a pass of
  the read that its last identity check discards. That check is made again after the
  pass's write, and a pass found invalid then, or ended by an error, gives back the
  limits it bound. Every pass keeps the records seen it judged, whatever ends it. A
  user's confirmation of the payee's unconfirmed `identity.json` stands only for the
  version it was given for: a staged attempt meeting another version the Dispatch hasn't
  confirmed stays pending, and nothing read under that version binds it. Once the attempt is journaled they are
  written in the commit that keeps the records seen; before that, they are carried in
  memory into its first journal write. Every check, from the one before any read to the last one before the payment
  method's call, judges them beside the planned record's own limits, so the payment is
  never made past a deadline a verified record set, whatever a later record or
  `record_max_age` says. A record only the service's time shows expired stays refused
  with `destination` when the payee's `identity.json` or the record read again then
  can't be confirmed. A
  `no_destination` refusal names every other payee app the call could not read, as the
  planning read's does (Paykit spec 4, 7.2).

- A payment checks its request's payment deadline, by device clock and the
  highest verified service time, right before every handoff, a repeat
  included: a first handoff past it is written `failed`, and no repeat is
  made (Paykit spec 7.2).
- A staged payment that waited before its handoff renews its view when it
  goes on: the obligation found paid, a cancellation (also one only kept),
  rejection, payment deadline passed, ended or conflicted Allowance,
  manual-only mark, a block floor kept past an automatic payment's request,
  passed automatic window or a closed orphan window writes it `failed`; a hold
  placed during the wait or a record that doesn't read holds it; and
  `resume_payments` writes `failed` for one that can no longer go on, giving
  back its Allowance reservation. The payment method is asked last, once per
  resume, and a lookup that fails only holds the attempt; an executor reads
  the account inventory again before the handoff, as when it opened the
  attempt, and checks its limits again with the attempt's own reservation
  counted once: over a limit no outcome frees it is written `failed`, over one
  whose room can come back it waits. A destination kept with the attempt that
  has expired writes it `failed` at the resume as at funding. A claim showing
  the waiting attempt `unknown` writes it `failed` on the claim.
- `fund_staged_attempt` and `fail_staged_attempt` answer `PayOutcome::Resolved`
  for a staged attempt whose wait already ended before its handoff (finished,
  abandoned or still writing its `failed`, also after a resume), instead of
  `Refusal::Usage`. A restored entry and one that went on to its handoff are
  still refused as `Refusal::Usage`.
- A first handoff by hand stops on a record that shows the request paid,
  rejected or cancelled by anyone but the payee whose cancellation crosses it,
  and a repeat judges the own certificate by the service time (Paykit spec
  7.2, 8.1).
- A confirmation of an unconfirmed payee identity is kept with a staged
  payment for the identity version it was given for. A journal written by an
  earlier development build with the older shape of that field is refused.
- After a provider loss, a wallet holding `paykit_pay` that followed it
  rewrites the block floor at its next receive while the floor is below its
  loss bound (the later of the end of the loss's window plus the clock
  tolerance and the declaration plus 120 seconds and five tolerances; unknown,
  so the floor needs rewriting, while the declaration time is), or below a
  floor it saw before the loss, whoever wrote it; also once the floor is seen
  divergent, unreadable or refused (Paykit wire 5.6, Rewriting the floor).
  One-time requests created after the rewritten floor are paid automatically
  again. A wallet keeps one loss window, never moved earlier; a wallet added
  after a loss takes it from the first service time it verified, keeps it in
  its backup, and never rewrites the floor for that loss (Paykit spec 7.3).
  Removed: `Refusal::FloorHeld`, `HeldForUserReason::FloorRecordUnreadable`,
  `NoticeKind::BlockFloorHeld` and `NoticeKind::AutomaticPaymentsHeld`, with
  their binding codes `floor_held` and `floor_record_unreadable`.
- A staged payment whose wait ends without a handoff is journaled as ended
  before the batch that writes its `failed` goes, so a batch kept for a later
  submit never sits beside an attempt that could still be funded.
- An executor opens no attempt, and a staged one's wait doesn't end in a
  handoff, while the account inventory shows an earlier attempt of the same
  obligation still pending, whatever a lookup of that attempt answers: the
  payment is refused as `Refusal::MayBePaid` and goes once the method no longer
  reports it pending (Paykit spec 7.1, 8.3).
- `resolve_attempt` on a staged payment still waiting before its handoff ends
  the wait in the journal before its batch goes, so a kept batch never sits
  beside an attempt that could still be funded. A restored attempt is never
  ended that way, by any call: the original device may have funded it after
  the backup, so it stays on the payment method's history.
- An executor's staged payment the account inventory lists pending itself,
  from the host's own funding record (a swap), is still handed off; any other
  attempt of the obligation listed pending holds it.
- A block floor kept past an automatic payment's request ends its wait even
  when the request's record is missing, doesn't read or can't be reached: the
  floor is judged on the signed request kept with the attempt (Paykit spec
  7.2, wire 5.6).
- A journal entry marked ended before its handoff that still waits, or that
  holds anything a handoff leaves (a proof, the method's failure, a question
  to the method, a released acceptance), is refused as a corrupt store. The
  method's facts never produce one: facts that only ask again, such as a
  restored copy's, leave the end standing, and the method's proof or failure
  clears it, so an in-place restore over such facts goes through.
- `resolve_attempt` with `Resolution::Done` on a restored staged payment no
  longer fails as a corrupt store: the restored copy's staged flags are
  settled before its acceptance is released.
- A user's staged payment keeps the earlier attempts whose doubt the user
  confirmed when it was opened, `unknown` ones included. A doubt found when its wait ends beyond those
  writes it `failed`, held for the user, so the next payment asks for the
  confirmation (Paykit spec 7.1, 7.2).

## [0.2.0-rc1] - 2026-12-14

First published build of Paykit v0.2, for integration work. It is not a
launch candidate.

- Paykit v0.2 on the Pubky Dispatch, as `specs/v0.2/` describes: payment
  requests, attempts on claims, Allowances, recurring requests, Private
  Payment Lists, receipts, backup and restore, through the new Swift and
  Kotlin surface (`WalletEnrollment`, `WalletHost`, `NativeWallet`, and the
  host's `WalletStore`, `WalletHomeserver` and `PaymentMethod`).
- An app that holds the user's identity key can approve its own enrollment
  with `WalletHost.approveOwnEnrollment`, and take over signing on this
  device with `WalletHost.restoreOwnSigner` once the user confirms.
- `NativeWallet` manages contacts: `allowList`, `admits`, `keepPeer`,
  `removeKeptPeer`, `removeReply`, `block` and `unblock`.
- `billingPeriodAt` names the Billing Period of a recurrence at a given time,
  for the period payment calls.
- No migration from v0.1: v0.1 state, Allowances and recurring requests do
  not carry over (Paykit spec 16), and v0.1 and v0.2 apps cannot pay each
  other.
- Needs a Pubky Dispatch service to run against.
- The Swift module, Kotlin package and native library keep the `paykit`
  names, so an app links v0.1 or v0.2, not both.
- Update the locked `serde_json` dependency to 1.0.157.
- The entries under Unreleased below belong to the v0.1 line, which `master`
  held until v0.2 was merged into it.

## [Unreleased]

### Added

- Pubky app profile writes: `fetch_pubky_profile_with_revision`, `publish_pubky_profile`, `upload_pubky_app_avatar`, `delete_pubky_profile` and `pubky_app_profile_session_capabilities` let an app edit the shared `/pub/pubky.app/profile.json` and its avatar.
- React Native package `@synonymdev/react-native-paykit` in
  `paykit-react-native/`, generated from the `paykit-ffi` UniFFI metadata with
  uniffi-bindgen-react-native. It exposes the same SDK surface as Swift and
  Kotlin, but TypeScript names keep the `Ffi` prefix (`FfiPaykitSdk`,
  `FfiSdkStateBlobStore`, and so on). It requires the React Native New
  Architecture, supports React Native 0.78 and later (including 0.80 and
  later, Expo SDK 54 and later) and 64-bit Android only (`arm64-v8a` and
  `x86_64`), and is published to npm by the `npm Package` workflow.
- `SignupCodeRejected`, `PaykitSdkError::is_signup_code_rejected` in Rust and
  the `identity/signup_code_rejected` error code in Swift and Kotlin report a
  signup code that the homeserver refused as missing, malformed, unknown or
  already used during `sign_up` or `approve_auth`.
- `claim_payment_request_for_preparation` in Rust and
  `claimPaymentRequestForPreparation` in Swift and Kotlin reject blocked
  counterparties before App Registry access and atomically recheck that policy
  when claiming a Payment Request for preparation.
- `PaymentRequestRecord` exposes `proposal_recorded_at` and
  `acceptance_recorded_at` in Rust, and `proposalRecordedAt` and
  `acceptanceRecordedAt` in Swift and Kotlin. They are the local times this
  device stored the proposal and the recorded Acceptance; their meaning depends
  on the local role.
- `paykit_sdk::payment_proof_event_len` in Rust and `paymentProofEventLen` in
  Swift and Kotlin return the exact byte length of the Payment Proof Event
  Message that `submitPaymentProof` would queue, so payers and payees can check
  it against the 1000-byte limit before payment approval or before offering a
  method. It takes the local (sending) App ID from `PaykitSdkConfig`, not the
  submission's `payment_app_id`. It is a measurement, not a validity check.
- `accept_pending_allowance_proposals` in Rust and
  `acceptPendingAllowanceProposals` in Swift and Kotlin accept up to a limit of
  one counterparty's pending Allowance proposals in one transaction, with work
  bounded by a per-link record cap instead of the link's whole history.
- `EncryptedLink::prepared_private_send_slot` and `PreparedPrivateSendSlot`
  report whether the destination slot of a prepared send is free, already holds
  that exact ciphertext, or holds another packet.
  `EncryptedLink::skip_published_write_slots` moves the next write slot and
  sending nonce past packets already stored on the link's write stream, and
  `EncryptedLink::next_write_slot_path` reports the slot the next packet uses.

### Changed

- Update the locked `serde_json` dependency to 1.0.157.
- A first Pubky app profile for an identity with nothing under `/pub/pubky.app/` is created on Pubky social v1, without pubky.app's migration flag. The identity's own profile, follows and avatar also follow social v1 when it has a social v1 profile but no flag, and a profile delete removes the pubky.app (v0) copy before the social v1 profile, and `upload_pubky_app_avatar` returns a protocol error for an identity with no profile yet.
- Before a send run first encrypts on an Encrypted Link, the SDK moves the
  link past write slots that already hold packets and stores the advance, so
  it never prepares a ciphertext for a used slot. That first send is published
  on the slot found free. Other prepared sends, including ones restored from
  storage, check their destination slot first. A slot that already holds the
  same ciphertext counts as sent without a second write. A slot that holds
  another packet is never overwritten: the SDK moves the link past the stored
  packets and prepares the message again on the next free slot. A message that
  meets a second taken slot in the same run waits for the normal retry backoff.
  Each send costs one extra `HEAD` request to the sender's own homeserver when
  the next slot is free.
- `EncryptedLink::send_private_application_message_json` and the `paykit-lib`
  send helpers built on the same path, such as `set_private_payment_list`,
  move the link past write slots that already hold packets before they
  encrypt. This also costs one `HEAD` request per send.
- A payee no longer marks a Payment Request invalid when it stores an
  otherwise-valid Acceptance after its local proposal expiry, such as an
  in-time Acceptance fetched late. Later Payment Proofs are recorded and the
  payee can cancel. Records are re-derived from the event log, so after
  upgrading, requests a wallet showed as invalid may now appear as `Accepted`,
  `ProofSubmitted` or `ActiveRecurring`.
- `sign_up` in Rust and `signUp` in Swift and Kotlin report network failures,
  5xx and 429 answers, and failed PKARR publishes or resolves as transport
  errors instead of identity errors. This covers the homeserver record lookup
  before signup, the signup request, the record republish for an existing
  account, and the grant exchange of the sign-in that follows. A malformed
  homeserver record stays an identity error. The grant exchange of `sign_in`
  and `signIn` does the same. External auth flows and `approve_auth` keep their
  identity errors.
- Identify an outbound Private Application Message larger than the pubky-noise
  message size (1000 bytes) with `PaykitSdkError::is_message_too_large` and the
  `message_too_large` FFI protocol code. It is still a `Protocol` error, and
  its context now carries the message and limit byte counts. Proposing a
  Payment Request and submitting a Payment Proof check the size before link
  readiness, so a not-ready link no longer hides the size error, and nothing is
  queued. `propose_payment_request_with_id` refuses oversized terms before it
  checks earlier use of the Payment Request ID.
- `PaykitSdk.stateRevision` in Swift and Kotlin, and `FfiPaykitSdk.stateRevision`
  in React Native, no longer wait for other calls on the same handle when the
  SDK uses callback storage. While another call holds the storage lock (a
  state transaction, or another `stateRevision` still reading on another
  thread), they throw the retryable `SharedStateBusy` error with code
  `state_transaction_in_progress`. Previously they blocked until that call
  finished, which could deadlock React Native. Retry after the other call
  finishes.

### Fixed

- `sign_up` in Rust and `signUp` in Swift and Kotlin no longer move an identity
  to another homeserver. They fail with a policy error, before anything is sent
  to the homeserver or published, when the identity's homeserver record names a
  different homeserver. A record lookup error also fails the sign-up. The check
  adds PKARR lookups, which take longest for a first-time signup.
- A platform callback (`SdkStateBlobStore`, `SdkPubkySessionProvider` or
  `SdkPaymentAdapter`) that throws an error other than `PaykitError` (Swift) or
  `PaykitException` (Kotlin) now returns a `Storage` error with code
  `unexpected_callback_error` instead of panicking in Rust. Previously the panic
  reached the app as an internal panic error that included the platform error
  text, and a throw from `SdkStateBlobStore` left that SDK handle failing every
  later call with `state_transaction_lock_poisoned`.
- `resolve_public_payment_request` in Rust and `resolvePublicPaymentRequest` in
  Swift, Kotlin and React Native now fail with a policy error for a blocked
  counterparty, before its App Registry is read, instead of resolving its
  Payment Request.
- In the Rust-only SSE-assisted private intake API (`start_private_intake` and
  `PrivateIntakeSupervisor`), one Linked Peer or pending Encrypted Link
  Handshake peer with no resolvable Pubky homeserver no longer makes
  `start_private_intake` fail for every peer, and no longer freezes a running
  supervisor's peer set while marking every stream `Stale`. That peer reserves
  no stream, is reported `Stale` in health, and is retried on each topology
  refresh.

### Integration

- Use the guarded preparation API before preparing payment, and compare its
  returned proposal and applicable Billing Period with the approved terms.
  Existing acceptance, authorization and execution checks remain required. The
  legacy execution-claim API retains compatibility behavior without this guard.
- Use bindings and native libraries generated from the same SDK release. The
  corrected FFI method documentation changes a UniFFI compatibility checksum;
  mixing earlier bindings or native libraries fails SDK initialization. Payment
  behavior and callable signatures are unchanged by the documentation update.
  Mocks and conformers of the generated SDK interfaces must implement the new
  preparation-claim method.
- The corrected payment accounting, Payment Request Acceptance, and backup
  restore FFI documentation also changes UniFFI compatibility checksums.
  `allowanceAccountingState` returns null only when no accounting state exists;
  state that requires reconciliation is returned. Payment behavior and callable
  signatures are unchanged.
- The payment accounting guidance now documents the manual Payment Request
  payment sequence, one trusted time for automatic Acceptance, what counts as a
  definitive `Failed` outcome on each Rail, and how to reconcile after restoring
  an older backup without paying twice.
- Before signing up an imported or unknown key, call `republishIdentity`. On
  `true`, sign in and never fall back to sign-up automatically; on `false`,
  sign-up is safe; on an error, retry later. Treat a policy error from sign-up
  as "this identity lives on another homeserver" and sign in instead.
- Branch on sign-up and sign-in errors by category and code. Retry a
  `transport` error later; after any sign-up failure, retrying with the same
  identity, homeserver and signup code is safe. On `signup_code_rejected`, ask
  for a code without telling the user to discard theirs. Never fall back from
  a failed sign-in to sign-up automatically; call `republishIdentity` to tell
  a missing record from a transient failure. Wallets that catch identity
  errors from these calls must also handle transport errors. The updated
  `signUp` and `signIn` documentation changes UniFFI checksums, so regenerate
  the bindings and native libraries together.
- Regenerate bindings and native libraries together: the new Payment Request
  record fields change the generated record layout, so do not mix them with
  earlier builds. Payees should not count payment evidence earlier than the
  proposal record time minus a payment-method tolerance as paying a request;
  see the Payment time and attribution rule in `specs/payment-requests.md`.
- Throw `PaykitError` (Swift) or `PaykitException` (Kotlin) from platform
  callbacks to keep a specific error variant and code.
- Regenerate bindings for `paymentProofEventLen` and the message size
  documentation on `proposePaymentRequest`, `submitPaymentProof`,
  `PaymentRequestTerms` and `PaymentProofSubmission`. Protocol errors have a new
  code value, `message_too_large`; apps that branch on codes should handle it.
- The Pubky HTTP client verifies HTTPS hosts only against the `webpki-roots`
  list, not the operating system trust store. If you use your own HTTPS
  homeserver or auth relay, confirm its certificate chain ends in a root that
  `webpki-roots` 1.0.11 still includes. A chain that ends only in a removed root
  now fails TLS verification.
- Rust integrators must update their own `Cargo.lock`, because Cargo ignores the
  lockfile of a dependency. Confirm `webpki-roots` and `webpki-root-certs` resolve
  to 1.0.10 or later and `rustls-webpki` to 0.103.16 or later. Swift, Kotlin and
  React Native apps get these versions by updating to a release built from this
  repository's lockfile.

### Security

- Update `rustls` from 0.23.45 to 0.23.46 for upstream TLS security fixes.
  Swift, Kotlin and React Native apps need a release rebuilt with this version;
  Rust integrators must update `rustls` in their own `Cargo.lock`.
- Update `webpki-roots`, `webpki-root-certs` and `rustls-webpki` so the Pubky HTTP
  client no longer trusts the distrusted emSign G3 certificate paths
  (RUSTSEC-2026-0381, RUSTSEC-2026-0382, RUSTSEC-2026-0383). Requests that use
  the platform verifier, such as pkarr relay lookups and grant logout over ICANN
  HTTPS, keep following the operating system trust store on iOS and Android. The
  `webpki-roots` update also brings upstream root store changes. It removes 22
  roots in total, including `DigiCert Global Root CA`,
  `COMODO Certification Authority`, `GTS Root R2`, `QuoVadis Root CA 2` and
  `QuoVadis Root CA 3`, and adds SECOM TLS 2024 and Telia TLS v3 roots.

## [0.1.1-rc1] - 2026-10-20

### Added

- `private_message_scheduling_snapshot` in Rust and
  `privateMessageSchedulingSnapshot` in Swift and Kotlin return linked peers and
  pending outbound counterparties from one fresh shared-storage operation.
- `read_payment_requests` in Rust and `readPaymentRequests` in Swift and Kotlin
  return identity status and a counterparty's Payment Requests together. An
  optional expected-payer check rejects an identity mismatch before listing
  requests can refresh durable identity or key bindings.

### Changed

- Reduce shared-state reads during Payment Request execution claims, acceptance,
  and Payment Proof submission while preserving authorization checks,
  independently durable commits, and uncertain-write recovery.
- Rebuild Swift and Kotlin bindings and native libraries together. There are no
  wire-format, capability, or stored-state changes.

### Integration

- Apps must call the new combined-read APIs to use their scheduling and request
  read improvements. Results do not authorize payments and must not be reused
  across mutations or identity/session changes. Retain authoritative request,
  quote, and proof checks.
- Use matching generated bindings and native libraries. Mocks implementing the
  generated SDK interface must implement the two new methods.

## [0.1.0] - 2026-10-16

### Changed

- Use Pubky Noise 0.1.0 and Pubky SDK, testnet, and Homeserver 0.16.2.
  Noise HTTP read failures remain transport errors, including 408, 429, and
  5xx responses; they do not invalidate Encrypted Link state. Retry policy
  remains the caller's responsibility.
- Pubky Auth helpers retain shared-secret, bare-grant requests and their
  existing pending-state format. HPKE approval envelopes are rejected rather
  than treated as shared-secret requests. Swift and Kotlin binding APIs are
  unchanged.
- Update the locked Rustls dependency to 0.23.45.
- Pubky shared-state storage now requires Homeserver 0.16.2+ with GCS on every
  serving instance. Pending writes are reconciled by confirmed exact-ciphertext
  republication under the state lock instead of a five-minute cooldown. Failed
  reconciliation remains pending. Reconciliation adds no marker file, allowing
  an equal-accounted-size replacement at full quota; lease durations and
  save-before-send are unchanged. Generation conflicts require a fresh operation. No state-format
  or binding API change is required.

## 0.1.0-rc77 - 2026-10-15

### Fixed

- Public file and text fetches and URI helpers accept percent-encoded Pubky URIs
  returned by directory listings, including paths with spaces, Unicode and literal
  percent signs, without encoding them a second time.

### Security

- Public Pubky URI parsing, resolution, listing, file fetches and Paykit blob
  deletion reject decoded backslashes and ASCII control characters instead of
  allowing URL parsing to reinterpret the requested resource.
- Parse errors for a counterparty's public Encrypted Link recovery marker and
  for any identity's public Paykit App Registry no longer echo the remote
  document (the marker or registry `kind`, App IDs, Payment Endpoint Identifier
  keys, and serde error fragments quoting the JSON) into
  `PaykitSdkError::LinkObservation` or `Protocol` contexts, generated
  Swift/Kotlin exception messages, or the private receive intake report. The
  contexts are now static labels and the serde cause is dropped.
- Payment Request and Payment Proof validation errors no longer echo decrypted
  field values. The unsupported Recurrence unit error is now static, and the
  Payment Endpoint Identifier forbidden-character error reports only the code
  point and byte offset instead of the character and the whole identifier.
  Event ID and Payment Request ID errors no longer include the UUID parser's
  text either, so their wording cannot depend on that crate. So text a
  counterparty sends over the Encrypted Link no longer reaches
  `validation_error()`, the persisted parse error, or the `invalid_reason`
  field the bindings expose. The same messages are rejected as before, with
  the same error variants.

## 0.1.0-rc76 - 2026-10-14

### Fixed

- Public directory pagination preserves percent-encoded paths and cursors and
  checks progress using decoded storage-path byte order, matching Homeserver
  listings for non-ASCII names and literal percent signs.

### Security

- `evaluate_allowance_candidates` derives a counterparty's Allowance history
  once per call instead of once per Allowance, so each unanswered Allowance
  proposal a counterparty sends no longer adds a full pass over that history
  to every evaluation. Results and watermarks are unchanged.
- Validating the wallet accounting ledger took time quadratic in its size, and a
  linked counterparty can add Allowance watermark rows without a user decision.
  Validation, which runs whenever stored SDK state is loaded or saved, and the
  watermark merge on reconcile and backup restore now take linear time.

## 0.1.0-rc75 - 2026-10-14

### Added

- `list_pubky_directory_page` in Rust and `listPubkyDirectoryPage` in Swift and
  Kotlin for bounded, shallow public-directory pages with validated cursors.
  Continue until an empty page and restart to discover earlier insertions;
  the entry limit does not bound Pubky's response buffering.
- `import_contacts` in Rust and `importContacts` in Swift and Kotlin to atomically
  add missing, unblocked contacts for an expected identity. Existing labels and
  metadata are preserved; retained peer blocks prevent removed contacts from
  being re-added. No markers are published, peers unblocked or payments approved.
  Apps mocking the generated SDK interface must implement both new methods.
- Provided method `StorageTransaction::has_payment_request_execution_claims`,
  which reports whether any Payment Request execution claim is held for one
  counterparty. It has a default, so existing implementors keep compiling, but
  the default exports the full storage state on every call, so custom adapters
  should override it.

### Security

- Private receive no longer re-derives a counterparty's whole Payment Request
  history for every received message unless the local identity holds a Payment
  Request execution claim with that counterparty. It also no longer re-parses
  every stored Delivery Confirmation for each received Event Message. Both costs
  grew with the counterparty's retained history, which has no item limit once
  the local identity has chosen that counterparty, so receiving its messages one
  by one took quadratic time. Per-message cost still grows with retained state:
  while a claim is held (including for the life of a recurring Payment Request
  the wallet pays), intake still re-derives that history, intake still copies
  the counterparty's stream items and outbound messages, and storage adapters
  that load or save the whole state do so in each transaction.

## 0.1.0-rc74 - 2026-10-12

### Added

- `forget_peer` in Rust and `forgetPeer` in Swift and Kotlin, which deletes what
  a `Blocked` counterparty sent when the local identity never acted on it and
  so releases it from its retained private stream item limit. It is local and
  irreversible and applies to every Paykit App on the identity. It removes the
  received private stream items with their Event Message dedupe and Receipt
  Access records and the local Delivery Confirmations for them. It is refused
  with `Policy` when the local identity has payment history with that
  counterparty (a queued or sent Payment Request or Allowance Event Message, an
  execution claim, a wallet accounting occurrence or association, or a
  retrieved Receipt), because those records name only ids the counterparty
  could send again with different terms. Such a counterparty stays refused if
  it is at the limit. Receipt Access that was never retrieved is deleted with its
  Receipt Decryption Key. Apps that mock the generated SDK
  protocol or interface must add the method.

### Changed

- **Breaking (Rust and FFI API):** `restore_backup_state` and the FFI
  `restoreBackupState` and `restoreBackupString` take a required
  `RestoredLinkPolicy`. `Resume` keeps the previous behavior. `RequireRecovery`
  discards saved Encrypted Link and handshake snapshots, lists the affected
  peers in `recovery_required_peers`, and leaves their queued private messages
  waiting for a fresh Encrypted Link Handshake. The backup format is unchanged.
- **Breaking (Rust and FFI API):** `accept_allowance`,
  `accept_payment_request`, and `claim_and_accept_payment_request`, and the FFI
  `acceptAllowance`, `acceptPaymentRequest`, and
  `claimAndAcceptPaymentRequest`, take a required
  `expected_proposal_stream_item_id` (`expectedProposalStreamItemId`): the
  `proposal_stream_item_id` of the record whose terms were approved, as
  displayed. Acceptance is refused with `Policy` when the current proposal for
  that id is a different stream item, so an approval cannot land on terms that
  replaced the approved ones after `forget_peer`.
- Identify the retained private stream item limit refusal with
  `PaykitSdkError::is_retention_limit_reached` and the `retention_limit_reached`
  FFI policy code. It is still a `Policy` error and the generated Swift/Kotlin
  error shape is unchanged.

### Fixed

- `observe_state` reports an unbound stored Noise key separately from an
  identity or key mismatch. Callers must initialize with a private-link-capable
  session before observing private state; a rejected observation leaves storage
  unchanged.

### Security

- Restoring a backup older than the last private send and resuming its links
  reused a transport key and nonce and overwrote a published outbox slot. The
  SDK cannot tell whether a backup is current, so apps must now choose: pass
  `RequireRecovery` for an old or uncertain backup, and `Resume` only when no
  runtime for this identity sent or received private messages after the export.
- Approving a signup auth request no longer moves an identity that has a
  homeserver record to the homeserver chosen by the requester. `approve_auth` and
  `approve_auth_with_companion_claim` in Rust, and `approveAuth` and
  `approveAuthWithCompanionClaim` in Swift and Kotlin, now look up the approving
  identity's homeserver record before anything reaches the requester. A request
  naming a different homeserver fails with a policy error. A request naming the
  published homeserver is approved without signing up or republishing. A record
  that no longer resolves but is still cached by a relay or the client fails the
  approval until `republish_identity` (`republishIdentity`) rebroadcasts it, and
  a lookup error fails the approval. Signup still runs when no record at all is
  found for the identity. An identity whose PKARR record names no homeserver is
  not signed up by an approval, because that record can be older than a
  homeserver record. It signs up with `sign_up` (`signUp`) and a homeserver the
  caller already trusts.
- Companion claim approval applies the same checks before the claim is signed or
  delivered and reports a refusal as an invalid request, so a refused signup
  request receives neither the claim nor the grant.
- An account-already-exists answer to that signup now fails the approval instead
  of republishing the homeserver record. `sign_up` (`signUp`), called with a
  homeserver the caller already trusts rather than one taken from the auth URL,
  is unchanged and restores the record. A record that no reachable relay caches
  still counts as none, so a caller that knows an identity's homeserver should
  compare it with the request's `homeserver_public_key` before approving.
- Bound the private stream state one Linked Peer can make the SDK retain on
  its own. The limit applies until the local identity has queued or sent that
  counterparty a Payment Request, a Payment Request Acceptance, a Payment Proof,
  an Allowance proposal, or an Allowance Acceptance, or has it saved as a
  contact; a counterparty it chose this way is not refused for the number of
  retained items. Until then a
  counterparty may have at most 4,096 retained private stream items; a message
  past that limit fails `receive_private_messages` with a `Policy` error and
  stays unacknowledged. Before refusing, the SDK deletes that counterparty's
  Private Payment Lists that a later valid list from the same Paykit App
  superseded, on every storage adapter; nothing else is pruned automatically.
  Re-sends identical to the first stored copy of an Event Message are retained
  at most twice, then confirmed again without new state; conflicting payloads
  are still retained and count toward the limit.

## 0.1.0-rc73 - 2026-10-11

### Added

- `PaykitSdk::observe_state` in Rust and `observeState` in Swift and Kotlin
  for coherent, identity/key-validated display observations of stored Contact
  Records, Linked Peer states, Payment Requests and decrypted Receipts through
  one guarded storage transaction.
- Observations are display-only, not payment authority or a remote freshness
  guarantee. They do not receive peer messages, retrieve Receipts or refresh
  remote authorization. Keep display data scoped to identity and key generation,
  discard it when session access is cleared, and retain authoritative payment APIs.

## 0.1.0-rc72 - 2026-10-08

### Added

- `propose_payment_request_with_id` for callers that persist a Payment Request ID
  before queueing. Matching retries recover the original proposal IDs without
  restoring payment authority or resetting delivery state.

### Changed

- Reuse prepared Encrypted Link Handshake reads within each phase while retaining
  checkpoint, identity, authorization and recovery validation.
- Distinguish invalid published link metadata with `PaykitSdkError::LinkObservation`
  and the `link_observation_failed` FFI error code, preserving transport, storage
  and identity errors.

## 0.1.0-rc71 - 2026-10-07

### Added

- Optional asset-rail conversion rates, such as `usdt-polygon`, which override
  asset-wide rates for accepted endpoints on that rail. Fixed terms can also
  price the requested asset; per-period quotes remain cross-asset only.
- `ConversionRate::for_endpoint` selects the applicable explicit rate. Wallets
  retain amount calculation and settlement verification responsibility.
- Paykit integration skill for coding agents covering shared-identity
  authorization, payment workflows, persistence, and recovery.

### Changed

- Explicitly priced endpoints require manual approval rather than consuming an
  Allowance in the original request amount. Bare cross-asset rate semantics and
  wire shapes are unchanged. Both peers must support rail-specific pricing;
  older peers reject the new selectors, so do not silently downgrade them.

## 0.1.0-rc69 - 2026-10-07

### Fixed

- Return temporary shared-state contention after bounded lock acquisition retries,
  without repeating the acquisition batch as a state revision conflict. Lock expiry
  and uncertain-write recovery waits are unchanged.

## 0.1.0-rc68 - 2026-10-07

### Fixed

- Reject Payment Request claim and acceptance for a freshly observed revoked
  App even if another instance overwrites the authorization cache with older permissions.

## 0.1.0-rc67 - 2026-10-07

### Changed

- Reuse guarded Encrypted Link Handshake state within each phase and combine
  lease acquisition with authorization pinning, reducing shared-state round
  trips while preserving save-before-send and cross-phase validation.

### Fixed

- Retain refreshed counterparty app authorization when Payment Request execution
  claim or acceptance is rejected.

## 0.1.0-rc66 - 2026-10-07

### Added

- Atomic Payment Request execution claim and acceptance through
  `claim_and_accept_payment_request` in Rust and `claimAndAcceptPaymentRequest`
  in Swift and Kotlin. Acceptance is durably queued without waiting for delivery;
  payment preparation and execution retain their ownership checks.

## 0.1.0-rc64 - 2026-10-06

### Added

- Bulk Contact Record removal and peer blocking through
  `remove_contacts_and_block_peers` in Rust and `removeContactsAndBlockPeers` in
  Swift and Kotlin. Busy peers and contacts with public markers are retained.

### Changed

- Batch Encrypted Link Handshake state reads and release the peer lease with the
  final checkpoint, reducing shared-state round trips without changing the
  save-before-send boundary or recovery checks.
- Use published `pubky-noise` 0.1.0-rc12 instead of a Git revision. Persisted
  formats are unchanged from rc63.

## 0.1.0-rc63 - 2026-10-06

### Added

- Atomic Contact Record batch updates through `save_contacts` in Rust and
  `saveContacts` in Swift and Kotlin.
- Optional paired storage and backup revision metadata through
  `observed_backup_state_revision` in Rust and `observedBackupStateRevision` in
  Swift and Kotlin. Historical observations do not replace fresh authorization
  or confirm backup completion.

### Changed

- Combine shared-state reads and checkpoints for payment preparation, private
  message delivery, App Registry publication, and Payment Endpoint cleanup while
  preserving authorization checks, peer leases, and durable message state.
- Batch Payment Request and Allowance record queries and allow independent
  public reads to proceed concurrently.
- Restore Noise handshakes from saved transcripts and stage handshake writes
  before publication. The pre-launch snapshot format changes; apps sharing an
  identity must update together. No legacy snapshot migration is provided.

### Fixed

- Preserve confirmed lock-loss errors as retryable contention without weakening
  uncertain-write handling.
- Validate restored Encrypted Link authorization and retain refreshed app
  authorization when Payment Request validation fails.
- Preserve handshake retry checkpoints when saving shared state fails.

## 0.1.0-rc62 - 2026-10-03

### Fixed

- Process outbound peer batches sequentially so shared-state contention cannot
  consume waiting peers' link leases before publication.

## 0.1.0-rc61 - 2026-10-03

### Changed

- Combine shared-state checks for private message sends, receives, and Payment
  Request preparation while preserving durable ciphertext and peer leases.
- Deliver private-list updates to independent peers concurrently, with ordered
  messages per peer and reservation expiry checked after cleanup.

## 0.1.0-rc60 - 2026-10-03

### Added

- Identity-signed Noise key authorization outside delegated Paykit write scopes.
- SDK verification and persisted peer-generation checks for new and restored
  Encrypted Links, with authorizer publication APIs in Swift and Kotlin.
- Verify each handshake peer's X25519 static key against its signed authorization,
  including on snapshot restore, using Pubky Noise's remote-key API.

### Changed

- Private app setup requires a published key authorization. Key rotation and
  shared-state recovery require the Pubky identity secret and separate authorizer
  capabilities plus an existing protected authorization. They commit replacement
  state, update the App Registry, then publish replacement authorization.
- rc59 persisted integration data is unsupported; rc60 testing requires fresh/reset
  state, not in-place upgrade or migration. See [Backup And Restore](specs/paykit-sdk.md#backup-and-restore)
  for all affected formats and the existing-authorization prerequisite.

## 0.1.0-rc59 - 2026-10-01

### Fixed

- Redact sensitive payment, profile, and shared-state records in Swift and Kotlin
  debug output.
- Report shared state as busy when lock acquisition fails and pending writes
  cannot be ruled out.

## 0.1.0-rc58 - 2026-10-01

### Fixed

- Report competing peer operations as retryable shared-state contention.
- Keep private payment resolution pending while another app owns the peer.
- Preserve transport and protocol failures if recording the failure also
  encounters shared-state contention.

## 0.1.0-rc57 - Unreleased

### Added

- An identity-wide Paykit App Registry with app-owned endpoints and
  identity-wide payment preferences, replacing receiver folders and markers.
- Encrypted Pubky-hosted SDK state shared by authorized apps, including Encrypted
  Links, private messages, requests, and receipts. Swift and Kotlin expose the
  shared-state constructors.
- Delegated Paykit keys and key rotation that preserve identity history while
  relinking counterparties.
- Explicit backup recovery for missing or corrupt Pubky shared state using a
  replacement Paykit key, with relinking and wallet reconciliation.
- Added shared Allowance request matching, exact decimal arithmetic, anchored
  and rolling period calculations, and amount/count/lifetime limit evaluation.
- Added durable SDK Allowance selection, automatic Acceptance, deferred and
  manual-only decisions, user-authorized future Billing Period reassociation,
  atomic manual/automatic payment exclusion, reservations, fresh execution
  handoff checks, outcome accounting, and trusted-time watermarks. Swift and
  Kotlin expose the same accounting APIs. Wallets retain consent, scheduling,
  endpoint verification, external payment idempotency, execution, and settlement
  responsibility.
- Added complete accounting backup/recovery with explicit wallet reconciliation.
  Missing or restored accounting blocks new admissions; known committed usage
  and unresolved attempts are retained, and Payment Proofs never rebuild usage.
- Added the V1 Allowance lifecycle across the Rust library, SDK runtime, and
  Swift/Kotlin bindings, including durable derivation, backup/restore, Event
  ID replay handling, and Encrypted Link recovery behavior.
- Added the Private Message Kinds `paykit.allowance_proposal`,
  `paykit.allowance_acceptance`, `paykit.allowance_rejection`, and
  `paykit.allowance_end` (Event Message semantics). `paykit-sdk` exposes
  `list_allowances`, `allowance_record`, `propose_allowance`,
  `accept_allowance`, `reject_allowance`, and `end_allowance`; the FFI, Swift,
  and Kotlin bindings expose the same surface with `get_allowance` in place of
  `allowance_record`, plus the Allowance record, terms, and state types
  documented in `specs/allowances.md`.
- Documented wallet integration requirements for using accepted Allowances
  with ordinary one-time and Recurring Payment Requests.
- Added optional `allowance_id` reporting to Payment Proofs and their SDK and
  binding records. Rust callers can use `PaymentProof::with_allowance_id` or
  `PaymentProofSubmission` with `submit_payment_proof_submission`; the existing
  SDK `submit_payment_proof` method remains available without attribution.
  Reporting does not authorize payment, prove settlement, or change usage.

### Changed

- Shared private state requires identity-wide `/pub/paykit/:rw` session scope.
  Recovery marker exchange is mandatory; the recovery-marker opt-out is removed
  from Rust, Swift, and Kotlin configuration.
- Encrypted Link paths bind both peers' persistent recovery attempt IDs.
  Snapshots retain those IDs, and recovery leaves retired streams untouched.
  Markers remain after relinking; explicit removal requires a blocked peer.
  Low-level handshake and outbox cleanup APIs take an `EncryptedLinkRecoveryContext`.
- **Rust API:** `PAYKIT_PATH_PREFIX` includes its trailing slash;
  `MAX_ENCRYPTED_RECEIPT_BYTES` is now `ENCRYPTED_RECEIPT_MAX_BYTES`.
  `PaykitAppRegistry::set_noise_public_key` takes the key generation explicitly.
- Counterparty APIs take Pubky identities instead of receiver paths. App Registry
  APIs replace Receiver Markers; publishing and SDK configuration require an
  explicit `PaykitAppId`. Private messages retain their source App ID while
  links and private state are shared across the identity.
- Storage transactions and backups retain the active Noise public key. Custom
  adapters must implement its load/save methods atomically with private state,
  and `renew_paykit_app_operation` must only extend the matching stored lease.
- Upgrade Pubky to 0.14 and Pubky Noise to 0.1.0-rc11. Encrypted Link transport
  packets authenticate the message length and padding while retaining the
  1000-byte application payload limit. Communicating peers must use the same
  transport format.
- Use renewable WebDAV write locks for encrypted shared-state transactions and
  App Registry, profile, and Payment Endpoint updates. Stale-edit checks compare
  resource contents under the lock instead of relying on ETags.
- Unconfirmed shared-state writes leave pending markers and trigger a five-minute
  cooldown before the next state read. This reduces late-write risk but does not
  replace homeserver commit-time lock enforcement.
- **Protocol/API:** conversion/deadline terms and the
  `paykit.payment_conversion_quote` event require support from both peers.
  Callers must establish that support before opting in; the existing broad
  App Registry capabilities do not negotiate this extension. Old strict parsers
  reject these terms. Request/proof initializers and event matches must be
  updated with matching native bindings. No development-format migration is added.
- Startup and backup restore refresh derived inbound parser metadata and add
  newly recognized Event IDs to conflict detection while preserving raw evidence,
  receipt history and transport state. Delivery recovery no longer hides earlier
  Payment Proofs during request derivation.
- **Storage:** The unreleased SDK backup schema and both platform storage
  envelopes remain version 1 and may evolve directly during development. Previous
  development data is unsupported; no migration is provided. Restore cannot
  replace live shared state and requires complete wallet reconciliation; missing
  history never implies zero usage. Custom storage adapters must persist the new
  accounting field and transaction methods atomically.
- **Breaking (Rust API):** `AllowanceAcceptance::new`,
  `AllowanceRejection::new`, `AllowanceEnd::withdrawal`, and
  `AllowanceEnd::accepted` now return `Result` and reject lifecycle messages
  that reuse their causal Event IDs.
- **Wire compatibility:** Payment Proofs carrying `allowance_id` are rejected
  by older closed-world readers. This is a coordinated pre-release schema
  revision, not a backward-compatible extension. The field is omitted when
  attribution is absent; explicit `null` is invalid on the wire.
- **Breaking (Rust API):** Payment Amount, Billing Period, Recurrence, Payment
  Request terms, and all Payment Request event values use validated constructors,
  builders, and read-only accessors in place of public fields and struct literals.
  See the Payment Request API migration guide in `paykit-lib`.
- **Breaking (record construction):** SDK `PaymentProofRecord` literals and
  Swift/Kotlin proof submission and result records include optional Allowance
  attribution.
- Removed backup migration for unreleased Allowance development formats.
  Restore rejects stale stream metadata and missing indexes without replacing
  existing state; current-format raw unsupported evidence remains retained.

### Fixed

- Preserve allocated Noise slots through reservation expiry and backup recovery.
- Serialize key rotation against active session operations and make callback
  storage rotation retries idempotent. Restoring with a replacement key relinks
  peers without discarding payment history.
- Retire unsent private lists atomically with app removal, allow the recorded
  payer app to cancel after one-time proof submission, and remove managed
  endpoints whose replacement failed to publish.
- Report private lists blocked behind failed sends, preserve queue errors during
  cleanup, and isolate unavailable registries when listing history and requests.
- Reject backup restores that would discard retained Payment Request lifecycle
  or conflict evidence, so received Cancellation cannot be undone by restoring
  an older backup and reconciling unchanged payment history.

- Retained repeated and corrective one-time Payment Proofs after `ProofSubmitted`
  when their Acceptance is present. A repeated proof does not represent another
  payment, and reuse of an Event ID with changed bytes still fails closed.
- Kept the first crossing Payment Request Acceptance after payee cancellation;
  a second Acceptance now invalidates history without replacing the first.

## [0.1.0-rc56] - 2026-09-28

### Added

- Payment Request conversion terms, payment deadlines, recurring payee quotes,
  and quote selection on Payment Proofs, exposed through Rust, Swift, and Kotlin.
- An ERC-20 EIP-712 payment-proof profile and interoperability vectors. This
  specifies the proof format, not an EVM verifier.

### Changed

- New wire extensions require coordinated peer support. Persisted rc55 SDK state
  is not supported by rc56.

## [0.1.0-rc55] - 2026-09-15

### Added

- One-shot identity republishing through `PubkySessionBootstrap.republishIdentity`.
  Rebroadcasts an existing signed record unchanged without a secret or session.

### Fixed

- Android builds no longer request the unavailable legacy SDK `tools` package.

## [0.1.0-rc54] - 2026-09-14

### Added
- Expose `PaykitSdk.backupStateRevision` in Swift and Kotlin to detect backup-content changes without treating transient operation leases as wallet changes.
- Allow callers to set a smaller public-file download limit through the SDK and platform bindings.

### Fixed
- Avoid unnecessary SDK writes for empty private receives and unchanged identity or established-link checks.
- Reuse unchanged reservation-backed Private Payment Lists during routine synchronization while preserving outbound retries and conservative republication after restart or relink.

### Changed
- Make `PrivateStreamIntakeReport.receive_batch_id` optional because an empty receive no longer allocates a batch.


## [0.1.0-rc52] - 2026-09-10

### Security
- Bound public response reads while streaming (JSON documents, profile files, Encrypted Receipts, and Encrypted Link recovery markers) and cap directory listing pagination, rejecting non-advancing cursors.
- Keep decrypted private-message plaintext out of parse errors and zeroize FFI auth URL inputs.
- Fail identity refresh and identity-scoped receipt writes when the sign-out generation changed, so concurrent sign-outs cannot cross-write identity state.
- Refuse to supersede a Private Payment List whose send outcome is unknown, preventing transport key/nonce reuse after a failed publish.
- Update `rustls-webpki` to 0.103.15, patching certificate-validation advisories.

### Fixed
- Update `pubky-noise` to 0.1.0-rc8, which rejects malformed outbox packets instead of panicking, and republish the retained prepared packet on send retries.
- Reject Encrypted Receipts above the shared 256 KiB limit at issuance so they cannot be created unretrievable.

### Changed
- `EncryptedLink`/`EncryptedLinkHandshake::snapshot` and `serialize` now return `Result`; `EncryptedLink::retry_pending_send` recovers a retained prepared send.
- Export `MAX_ENCRYPTED_RECEIPT_BYTES`.

## [0.1.0-rc51] - 2026-09-04

### Fixed
- Preserved Payment Request history and payer/payee roles when inbound and
  outbound request lifecycles interleave.

## [0.1.0-rc50] - 2026-08-31

### Added
- Added explicit local-only session forgetting for offline recovery without
  implying remote grant revocation.

### Fixed
- Cached restored Pubky grant sessions so repeated or concurrent SDK calls do
  not rotate and invalidate each other's bearer credentials after restart.
- Normal SDK sign-out now revokes the Pubky grant before clearing local session
  access and identity-scoped state, and preserves local state when live access
  is unavailable so revocation can be retried.

## [0.1.0-rc49] - 2026-08-28

### Added
- Add keep consumer rules for JNA types UniFFI needs under R8.

## [0.1.0-rc48] - 2026-08-26

### Changed
- Upgraded Pubky to `0.11.0` and moved session bootstrap and external auth to
  revocable grant sessions with proof-of-possession credentials.
- Added secure save and resume support for pending Pubky grant auth requests.
- Session bootstrap now requires a stable app-owned Pubky client ID and accepts
  only grant-backed sessions and grant auth URLs.
- Grant signup approval now creates the identity on the requested homeserver
  before issuing the application grant.

## [0.1.0-rc47] - 2026-08-26

### Fixed
- The Android AAR now also ships targeted R8 consumer keep rules for the UniFFI/JNA FFI surface, in addition to the existing rustls platformverifier keep.

## [0.1.0-rc46] - 2026-08-20

### Fixed
- Configured the canonical Git LFS endpoint so Swift Package Manager can fetch
  Android native artifacts through its local source-control mirror.

## [0.1.0-rc45] - 2026-08-20

### Fixed
- Republished complete iOS and Android binding artifacts so package consumers
  can resolve the release from a clean cache.

## [0.1.0-rc44] - 2026-08-20

### Fixed
- Kept locally accepted or rejected incoming Payment Requests out of the
  actionable queue after their private response was queued locally.
## [0.1.0-rc43] - 2026-08-05

### Fixed
- Rejected invalid local Pubky testnet hosts before constructing the native
  client, avoiding a panic for malformed configuration.

## [0.1.0-rc42] - 2026-08-05

### Changed
- Simplified binding-layer Pubky network configuration so production remains
  the default and setting a local testnet host opts into local testnet.

## [0.1.0-rc41] - 2026-08-04

### Added
- Exposed explicit production and local-testnet Pubky client configuration to
  Swift and Kotlin consumers, including custom DNS hostname and IPv4 support
  for emulator-hosted test environments.

## [0.1.0-rc40] - 2026-07-27

### Fixed
- Published Android libraries with stable GNU build IDs.

## [0.1.0-rc39] - 2026-07-21

### Fixed
- Republished the iOS and Android release artifacts under a fresh release
  candidate after the Android `0.1.0-rc38` package upload ended in an
  immutable GitHub Packages artifact conflict.

## [0.1.0-rc38] - 2026-07-20

### Added
- Private payment resolution now returns an opaque Private Payment List version
  and accepts the last consumed version, returning a distinct waiting status
  until a newer complete list is available.

### Changed
- **Breaking (Rust API):** `PaykitSdkError::NotFound`, `Protocol`, `Policy`,
  and `RecoveryRequired` changed from tuple variants (`NotFound(String)`) to
  struct variants (`NotFound { context: String, source: Option<anyhow::Error> }`),
  matching the other four variants. Update constructions to
  `NotFound { context: msg, source: None }` and patterns to
  `NotFound { context, .. }`. The generated Swift/Kotlin error shape is
  unchanged.
- A missing Encrypted Receipt during `retrieve_receipt` now surfaces as the
  `not_found` FFI error code instead of `transport_error`.
- FFI exception messages are redacted:
  - anyhow cause chains carried in the SDK error's `source` (which can carry
    request URLs and response bodies) are no longer rendered into exception
    text; the only `source` that survives the FFI conversion is a
    `PaykitFfiError` stashed by paykit-ffi's own callback plumbing,
    recovered by downcast (see Fixed).
  - Receipt Locations no longer appear in storage/retrieval error messages.
  - These Receipt and Receipt Access error paths now use static labels: the
    shared version/kind check (which also backs the Payment Request event
    wire parsers), the encrypted-envelope serde, base64, and nonce-length
    checks, the decrypted-plaintext and Receipt Access JSON parses, the
    fetched-body UTF-8 check, Receipt Decryption Key validation, and
    backup-restore encrypted-receipt validation. Values from those paths no
    longer reach generated Swift/Kotlin exception text. Private Payment
    List parsing and the SDK's outbound private-message validation still
    embed offending values in error contexts; redacting those is a known
    follow-up.
- Rust SDK errors converted from `paykit_lib::PaykitError::InvalidData` no
  longer retain the structured source chain: the lib-to-SDK conversion drops
  the `source` before the FFI boundary, so `Error::source()` returns `None`
  and `Debug` output no longer renders the dropped cause chain. Detail that
  a lib call site folds into the `context` string itself is unaffected by
  this conversion and still appears in `Display`/`Debug`.
- Split public and private payment resolution across the SDK and platform
  bindings. Each mode now has distinct receiving details, endpoint candidates,
  adapter callbacks, statuses, and result types.

### Fixed
- Platform callback errors now survive the FFI -> SDK -> FFI round trip
  losslessly for all eight error variants: the original variant, custom
  machine-readable code, and reason are recovered by downcast instead of
  degrading to the variant's generic code.

### Removed
- Removed mixed contact-payment resolution and implicit private-to-public
  fallback. Applications now choose public or private payment resolution
  explicitly.

## [0.1.0-rc37] - 2026-07-17

### Added
- Receiver Markers now publish a receiver-scoped Noise public key. The SDK
  discovers that key before establishing an Encrypted Link, so private path
  derivation no longer requires access to the Pubky identity secret key.
- SDK and FFI session access now carry a separately persisted receiver Noise
  secret key, including secure-storage import/export support in the bindings.

### Changed
- Encrypted Link, handshake, and recovery path derivation now use receiver
  Noise keys while retaining Pubky identity keys solely for homeserver routing
  and receiver-pair domain separation.
- Encrypted Link snapshots now include the counterparty receiver Noise public
  key so existing links can be restored without repeating public discovery.
- Session signup, signin, auth completion, and import require the receiver Noise
  key explicitly so reauthentication can reuse it. Ring- or server-owned Pubky
  identities remain private-link-capable without exposing the identity secret.
- Identity status now reports the optional persisted public key and live-session
  availability directly, removing redundant capability enums and flags.

## [0.1.0-rc36] - 2026-07-14

### Fixed
- Corrected Android certificate verification so unavailable CRL status does
  not masquerade as explicit certificate revocation during Pubky Auth relay
  delivery. Explicit revocation and unrelated validation failures remain
  fail-closed.

## [0.1.0-rc35] - 2026-07-14

### Added
- Added high-level application-defined companion claim approval for
  `pubkyauth://` requests, including request-bound identity signatures,
  claim-specific relay delivery, and fail-closed AuthToken ordering.
- Exposed generic companion claim inputs and distinct approval errors in the
  generated Swift and Kotlin bindings, leaving application payload schemas and
  capability choices to SDK integrators.

## [0.1.0-rc33] - 2026-07-08

### Changed
- Public Payment Endpoints, private message paths, receipt locations, recovery
  markers, Paykit Profile paths, Contact Record paths, and Paykit blob paths
  are now scoped under explicit receiver paths.
- Encrypted Link and handshake snapshots now persist receiver scope with the
  underlying Noise state and reject restore into mismatched receiver paths.
- SDK and FFI session bootstrap now require caller-provided
  `requiredSessionCapabilities(config)` scopes instead of exposing a broad core
  Paykit capability helper.

### Removed
- Removed default Paykit profile/contact path constants and broad core session
  capability helpers. Apps must pass an explicit receiver path/config.
- Removed the unmaintained `paykit-react-native` package. Supported platform
  bindings are Swift and Kotlin.

## [0.1.0-rc32] - 2026-07-07

### Fixed
- Serialized recovery-marker outbox cleanup under the peer link operation lease,
  preventing concurrent relink handshakes from losing their first message.
- Allowed newer recovery markers to recover stale pending handshakes after the
  peer link operation freshness window.

## [0.1.0-rc31] - 2026-07-06

### Fixed
- Rebuilt and republished SDK/FFI release artifacts so the Swift Package
  manifest checksum matches the uploaded `Paykit.xcframework.zip` asset.

## [0.1.0-rc30] - 2026-07-06

### Fixed
- Rebuilt SDK and FFI release artifacts for the Encrypted Link recovery outbox
  cleanup release.
- Stabilized recovery marker testnet coverage around second-precision marker
  freshness.

## [0.1.0-rc29] - 2026-07-05

### Fixed
- Published release artifacts that include Encrypted Link recovery outbox
  cleanup for delete/recreate identity flows.

## [0.1.0-rc28] - 2026-07-05

### Fixed
- Remote Encrypted Link recovery markers no longer reset an already in-progress
  recovery handshake, preventing peers with mutual recovery markers from
  repeatedly restarting relink attempts.
- Fresh recovery handshakes now clear the local encrypted outbox so peers do not
  read stale ciphertext left at deterministic private stream paths after an
  identity is deleted and recreated.

## [0.1.0-rc27] - 2026-07-04

### Fixed
- Stored Encrypted Link handshakes that restore but fail to advance now mark
  the peer recovery-required so `ensure_link_with_peer` can start a fresh
  handshake instead of retrying the same stale snapshot.

## [0.1.0-rc26] - 2026-07-03

### Changed
- SDK and FFI Pubky auth start/resume helpers are now async so Ring auth flows
  start inside the UniFFI Tokio runtime on mobile.

### Fixed
- `ensure_link_with_peer` now starts a fresh deterministic Encrypted Link
  handshake in the same call after a stale stored handshake fails to restore and
  marks the peer recovery-required.

## [0.1.0-rc25] - 2026-07-02

### Changed
- Pubky secret key derivation now matches Pubky/Ring BIP39 behavior:
  SDK and FFI helpers derive from a BIP39 seed or mnemonic by using the first
  32 bytes of the BIP39 seed with an empty passphrase, instead of Paykit
  runtime-label HMAC derivation.

## [0.1.0-rc23] - 2026-07-02

### Fixed
- `ensure_link_with_peer` now starts a fresh deterministic Encrypted Link
  handshake when a peer is already marked recovery-required, instead of
  restoring stale local link or handshake snapshots.

## [0.1.0-rc21] - 2026-06-23

### Added
- Added the `paykit-sdk` crate, a stateful Pubky-backed runtime for Paykit
  identities, public endpoint publication, Encrypted Links, private streams,
  Private Payment Lists, Payment Requests, Receipts, contacts, profiles, and
  SDK-managed backup/restore.
- Added SDK FFI bindings for iOS and Android, including session bootstrap,
  state blob storage, payment adapter callbacks, contact payment resolution,
  private list publication, Payment Request flows, Receipt flows, profile/blob
  helpers, and backup export/restore.
- Added Encrypted Link Recovery Marker helpers and paginated Pubky public
  directory reads in `paykit-lib`.
- Added `specs/paykit-sdk.md` and `specs/paykit-sdk-bindings.md` to document
  the SDK architecture and mobile binding direction.

### Changed
- Public and private payment coordination now keeps durable runtime concerns in
  `paykit-sdk`, while `paykit-lib` remains the stateless protocol/Pubky helper
  crate.
- Mobile bindings now expose SDK-level workflows for the main Bitkit integration
  paths instead of requiring apps to compose low-level protocol operations.
- Pubky profile fallback now tolerates invalid optional profile fields by
  dropping those fields while preserving usable profile data.

## [0.1.0-rc19] - 2026-06-17

### Fixed
- Published Android native symbols from a reproducible release workflow with
  normalized release tags and pinned bindgen tooling.

## [0.1.0-rc18] - 2026-06-15

### Fixed
- Published stripped Android bindings with separate native debug symbols and
  16 KB LOAD alignment for all packaged ABIs.

## [0.1.0-rc12] - 2026-06-03

### Added
- Encrypted Receipt APIs in `paykit-lib`: `ReceiptDraft`, `Receipt`,
  `PreparedReceipt`, `ReceiptAccess`, `ReceiptDecryptionKey`,
  `prepare_receipt`, `store_prepared_receipt`, `send_receipt_access`,
  `parse_receipt_access_json`, and `decrypt_receipt`.
- Payment Request APIs in `paykit-lib`: request/proof/event types, send helpers,
  `parse_payment_request_event_message`, and stateless proof/request validation.
- FFI private stream and receipt exports in `paykit-ffi`:
  `FfiPrivateApplicationMessage`, `FfiReceiptDraft`, `FfiReceipt`,
  `FfiReceiptAccess`, `FfiPreparedReceipt`,
  `paykit_receive_private_application_messages`, `paykit_prepare_receipt`,
  `paykit_store_prepared_receipt`, `paykit_send_receipt_access`,
  `paykit_receipt_location`, and `paykit_decrypt_receipt`.
- FFI and React Native Payment Request exports for typed event records, send
  helpers, raw event parsing, canonical event serialization, and stateless
  proof/request correlation validation.

### Changed
- **BREAKING:** `paykit-lib` now treats Pubky as the only supported transport.
  Public Payment Endpoint APIs accept concrete Pubky SDK handles (`PubkySession` for
  writes and `PublicStorage` for reads) instead of generic transport traits.
- Private Application Messages now use
  `EncryptedLink::receive_private_application_messages` as the low-level
  ordered receive API. Typed receive/routing helpers belong in a future
  SDK/runtime layer.
- The private endpoint-sharing protocol and APIs now use
  `PrivatePaymentList`, `set_private_payment_list`, and
  `paykit.private_payment_list`.
- Receipt structs and wire JSON now use `payment_reference` and optional
  `PaymentAmount { value, asset }` instead of generic `reference`,
  string-only `amount`, and `currency`.
- Receipt Metadata is now a JSON object, matching Payment Request metadata.
  FFI exposes it as `metadata_json`; React Native exposes it as `metadata`.
- Event Messages now carry `EventId`; `ReceiptAccess` includes `event_id` and
  no longer carries an encryption `algorithm` field.
- Unsupported syntactically valid Private Application Message kinds are returned
  by the raw stream for future SDK/runtime routing instead of being hidden or
  dropped by typed getters.
- `PaymentEndpointIdentifier::new("private")` is now rejected with `PaykitError::Validation` because
  `private` is reserved for private Paykit storage paths.

### Removed
- **BREAKING:** Removed the `pubky` feature flag, `AuthenticatedTransport` /
  `UnauthenticatedTransportRead` traits, and Pubky transport adapter wrappers.
  Pubky dependencies are now unconditional.
- **BREAKING:** Removed library and FFI typed private receive helpers for
  individual private message kinds. Callers now use the ordered private message
  stream plus stateless parsers.
- **BREAKING:** Removed the one-shot receipt issuance convenience API in favor
  of explicit `prepare_receipt`, `store_prepared_receipt`, and
  `send_receipt_access` steps.
- **BREAKING:** Removed `reference` from `PrivatePaymentList`; Payment
  References now belong to Payment Requests, Payment Proofs, and Receipts.
- **BREAKING:** Removed Payment Reference generator helpers from the library,
  FFI, and React Native surfaces. Callers now provide their own free-form
  Payment Reference values.

### Security
- Receipt Decryption Keys are redacted from Rust `Debug`/`Display` formatting
  in the library and from Rust FFI wrapper debug output. Generated platform
  bindings still expose raw key fields, so callers must treat them as secrets.
- Receipt Locations are validated against their `ReceiptId`, and decrypted
  receipt plaintext is rejected if its Receipt ID does not match the
  authenticated Receipt Location.

## [0.1.0-rc2] - 2026-03-10

### Removed (BREAKING)
- **`get_profile` and `get_known_contacts` helpers removed.** Profile fetching and
  contact discovery are outside Paykit's scope — callers should use the Pubky SDK
  directly for these operations.
- **`pub use pubky` re-export removed from `paykit-lib`.** Downstream crates that
  relied on `paykit_lib::pubky` must add `pubky` as a direct dependency.
- **`PaykitError::Profile` variant removed.** Exhaustive `match` on `PaykitError`
  must drop this arm. The enum now has four variants.
- **`PUBKY_FOLLOWS_PATH` constant removed** from `transport::pubky`.
- **`pubky-app-specs` dependency removed** from `paykit-lib`.
- **FFI:** `paykit_get_profile`, `paykit_get_contacts`, `FfiProfile`,
  `FfiProfileLink`, and `PaykitFfiError::ProfileError` removed from bindings.

## [0.1.0-rc1] - 2026-03-04

### Changed (BREAKING)
- **`MethodId` is now validated at construction time.** The inner field is private;
  use `MethodId::new("lightning")?` instead of `MethodId("lightning".into())`.
  Accepted characters: ASCII alphanumeric, hyphens, underscores, and dots (max 64
  chars). Path traversal components (`.`, `..`) are rejected.
- **`EndpointData` inner field is now private.** Use `EndpointData::new("...")` to
  construct and `.as_str()` / `.into_inner()` to read.
- **New `PaykitError::Validation` variant.** Exhaustive `match` on `PaykitError`
  must now handle this variant, returned when `MethodId::new()` rejects invalid
  input.

### Added
- `MethodId::new()` — validated constructor enforcing safe path-segment invariants.
- `MethodId::as_str()`, `Display`, and `AsRef<str>` for read access.
- `EndpointData::new()`, `EndpointData::as_str()`, `EndpointData::into_inner()`,
  `Display`, and `AsRef<str>`.
- 23 unit tests covering `MethodId` validation (positive and negative cases) and
  `EndpointData` accessors.

### Security
- Mitigated path injection vulnerability in `MethodId`. Previously, a caller could
  inject path traversal sequences (`../`), null bytes, or special characters into
  storage paths via unvalidated `MethodId` values. Depending on how the storage
  backend handles paths, this could lead to writing to unintended locations, reading
  other users' data, or storage corruption.

### Migration guide
- Replace `MethodId("name".into())` with `MethodId::new("name")?` (or `.unwrap()`
  for known-good literals in tests).
- Replace `EndpointData("payload".into())` with `EndpointData::new("payload")`.
- Replace `.0` field access with `.as_str()` on both types.
- Add a `PaykitError::Validation(_)` arm to any exhaustive `match` on `PaykitError`.
- Downstream bindings (Swift/RN/Kotlin) that construct `MethodId` must be updated to
  handle the `Result` returned by `new()`.

## Initial Development - 2025-11-21

These notes describe the initial public development snapshot, not the final
0.1.0 release.

### Added
- Initial public development snapshot of `paykit-lib`, exposing a stateless
  transport layer for the Paykit protocol.
- Trait-based abstraction (`AuthenticatedTransport`, `UnauthenticatedTransportRead`)
  so integrators can inject their own SDKs or mocks.
- Feature-gated `pubky` adapters providing ready-made transport implementations plus
  exported constants for path prefixes.
- High-level helpers to set/remove endpoints, list supported payments, and list known
  contacts, including comprehensive async tests that run against the `pubky-testnet`
  harness.
- Crate metadata, README documentation, and MIT licensing to prepare the crate for
  publication on crates.io and docs.rs.

[0.2.0-rc1]: https://github.com/pubky/paykit-rs/releases/tag/v0.2.0-rc1
[Unreleased]: https://github.com/pubky/paykit-rs/compare/v0.1.0...HEAD
[0.1.0-rc56]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc56
[0.1.0-rc55]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc55
[0.1.0-rc54]: https://github.com/pubky/paykit-rs/compare/v0.1.0-rc52...v0.1.0-rc54
[0.1.0-rc52]: https://github.com/pubky/paykit-rs/compare/v0.1.0-rc51...v0.1.0-rc52
[0.1.0-rc51]: https://github.com/pubky/paykit-rs/compare/v0.1.0-rc50...v0.1.0-rc51
[0.1.0-rc50]: https://github.com/pubky/paykit-rs/compare/v0.1.0-rc49...v0.1.0-rc50
[0.1.0-rc49]: https://github.com/pubky/paykit-rs/compare/v0.1.0-rc48...v0.1.0-rc49
[0.1.0-rc48]: https://github.com/pubky/paykit-rs/compare/v0.1.0-rc47...v0.1.0-rc48
[0.1.0-rc47]: https://github.com/pubky/paykit-rs/compare/v0.1.0-rc46...v0.1.0-rc47
[0.1.0-rc46]: https://github.com/pubky/paykit-rs/compare/v0.1.0-rc45...v0.1.0-rc46
[0.1.0-rc45]: https://github.com/pubky/paykit-rs/compare/v0.1.0-rc44...v0.1.0-rc45
[0.1.0-rc44]: https://github.com/pubky/paykit-rs/compare/v0.1.0-rc43...v0.1.0-rc44
[0.1.0-rc43]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc43
[0.1.0-rc42]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc42
[0.1.0-rc41]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc41
[0.1.0-rc40]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc40
[0.1.0-rc39]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc39
[0.1.0-rc38]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc38
[0.1.0-rc37]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc37
[0.1.0-rc36]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc36
[0.1.0-rc35]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc35
[0.1.0-rc33]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc33
[0.1.0-rc32]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc32
[0.1.0-rc31]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc31
[0.1.0-rc30]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc30
[0.1.0-rc29]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc29
[0.1.0-rc28]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc28
[0.1.0-rc27]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc27
[0.1.0-rc26]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc26
[0.1.0-rc25]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc25
[0.1.0-rc24]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc24
[0.1.0-rc23]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc23
[0.1.0-rc21]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc21
[0.1.0-rc19]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc19
[0.1.0-rc18]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc18
[0.1.0-rc12]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc12
[0.1.0-rc2]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc2
[0.1.0-rc1]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0-rc1
[0.1.0]: https://github.com/pubky/paykit-rs/releases/tag/v0.1.0
