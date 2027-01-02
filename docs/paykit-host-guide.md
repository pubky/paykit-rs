# Paykit host guide

A wallet owns one `Paykit` handle for each approved App ID. Supply the same
durable Dispatch store, transport, clock and Homeserver access when reopening it.
Use the [Dispatch app host guide](https://github.com/pubky/pubky-dispatch/blob/1ef2e97be878133c892bf40727bcf1e5d2213a56/docs/app-host-guide.md)
for store guarantees, approval and client outcomes. Keep app keys and backups in
host-protected storage and serialize operations on the handle. A memory store
cannot preserve unanswered writes or payments across a restart.

**Common tasks**

- [Open a wallet and pay a one-time request](#open-a-wallet-and-pay-a-one-time-request).
- [Send queued messages and check delivery](#sending-queued-messages).
  `Queued` and `Kept` mean the wallet saved work. Neither confirms delivery.
- [Check a payment before retrying it](#payment-and-delivery-progress).
  Neither a `Pending` result nor a decision to stop waiting means the
  payment failed.
- [Cancel a subscription](#cancelling-a-subscription) or
  [handle a cancellation as the seller](#selling-with-a-request).
- [Restore a backup](#after-a-restore-or-a-provider-loss) and
  [review messages held during restore](#messages-held-at-restore).
- [Handle notices and errors](#notices-and-errors), [refusals](#refusals)
  and [wallet errors](#wallet-errors).

**More tasks**

- Receive: [publish a public endpoint](#publish-a-public-endpoint),
  [sell with a request](#selling-with-a-request),
  [credit a payment exactly once](#crediting-a-payment-exactly-once),
  [accept payments without a request](#payments-without-a-request),
  [share a Private Payment List](#sharing-a-private-payment-list).
- Recurring and automatic payments:
  [request and Allowance status](#request-and-allowance-status),
  [schedule a Billing Period](#scheduling-a-billing-period).
- Contacts: [block a counterparty](#blocked-counterparties),
  [reply grants and push](#reply-grants-and-push).
- Apps and the signer: [approve another app](#approve-an-app),
  [sign out](#when-the-user-signs-out),
  [another copy of this app takes over](#when-another-copy-of-this-app-takes-over),
  [the signer removed this app](#after-the-signer-removed-this-app).
- Provider loss: [start the account again](#starting-the-account-again-after-a-provider-loss),
  [a possible payment before the loss](#possible-payment-before-a-provider-loss).
- Writing the payment method (`Rail`, `PaymentMethod` in the bindings): the fee,
  proof and payload rules further below, then
  [choice of endpoints](#the-payment-methods-choice-of-endpoints),
  [proof](#the-payment-methods-proof),
  [settlement ID](#the-payment-methods-settlement-id) and
  [time tolerance](#the-payment-methods-time-tolerance).
- Before the first call: Rust hosts read
  [Thread stack for a Rust host](#thread-stack-for-a-rust-host); hosts of the wallet
  bindings read [Calls into the host that take too long](#calls-into-the-host-that-take-too-long).
  To develop against a Dispatch on your own machine, see the
  [`paykit-ffi` README](../paykit-ffi/README.md#run-against-a-dispatch-on-your-own-machine).

Paykit's terms, such as Billing Period, Allowance and Private Payment List, are defined in
[THESAURUS.md](../THESAURUS.md).

A search of the store by prefix (`StateStore::scan`, `WalletStore.scan` in the bindings)
must cost by what it returns, not by what the store holds. Paykit searches by prefix
several times in most calls, and the store grows with every payment, so a search that goes
over every key makes each call slower as the wallet is used. In a SQL store, index the
namespace and the key together, and compare the key column itself with a range:

```sql
SELECT key, value FROM entries
WHERE namespace = :namespace AND key >= :prefix AND key < :next_prefix
ORDER BY key LIMIT :limit
```

`:next_prefix` is the prefix with its last byte below `0xFF` raised by one and any bytes
after it dropped. Leave that condition out when the prefix has no such byte. When the call
gives an `after` that isn't before the prefix, `key > :after` takes the place of
`key >= :prefix`. Store keys as binary values, which compare byte by byte.
Never compare a function of the key, such as `substr(key, 1, n) = :prefix` or `hex(key)`:
the database can't use the index for it and reads every key of the namespace.

Stored state and backups written by a build before the first release of v0.2 are
not carried across builds: a later build may refuse them, and nothing is upgraded.
From the first release on, every change to a stored format comes with a migration.

The integrator chooses whether to enroll an App ID per installation or share one
App ID and its keys. A separate App ID has its own signer approval and can be
revoked independently. Installations sharing an App ID have the same grants.
Synchronize receive keys, cursor, the public endpoint member and its deadline,
payment journal and backend payment history across those installations and restores. The wallet owns payment-method
idempotency and must prevent duplicate execution of an attempt.
For example, two wallets enrolled independently under the same payer identity
use distinct App IDs and can both retrieve the seller's receipt for the same payment.

> **Your payment method must limit fees.** Paykit configures, reports and checks no fee:
> the amount it pays is checked, but whatever fee your payment method adds on top is
> yours to bound. Set that limit in your payment method, most of all for payments made
> without the user present, such as automatic payments and an Allowance's: fees don't
> count against an Allowance's limits, and a payee can influence them through the
> destination it chooses.

Use `RailPayment::user_started` to choose the fee limit, even on a repeat.
`allowance_record_key` identifies the original attempt's Allowance, if any.
A scheduled payment can be automatic without one. Neither field authorizes
a payment.

In Rust, `RailPayment::first_handoff` says whether this call of `Rail::pay` is the first one
for its attempt. It is `false` when a resume repeats the handoff, because nothing tells what
became of the earlier call. Pay a repeat as you pay a first handoff, under the same
idempotency key. The field matters when your rail keeps an answer that came after the wallet
stopped waiting, to give it from `Rail::handoff_answer`. Keep a late `Refused` only for a
first handoff: then no payment started. A refused repeat says nothing of the earlier call,
which may have paid (Paykit spec 7.2). With the feature `test-support`, for tests only,
the module `rail::handoff_cases` helps to test such a rail: `handoff_cases` lists what it must
answer in each situation, and `payment` makes the `RailPayment` to call its `Rail::pay` with.

`RailPayment` and `ProofCheck` name the payer's and the payee's identity, so a payment
method whose proof is signed can bind both (Paykit spec 7.2). In `ProofCheck`, `payer` is
the verified sender of the proof message. Check a proof against these two, never against
an identity the proof itself states. In the bindings they are `payer` and `payee` of
`MethodPayment` and `MethodProof`, 32 bytes each.

`ProofCheck::paid_for` (`paidFor` of `MethodProof`) says what the payment is for: a
request, a Billing Period or no request. For a request or a Billing Period, `amount` is
the amount asked for, so a method can accept a payment of more. Without a request, it is
what the payer stated and the payee records as paid, so check that the payment is exactly
that amount (Paykit wire 4.10).

A Payment Endpoint Payload has the form its payment method defines. For Bitcoin it is the
bare address, the bare BOLT11 invoice or the bare LNURL, as text and nothing else: no
payment URI (`bitcoin:`, `lightning:`) and no JSON object
([Bitcoin Payment Proof profile](../specs/bitcoin-payment-proofs.md#payment-endpoint-payload)).
Paykit carries the payload without reading it, so no payee call refuses a wrong form: it
shows only at the payer, whose payment method can't use the endpoint. Test a
payee's endpoints with a payer's payment method, not only with the payee's own code.

`ProofCheck::payload` (`payload` of `MethodProof`) is what the payment must have been made
to: the payload the request or the period details gave, or, for a proof that names a
version of a Private Payment List this app shared, the payload that version offered this
payer. The wallet keeps what each version offered until 30 days after the list's expiry.
Compare the payment with it. For a proof with a `payload`, a method needs no record of its
own of which address or invoice went to which payer. For an LNURL, it needs its service's
record of which LNURL the invoice was issued for.

`payload` is absent where the wallet knows none: a proof of a public endpoint, of a list
another of the identity's apps shared, or one that arrives after those 30 days, as can
happen for a request to a required app or to any destination and for a payment without a
request (Paykit spec 7.2, 8.4). Then the method's own record of what this app offered
decides, so keep one for good:

- **Where the proof itself doesn't show who paid, as for Bitcoin,** it isn't enough that the
  payment went to one of the payee's own endpoints: anyone can name an address that someone
  else paid. The record must show that this app gave `payer` that address, that invoice, or
  the LNURL that the invoice was issued for, in a Private Payment List. A public one never
  counts (the payee's checks
  [on-chain](../specs/bitcoin-payment-proofs.md#the-payees-checks-on-chain) and
  [over Lightning](../specs/bitcoin-payment-proofs.md#the-payees-checks-over-lightning)).
- **Where the proof shows it, as the signature of a USDT proof does,** the payment must have
  gone to an address that this app offered for that identifier, a public or an earlier one
  included ([the payee's checks](../specs/usdt-payment-proofs.md#the-payees-checks)).

If the method can't read its record now, it answers with an error, never that the payment
isn't verified.

## Open a wallet and pay a one-time request

Use `Paykit::join` with a signer-approved `JoinRequest` at enrollment. On an
ordinary startup, load the existing App ID. Use `Paykit::restore` with an
authorized `PaykitBackup` when recovering the app. That path validates the
Paykit layer and installs the payment journal with the client state. The
`*_with_protocols` constructors allow other protocols on the same App ID. Keep
the exact Paykit protocol instance supplied to the registration closure.

In Kotlin and Swift, pass the same `WalletScopes` to `beginEnrollment` and
`prepareEnrollment`. Choose the roles this app needs. A request scope covers every
request, while `requestLabels` limits the app to the named labels. The SDK derives
required scopes and Dispatch permissions. Keep the same scope set and authentication request when resuming
a pending enrollment (Paykit spec 3.1, 3.2).
A host that holds the identity key approves its own request with
`approveOwnEnrollment`. The `paykit-ffi` README gives the steps.

With its approval, an app asks for one private folder of the user's Homeserver for
each of its roles, where the identity's apps keep the history of its payments (Paykit
spec 3.4). The scopes decide which: a payer's, a payee's or a label's, and one for the
settlement marks of every app that receives payments. The host names none of them:
`beginEnrollment` returns them in `capabilities`, after the app's record, and in Rust
`RequestedScopes::capabilities` does. Put that value in the sign-in link and pass it to
`prepareEnrollment`. It is part of the one approval, so ask the user nothing more. A user
may decline a folder in a signer that allows it, and the wallet works without it.

An app that also edits or reads other files on the user's Homeserver, such as the
user's public profile, asks for them in that same request, so the user approves
once. Add each file or folder to those `capabilities`, joined by `,`: `path:rw` to
read and write it, `path:r` to read it. A path that ends in `/` is a folder with
everything in it. For example:

- `/pub/pubky.app/profile.json:rw`
- `/pub/pubky.app/blobs/:rw`
- `/pub/pubky.app/files/:rw`
- `/pub/social/v1/profile.json:rw`
- `/pub/social/v1/files/:rw`
- `/priv/social/v1/_migrated.json:r`
- `/pub/paykit/:rw`

The sign-in link must carry the same `capabilities` as the signed request. Ask
only for what the app uses: the user sees each path, and each one makes the link
and its QR code longer. `prepareEnrollment` refuses a path in the Dispatch's own
folders, one that covers another, more than 32 in all and a value without one of
the capabilities `beginEnrollment` returns for these scopes, as `InvalidInput`, field
`capabilities` (Dispatch spec 3.4, Dispatch wire 3.9 step 3). A signer may let the
user decline a path and approve the rest. So read what was granted from the
capabilities of the Pubky session the sign-in returns, never from what the app
asked for: a path missing there was declined. Then switch off what of your app needs
it, and keep the wallet. To ask again, start a new sign-in when the user next wants
that feature.

Pass an optional `WalletConfig` to `WalletHost` for join, load and restore.
Each omitted setting keeps the SDK default. Use `sellingLabel` for the label on
outgoing requests, `orphanAfterS` for the attempt's orphan age in seconds, and
`resendBudget` for the maximum number of messages re-sent to each requester per day.
Register handled message kinds in `extensionKinds` and ask for their prefixes
at enrollment. Public Payment Endpoints require the unlabelled request scope
and `publishesRecord` enabled (Paykit spec 3.3, 4, 7.2, 9, Dispatch spec 4.2).

The one-time payment path uses these SDK calls. Keep the receive summary so
the host can handle its duty events. List received requests and show the
selected request's payee and amount. To show or refresh one request already
listed, call `request` with its reference instead of listing them all: it answers
the same entry, and for a one-time request without reading the wallet's other
request records. In the wallet bindings, `request` reads a one-time request and
`recurring_request` a recurring one, and each fails with `not_found` for the
other kind. A bindings wallet that wants both lists calls `request_lists`,
which reads the records once instead of twice. Nor does it need to
read all payments again for one of them, such as the one an outcome names:
`payment` reads it by its attempt ID. Call `pay_request` with
that request's opaque reference only after the user chooses to pay it.
A cancellation that arrives during `pay_request` doesn't stop a payment already
under way, so finish any slow work first and call `receive` just before paying
if the wallet's last read isn't fresh. Retain the returned attempt ID and
exact outcome through UI refreshes. An unanswered or uncertain call stays
pending while the existing attempt is resolved.

```rust
use std::sync::Arc;

use paykit_sdk::{
    AppEnv, AttemptId, PayOptions, PayResult, Paykit, PaykitConfig, Rail, ReceiveSummary,
    RequestRef, RequestView, Result, Stage, Timer,
};

async fn open_wallet(
    env: AppEnv,
    app_id: [u8; 16],
    rail: Arc<dyn Rail>,
    timer: Arc<dyn Timer>,
) -> Result<Paykit> {
    Paykit::load(env, PaykitConfig::default(), app_id, rail, timer).await
}

async fn refresh_wallet(wallet: &mut Paykit) -> Result<ReceiveSummary> {
    wallet.receive(None).await
}

async fn one_time_requests(wallet: &Paykit) -> Result<Vec<RequestView>> {
    Ok(wallet
        .requests()
        .await?
        .into_iter()
        .filter(|request| !request.recurring)
        .collect())
}

async fn pay_selected(wallet: &mut Paykit, request: &RequestRef) -> PayResult {
    wallet.pay_request(request, PayOptions::default()).await
}

async fn payment_after_restart(wallet: &Paykit, attempt_id: &AttemptId) -> Result<Option<Stage>> {
    Ok(wallet
        .payments()
        .await?
        .into_iter()
        .find(|payment| &payment.attempt_id == attempt_id)
        .map(|payment| payment.stage))
}
```

To show the user where the payment goes before they approve it, preview it with
`request_destination_preview` and name what the user chose in the payment (Paykit
spec 8.1, "Showing the destination"; 8.4). The preview lists every destination
the payment can be made to, in the payment method's order, each with its amount
and `confirmations`: what the user must have confirmed before it is paid, empty
for none. Build the payment's options once, preview with them, then add the
destination chosen, with its confirmations, and pay. The review shows each
confirmation, so the user's one Pay covers it. A payment that names no
destination is made to the first that needs no confirmation, which needn't be
the first listed.

Each confirmation, where it comes from and where it goes back (bindings: the
same refusal in `confirmedRefusals`):

| Confirmation | Comes from | What the user sees | Passed back to |
|---|---|---|---|
| A hold after a restore, `Refusal::HeldAfterRestore` | The preview or the payment, refused with it | The payee may have cancelled this request since the backup the wallet was restored from, or in messages it missed | The preview and the payment |
| A possible earlier payment, `Refusal::MayBePaid` with a `doubt` | The preview or the payment, refused with it | An earlier payment of this may have gone through; paying again can pay twice | The preview and the payment |
| A rate, `Refusal::PricedByRate` | A destination's `confirmations` | The rate and the amount it gives | The payment to that destination only |
| Another amount, `Refusal::Transfer` | A destination's `confirmations` | The amount that is transferred, beside the one asked | The payment to that destination only |
| A blocked payee, `Refusal::Blocked` | Every destination's `confirmations` | The payee is blocked | The payment to that destination only |

The first two hold the payment wherever it goes, so the preview needs them
before it can list anything. The other three are of one destination and its
amount: a preview refuses them as input (`Refusal::Usage`; bindings: invalid
input). `MayBePaid` without a `doubt` can't be confirmed. Where the payment
method showed an earlier payment running only while this one was prepared, the
next preview or payment carries the doubt. A doubt with `may_be_moved` set is of an
old payment whose record may have been moved to the user's Homeserver
(Paykit spec 6.1): show the same warning.

A blocked payee's destinations are listed because the user may pay it without
unblocking it, once shown that it is blocked (Paykit spec 8.1). A host that
doesn't offer that looks for `Refusal::Blocked` in the first destination: all
carry it or none does. It then shows that the payee is blocked and no Pay. The
preview of a subscription not accepted yet is refused with `Refusal::Blocked`
itself, as accepting it is.

The payment is made only to that destination, and only for the amount shown:
`amount` is what the payment method transfers, excluding its fee, and goes back
unchanged as `expected_amount`. When the destination is no longer offered and
another is, the method pays nothing the payee offers any more, or it would now
transfer another amount, the payment is refused
with `HeldForUserReason::DestinationChanged` (bindings: `destination_changed`)
before any write, whatever the new one needs, also when the rate authorized for
it now gives another amount. Preview again and show the new list, or the
preview's refusal. A preview takes no destination either (`Refusal::Usage`;
bindings: invalid input). When the payee offers nothing to pay any more, or
nothing the method pays while another of its lists has expired or is used up,
the payment is refused for that instead, such as with `WaitingForList`. A
request paid to public endpoints keeps the public endpoints' rule for a payload
replaced, `PublicEndpointChanged`.

The preview never calls the payment method to pay or look a payment up, and
writes no payment state: no journal entry, attempt, claim, activity record,
paid or settled mark. It answers from what the wallet keeps, and keeps only the
public records it saw and a divergence it found, so that a later payment is
never shown older data. A request the payment would hold answers the preview
with the same refusal: a possible earlier payment it knows of
(`Refusal::MayBePaid`, passed with the same confirmation), an endpoint of an app
the payee removed, or an `orphan_after_s` below the method's floor. A
destination whose amount the method can't say is left out, as there is no
amount to show. The list is never empty: with nothing to list, the preview is
refused as the payment is. With no usable list, the preview sends a list request
only when one is due, as any list request is sent (reading the deny list
first), and answers `WaitingForList`, or `NoPrivateLists` when no app of the
payee's sends lists. It doesn't read the deny list otherwise:
when the copy held names the payee as blocked, every destination carries
`Refusal::Blocked` with its own amount. A blocked payee is never asked for a
list: the preview answers `CounterpartyBlocked` when it would have to be, also
while an earlier list request is unanswered.

```rust
use paykit_sdk::{
    PayOptions, PayResult, Paykit, Refusal, RequestRef, Result, ShownDestination,
};

async fn approval_screen(
    wallet: &mut Paykit,
    request: &RequestRef,
    options: &PayOptions,
) -> Result<Vec<ShownDestination>> {
    // For each, the host's method shows `payload` (such as an address) and `amount`, the
    // amount the payment moves, and the host shows its `confirmations`.
    wallet.request_destination_preview(request, options.clone()).await
}

// The payment's options once the user chose and approved `shown`, with all it needs.
fn paying_what_was_shown(options: PayOptions, shown: &ShownDestination) -> PayOptions {
    let named = options
        .with_list_app(shown.app_id)
        .with_endpoint(shown.endpoint_id.clone())
        .with_expected_payload_hash(shown.payload_hash)
        .with_expected_amount(shown.amount.clone());
    shown.confirmations.iter().fold(named, |options, needed| match needed {
        Refusal::PricedByRate { payment } => options.with_rate_authorized((**payment).clone()),
        Refusal::Transfer { quote, .. } => options.with_transfer_confirmed((**quote).clone()),
        Refusal::Blocked { payment } => options.with_blocked_confirmed((**payment).clone()),
        // One this host doesn't know, and so didn't show: the payment is refused for it.
        _ => options,
    })
}

async fn pay_what_was_shown(
    wallet: &mut Paykit,
    request: &RequestRef,
    options: PayOptions,
    shown: &ShownDestination,
) -> PayResult {
    wallet.pay_request(request, paying_what_was_shown(options, shown)).await
}
```

A Billing Period the user pays by hand is shown the same way (Paykit spec 8.2).
Call `receive`, then `period_destination_preview` with the request and the
period, and pay with `pay_period` for the same period, its options built as
above. When the request has `per_period_endpoints`, a later period shows the
endpoints of its latest signed details the method can pay. The payment is made
to the destination shown while the details carrying it are valid, and is refused
with `DestinationChanged` once later ones the method can pay give another payload
under that app and identifier. A rate from the period's details comes as
`Refusal::PricedByRate` in `confirmations`, and the payment is made at the rate
shown, to the details that carry it, also after later ones. A period that hasn't
started is refused with `PeriodNotStarted`, as its payment is, unless the user chose
to pay it early (`PayOptions::with_early_payment_confirmed`; `earlyPaymentConfirmed`
in the bindings' `PaymentOptions`): pass that to the preview and to the payment.
With 16 periods of the subscription under way, only the payment is refused
(`AttemptedPeriodsFull`), before any write.

One approval can accept a subscription and pay its first period: preview the
period of the subscription not accepted yet and show it, then, once the user
approves, call `accept_subscription` and `pay_period` with the options built as
above. When the destination or amount changed between accepting and paying, the
payment is refused with `DestinationChanged`: the subscription stays accepted,
nothing was paid, and the app shows a new preview. While the acceptance is still
`Kept`, the payment is refused with `NotSubscribed`: make it again after a
`receive`. The preview is refused where accepting would be (`Blocked` and
`HeldAfterRestore` are confirmed in `accept_subscription_with`), and with
`NotSubscribed` when the period's destination or every rate comes from period
details, which arrive only after the acceptance: accept first, then preview.

Paying a contact without a request takes one review and one Pay too (Paykit
spec 8.4). Call `contact_destination_preview` in private mode. If there is no
private destination, call it again in `PaymentMode::Public` (bindings:
`public_endpoints_confirmed`), where the mode only selects what to show. Each
lists every destination of its mode, as for a request. The review shows the
recipient, the amount and what the destination needs confirmed. Whether it says
that the destination is private or public, which is the mode previewed, is the
host's choice. The user's Pay on it is the confirmation. Then call `pay_without_request` with the options of the
preview, naming the destination chosen as for a request, its amount and
confirmations included. Keep the mode: a `ShownDestination` doesn't say whether
it is private or public, and the payment pays in the mode it is given.

The payment is made only to that destination and for that amount. When it is
refused with
`DestinationChanged`, `PublicEndpointChanged` or `NoDestination`, nothing was
paid: preview again and show a new review. Never retry a private payment in
public mode without one. When the contact offers nothing to pay any more, the refusal is the
one of a payment naming nothing, such as `WaitingForList` once the contact was
asked for a list, or `NoPrivateLists` when none of the contact's apps sends any. A change
found after the attempt was recorded refuses it with `AttemptFailed`: nothing was paid either.

Every call of `pay_without_request` (`payWithoutRequest`) starts a new payment.
An earlier one to the same contact that is still open doesn't stop it. So while
an earlier call to the same contact hasn't answered, start no other one: it would
wait behind the first and then pay once more. Close a payment review for that
contact that was opened meanwhile. The call can stay open after the money moved,
while the outcome is written, so show the payment as sent as soon as the host's
own payment method has a success for it, without waiting for the call's answer. After
`Pending`, a time limit of the host's own or no answer, the host reads `payments`
and `payment_outcomes` (`paymentOutcomes`) first, and doesn't call again by
itself. The user may pay the same contact again on purpose.

A preview with a destination to show sends nothing. With no usable list, a
private one asks the contact for a list, at most once a day for each app and
version held, and answers `WaitingForList`: preview again after a `receive`. A
blocked contact is asked for none: the preview answers `CounterpartyBlocked`,
as the payment does, until the user unblocks it.

Some contacts send no Private Payment Lists, such as a shop whose only app sells under a
label. The preview and the payment are then refused with `NoPrivateLists`, and ask for no
list: say so, and don't show the payment as waiting. The wallet says this only once the
contact's own servers showed all of their apps. For somebody the wallet never sent anything to
that comes with the first request for a list, so the first preview or payment still answers
`WaitingForList`, and the next one tells it apart.

```rust
use paykit_sdk::{
    PayOptions, PayResult, Paykit, PaymentAmount, Result, ShownDestination, UnrequestedPayment,
};

async fn contact_review(
    wallet: &mut Paykit,
    contact: [u8; 32],
    amount: &PaymentAmount,
    // The mode to show; a rate, a transfer or a block confirmed is refused here.
    options: &PayOptions,
) -> Result<Vec<ShownDestination>> {
    let payment =
        UnrequestedPayment::new(contact, amount.clone()).with_options(options.clone());
    wallet.contact_destination_preview(&payment).await
}

// `options` are the preview's with the destination the user approved, as
// `paying_what_was_shown` above builds them.
async fn pay_contact(
    wallet: &mut Paykit,
    contact: [u8; 32],
    amount: &PaymentAmount,
    options: PayOptions,
) -> PayResult {
    let payment = UnrequestedPayment::new(contact, amount.clone()).with_options(options);
    wallet.pay_without_request(payment).await
}
```

`RequestView::status` describes the SDK's stored view. Read it together with
`manual_only`, `held` and `divergent`. `PayResult` carries the outcome or error
and any unavailable public endpoint apps. Keep an explicit conservative fallback
for future variants in non-exhaustive enums.

After a restore that isn't clean, the wallet raises the identity's block floor to
the time of its first read of the deny list. A one-time request created before that
time plus the 5-minute clock tolerance opens `manual_only`, whatever its sender,
blocked before or not: it is paid only by hand. One created later opens without it,
unless a higher floor or a hold covers it too, or it may be an old request sent again
([Restoring a backup](#restoring-a-backup)).

A request 30 days old or older opens `manual_only` too, unless the Dispatch accepted it
before that and the wallet only reads it late (Paykit spec 6.1). The user pays it as any
other. If it is a subscription, its Billing Periods are paid by hand.

When `reject_request`, or `cancel_request` of a one-time request, fails and the error's
`kept_batch()` names a batch, don't call it again: the wallet sends that batch by itself.
Until the request record shows the answer, `manual_only` is set, and this wallet neither
pays nor accepts the request automatically. If the Dispatch refuses the batch, the request
stays so: the user rejects or cancels it again, or pays or accepts it after all.

After `quota_exceeded`, a full limit at the Dispatch, the answer is kept too and
`manual_only` is set: tell the user that it isn't recorded yet. `receive` and
`resume_payments` record and send it once there is room, with nothing to ask the user. Two
things end that, and leave the request to the user as above: a payment of the request
attempted since by any of the user's wallets, and the loss of the identity's provider, after
which the wallet can't tell whether there was one. Then the user answers again. An answer the
user gives meanwhile takes the kept one's place. A request that was `manual_only` before the
user answered is no different.

An answer can come after the wallet's own automatic step. A payment under an Allowance that
wasn't handed off yet, such as a staged one, ends `failed`: the call's error is
`Refusal::PaymentInProgress`, `Refusal::MayBePaid` where the claim already shows it unknown,
or `Refusal::AlreadyAccepted` for a rejection where the record holds an earlier payment's
acceptance, and `manual_only` is set as above. A subscription accepted under an Allowance
stays accepted: `Refusal::Subscribed` is the error, its Billing Periods are paid
only by hand, and the user ends it with `cancel_request`.

## Publish a public endpoint

An app with plain `paykit_request` and record publication enabled can use
`set_public_endpoint` to add a reusable destination. A new offer has no Paykit
deadline by default. To choose a fixed cutoff for the whole offer, call
`set_public_endpoints` with the complete endpoint map and `Some(timestamp_ms)`.
Use `None` to offer the full set without a Paykit deadline. A different protocol on the same App ID may
require an earlier deadline for the signed record. Receive renews the record
within the identity age limit. Once the cutoff arrives, upkeep withdraws the
endpoints. A fresh explicit offer may choose a new deadline.

`own_public_endpoints` reads the latest locally signed offer. A successful
`Publication::Published` confirms the Homeserver copy. If a sibling protocol
delays signing, `PaykitError::PublicEndpointChangePending` means that the
client retained the requested edit. Show the withdrawal as pending until the
client signs the updated record and reports its publication.

The client saves an endpoint edit before it reads the service time to sign it.
So an edit whose time read failed may already be saved, though the call returned
that error and never `Publication::Published`, and the same run's next `receive`
signs and publishes it. That read fails on a `transport` error, and on an error
answer of the service such as `dispatch_unavailable`. Call `receive` and read
`own_public_endpoints` before trying again: sending the same map again changes
nothing, while a different map replaces the saved edit.

After a load, the first edit of the app record, and `update_own_record`, reads
the feed before it signs, unless a `receive` since the load has read to the end
of the feed. Another device of the app may have signed a newer record meanwhile,
and the Dispatch keeps the later `updated_at`, so the edit builds on that record,
not on the one this wallet held (Dispatch spec 4.2, Paykit spec 4). If that read
fails, the call returns the read's error and the edit itself is not saved. Reads
made before the failure may already have done what a `receive` does, and their
events arrive with the next `receive`. Treat the read's error as a receive error:
take the duties from `wallet.unacknowledged_events()` and acknowledge
them as "Notices and errors" says after a receive error. Until a read reaches
the end of the feed, the call is refused with `NotNowReason::RecordReadOwed`.
The call makes these reads itself, up to four of them, so it needs no `receive`
before it and no loop around it. After this refusal, keep the edit and make it
again after a later `receive`. Only the calls that edit the app record answer
it: `set_public_endpoint`, `remove_public_endpoint`, `set_public_endpoints` and
`update_own_record`. A request, a payment, a contact or a block never waits for
this read. The refusal lasts while the feed has entries not read yet, a read stops,
or a listing of the app's shared records is still owed or waits for a scope key.
A read stopped for good, such as by the app's removal, returns the client's
refusal instead of `NotNowReason::RecordReadOwed`. The reads an edit makes
hand their events and effects to the host only in the summary of the next
`receive`, so after an edit of the app record, call `receive` before dropping
the wallet.

At an app that doesn't publish its record, or whose certificate lacks
`paykit_request`, that read's upkeep can withdraw every public endpoint the
record held before the edit is refused as an offer: with `Refusal::ScopeMissing`
when the certificate lacks `paykit_request`, otherwise with `Refusal::Usage`.
The withdrawal is signed though the call returned an error. Read
`own_public_endpoints` to see the result.

A reload or a restore before the next `receive` signs an edit saved after a
failed time read holds that saved edit aside, and the wallet
never signs it, a withdrawal included (Paykit spec 4, "Changes saved and not yet
signed"). A fresh join starts on an empty store and has no prior saved edit held
aside. The load or the restore itself, before it returns and before any read,
raises `NoticeKind::PublicEndpointChangeNotPublished` and clears the held edit,
so no later call can sign over it. The notice names each endpoint the change
named by its class: to withdraw (`endpoints_withdrawn`), to offer
(`endpoints_offered`) and to give a new payload (`endpoints_changed`). Each held
change is a notice of its own, with its own `id`. If the notice can't be
written at the open, the wallet still opens: the edit stays held, and every call
that would sign the record is refused until the next `receive`, or the next such
call, tells it: with the store's failure, the alarm or a reload the store asks
for (`Refusal::HeldForUser`) itself, as any other call gets it, or else with
`NotNowReason::EndpointChangeUntold`. A `receive` tries the telling before it
reads anything at the Dispatch, and while the telling fails it ends on that
error with nothing read. So a `receive` takes a renewed certificate, under which
the client signs the app record again, only once the change is told (Dispatch
spec 3.2, Paykit spec 4). For an app the client stopped, that left or that is
gone, the `receive` reads on and returns the client's own refusal or report.

On `NoticeKind::PublicEndpointChangeNotPublished` the host must:

- once a `receive` has read since the load or the restore, withdraw again each
  endpoint in `endpoints_withdrawn` with `remove_public_endpoint`, without asking
  the user again: the user already asked. The read first brings the record other
  devices had signed since, so the call removes under the current record and
  doesn't sign this device's older copy of the other endpoints over theirs. After
  a load, the call makes that read itself when no `receive` has. After a
  restore, the call makes that read itself first, and is refused with the
  Dispatch client's `NotNow` only when the read can't finish. If another
  device offered that endpoint again since, the user offers it again;
- show the user `endpoints_offered`, `endpoints_changed` and the current
  `own_public_endpoints`, and make those offers and payload changes again only
  when the user asks;
- with all three lists empty, show the user that a change of the public
  endpoints wasn't published, with the current endpoints;
- acknowledge the notice. It can be told again for the same change, with the
  same `id`, and acknowledging it again is no error.

Until then a withdrawn endpoint stays published, and the upkeep keeps renewing
the record that holds it.

A limit remains. When a renewed certificate is taken, the client signs the app
record again, never with the held change. After a load or a restore it takes no
renewed certificate before it has read the record the Dispatch holds for the
app, and the record it signs under the renewal builds on the base that read
settles, with this run's own changes (Dispatch spec 4.2). Paykit tells the
change before the reads that take a certificate in the ordinary course: a
receive's reads and its listings of the shared records. A call tries the
telling before it reads, and can end on it, when it is
a `receive`, when it makes a restore's first read (every write that waits for
that read does, a `block` included), when it lists the app's shared records,
such as `reconcile`, and when it proposes an Allowance (`propose_allowance` and
`propose_executable_allowance`). Any other request to the app's own Dispatch can
still take a certificate while the change is untold, when its answer shows that
the identity moved or isn't hosted there and the client then reads the own
`identity.json`. Examples are the refresh of the deny and allow lists before a
send or a flush, the refresh of the own `identity.json` before a payment or a
send and for a loss report (`recovery_members`), the reads of the own directory
during sends, the calls of a provider move or a provider loss, and any call the
host makes through `Paykit::app_mut`. This lasts from a failed telling at the
open until a call that tells the change, or a call that signs, tells it.

After restoring a backup, drive the wallet's first receive: until it has read
the record the Dispatch holds for the app, the record isn't changed or
published (Dispatch spec 4.2, 12.4). An endpoint edit asked before then
(`set_public_endpoint`, `remove_public_endpoint`, `set_public_endpoints`), and
`update_own_record`, make that read themselves first. They wait
(`NotNowReason::RecordReadOwed`, `RetryLater` in the bindings) only when the
read can't finish, or while the next paragraph's wait holds; a
read that fails returns its own error. Until the read, the client's own
publication reports `Publication::AwaitingRead`. A quote asked with
`pay_period_automatically` and `PeriodPrice::QuoteFor` doesn't read first: it is
refused with `client_not_now` until a `receive` has made that read.

The wait can last past the first receive. It stays while the Dispatch client
reports the record base unread (`AppEvent::RecordBaseUnread`): the read
couldn't take the record the Dispatch holds as the base for the next record.
The causes are an entry of the app in the Dispatch's directory that doesn't
verify, a record under another certificate, and a record under a renewal the
app refused (Dispatch spec 4.2). Each later receive looks again. It also stays
while `identity.json` lists a renewed certificate the app refused
(`AppEvent::CertificateRefused`): the Dispatch refuses a record under the
certificate the app presents until the app takes one it runs with. Meanwhile
`receive` keeps going and leaves the record owed in
`ReceiveSummary::app_record_owed`. After a restore that hasn't read its first
feed page, as under a renewal the app refused, `receive` doesn't get to the
record and sets nothing there, and payments and messages wait: they answer the
client's `NotNow`. No receive ends a wait for a renewal the app refused, whether
`identity.json` lists it or the record at the Dispatch is under it: the calls
above then answer `NotNowReason::RecordRenewalRefused` (`RetryLater` in the
bindings) until the signer issues a certificate the app runs with, or the host
registers the protocol the app lacks. Keep the change pending and make it again
once the cause clears.

`AppEvent::CertificateRefused` (`WalletEventData::Account { event:
AccountEvent::CertificateRefused { issued_at, refusal } }` in the bindings)
tells of such a renewal, once: it lacks a scope or a permission that the app's
Paykit scopes need, another protocol of the app refuses it, or it holds a scope
no protocol of the app owns; `refusal` says which (Paykit spec 3.2). The app
never takes it. It goes on receiving, sending and paying under the certificate
it holds until that one expires, or until the signer closes it, as a renewal that
removes a scope or a permission does at once (Dispatch spec 3.2). From then on a
payment answers `Refusal::NotCurrent`, with nothing written or paid; an attempt
that waits for its funding ends `failed` when it is funded, with the same refusal
inside `Refusal::AttemptFailed`. An app whose shared records aren't all listed
yet, as after a restore, waits for the next renewal with its payments and
messages, as above. Show that the app needs an updated approval from
the signer app, and acknowledge the event. The first `receive` after the signer
issued a certificate the app runs with takes it, with no other call. Until then
`App::record_waits_for_renewal` goes on saying so in Rust, also after the event
is acknowledged and after a restart: a host with no user in front of it, such as
a shop's server, asks that one.

`RecordBaseUnread` is information: acknowledge it like any other event and ask
the user nothing. When the entry doesn't verify, the receive that reaches the
end of the feed reads it a second time, then goes on by itself from the record
this device holds and publishes that one again (Dispatch spec 4.2, 12.4). An
endpoint withdrawn since the backup, which only the unreadable record showed as
withdrawn, can come back that way: show the wallet's public endpoints as
`own_public_endpoints` gives them, and the user removes one they don't want.

When publication
returns `Publication::AwaitingRecord`, the wallet still has a newer record
choice to settle. Keep the change pending and continue normal receives. A held
record change of any protocol in the app makes publication wait until it is
decided (Dispatch spec 4.2): while another protocol keeps a held change
undecided, the Homeserver copy is not repaired, Paykit's public Payment
Endpoints included. Have that protocol decide its change; Paykit never clears
another protocol's held change.
A restore carrying only the accepted offer can repair its missing public copy.

Each receive also brings the app record up to date after its read. A receive
that tries that upkeep still does its other work, and sets
`ReceiveSummary::app_record_owed`, when the record can't be brought up to date
for one of these reasons:

- the Dispatch client refuses the update as one it can't sign, for example
  because the rail now pays a list of endpoint identifiers the record can't
  carry;
- the own Dispatch doesn't answer;
- the record's copy on the Homeserver couldn't be written;
- the record's copy on the Homeserver is missing while the app runs on devices
  that share its keys: another device may have removed it to leave, so it is
  written back, and the reason clears, at the first receive that reads the
  feed to its end and so shows the app current;
- the Dispatch has accepted no record of the app yet, as after a provider loss
  or a restore from a backup that carries none: the copy is written once it
  does;
- a newer change of the record is still settling, and the copy waits for it;
- a renewal is due and the record has an expiry policy this version doesn't
  know, which a newer version brings up to date.

A receive whose read stopped, or that returned early, skips the upkeep and
says nothing of these. Any other upkeep failure fails the receive. The record
is tried again at the next receive that tries the upkeep, and
`update_own_record` tries it at once and returns its outcome.

The first receive after `Paykit::load` also reads the app's own entry in its
Dispatch's directory for this upkeep, once after each load (Dispatch spec 4.2),
and so returns one round trip later. For an app that publishes its record, the
Dispatch client's read also checks the record's copy on the Homeserver, one
more round trip: at the first receive after a load, then at most every 10
minutes, or whenever a publication is owed. When no work on the record was
left from before the load, these reads come after the received messages are
durable, so nothing is lost: if the own Dispatch doesn't answer the directory
read, the receive still returns what it received and sets `app_record_owed`,
and the next receive reads the entry again.

The Dispatch client reads the same entry once more after each load, before the
app's first write or backup, to see whether another copy of the app took over
(Dispatch spec 3.6). That is one more round trip in whichever call writes first.

While the store couldn't tell whether the last write of the record was applied,
every receive sets `app_record_owed`: neither a receive's upkeep nor
`update_own_record` changes or renews the record until the app is loaded again
with `Paykit::load`. A delivery the client kept goes again at the start of its
next read, so one that keeps failing there fails that receive.

## Use a Dispatch App built by the host

When the host opens the Dispatch App, use `PaykitConfig::protocol` to build the
protocol with the wallet's configured extension kinds. Register it in the App's
protocol set. Hand the App and that exact
protocol instance to `Paykit::attach` immediately after `App::join` or
`App::load`, before driving its feed or outbox. The wallet uses the same rail
as the protocol and the clock, Homeserver reader and publication setting of
the App. Other registered protocols stay with the App. As after a load, the
first edit of the app record after `Paykit::attach`, right after `App::join`
too, waits for a read to the end of the feed, as "Publish a public endpoint"
says.

```rust
use std::sync::Arc;

use paykit_sdk::{App, AppEnv, Paykit, PaykitConfig, Rail, Result, Timer};

async fn attach_wallet(
    env: AppEnv,
    app_id: [u8; 16],
    config: PaykitConfig,
    rail: Arc<dyn Rail>,
    timer: Arc<dyn Timer>,
) -> Result<Paykit> {
    let protocol = config.protocol(rail);
    let app = App::load(env, Arc::clone(&protocol), config.app.clone(), app_id).await?;
    Paykit::attach(app, config, protocol, timer).await
}
```

Use an SDK join constructor when Paykit should check the approval and the
rail's capabilities before the App is saved. Open backups with
`Paykit::restore` or `Paykit::restore_with_protocols` so Paykit validates the
journal before any restore write. If an SDK-restored store is still in
reconciliation on startup, reopen it with the SDK load constructors.

Back up after a `Rotated` event and after the app's own changes. Also back up
when the receive report's `generation` or `sequence` (`report.cursor.generation`
or `report.cursor.seq` in Rust) differs from its value in the last uploaded
backup. A receive can advance the cursor even without events. The first backup
after a load needs the network: until the Dispatch answers whether another copy
of the app took over (Dispatch spec 3.6), it fails and exports nothing. Make it
again once the network is back.

A backup restored in place, into the store of the installation it came from, keeps
what that installation still holds that stops a payment or records the payment
method's answer: a cancellation or an Allowance end not yet recorded, an Allowance
removed from the consent list, an answer held back, a block not yet in the deny
list, the newest payee records seen, the pause over a divergent record and the
messages kept over it, a list held over an unreadable record, and
each attempt's payment-method proof or failure (`jf/`). An attempt that ended
there after the backup, since no payment was started, the user resolved it or the
payee's receipt showed it paid, stays ended; an end that isn't sure stays in doubt.
Those method facts are
merged with the backup's and laid over every restored journal entry, so a backup
entry still `Paying` whose installation already learned the proof is restored as
paid and the restored app finishes writing `done` and sending the proof; for the
other kept items the restored app can only do less because of them, and the user
can act on each as before, by unblocking or consenting to a new Allowance. If the
installation's store is damaged or its kept proof or payment time for an attempt
disagrees with the backup's so that `Paykit::restore` refuses it, restore into a
new, empty store instead: that restore reads nothing of the old installation.

It also keeps the holds that installation was under, from an earlier restore or
from messages it missed, with the re-send requests they still owe. The restored
app's hold then reaches as far as the later of the two sides', and no answer given
before the restore counts: each request it covers and each Allowance on the consent
list waits until the user lets it go on again, also after a clean restore (Paykit
spec 7.2).

A receipt that installation sent with no answer yet may have been delivered or not.
The restored app sends none by itself and tells the host once, with
`NoticeKind::PossiblyDelivered`.

Every restore, in place or into a new store, installs the seen marks the backup
carries in place of the store's own (Dispatch spec 12.4 "Seen marks"). When some
were left out, the restore reports `AppEvent::SeenMarksIncomplete` once for each
registered protocol (`WalletEventData::Record { event: RecordEvent::SeenMarksIncomplete { .. } }`
in the bindings). It
is a notice, with nothing to acknowledge: from then on a record without a mark
is checked as new. A backup made before backups carried seen marks is refused.

An app holding plain `paykit_request` also reads the requests that other apps of
the identity sent under a label, such as the orders a shop's server manages. Its
backup leaves them out, as each app backs up its own (Paykit spec 6, "Verified
receipts"). It keeps what refuses a second credit of their settlements: the
settlement's mark, or else the receipt itself. The restored app reads those
requests again from their records, and reports nothing missing.

Register the extension kinds your app handles with `PaykitConfig::with_extension_kinds`.
After a receive, read `Paykit::extension_messages` and acknowledge each message by
sender and message ID once your extension has durably handled it. Reads leave the
messages available to the host across restarts. The wallet can evict untaken
messages when the per-sender or total bound is reached (Paykit spec 3.3).

## Outgoing payment history and payer access

An app granted `paykit_pay` can make payments and read the identity's past and
future outgoing Paykit history. This includes earlier payments made by other
wallets under the same identity and payments made without a request.

The bindings' calls don't show all of it. `requests` and `recurringRequests` show
which requests and Billing Periods were paid, by whichever wallet. `payments`
lists only this installation's own payments, and a restore into an empty store
doesn't bring back those made after the backup. `receipts` lists the receipts the
payees signed, whichever wallet paid, also for payments without a request.
Before its receipt has come, no call shows a payment without a request that
another wallet made.

We recommend that the signer or host explain this access in its own words
before the user approves the grant. This applies to direct payer grants,
Allowance executor grants with payer access, and grants that bundle payer
access with another protocol.

## Payment and delivery progress

Use the SDK states below to explain payment progress in the wallet's own words.
The wallet chooses how to present each state. While a payment may already have
gone through, keep that uncertainty clear and follow the reconciliation rules.

A Kotlin or Swift wallet can return no entry from `messageDelivery` after
delivery retention expires or after a restore. A retry can be refused after
an earlier try was accepted and its answer was lost. When delivery is
`Failed`, check the request or record before sending a replacement (Dispatch
spec 11, 12.4).

After loading, read the durable journal with `Paykit::payments()`. Match the
existing `PaymentView::attempt_id` and use its `stage` to track progress. A durable
`Stage::RailPaid` entry means the rail paid, with outcome reporting still
pending. Use `resume_payments` to progress outstanding work, then read
`payments()` again to refresh the journal view.

`resume_payments` returns every payment outcome the host has not yet acknowledged.
That includes outcomes for open payments and payments the call ended, even if
the outcome came from a background settlement, a cancelled call or a previous
session. A payment that ended without this wallet's own outcome, because the
user or another app resolved it, comes as
`PayOutcome::Resolved`: show nothing new to pay and read its state from `payments()`.
After durably recording or showing an outcome returned by `pay_*`, `resume_payments`,
`reconcile`, or `payment_outcomes`, pass that exact outcome to
`acknowledge_payment_outcome` (`Paykit::acknowledge_payment_outcome` /
`NativeWallet::acknowledge_payment_outcome`). Once acknowledged, no later
`payment_outcomes`, `resume_payments`, or `reconcile` call reports that same outcome
again unless a more conclusive outcome supersedes it (such as a payment found paid
after an earlier open or failed outcome; Paykit spec 7.2). After acknowledging `Pending` or
`Uncertain`, follow the payment in `payments()`. Do not rely on `resume_payments`
to repeat the same outcome.

A host may show a payment as sent as soon as its own payment method reports it
paid, before the `pay_*` call returns. Every answer of the call after that,
`Paid`, `PaidUnreported`, `PaidOutcomeUnwritten`, `RecordHeld` or
`RecordDivergent`, only says how far the payment's record is, and none takes the
"sent" back. Neither does `Pending`: the call answers it when the method took
longer than Paykit waits for it (30 seconds in the Kotlin and Swift bindings),
when the store couldn't keep the proof, or when the proof isn't a JSON object
Paykit can read. The attempt then stays open. In those bindings the other calls
go on while the method pays, so `payments` and `payment_outcomes` can show such a
payment before its `pay_*` call returns, pending first. An answer that came too
late is recorded by the wallet itself. In the other cases, and after a restart, a
resume asks the method for the payment by its attempt ID, so that lookup must
report it paid too. The outcome comes through `payment_outcomes`.

A payment that waits before its handoff, staged with `CommitOutcome::Pending`,
goes on only through `fund_staged_attempt`. That call reads the claim, the own
identity document and the request record again and repeats every check before the
method is called. While the own identity document can't be confirmed, it returns
`Refusal::IdentityUnavailable` and leaves the attempt waiting: call it again.

Anything that means the wait can no longer end in a payment writes the attempt
`failed` and returns `Refusal::AttemptFailed` with the reason, and nothing is
paid: the obligation found paid by another attempt, a cancellation or
rejection, a payment deadline passed, a Private Payment List the payee withdrew
since, an ended or conflicted Allowance, an automatic payment marked manual only,
held by a block floor raised past its request or past its Billing Period's
automatic window, or too little time left before the attempt's orphan age. The
payment method is asked about earlier attempts before the request record is read,
and an executor reads the account inventory and checks the Allowance's limits
again before the handoff, counting the
attempt's own reservation once; a lookup that fails, an earlier payment still in
doubt for an automatic one (by a lookup or by the account inventory), or a limit
whose room can come back leaves the attempt waiting. The waiting attempt itself
in the account inventory, as a host that records its own funding before calling
`fund_staged_attempt` (a swap) lists it, holds nothing. A limit no outcome
frees, or a destination past its expiry, writes it `failed`.

A user's payment goes on over only the doubt the user confirmed when it was staged
(`PayOptions::with_may_be_paid_confirmed`); a doubt found since writes it
`failed` with `Refusal::HeldForUser`, and the user's next payment returns
`Refusal::MayBePaid` with that doubt to confirm. A hold placed during
the wait, such as a `missed` feed item, returns `Refusal::HeldAfterRestore`,
and a record that doesn't read returns `Refusal::NotNow`; both leave the
attempt waiting: show the hold, and
call `fund_staged_attempt` again once the user confirms with
`confirm_possibly_cancelled` (in the bindings, `swapFundPayment` again after
`confirmPossiblyCancelled`).

`resume_payments` writes `failed` for a waiting
attempt that can no longer go on and reports it as `PayOutcome::Failed`; one
that can still go on stays `PayOutcome::Pending`. Once the wait has ended before
the handoff, by that call or a resume, a later `fund_staged_attempt` or
`fail_staged_attempt` answers `PayOutcome::Resolved`: nothing was funded, so a
host that recorded its own funding-started evidence first can record that the
payment was never funded. An entry restored from a backup, or one that reached
its handoff, is refused as `Refusal::Usage` and never reads as unpaid. A user's confirmation of an
unconfirmed payee identity holds only for the `identity.json` version it was
given for (Paykit spec 7.2, "Handoff window").

A request's payment deadline binds every handoff, the repeat of an attempt
included: past it, the wallet ends a first handoff `failed` and makes no repeat,
which leaves the attempt open as possibly paid (`PayOutcome::Uncertain`).

When another wallet marks a subscription manual-only, the wallet that started
a payment by hand can still resume that attempt after a restart. The SDK
reuses the same attempt ID if the method still guarantees idempotency. A
cancellation can withhold that repeat and leave the original payment uncertain.

After restoring, call `Paykit::finish_reconcile` (`finishReconciliation` in
the wallet bindings) after each `receive`. The user reviews nothing and is asked
nothing, also where the app can't verify its history, as after more than 30 days
away (`App::chain_gap`): the end of reconcile mode ends that too (Dispatch spec
8.3). In an app that runs another protocol beside Paykit, each protocol ends its
own part, that one's through `App::end_reconcile_for` or
`Paykit::end_protocol_reconcile`, and the last end ends the mode. Paykit's own
restore-held messages aren't settled by the finish: a later `receive` decides
them.

Call `finish_reconcile` after each `receive`, always: also once it has answered
`Done`, and in an app that was never restored. The host then keeps no state of
its own about a restore, and misses none of what a call can still have to do
after a `Done`: a payment record whose key comes later (below), an app given
`paykit_pay` later, or an app that stopped between the end of reconcile mode and
the call's last write, whose new payments wait for the next `Done`
(`RecoveryReason::PayerPassOwed`). With nothing due a call sends no request and
writes nothing: it reads the events not acknowledged yet, two marks, and each
record that still waits for its key, from the app's own store. It never reads
the feed or lists the records itself: `receive` does. Once those reads are done
it reconciles as `reconcile` does, then answers:

- `Done`: Paykit's part of reconcile mode is over, or there was nothing to
  finish. Ask nothing. Payments the restore left in doubt don't hold it: from
  the end on, uncertainty is per obligation (Dispatch spec 12.4 step 2.4).
  `Done` carries the reconciliation's report, which lists them. Each stays
  held from every automatic payment and repeat, and paid by hand only over its
  doubt, until the user decides it, when they choose to (`resolve_attempt`). A
  one-time request's row shows its doubt (`RequestStatus::MayBePaid`), and a
  Billing Period's view its own (`PeriodView::may_be_paid`, set for a payment
  still being made too, with `PeriodView::being_paid_here` where this app makes
  it). The user can say that a period was paid also when the wallet that paid it
  is gone. An unrequested payment's is in the report. `Paykit::reconcile` lists
  the ones in doubt again, after the end too. One the payment method still reports
  running, can't answer for now, as while its node syncs, or refuses to look up is
  among them and holds no other payment. `resume_payments` asks about each again,
  and returns a reason that lasts. A payment made after the backup is only asked
  about again by another `reconcile` where the records don't tell which endpoint it
  went to, or where the method's history doesn't survive a restore.
  The finish decides, acknowledges
  or clears nothing of them. A restore whose first read gave no verdict counts as not clean, and
  its re-send requests are queued, once. Reconcile mode ends once every protocol
  has ended its part: the finish never ends another protocol's part.
- `Later`: only this app's own next receives are missing: the restore's first
  read, a read to the end of the feed, the records still listing, a provider
  loss's evidence upload, or a raise of the block floor to send again. Nothing
  ended, though the call may have reconciled already, which is safe to repeat.
  Show nothing and call again after the next `receive`.

A payment record sealed under a scope key the app doesn't hold holds nothing but
its own payment. The finish ends beside it, every other payment goes, and a
payment of that request, by hand too, is refused as
`NotNowReason::ValueAwaitsKey`, since the record may show it paid. Once the
signer has stored the key, the record opens at the next `receive`. The first
finish after that reconciles again: a payment made after the backup, which only
that record names, is reported and its proof sent. No `receive` or resume does
that, which is why the finish is called after each `receive`, also after `Done`:
a host that stops calling it leaves the payee without the proof of a payment
made, until its next finish or `reconcile`. Until the key comes nothing needs the
user, and a key that never comes leaves that one request unpaid through Paykit.

Each call answers from state only: a `Later` stays the answer until the state
changes. `Refusal::NotNow` (`RetryLater` in the bindings) means that this app's
next reads may not be enough, as while the signer still has to store the current
scope key, or where no read the app owes explains the refusal: nothing ended,
payments stay refused, and there is nothing to ask, so call again after a later
`receive`. A transport, store or service failure stays an error,
never `Later`: retry as for `receive`. So does a stopped wallet's refusal, as
from any other call: an alarm, this app removed or having left, the account
gone, another copy of this app having taken over, or a recovery the provider
requires. Handle those as elsewhere. A wallet that runs `swap` finishes it
with `finishSwapReconciliation`, after the host's own swap steps. It judges
the same causes, and also waits while a listing is owed, and answers
`RetryLater` while the wallet has no current key of `swap`. When nothing holds
its end, it ends the swap's part first and then settles the swap's held
messages; otherwise it changes nothing. A `swap.swaps` record sealed under a key
not held doesn't hold the end: it shows no swap that needs its provider, so a
status request the restore held for it goes with no reply grant. Call it
until it has answered `Done`, also once reconcile mode is over: a call stopped
after the end settles the messages then. The host's swap steps: it read
`swap.swaps` and the swaps' claims and marked uncertain any own attempt
missing from its journal (`specs/swap/spec.md` Section 9.3).

After `Done`, these can still wait for the user, each where the host reads it
today:

- payments in doubt, as `reconcile` lists them, each decided with
  `resolve_attempt`;
- payment outcomes in `report.resolved`, acknowledged with
  `acknowledge_payment_outcome`;
- divergent records, in `divergent_records`, confirmed with
  `confirm_divergent`;
- held lists, in `held_lists`, confirmed with `confirm_held_list`;
- a request held after a restore that wasn't clean, refused with
  `Refusal::HeldAfterRestore` and paid with the user's confirmation;
- an Allowance not resumed after the restore, refused with
  `HeldForUserReason::AllowanceNotResumedAfterRestore` ([Resuming an Allowance
  after a restore or a provider loss](#resuming-an-allowance-after-a-restore-or-a-provider-loss)).

A missing receipt or an unavailable provider can leave the outcome unresolved.
Read `Paykit::notices()` after the first receive and on subsequent loads. A
`PossiblyDelivered` notice identifies an outgoing message whose recipient may
already have it. Reconcile it using the message ID, recipient and signed hash.
A receipt can still raise this notice after a provider loss and a later request
cancellation. The wallet verifies the original receipt write with the service
identity from that generation, then matches it to the signed receipt still held
for the same request. An unresolved receipt stays pending when that evidence
is unavailable.
The original wallet can resume an outstanding delivery when reopened from its
current store.

| Case | What to show or do |
|---|---|
| `PayOutcome::Paid` | The payment is recorded and its proof is queued. Show it as paid and keep the attempt ID. |
| `PayOutcome::PaidUnreported` | The method paid, and the wallet as a whole stopped before the outcome was recorded: the app is no longer current, its certificate expired, the account awaits a recovery, the store failed, another copy of this app took over, or an alarm. Show it as paid, still being recorded; never as refused or failed. Ask the user nothing and don't pay again. A stop that still stands comes with the next call that meets it, such as `receive`: handle it by its code. Once it is lifted, a resume records the payment and sends its proof. |
| `PayOutcome::Failed` | No payment was made and the failed outcome was recorded: the method definitively did not pay or refused the call, this app ended the attempt before calling the method, or the user confirmed it failed. Show the reason. |
| `PayOutcome::Pending` | Keep showing the same attempt while the method reports or the SDK resumes it. |
| `PayOutcome::Uncertain` | Show that it may already be paid. A receipt settles it, or the user does when they open the payment (`resolve_attempt` with the obligation and attempt of its entry in `payments`, also for a payment made offline), here or in another of their wallets, after which a later resume here ends it. |
| `PayOutcome::PaidOutcomeUnwritten` | The method paid and the proof is in the journal. Resume the same attempt to record it and queue the proof. |
| `PayOutcome::RecordHeld` | The method paid, but the record update is held. Resume when the record is readable or repaired. |
| `PayOutcome::RecordDivergent` | The method paid and the record awaits confirmation. Show the named record, confirm it with the user and resume. |
| `PayOutcome::Resolved` | The attempt is over: the user or another app resolved it, or it finished with nothing of this call's to report. Nothing new is paid. It doesn't say that no payment was made: read the payment's state from `payments` and the claim. In the Kotlin and Swift bindings it is opaque: they expose no claim read and no typed resolution, so a host can tell only that nothing new is paid, whether the method gave a proof (`paidByMethod`, while the wallet keeps the entry), and for a request its status and receipts; not who resolved the attempt or how. |
| `Stage::Recorded` | The journal exists before the Dispatch attempt write. |
| `Stage::Attempted` | The attempt is written and checked. Payment has yet to be handed off. |
| `Stage::Paying` | Handoff may have happened. Treat the attempt as potentially paid. |
| `Stage::RailPaid` | The method reported payment. The SDK still owns outcome recording. |
| `Stage::RailFailed` | The method reported a definitive failure. The SDK still owns outcome recording. |
| `Stage::AcceptanceOwed` | The payment outcome is recorded. Resume the outstanding acceptance delivery. |
| `Stage::Finished` | The journal operation finished. Read the request or activity for the outcome. |
| `Stage::Abandoned` | The journal entry ended before the attempt was written or money could move. |
| `Resolution::Done` | The user confirms the attempt was paid. Refused with `Refusal::Usage` for an attempt of this wallet's that never started its payment, such as one still at `Stage::Attempted` without a restore: offer `Failed` for it, or let it go on. A payment made offline and not recorded yet is recorded only with its proof, if the method finds one later. |
| `Resolution::Unknown` | The user leaves the attempt unresolved. A later attempt carries possible-duplicate risk. |
| `Resolution::Failed` | The user or the wallet confirms the attempt definitively did not pay: the money did not move and can't settle later. Under an Allowance it gives the attempt's reservation back, unless the wallet's payment-method history still reports the payment pending. A timeout, a missing receipt or an unreadable history is no such confirmation. Refused with `Refusal::AlreadyPaid` once the wallet has seen the payment made by the method's proof or paid history, a signed `done` on the claim, or a payer proof on a dated write of the record; a claim read showing `done` without a signature, or a copy of a proof held without a dated write, doesn't refuse it. |
| `MessageDelivery::Kept` | The batch is saved, and goes by itself with the same signed bytes. Don't make the call again. |
| `MessageDelivery::Queued` | Keep the same message ID while the outbox retries. A refusal with a code this version doesn't know also keeps the message queued, for a time, and so does a recipient's service that no longer hosts them (Dispatch spec 11). |
| `MessageDelivery::WaitingForAdmission` | Tell the user the recipient needs to admit this identity. |
| `MessageDelivery::CertificateNotCurrent` | Obtain renewal from the signer. The message can wait in the outbox. |
| `MessageDelivery::Accepted` | The recipient's inbox accepted the message. Payment and credit have their own outcomes. |
| `MessageDelivery::Failed` | Show the failure and inspect the record and attempt before deciding whether to send something new. |
| `MessageDelivery::Other` | Preserve and display the client state conservatively. |

## Request and Allowance status

`allowances` returns the Allowances the app can show in `entries`. A record or
pending proposal it can't read or verify doesn't fail the list: `left_out` counts
those, so only while it is zero and `complete` is true does an Allowance's
absence show that there is none. `never_open` says how many of them can't be used
until the record is written again, as a faulty own app could write one: say that
they can't be read, not that they are loading. The wallet pays nothing under
them, and there is nothing for the user to do. While a record or pending proposal
waits for its scope key, the whole call is refused with `NotNow`
(`ValueAwaitsKey`) instead, and `allowance` is refused with `HeldForUser`
(`Unresolved`) while a proposal the app can't read or verify might be the one
asked for.

The `record` returned by `propose_allowance`, `allowance` and `allowances`
is the account’s permanent Allowance key. The pending proposal lives at its
own ordinary key until answered or withdrawn. Pass the returned key to
`accept_allowance`, `accept_executable_allowance`, `reject_allowance`, `end_allowance` or `discard_pending_allowance`.
The seller uses `propose_allowance` with `AllowanceRole::Allowee` or answers
with `accept_allowance`. The payer uses `propose_executable_allowance` or
`accept_executable_allowance` after the user confirms the counterparty, budget
and automatic payments by this wallet.

Before creating a proposal, the wallet checks the current proposals for that
counterparty. Sent and received proposals have separate counts. A wallet that
sees eight already sent waits for one to close before it creates another.
A proposal the wallet can't read counts as one with every counterparty, in
both directions. Where only such proposals bring the count to eight, a new one
is refused with `NotNow` while some of them may still be read, and otherwise
with `HeldForUser` (`RecordUnreadable`). Ending or answering a proposal the
wallet can read makes room for one. A received one waits until there is room.
Records not listed yet also hold creation. Concurrent wallets may both
create while they each see fewer than eight.

Before you start an Allowance for a counterparty, call `receive`, then
`has_unjudged_message_from` with their identity. While it answers `true`, an older request of
theirs may still wait, which the Allowance would pay once it is judged (Paykit spec 8.1). Wait,
ask the user nothing, and ask again after a later `receive`. It asks no service and knows only
messages already read. The wait ends once the counterparty's servers answer and a `receive`
judged the message. While they can't be reached, the wallet drops a message whose sender it
couldn't check 21 days after it was accepted.

The answer also counts a stored request of theirs that the wallet still means to record, whatever
it waits for. It ends once the request is recorded or given up. A missing scope key ends the wait
at the latest 21 days after the request was accepted. After a refused write it is about 30 days,
longer while the wallet's records aren't listed yet or a write without an answer may still land. A
request the wallet can't process yet, as when its storage fails, its block list isn't read or its
own certificate is refused, waits until that is over. So hold back only the Allowances of a
counterparty with the answer `true`. A `receive` that reports `scope_keys_awaited`, a refused
certificate or a deferred message is no reason to hold back the Allowances of others.

A wallet with `paykit_allowance` can read another app’s pending record on its
account. `PendingAllowanceRecord::read` and `bind` check the signed parties,
proposal and physical key (Paykit wire 5.4). An unreadable or flagged value
keeps the last qualified roles and holds further action. A verified current
deletion ends that proposal’s lifetime.

If the payer restores a backup made before withdrawing the proposal, the wallet
cannot reopen the deleted proposal for spending. Even if neither the restored
wallet nor the service has a record of sending the withdrawal, it may have
been sent. The wallet does not resend it on that basis. A seller who accepted
the proposal may still see `Accepted` if the withdrawal never arrived.

An answer can lose to an earlier one. The user accepts a proposal, the Dispatch
doesn't answer, and the user then rejects it; or the user withdraws a proposal
the seller has already accepted. If the acceptance counts, the Allowance shows as
accepted all the same. Rejecting or withdrawing takes back the user's approval of
automatic payments, so nothing is paid under it by itself: `consented` is
`false`, `confirmation_needed` is `true`, and the user can confirm it
(`Paykit::confirm_allowance_executor`) or end it (`Paykit::end_allowance`).

The Dispatch can refuse an answer or a withdrawal, such as for a full limit
(`quota_exceeded`). Either the call fails with that error, or the wallet had kept
the write without an answer and it is refused when it goes again:
`Paykit::message_delivery` then shows `MessageDelivery::Failed`. Either way
nothing was recorded or sent, the Allowance still shows as `Proposed`, and the
wallet doesn't try again by itself. The user can give the same answer or the
other one once the cause is gone.

On explicit acceptance, each party records the signed proposal and answer and
removes its current pending proposal together. The payer’s write also creates
the empty spending ledger bound to that answer. The payer wallet needs
`paykit_allowance` to approve the original and `paykit_allowance_execute`
to create the ledger. Every later ledger write needs the same execution scope.
An unanswered write retains the original signed reply for retry. Automatic
payment also requires the payer's explicit choice to use this wallet as executor.

After the original exchange applies, the approving payer calls
`Paykit::resume_allowance_executor` with the permanent Allowance handle to
complete its first executor grant. Repeating that call or reopening the same
wallet preserves the original grant. A sibling wallet, missing original
application or unverified ledger change leaves the grant held. When the grant's
write gets no answer, the Allowance isn't consented yet even if the grant later
applies: retry `Paykit::resume_allowance_executor` until it succeeds. Each retry
sends the kept grant again first, so no `receive` is needed in between, and no
second grant is built. While a record the grant needs can't be read for now, the
call fails with a `RetryLater` error, mostly `Refusal::DispatchUnavailable`. The
user has nothing to decide: what they approved stands. Make the same call again
later, after `retry_after_ms` where it is set, a confirmation with the `hold` it
was given for. If the client instead gives the grant's batch up with an
unknown outcome (`AppEvent::KeptBatchDropped`), the grant may have applied without
this app's record of it, and the resume stays held. After a
restore that isn't clean or a `missed` item, the user confirms again before the
first grant, as for any Allowance that requires consent again: show the
counterparty, terms and this executor before calling
`Paykit::confirm_allowance_executor`. These calls establish the first grant.

Call `Paykit::reconcile_allowance` to read this executor's verified usage.
The method adapter supplies `Rail::allowance_history` for the payer's entire
wallet account, including other installations and previous certificate lifetimes.
`Some`: the complete history, for a host that supplies one. An error: the host
supplies one but can't read it now; it holds automatic payment and never falls
back to the lookups. `None` (`null` from `allowanceHistory` in the bindings):
the host supplies none, whether or not the wallet keeps one. Only a complete
history may be answered as `Some`.

Which to choose: with a history supplied, an Allowance can go on after a restore
even where the method's own lookups expire, and without asking the user where
the history explains everything since the backup and no resume was confirmed
before. But it then counts for every automatic payment, except under an
Allowance resumed after a provider loss, where only the method's own lookups
answer (Paykit spec 8.3, After provider loss). In this version a failed or still
pending payment the user made by hand in it holds automatic payment. A
host whose method's own lookups last, for every installation that uses the App
ID, can do without one: after each restore the user confirms a resume, and again
if another installation moves the ledger on by more than one write before this
app reads it.

While the method answers `None`, Paykit can still pay automatically from the
method's lookup (`Rail::payment_by`) of each attempt the Allowance ledger lists
that isn't `done`. An attempt this
installation made that the lookup doesn't know counts as never handed off, and
its reservation is released. Any other attempt the lookup doesn't know, such as
another installation's, stays reserved until it is `done` or the lookup says it
failed, and the user can pay its request by hand (Paykit spec 8.3, Own lookups outside a restore). The
lookups are used only when all of these hold:

- the executor's state for the Allowance was never restored from a backup, or its
  user confirmed a resume since the last restore: then the lookups answer only for
  attempts this installation journaled after it;
- its app has held every grant of the Allowance and has written no repair;
- the method keeps its history for good (it declares no history retention);
- the lookup answers for every installation that uses the App ID: a wallet that
  shares its App ID across installations answers it for all of them, or supplies
  the complete history.

Otherwise `None` holds automatic payment, and the complete history is what lets
it pay. When reconciliation
returns `None`, show usage as unknown and keep automatic payment on hold.
While the Allowance or its ledger can't be read for now, it fails with a
`RetryLater` error instead: call it again later, and hold nothing for the user.
An older backup can predate the proof of the original grant. When the
installed wallet still has that proof and its later ledger, reconciliation
counts the outstanding reservations. Show the existing consent prompt if the
restored Allowance requires confirmation.

After a provider loss, an Allowance granted before the loss pays nothing
automatically until its user confirms a resume, as after a restore: its view shows
`resume_needed`, and a payment and the executor's grant both answer `HeldForUser`
with `AllowanceNotResumedAfterRestore`. One confirmation resumes it for requests
that come after the loss (After a provider loss, in Resuming an Allowance after a
restore or a provider loss).
A one-time request created before the block floor rewritten after the loss is
paid only by hand, under an Allowance or not (Paykit spec 8.1, 8.3).

Check `Paykit::ledger_alarm` when opening the wallet and after a reconciliation
error. If it returns an alarm, show that payments are paused and explain why.
The Dispatch client stops new attempts, including manual payments (Dispatch
spec 10.1). The signer ends it: it declares a provider loss, at the same
service or another one, or moves the identity or changes the service key. Keep
calling `receive` at the usual pause meanwhile. The receive that follows the
later generation reports `AppEvent::AlarmEnded`: stop showing the alarm, then
acknowledge the event, which stays in `unacknowledged_events` until then. After a
restore, go by `App::alarm` (`restoreState().alarm` in the bindings), since the
backup can carry an event from before it. After a provider loss, finish the
reconciliation before payments go again. A payment whose claim this app saw
settled at the lost service still counts as made. The new service never held
that claim, so it may show it free or not at all, and the app can take that for
another fault: it raises an alarm again, which the signer ends the same way. A
free claim raises none where the app keeps the proof the lost service signed
when the claim settled.

Under an Allowance, a failed attempt gives its reservation back, amount and
count, whichever of the user's apps recorded the failure (Paykit spec 8.3,
`failed` releases): the payment method answering that it failed, or the
wallet's confirmation of an attempt it can't resolve otherwise
(`resolve_attempt` with `Resolution::Failed`, `resolve_confirmed_attempt` in
the bindings). The wallet decides, so confirm a
failure only when this exact attempt did not move money and can't settle
later. A timeout, a missing receipt or a history that can't be read leaves the
attempt unresolved, and it stays counted. A failed attempt whose payment the
wallet's payment-method history still reports pending stays reserved too, and
its claim is not paid again automatically, until the history answers (Paykit
spec 8.3, Pending holds a failure). Receive or resume and read the
verified usage again before showing the capacity back. If the payment turns
out to have gone through, a later paid outcome or proof counts it spent again,
once, which can take the Allowance past a limit by at most that payment.

A failed attempt that another of the user's apps made holds its claim the same
way, whatever this app's payment method says of it: only the app that made it
can tell whether its money moved, and its answer doesn't reach this app
(Paykit spec 7.1). A `Refusal::MayBePaid` names such attempts in its doubt
(`other_app_failed`, `otherAppFailed` in the bindings): show the user that
another of their devices may already have paid this, or its payment may still
complete, so paying again could pay twice. No automatic payment
goes, under an Allowance or by the app's own policy; the user can pay by hand
over that doubt. The hold ends once the claim settles or a payer record holds
the attempt's proof, and the payment is then refused as paid, as it is when
this app's payment method shows that attempt paid.

The Dispatch deletes a claim without a deadline 400 days after its last entry at
the earliest. A payment the user marked paid without a proof shows nowhere after
that. So an old request without a deadline, or an old Billing Period of a
subscription without one, that a wallet had started to pay and no proof shows
paid, is refused with `Refusal::MayBePaid`, its doubt saying so (`claim_deleted_by_age`,
`claimDeletedByAge` in the bindings; Paykit spec 7.2). Its row shows
`RequestStatus::MayBePaid`, a period's `PeriodView::may_be_paid`. Show the user
that it is old and may already have been paid. No automatic payment goes; the
user can pay by hand over that doubt, each time anew.

To pay an eligible one-time request, call `Paykit::pay_under_allowance`
with the same permanent Allowance handle. The wallet reserves the transfer
amount under the grant before calling the payment method. A refused limit, or
usage left unknown (no complete history and no own lookups it may use, or a
lookup that fails), leaves the request unpaid. Use the request and
receipt views to show a completed payment. The user can still choose to pay
a request by hand with `Paykit::pay_request`.

While the Allowance or its ledger can't be read for now, the call fails with a
`RetryLater` error, mostly `Refusal::DispatchUnavailable` ([Refusals](#refusals)):
no attempt was opened and nothing was paid. The user has nothing to decide, and
the wallet doesn't pay the request by itself: make the same call again after the
next `receive`. `Paykit::accept_subscription_under_allowance` and
`Paykit::pay_period_under_allowance` answer the same way. This is about the
reads before an attempt is opened. Where the last check before the payment
starts can't read them, the call answers `PayOutcome::Pending`: nothing was paid
yet, and `resume_payments` settles the attempt after a later `receive`.

Paykit adds no rule on when a request was created relative to the
Allowance. A host that pays automatically only requests created after the
Allowance was accepted reads two times: `RequestView::created_at_ms`, the
request's signed `created_at` (bindings `OneTimeRequest.createdAtMs`), and
`AllowanceView::acceptance_created_at_ms`, the signed `created_at` of the
acceptance (bindings `AllowanceView.acceptanceCreatedAtMs`), which is `None`
while the record holds no acceptance. Both are signed claims from two
different clocks, the payee app's and the accepting app's, so a host
comparing them chooses its own clock tolerance. A
payee can always date its own request later, so the comparison keeps older
requests out of automatic payment and is not a proof.

To label a payment as automatic, read the Allowance it was made under. Keep no
list of your own. The value is the Allowance's `record`, as every Allowance
call takes it, and it is absent for a payment by hand:

- `PaymentView::allowance` (bindings `PaymentEntry.allowance`), for each
  payment in the journal;
- `RequestView::allowance` (bindings `OneTimeRequest.allowance`), for a paid
  one-time request, and `PeriodView::allowance` for a paid Billing Period at
  the payer. Both come from the stored payment proof, so they show after a
  restore too. A payment settled since the backup isn't in `payments()` then:
  show it from its request.

The same three carry the proof that the payment method gave: `PaymentView::proof`,
`RequestView::proof` and the payer's `PeriodView::proof` (bindings `proofJson`, a
JSON object). With it a host finds the payment in its own wallet, such as by a hash
in the proof, also after a restore and once the record moved to the user's
Homeserver. It is absent until there is a proof, and stays absent where the user
said that a payment was made. Its content is the method's alone: keep it out of
logs, and never show it to the user.

`AllowanceView::totals` holds what the Allowance has paid, in the asset of its
terms and without fees: `paid`, and apart from it `reserved`, the payments whose
outcome the ledger doesn't hold yet. It is absent where the amount isn't known,
such as on the Allowee's side, before the acceptance or while the ledger can't be
read or believed: show no amount then, not zero. It is for display;
`Paykit::reconcile_allowance` gives the usage the limits are checked against.

| Case | What to show or do |
|---|---|
| `RequestStatus::Open` | Show the request and the current conditions for acting on it. |
| `RequestStatus::BeingPaidHere` | Show the current payment attempt. |
| `RequestStatus::BeingHandledByOtherWallet` | Show that another own wallet holds the attempt. An attempt cut off on one device, such as by a crash, holds the request on the identity's other devices until it is orphaned, by default the payment method's longest completion time plus ten minutes: a known limit, kept so that the request is never paid twice. Once that attempt is orphaned, the request shows `RequestStatus::MayBePaid` instead, and paying is refused `Refusal::MayBePaid` without a doubt (`may_be_paid_reconcile`). Once that attempt is reconciled as not paid, a request past its deadline is then refused `Refusal::DeadlinePassed`, after the user confirms any doubt that remains. |
| `RequestStatus::MayBePaid` | Show the doubt and follow the SDK's confirmation or reconciliation path. It includes the wallet's own payment that failed after the payment method had shown it running, until the method's history shows it failed: `Open` from then on, after a restore too. |
| `RequestStatus::Paid` | Show it as paid, based on the settlement, the held payment proof, or the wallet's own record of the payment, which a restore brings back before the claim is read again. |
| `RequestStatus::Rejected` | Show that the identity rejected the request. A payer's dismissal of a request is a rejection: record it with `reject_request` (`rejectRequest` in the bindings). It is recorded on the request, so it shows after a restore too. `cancel_request` ends a subscription or a request already accepted; on a request not yet answered it shows `RequestStatus::Cancelled` instead. |
| `RequestStatus::Cancelled` | Show that the request was cancelled: `stopped_by` says by the payer or by the payee. While it is absent, show that the subscription is being cancelled: the user's cancellation isn't recorded yet. |
| `RequestStatus::Expired` | Show that the unpaid proposal expired. |
| `RequestStatus::Held` | Show the current restore or missed-item hold and ask for confirmation. |
| `RequestStatus::Unrecorded` | Show the received request while its record is still owed. Keep payment actions disabled. |
| `RequestStatus::Blocked` | Show that the payee is blocked and the request is paused. |
| `RequestStatus::Divergent` | Show the affected record and the recovery confirmation it needs. |
| `RequestStatus::Subscribed` | Show the active recurring request and its Billing Periods. |
| `RequestStatus::Ended` | Show that no new Billing Periods remain. Earlier periods can still have outcomes. |
| `PayeeStatus::Requested` | The request was sent and awaits an answer. It stays so after its proposal expiry, since a payment started before then can still be credited ("Selling with a request"). |
| `PayeeStatus::Accepted` | The payer is paying or has subscribed. |
| `PayeeStatus::Rejected` | The payer rejected the request, which is how a payer dismisses one. `stop_reason` is the reason it gave, if any. |
| `PayeeStatus::Cancelled` | Either side cancelled it: `stopped_by` says which side, not which of its apps. |
| `PayeeStatus::ProofReceived` | Use the payee's verification and credit path. Show the proof as awaiting credit. |
| `PayeeStatus::Receipted` | Show the payment as credited and retain the receipt. |
| `AllowanceStatus::Proposed` | The proposal awaits an answer. |
| `AllowanceStatus::Accepted` | A stored acceptance is visible. Payments funded by this Allowance require its executor. |
| `AllowanceStatus::Rejected` | The recipient rejected the proposal. |
| `AllowanceStatus::Ended` | Show that the Allowance stopped or was withdrawn. While `end_not_recorded` is set, show that it is being ended: the user's end isn't recorded yet. This wallet pays nothing under it; another of the user's wallets that executes it may still pay until then. This wallet records the end by itself at a later `receive` or `resume_payments`, also after `end_allowance` failed. Ask the user nothing. |
| `AllowanceStatus::Conflicted` | Show that the competing proposals or replies prevent further use. |
| `AllowanceStatus::AwaitingConflictCheck` | The wallet kept a message that may contradict this Allowance: placing it expired, or the proposal ended before the wallet read the Allowance's record. Keep this Allowance on hold while the wallet checks its record. The check may never settle: the user can end an accepted Allowance meanwhile with `end_allowance`. |

## Scheduling a Billing Period

Before the user accepts a recurring request, check its `destination`: unless
`per_period_endpoints` is set it serves every Billing Period (Paykit spec 8.2), so when the
payment method can pay none of its endpoints more than once, show that this wallet can't pay
the subscription.

The host schedules payments and records the user's recurring-payment policy. Accepting a
subscription schedules no payment. To fund it from an Allowance, its approving payer wallet
calls `accept_subscription_under_allowance` with the request and its permanent Allowance
handle. While a message from the payee waits to be judged, that call answers `NotNow`
(`read_again`): call `receive`, then accept again; the user can accept meanwhile (Paykit spec
8.2). For each eligible occurrence, call `pay_period_under_allowance` with that request
and its exact Billing Period. The wallet checks the pinned Allowance, available budget and
payment method before it pays. A rate-priced endpoint requires a different funding decision.
The protocol lets the user move a subscription's future Billing Periods to another accepted
Allowance (Paykit spec 8.3); the move never changes past usage, attempts already made,
reservations or obligations in flight. This version offers no call to make the move yet:
accepting the subscription again under the new Allowance answers `Refusal::Subscribed` and
moves nothing. Until then, after the Allowance a subscription was accepted under ends, its
later periods answer `Refusal::AllowanceEnded` and the host pays them by hand
(`pay_period`); a new Allowance pays the subscriptions accepted under it.
If a later period requires its own destination, the wallet waits for signed details for that
occurrence from the selling app named by the request, if one is named. It selects the
latest valid details the payment method can pay within the request and Allowance. A newer
rate-priced offer leaves an older payable offer available. An unexpired destination already
held for the occurrence remains usable after the window for receiving new details closes.
Missing details return `NoDestination`, and unsupported endpoints leave the period unpaid.
After interruption, call `resume_payments`. Read the seller's receipt with
`ReceiptsOf::Period` for the same request and period.

Every payment call names an exact Billing Period. Get it from the request's recurrence; do
not compute periods yourself (Paykit wire 4.4). A Rust host reads `RequestView::recurrence`
and calls `paykit_lib::periods::Recurrence::lookup` with a time, or `first` or `periods`. A
Kotlin or Swift host passes `RecurringRequest.recurrence` and a time to `billing_period_at`
(`billingPeriodAt`), which returns the period containing that time, or none outside the
recurrence. Pass the recurrence's `starts_at` for the first period and a period's `ends_at`
for the next. A recurrence with no `ends_at` never answers none from its `starts_at` on, so
stop at the host's own horizon, such as the current time; at a period that would end past
the latest time the wire carries, `billing_period_at` fails with `InvalidInput` (`at_ms`).
The first period has no previous one, and may start at 0, so never step back from it. A
payee can send a recurrence whose first or last period has a time outside the wire's range,
so no message can name any of its periods: `periods` then returns an error, as does
`lookup` at any time from the first period's start, and `billing_period_at` returns none at
every time. `first` returns an error only when the first period is out of range, and `last`
only when the last one is, so a Rust host checks both before using either. The `periods` of
either view list only the periods that already have a record, and the payer's also one
attempted with no record the app can read while it is or may be paid (`PeriodView::paid`,
`PeriodView::may_be_paid`). Both also list a paid period whose record moved to the user's
Homeserver, as long as the app holds nothing of what that record held
(`PeriodView::record_unread`, `recordUnread` in the bindings): show it as paid, with its
receipt and details as not readable now, never as a receipt still to come. `may_be_paid` is set while a payment of the period is being made,
by this wallet or another own one, and while its outcome isn't known.
`PeriodView::being_paid_here` is set beside it while this wallet is paying the period itself:
show a payment in progress then, not a doubt.

For a current period outside an Allowance, choose how
the host may use the endpoint before calling `pay_period_automatically`.

- Use `PeriodPrice::RequestedAmount` when the host authorizes an eligible endpoint that
  transfers the requested asset and amount. This call can pay immediately.
- Use `PeriodPrice::QuoteFor(endpoint)` to inspect a signed rate for that endpoint.
  The call returns `PricedByRate` or another refusal and opens no attempt. It still opens
  no attempt when another endpoint can transfer the requested amount.
- Use `PeriodPrice::AtRate(quote)` only after the host authorizes that exact quote. If
  the user or policy declines it, leave the period unpaid and make no payment call.

For example, a user can authorize one subscription's current monthly period at a named
shop, payable to its chosen BTC endpoint for at most 0.0002 BTC at a rate of at most
0.00002 BTC per requested USD. Check the request, period, destination and both assets
before comparing the decimal amounts. If either ceiling is exceeded, keep the payment
waiting or show this quote to the user. The same standing policy can evaluate the next
month's quote. The SDK checks the signed source, amount and payment method again. The
SDK makes no fee check: your payment method bounds the fee. For a payment by hand, pass the
authorized quote through `PayOptions::with_rate_authorized`.

The SDK checks the automatic payment window, the request and period records, and the
usual payment restrictions again before handoff. A missed period remains available for
`pay_period` when its other payment conditions hold.

While a message from the payee waits to be judged, such as when their Homeserver couldn't be
reached during `receive`, no automatic payment goes to them, by policy or under an Allowance:
the message may be their cancellation (Paykit spec 8.1). The same holds while their
cancellation or `allowance_end` is stored locally because it couldn't be processed yet, until
the SDK keeps its stop, and while a stored message of theirs can't be read. The call answers
`NotNowReason::ReadAgain` (`read_again`, `RetryLater` in the bindings) and opens no attempt.
Ask the user nothing: call `receive`, then make the payment again. What the user starts isn't
held back. A payment for a request or a Billing Period, or one without a request from the
payee's Private Payment List, first judges what its own look-up of the payee allows. It is
refused as `Cancelled` if that shows their cancellation, and goes by a newer list or a
withdrawal it shows: a destination of the older list that the user chose is refused, so show
the new one. `fund_staged_attempt` judges the same way before it hands off an attempt the user
started on a request, a Billing Period or a destination from the payee's Private Payment List,
and a cancellation, or a withdrawal of that list, has the attempt written `failed`.
The next `receive` reports what was read. A payment to a public endpoint and an acceptance go
on as if nothing waited. `resume_payments` likewise repeats no payment to them meanwhile, also none the user
started, and reports it `Uncertain`. Payments to others go on.

No automatic payment goes to anyone, with the same answer, until a `receive` since the wallet
was loaded has read the feed to its end: one that failed, or whose report says `more` or
`stopped`, may have left a cancellation unread. While it says `more`, read on, then make the
payment again. While it says `stopped`, or reports `AppEvent::ListingWaitsForKey`, reading
again changes nothing: automatic payments wait until what the report names is dealt with, so
show that to the user, as for any stopped read. A payment the user starts doesn't wait for
this. A repeat by `resume_payments` does, whoever started the payment: it is reported as
`Uncertain`, so call `resume_payments` again once the feed is read.

### Cancelling a subscription

`cancel_request` ends a subscription the user pays, also while one of its Billing Periods
is being paid or its payment's outcome isn't known (Paykit spec 8.2, "Ending"). No payment
of a period starts after it, by hand, automatically or under an Allowance, from any of
the user's wallets. A payment already handed to the payment method goes on to its outcome,
and its proof counts, with the subscription still cancelled. One that this wallet had not
handed off yet is written `failed`, and `payment_outcomes` tells it. If a handoff never
answered, for example because of a restart, Paykit doesn't repeat it once the subscription
is cancelled. That attempt stays
`PayOutcome::Uncertain` until a receipt or the user settles it, as the `PayOutcome::Uncertain`
row of [Payment and delivery progress](#payment-and-delivery-progress) says.

After the call, show each period whose `PeriodView::may_be_paid` is set as one that may
still be paid, or as being paid where `PeriodView::being_paid_here` is set too. It is a
status: ask the user nothing. It clears with the payment's outcome, so keep calling
`receive` and `resume_payments` as before. A failed payment that another of the user's
wallets made keeps it set here, since only that wallet's payment method can
tell that nothing was paid (Paykit spec 7.1).

When the call fails and the error's `kept_batch()` names a batch, don't call it again: this
wallet starts no payment of the subscription any more, and `receive` or `resume_payments`
finishes the cancellation, with nothing to ask the user. The same holds when the app ends
during the call, or the store can't tell whether it kept the cancellation: read the
request again, and while it shows `RequestStatus::Cancelled`, the cancellation goes on by
itself. After `quota_exceeded`, a full limit at the Dispatch, it goes on by itself too, once
there is room. After any other error the call changed nothing. Until it is recorded, the
subscription shows `RequestStatus::Cancelled` with no `stopped_by`, and another of the
user's wallets may still pay it. Show that state as being cancelled, not as done, until
`stopped_by` is set. A `PaykitError::Conflict` means that the user's other wallets kept
writing the request through 3 tries: nothing was cancelled, so call it again. When the
user cancels again while the first cancellation still waits, the call finishes that one
and answers `Refusal::Cancelled`, or names its batch again.

## Blocked counterparties

Blocking pauses what is open with a counterparty. It ends nothing (Paykit spec 8.1).
When the user blocks a counterparty with `block`, tell them that their open
subscriptions and Allowances with it are paused, not ended: while the block holds, no
Billing Period is paid automatically and no payment is made under an Allowance. To end
one, call `cancel_request` for a subscription the user pays, `cancel_sent_request` for a
request the user's shop sent, or `end_allowance` for an Allowance. List them with
`requests`, where a request from a blocked payee shows `RequestStatus::Blocked`, with
`payee_activity` for the requests the shop sent, and with `allowances`.

To hide blocked contacts on your screens, take `blocked_counterparties`: it answers from
the wallet's own copy of the list, with no network request. A `receive` reads the list
again once it is due; for a fresh answer use `allow_list`.

When the user unblocks a counterparty with `unblock`, show the subscriptions and
Allowances with it that resume paying automatically, from the same calls, so the user
can end any they no longer want before its next period is due. An unblocked subscription
pays its later periods automatically; cancelling or ending it is the explicit stop.
Messages held while the counterparty was blocked go once it is unblocked, unless they
are more than 30 days old. Those are given up and never sent from this installation, and
`NoticeKind::MessageGivenUp` names each one an activity record holds. The notice says
only that this installation never saw the message accepted: after a restore, the device
the backup came from may have delivered it.

## What the host drives

### Sending queued messages

The outbox is the host's to drive. `Paykit::flush` (`NativeWallet::flush` in the wallet bindings) has every queued message tried once, those of all contacts at the same time, and a contact's in their order. There are two exceptions. Messages that wait until the flush has read the service time or the deny list can go in another order, and after a later message that needs neither, such as a payment's proof (Paykit spec 8.1). And what the user sends can go before a message that waits because the contact's Dispatch was asked too often, also when both are about the same request: the recipient takes them in either order. In the wallet bindings it sends the swap requests too, the least tried first. `receive` signs and queues what it owes, such as the renewal of a Private Payment List, and retries the batches it keeps, but `flush` sends the queued lists: a `receive` doesn't wait for contacts that can't be reached.

Call it (Dispatch spec 11):

- when the app starts, returns to the foreground or gets its network back;
- after a `receive` whose report shows another `generation` or `sequence` than the report before it;
- after a call of the host's own that queues something, such as `publishListTo` in the wallet bindings;
- after `resumePayments`, `reconcile` and `finishReconciliation`, which try no message queued before them, so that no contact that can't be reached delays them;
- before the app goes to the background;
- otherwise from time to time, with growing pauses.

Call `resumePayments` at every app start, after a `receive` whose report says neither `more` nor `stopped`: it repeats no payment until a `receive` has read the feed to its end. Call it too when the payment method reports the outcome of a payment, also of one it had reported failed, and after a payment call that ended without a definite outcome. Otherwise call it only while `payments()` lists a payment whose stage is neither `Finished` nor `Abandoned`: when the app returns to the foreground, when it gets its network back, and in between with growing pauses. Don't call it after every `receive`: it goes through every payment the wallet keeps. Make one call at a time, and `flush` after it: the resume sends only the messages of the payments it finishes.

Don't call `flush` after a feed wait or a `receive` that brought nothing: each flush looks up again every contact that can't be reached. What a `receive` queues by itself, such as the renewal of a list, moves the `sequence` that the next `receive` reports, and goes with the flush after that one.

One `flush` is enough each time: a message that couldn't be delivered stays queued for the next flush. Before the app goes to the background the flush also sends the cursor move that the reads deferred (Dispatch spec 8.2).

In the wallet bindings, each contact's messages go on their own. A call that sends, such as a payment with its proof, queues its message and answers, and the wallet sends it right after. For that it asks the contact's servers, their Homeserver and their Dispatch, which takes long for one that can't be reached: no other call and no message to another contact waits for it, so the host needs no queue of its own. The calls that send one message (`sendRequest`, `proposeAllowance`, `proposeExecutableAllowance`, `sendPeriodDetails`, `acceptSubscription`, `acceptSubscriptionUnderAllowance`) answer with its `msgId` and a `delivery` that says `Queued`, or `Kept` while the batch waits to be accepted, never yet what the contact's Dispatch said. Only two calls wait for a message to be tried:

- `messageDeliveryAfterTry(msgId)` answers where a message stands once its try has ended. So a screen shows "Queued" or "Sending" at once, and changes to "Sent" when this call answers `Accepted`. With no try due it answers at once: for a message tried already, one whose batch is still kept, one that rests until a later pass, or an ID the wallet doesn't know. A host that stops waiting leaves the message queued, and it goes all the same. Call `flush` after this answer, not before it: a `flush` during the try can put the answer off by a request to the wallet's own Dispatch.
- `flush` returns once every message queued before it was tried and every send under way at that moment has ended, those of earlier calls included. It waits for the look-ups that received messages need too, those that had to wait for a place included unless 20 seconds went by. So wait for it before the app goes to the background, also right after a call that sends, with a time limit of the host's own.

A `flush` can take longer than a phone gives an app that goes to the background. A request to a server that doesn't answer ends only at its time limit: 10 seconds for a contact's Homeserver, then up to 40 for their Dispatch. With many such contacts it can take more than a minute. The host can stop waiting at any point:

- **Cancelling `flush`** in Kotlin ends only the wait; a cancelled Swift task keeps waiting. The sends go on in the background for as long as the app runs, those to contacts that weren't asked yet included.
- **`shutdown()`** doesn't wait for the requests still open but drops them. A `flush` under way fails with `Closed`.
- **When the system suspends or ends the app** in between, nothing is lost either, as after a `shutdown()`. Each message is stored until its recipient took it, and one that may have arrived is sent again as the same message, which the recipient takes once. What wasn't delivered goes with the next `flush`.

When the user's own Dispatch doesn't answer, a call that writes is saved before its first try and answers after it, which can take up to 40 seconds. A call made meanwhile begins only then, except behind a `sendRequest`: a further `sendRequest`, a `cancelSentRequest` or an `endAllowance` ends that wait at once, and the first request answers `Kept`. `stopWaitingForFirstTry()` ends the wait of a `sendRequest` under way without another call, such as when the user has waited long enough. It does nothing while something else holds the wallet, so show the request as being sent until its own call has answered. A Rust host counts what a request's first try gives way to with `Paykit::requests_give_way_to`. From there on each later call is saved behind the first at once, with nothing sent. If the app ends before a call has begun, nothing of it was saved, so a host that shows a write as queued before the call has answered must have saved it itself. For a request, it looks after a start for the order's own Payment Reference, as "Selling with a request" says. After a whole read (neither `more` nor `stopped`, no kept batch waiting, no record left out) an order without a record is shown as not sent. The host never sends it again by itself.

A payment by hand and most Allowance calls read before they write, so without an answer they fail after up to 40 seconds. `stopWaitingForDispatch()` ends that wait for the one under way: `payRequest`, `payPeriod`, `payWithoutRequest`, `proposeAllowance`, `proposeExecutableAllowance`, `acceptAllowance`, `acceptExecutableAllowance`, `rejectAllowance`, `endAllowance` or `confirmAllowanceResume`. A request has its own, `stopWaitingForFirstTry()`: neither ends the other's calls. When to call it is the host's choice, such as when the user has waited long enough. It returns at once, and the call answers by how far it got:

- **While it only reads**, it fails at once with `wait_ended` (`RetryLater`). Nothing was saved and nothing goes out later. Say that the Dispatch can't be reached, and let the user make the call again whenever they like: it starts anew. Two things to know. A rejection or the withdrawal of a proposal may already have taken back an approval of automatic payments given for that Allowance earlier, but not where it was ended before it knew the records, so the user's no counts for sure only once the call succeeds. And an earlier answer to the same proposal, or an earlier confirmation of the same resume, that is on its way already isn't recalled.
- **A payment** can be ended until its attempt is saved, before any money moves. It then answers `wait_ended` as the `error` of its result: nothing was paid, nothing is paid later or offline, and the user can pay the same thing again at once. A request for a newer Private Payment List that it queued goes to the contact all the same. If the payment is just recording something that came earlier, such as a cancellation, that one request goes on once it is being sent and the payment ends after it, at most one time limit later. Once the attempt is saved it isn't ended until the payment method has answered: a call to `stopWaitingForDispatch()` while the host's own `pay` still runs is dropped. So count how long the user has waited from the return of `pay`.
- **A payment the method has answered** can be ended again, while its outcome is written. A payment that was made then answers at once `PaidOutcomeUnwritten`, or `PaidUnreported` if it waits for its record behind another call: show it as paid. One that the method didn't make answers `transport_no_answer`, or, if it waits for its record behind another call, `Pending`, and `Uncertain` if it was made offline. It stays open until its failure is written, and until then the same request or period answers `payment_in_progress`. `resumePayments` writes the rest and sends the proof, once. The request that records a payment made offline goes on once it is being sent, which takes at most one more time limit. So always go by the call's answer: only `wait_ended` says that nothing was paid, and a payment that was made never answers it.
- **A proposal that is saved already** answers `Kept` and goes by itself, once.
- **The end of an accepted Allowance** is kept before it is written, and from then on nothing is paid under the Allowance on this device. `endAllowance` returns its message ID once its batch is saved. If it was ended at a read before that, it fails with the same code as where that read gets no answer, never with `wait_ended`. Either way read the view, not the error: it shows `Ended` with `end_not_recorded` until the end is recorded, which happens by itself, once.
- **An acceptance, a rejection, the withdrawal of a proposal or a resume after a provider loss that writes already** isn't ended. It goes on and returns its own answer, so take that answer even if the user has left the screen. For a resume that was refused there this is `Changed` with what stands now. An answer made again after it failed in its write is saved already, so it isn't ended either.
- **A resume that is kept already** stays kept. `confirmAllowanceResume` then fails with `dispatch_unavailable` (`RetryLater`), as where the reads after it get no answer, never with `wait_ended`: read the Allowance's view again, which shows what is missing.

It means the call under way: with two payments behind each other it ends the first one, and the second goes on. If a payment that the method has answered waits for its record behind the call under way, it ends that wait first. With neither it ends every payment by hand and every `proposeAllowance` that waits for the other side's servers or for its turn in the wallet: they all end together and at once, also while something else, such as a `receive`, holds the wallet, with nothing paid or sent, and the user can make each again. The exception is a call under way that only reads or updates what the wallet holds and asks no server, such as `payments()`, `requests()`, `allowances()` or `acknowledgeEvents()`: behind it, one that waits for its turn may go on and pay or send, as it begins right after. The stop can be dropped then, so call it again, such as once a second, while the payment or the proposal hasn't answered. Another Allowance call that still waits for its turn isn't ended, and it says nothing about a later call. It never ends an automatic payment, one under an Allowance or `resumePayments`. It ends only the wait for the user's own Dispatch and, for `proposeAllowance` and a payment, for the other side's servers. A Homeserver that `confirmAllowanceResume` reads has its own time limit, and so has the payment method. A Rust host counts the wait it ends with `Paykit::calls_give_way_to`.

A `receive` during a stall doesn't hold up the other calls. After a call or a `feedWait` that got no answer from the user's own Dispatch, the next `receive` first asks whether it answers again. Meanwhile the wallet is free, and without an answer the `receive` fails as one that reads does. Only a `receive` that is already reading when the Dispatch stops answering holds the others up, for up to 40 seconds.

A Dispatch can also be gone for good, and the user starts the account again at another one. An app whose Dispatch doesn't answer finds that by itself: `receive` then looks at the account's `identity.json` on the Homeserver, and one of the next ones goes on at the new Dispatch, within about 10 minutes. So the host goes on calling `receive` after a failed one, at the pauses `failedReadPauseMs` gives, however long the Dispatch doesn't answer. That matters most for an app on a server, which nobody opens and which doesn't sign for the identity.

A Rust host that runs the calls of its `Paykit` one after the other does the same. Its `Transport` notes whether the last request to the own account, whose path begins with `/v1/<identity>/`, got an answer. After one that didn't, and before the next `receive`, the host calls `App::pending_duty_events`, which loads the state a failed call left, takes `App::feed_wait(0)` and awaits that handle while the `Paykit` is free for other calls. If that got no answer either, it doesn't call `receive`. It does call it when the handle's `seconds()` is 0, since the wait then asked nothing, and when the account's `identity.json` on the Homeserver names a later generation, since the account then uses another Dispatch.

What becomes of a call made behind a saved one:

- **Saved as `Kept`:** a request, one-time or recurring, and the acceptance of a subscription by hand. The acceptance needs a copy of the deny list at most 10 minutes old. With an older one the call reads the list first, and fails after up to 40 seconds if the Dispatch doesn't answer that either. A request needs none: it is saved, and its message waits until a read of the list shows the contact not blocked. If the list then shows them blocked, the request stays queued until the user unblocks them or cancels it, and is given up after 30 days. A copy that shows the contact blocked already refuses the request. The end of an accepted Allowance returns its message ID, and `messageDelivery` answers `Kept` for it.
- **Saved, with an error that names the `keptBatch`** (`OutcomeUnknown`, code `kept_batches_ahead`): the cancellation of a sent request (`cancelSentRequest`), and the rejection or cancellation of a received one (`rejectRequest`, `cancelRequest`). Don't make the call again. For a one-time request the wallet looks first whether a payment of it is under way. When the Dispatch doesn't answer that, which can take up to 40 seconds, what the wallet last saw decides. If another of the user's apps started a payment meanwhile, the Dispatch refuses the saved answer later, and the wallet no longer pays that request automatically. The cancellation of a subscription can take as long: the wallet first asks about the Billing Periods it began to pay, and once one of these questions gets no answer, it saves the cancellation all the same.
- **Not saved:** a call that has to read from the Dispatch first fails, and nothing of it goes later. Those are both proposals of an Allowance, the withdrawal and the rejection of one that isn't accepted yet, `sendPeriodDetails` and `acceptSubscriptionUnderAllowance`. A proposal whose reads were answered and whose write isn't is saved as `Kept` all the same. `allowances()` doesn't list it until its batch is accepted, so the host shows it from the call's own answer while `messageDelivery` says `Kept`. A `BatchRefused` with its `batch_id` ends it. A call that builds on what a saved one writes fails too (`NotSent`), such as the cancellation, or a second acceptance, of a subscription whose acceptance is still `Kept`: `messageDelivery` of the first one's message ID says so. `cancelSentRequest` for a request that is itself still `Kept` fails with `not_found`: its record doesn't exist yet, and the request still goes.

The wallet bindings send what was saved by themselves, in order, while no other call waits. They go on until all of it went or one can't go now, which the next `receive` tries again. A Rust host does the same: after each call, and while `Paykit::kept_to_send` is true, it calls `Paykit::send_kept`. It can drop that future when another call comes.

The Dispatch can still refuse a saved write once it answers, such as a request for a full limit. A later `receive` then reports `DeliveryEvent::BatchRefused` (`AppEvent::BatchRefused` in Rust) with the `batch_id` that `Kept` named: nothing of it was recorded or sent, so show the send as failed. The wallet records an answer to a received request, or the end of an Allowance, again by itself when a full limit refused it, once there is room.

What the user sends goes at once, however many contacts are being asked at that moment: a request, an answer to one, a cancellation, an Allowance's proposal, answer or end, and the proof of a payment they made. What the wallet sends by itself, such as a receipt, the proof of a payment that `resumePayments` or `reconcile` finds made or an answer it records again, and the messages of a `flush` share a limited number of requests at the same time. While others wait, a contact whose servers don't answer gives way after 2 seconds and is asked again later, for longer. So the others wait for seconds only, also while many contacts can't be reached.

A contact's Dispatch can answer that it was asked too often (`429 rate_limited`). The messages to that contact then wait for as long as it says. The first `flush` or `receive` after that has them sent, a swap request only a `flush`, and `feedWait` ends in time for that `receive`, so the host does nothing for it. Meanwhile only what the user sends to that contact is tried, once.

A received message is checked against its sender's `identity.json`, and the wallet looks a sender up again when its copy is more than 10 minutes old. That goes the same way: `receive` waits for no contact, and brings the messages of all others. Its report counts the contacts being looked up in `sendersAwaited`. The host does nothing for it: once a message can be processed, `feedWait` ends as `Ready`, and the next `receive` brings it. An app that a push woke only for a moment, and whose report counts some, calls `flush`, then `receive` once more. A message of a contact that can't be reached waits, and each `receive` has the contact looked up again.

A payee is looked up that way too. While a preview, a payment, `payeePublicEndpoints`, `proposeAllowance` or `swapOpenPayment` asks the payee's Homeserver or Dispatch, the wallet answers its other calls and pays others, so only the call for that payee waits. Calls for one payee at the same time share the requests. A call whose Kotlin wait is cancelled, or whose Rust future is dropped, or that `shutdown` ends, while the payee's servers are asked for the first time, before the call has written anything (a payment isn't in `payments` yet), has written and paid nothing. Later it goes on: once a payment is recorded, the payee may be looked up once more, and the call runs to its end with nobody to hear the answer. Cancelling a Swift task doesn't stop the call: the look-up ends, the payment goes on and money can move. So a cancelled call isn't proof that nothing was paid: the host reads `payments` and `paymentOutcomes`. When the payee's Dispatch answers only after the call returned, the wallet still takes the answer, and the next payment goes by it (Paykit spec 4).

A Rust host, such as a shop's server, makes these requests itself. After every call on the wallet it asks whose servers there is something to ask (`Paykit::work_due`) and gives each contact a task of its own, which holds the wallet only between its requests (`Paykit::peer_step`, whose documentation has the loop). It asks after a `receive` too, whatever its report counts: messages that waited for a contact's Dispatch can be due as well as look-ups. A host that leaves out some of the listed work, as one that takes up only the look-ups, puts it off with the client's `App::put_off` (through `Paykit::app_mut`) and then asks again. Otherwise it keeps its place in the list, and can keep others off it. Messages put off go with the next `flush`. It puts off nothing that `Paykit::asks_new_contact` names: that message is tried once, and putting it off ends it. Its `Transport` and its `HomeserverReader` keep to what the [Dispatch app host guide](https://github.com/pubky/pubky-dispatch/blob/1ef2e97be878133c892bf40727bcf1e5d2213a56/docs/app-host-guide.md) says of `sleep`, of `limit_ms` and of a request that is dropped, since only so a contact whose servers don't answer gives way to the others. Without these tasks nothing is sent and no sender is looked up: `Paykit::flush` and the calls that send only note their messages. `Paykit::messages_to_send` tells which of them still wait for their try, and `Paykit::message_delivery` what became of one. For the payees, it runs a preview or a payment through `Paykit::payee_turn`, whose documentation has the loop, and after every call it also makes the requests of `Paykit::take_look_ups`, each in a task of its own. Without `payee_turn`, the call holds the wallet while the payee's servers are asked.

A request the recipient's Dispatch refused because the sender isn't admitted yet stays queued, and is sent again when a delivery try reaches it after the recipient admits the sender. For the first 5 minutes after the first such refusal every pass tries it, since people who add each other do it within minutes. After that a pass tries it once after each start of the app, and otherwise once an hour. It goes with the next pass, whatever the time, once that contact writes or its inbox accepts another message. For a message somebody waits for, such as a request whose payment window is open, a Rust host can have it tried at once with `Paykit::retry_delivery`. Like a call that sends, it only notes the message, which goes with the next steps the host makes, and answers where the message stood before. A shop's server may call it repeatedly for such a request until the buyer's inbox accepts it or the window ends; an app calls it when the user says the recipient has added them. While the recipient doesn't admit the sender, each call is one request to that contact's Dispatch. The call is for a message's first delivery: a queued re-send goes only while the wallet's copy of the deny list is fresh, and with an old copy it waits for the next `flush`, which reads the list again. The wallet bindings don't have this call. Don't call it for every queued message: the passes try those. `Paykit::message_delivery` (`NativeWallet::message_delivery`) tells where a message stands: kept in a batch, queued with its tries, waiting for admission, waiting for a current certificate, accepted by the recipient's inbox, or failed. `None` means the client keeps no delivery status for that message ID; the request's activity may still hold evidence, so look at it before sending anything in the message's place.

When the user adds a contact, call `keepPeer` (`Paykit::keep_peer`). If the contact wasn't admitted before, the wallet then sends it one message by itself in the background, which has the contact's app try again what was refused; the call doesn't wait for it, and there is nothing to show if the contact can't be reached.

To add several contacts, such as after an import, call `keepPeers` once with all of them. The wallet writes up to eight in one request and sends up to four requests at the same time, so 200 contacts take 25 requests in 7 rounds. `removePeers` takes contacts back in the same way: it does what `removeKeptPeer` and `removeReply` do together, and a blocked contact stays blocked. For more than four contacts it first reads, as a rule, who is on the list, so that it writes only what has to go. If this first read fails, as without a connection, nothing is removed or saved for later, and the error isn't `OutcomeUnknown`: make the call again. Both return an answer for each contact, in the order given. A Rust host makes one `PeersCall`, calls `Paykit::peers_turn` until it is done, and matches each answer by its `peer`.

A contact without an `error` is done. One with an `error` keeps no other from it, and its error tells whether it may be done all the same. With `OutcomeUnknown`, `Storage`, `Recovery` or `Closed` it may have been added or removed: the answer is missing, or the wallet stopped before it could tell. With any other error it wasn't.

After either, call again with those contacts whose change the user still wants. After a whole `receive` (neither `more` nor `stopped`) that reports no `KeptBatchesWaiting`, ask `keptPeer` what to show, and again after the next one while it says `Unknown`. `Blocked` doesn't tell whether the contact is kept as well. If the error names a `keptBatch`, the wallet sends the change again by itself. If the Dispatch applied it already, it isn't applied a second time. One that may have reached the Dispatch is dropped about 30 days after its first send, which the wallet reports as `KeptBatchDropped`. The Dispatch can still refuse it then, such as for a full limit of contacts. The host hears that as `BatchRefused` with that `batch_id`, and it holds for all the contacts of that request, also for those there was room for: call again with the ones whose error named it.

The requests sent at the same time are one turn of the wallet. Another call, such as a payment or a `receive`, waits behind at most one turn each time it queues for the wallet. The first turn may send up to four earlier batches again before its own, and so may a payment made right after a call that was interrupted. If the wallet is closed meanwhile, those already added or removed keep their answers, and so does an entry that names no identity, and each of the others has the error `Closed`. If no contact has an answer yet and no entry was refused by itself, the whole call fails with `Closed`, and so does one closed before its first turn began. Cancelling the call stops it only in Kotlin, after the turn under way; a cancelled Swift task doesn't, and the rest goes on until the wallet is closed.

Then share a list with all of them in one call too ("Sharing a Private Payment List").

To learn whether the user still keeps somebody as a contact, ask `keptPeer` (`Paykit::kept_peer`). It reads this device's copy of the lists and asks no service, so a contact that another of the user's devices removed counts as removed from the `receive` that reads it. `admits` doesn't tell this: it can stay `true` after `removeKeptPeer`, since a message to the contact lets it answer.

- `Kept`: a contact.
- `Blocked`: blocked by the user, whether kept or not. After an `unblock` it can stay so until the next `receive` has read the lists.
- `NotKept`: never added, or removed on any of the user's devices. One that another device has added since can still show so until a `receive` has read that, so ask again after a whole read (neither `more` nor `stopped`) before you act on it. Also one whose `keepPeer` failed here, so call that again before you act on it.
- `Unknown`: not kept as far as this device knows, but it can't tell yet, such as after a restore or a provider loss, once its last read of the lists is ten minutes old, after a read that was due failed, or until an `unblock` has reached the Dispatch. Leave the contact as it was and ask again after the next `receive`.

### Asking for a swap quote

A wallet enrolled with `swap` asks a provider for a quote over HTTPS, outside the Dispatch (`specs/swap/spec.md` Sections 3 and 4). It needs only the provider's public key: the wallet reads the provider's quote endpoint from its public app record and never takes a URL from the host.

1. `swapOffers` reads what a provider offers: its edges with their limits and indicative prices. Use it to choose whom to ask, and ignore an edge that is malformed or that you don't know. With `confirmed` false the provider's Dispatch didn't confirm its apps, or hasn't answered within 2 seconds of the other reads: see step 2. With `incomplete` true one of the provider's app records couldn't be read, so an offer may be missing. It tells the provider nothing.
2. `swapQuote` with the identifiers to pay from and receive on, and the amount: the lockup's on a reverse swap, before your claim fee, and the invoice's on a submarine one. Ask several providers at once if you like: the wallet takes other calls while it waits for a provider's Homeserver, Dispatch and quote. An app of the provider has 30 seconds, then the next one that offers the swap is asked. Cancelling a Kotlin call ends the request, but the provider may have got it. Each provider asked learns the wallet's identity and the amount, so ask when the user wants a swap, not in the background. A provider whose Dispatch didn't confirm its apps isn't asked: the call answers `identity_unconfirmed`. Ask the user, then set `unconfirmedIdentityConfirmed`, or ask another provider.
3. `Quoted` is a quote that passed the checks: signature, certificate and standing, that it answers this request, that it lasts at most 5 minutes and leaves time to fund, and the bounds on its timeout and confirmations. Judge its price yourself. `Refused` is the provider's own no: act on `code`, never on `reason`.
4. With `confirmed` false, only the provider's Homeserver vouched for its app: ask the user to confirm before you commit, or leave the quote.
5. `swapCommit` before the quote's `valid_until`, with `frame` and `checkedAt` as the record's `quote` and `quote_checked_at`, and `inviteCode` as its invite code. The code is a bearer secret: don't log it.

A quote reserves nothing and the wallet keeps none, so one you don't use needs no call. The provider keeps its own copy.

### Records of finished payments

A record of a finished payment may be moved from the Dispatch to the user's Homeserver, 30 days after its date at the earliest (Paykit spec 6.1). The wallet reads it there, so that it pays nothing twice for a user whose other app has moved it. No automatic payment waits for the Homeserver. Two things of this are the host's to do.

**Call `updateHistory` when the app is idle** (`NativeWallet::update_history` in the wallet bindings): in a loop while it returns true, once after the wallet was opened, and after a `receive` with nothing left to read. It moves the records that are finished, once they fill a file, and keeps what the wallet knows of the moved ones current. Each call reads or writes a few files, and the wallet's other calls go on meanwhile. The host can stop at any moment, and later calls go on from there. It asks the user nothing and needs no screen: a Homeserver that doesn't answer or refuses is no error, it returns false. A failure of the store or of the Dispatch does come as an error, handled by its case in [Wallet errors](#wallet-errors). Where nothing was moved and nothing is ready to move, it makes no request, but for listing Paykit's folders after a provider loss.

A move changes nothing that the wallet's lists and details show: the device keeps every moved payment, also while the Homeserver doesn't answer. A wallet restored from a backup, or added later, loads them with the same `updateHistory` calls, the latest first; it learns from its first complete `receive` that there are any ([Lists that aren't complete yet](#lists-that-arent-complete-yet)). Until then the lists don't show them, and the `not_loaded` (`notLoaded` in the bindings) of `requests`, `recurring_requests` and `payee_activity` counts them. The count is for display only: a wallet may say that older payments are still loading. Let nothing wait for it, since it never gets to zero while a file can't be read. A payment that a restored wallet knew is shown from what its backup kept, and isn't counted. No request that is still open is among them, so `left_out` doesn't count them. After a provider loss, a restored wallet shows the moved requests of another app's label only once that app is at the new service, and `not_loaded` doesn't count them until then.

A Rust host does the same with `HistoryWork::idle`: `Paykit::next_history_step` gives the next step, `HistoryStep::run` does it at the Homeserver without the wallet, and `Paykit::finish_history_step` takes what came of it.

**Before the user pays**, the wallet looks up the record of the request or the Billing Period, if it may have been moved. The wallet bindings do it in `requestDestinationPreview`, `payRequest`, `periodDestinationPreview`, `payPeriod` and `swapOpenPayment`, within 10 seconds in all, and the wallet's other calls go on meanwhile. A Rust host runs the steps of `HistoryWork::before` in the same way before each of these calls, for the request or for its Billing Period, and stops them at a limit of its own.

- A file shows it paid, rejected or cancelled: the call is refused `already_paid`, `rejected` or `cancelled`, as with a record at the Dispatch.
- Nothing about it was moved: the call goes on as for any request. An automatic payment of a request that old is refused all the same, so its user pays it.
- The wallet can't tell, as when the Homeserver doesn't answer or the user didn't approve Paykit's folder: a payment is refused `may_be_paid`, with the doubt to show, and a payment made with that doubt confirmed goes on.

**Before a payee credits a payment from before a provider loss**, its app looks up in the same way whether a file shows it credited already, since the record at the new service may be an older copy. The wallet bindings do it in `confirmPayment`, and a Rust host with `HistoryWork::before_credit` before each. A payment that a file shows credited isn't credited again.

**Late messages** about a payment whose record moved are taken by `updateHistory`. A payee's app credits nothing for the proof of a second payment, and tells its user of it as of any. This version moves no record of a request that wasn't paid, but a later one may: with the late proof of such a request, the app puts the record back at the Dispatch, and the payment is credited as any other. A payer's app puts the record back with a receipt that comes late. While the wallet can't tell what the files hold, it keeps the message for 30 days.

### Paying with a swap

A swap that pays a Paykit payment is one attempt, opened before the commit and funded only on the swap's own record (`specs/v0.2/capabilities-and-routing.md` Section 4.2). The bindings keep which swap an attempt pays, compute its horizon and set every deadline:

1. `swapOpenPayment` with the checked quote and the payment. It answers `Pending` with the attempt for the record's `paykit` member, and nothing is paid. The quote delivers to the payment's endpoint: a submarine quote's `amount_sat` is the payment's exact amount, a reverse one's is larger by your claim fee budget. That amount is what the payment method transfers, in whole satoshis: where the user confirms another transfer than asked, the confirmed one. Anything else is refused. Called again after a lost answer, also once the quote has ended, `result` holds `payment_in_progress` while the attempt waits for its swap: `payments` lists it, with `commitPending`.
2. `swapCommit` with that attempt and its claim key in the record's `paykit`, on a reverse swap with `pay_to` at the payee's exact amount. A record that names an attempt not opened for its quote, or leaves out its claim key, is refused. Called again after a lost answer, also once the quote has ended, the call tells what became of the first commit: `swap_quote_used` when the record holds it, `RetryLater` while its write may still land.
3. When the contract comes, verify it with its lockup and hold invoice, and write it with `swapWriteRecord`. The write is refused (`FenceClosed`) past the quote's `valid_until`: don't fund. Write `recovered: false` with it; `true` is taken only for a contract recovered after a provider loss.
4. `swapFundPayment`, for a submarine swap with the signed lockup not yet broadcast. It records that funding starts, before the funding deadline or not at all, and only then calls the payment method's `pay` with the attempt ID. `pay` pays the hold invoice, or broadcasts exactly that lockup, and answers pending until the swap completes. A record that pays an attempt takes its first funding evidence from this call only.

`Unfunded` from either ending call means that no payment was started and none will be: the attempt ended, and a record with a contract holds `unfunded`. Its outcome is `Pending` until the attempt's end reaches the claim, which `resumePayments` finishes. After an error, look at the attempt in `payments`: one with `commitPending` still waits, so call again. One without it was handed off or ended: a repeat of either call tells an ended one, and is refused for one handed off, which `resumePayments` finishes. `swapFailPayment` ends an attempt that will not be funded, only on proof read from the Dispatch: no commit was made, the provider refused it, the quote expired with no contract, the funding deadline passed (on a `disputed` record only once it holds `user_resolved` too, and not where its contract was recovered or it shows a claim, a preimage or a reverse swap's lockup), or the swap's record was compacted long after its end. Until then it answers `RetryLater`, also while the record waits for its recovery after a provider loss. Both calls answer that for an attempt that ended already too, while its commit may still land or its record awaits its recovery: keep its attempt ID and keep calling, so that a contract that comes back is recorded `unfunded`. While the record holds conflicting copies (`divergent` in `swapReadRecord`), an end that one copy shows proves nothing, since another may show a funding, and both calls answer `RetryLater`. Write the record back as read at once, or with a recovery's change, with nothing to ask the user: that settles the copies. One with no contract takes no other change (`AwaitsRecovery`). The bindings then mark the record `disputed`, for good, unless the copy is compacted, which is final. A disputed record is never funded, and its `refusal`, `unfunded`, `timed_out` and `failed_back` no longer end anything: `swapPaymentOutcome` answers from evidence of payment, the lockup's confirmed spend or `user_resolved` alone. Set its `final_at` again only on one of these. While a newer write only waits to be taken, the calls answer `RetryLater` whatever the copy shows. These are no waits either: `dispatch_client_hold` from `swapOpenPayment`, `swapCommit` and `swapFundPayment`, while the wallet reconciles after a restore; `swap_quote_used` from the first two, for a quote that has a record already, which may be this wallet's own commit whose answer was lost, so read the record before anything else ("Wallet errors"); `swap_not_fundable` from `swapFundPayment`, for a record that can't be funded on any more, so end the attempt with `swapFailPayment` past the funding deadline, on a disputed record once the user resolved the swap; `swap_resolved` from `swapFailPayment`, for a swap the user resolved whose record holds no contract, or is disputed and holds a recovered one or shows a claim, a preimage or a reverse swap's lockup, and whose attempt stays open; and `swap_record_unreadable` from `swapFundPayment` and `swapFailPayment`, for a record a newer version of the app wrote or that is damaged (`swapRecords` isn't `complete` then): ask the user to update the app, and call again after that. After a restart, `payments` lists the attempts that still wait with `commitPending`; take each on with these two calls. An ended attempt has no `commitPending`: repeat `swapFailPayment` with each attempt ID you kept until it answers `Unfunded`.

Your payment method answers `payment` for a swap's attempt from the swap's record. It can't call the wallet from there, so keep the latest `swapReadRecord` of each swap that still runs, read again when a status arrives and after each of your writes, and pass it to `swapPaymentOutcome`, a plain function, with the attempt ID and what you know beside the record (`SwapFacts`: a preimage, how the lockup was spent with 6 confirmations, and the checks for a payment that failed back, a lockup that a conflicting transaction invalidated, or a swap the user resolved). Unset facts are always safe. Then answer:

- `Paid`: paid, with the ordinary proof of the payee's endpoint: the claim's output on a reverse swap, the invoice's preimage on a submarine one.
- `Pending`: pending. A swap once funded stays so until it paid or failed, however long. A submarine lockup you refunded is no failure: the provider may have paid the invoice.
- `Failed`: failed. For a swap the user resolved, keep that you answered it and set `answeredFailed` from then on.
- `Unavailable`: throw `MethodError.Unknown`, never null or pending, which would release the payee's acceptance for a swap that may not exist. Only a record from `swapReadRecord` carries `serviceTimeMs`, without which no deadline counts as passed: read it again past the quote's `valid_until` or the funding deadline.
- `NotThisPayment`: the swap doesn't pay this attempt.

Find the attempt's swap first: ask about the record whose `paykit` names the attempt, whatever the others answer. Where none does, throw `MethodError.Unknown` in each of these cases:

- `swapRecords` doesn't answer `complete`. That takes a `receive` that read to the end since the wallet was loaded: receive and ask again.
- Its `unrecordedAttempts` names the attempt: the wallet committed to a swap for it whose record is still being written or was lost, or may have after the backup it was restored from, even where one rebuilt since is marked as paying none.
- Any record answers `Unavailable` for the attempt, or can't be judged. One whose copies conflict does, and so does a disputed one, or one rebuilt after a provider loss, that names no attempt, until the user marks it as paying none (`paykit` as `{"attempt_id": null}`).
- After a provider loss, another of the user's apps made the attempt: it isn't in this wallet's `payments`. That app may not have uploaded its swap records yet, which `complete` can't show. This lasts until a record names the attempt or the user says how the payment ended.

An attempt none of your swaps pays is your other payment methods' to answer.

### Claiming or refunding a swap

Two devices of one user can both see a lockup, so one of them holds the swap's claim before it broadcasts a claim or a refund (`specs/swap/spec.md` Section 6, "One driver"). The bindings keep which attempt is whose, across a restore and a provider loss; you bring what the chain shows:

1. `swapTakeClaim` with the chain's tip, before a first claim, or before a refund once the lockup timed out. Broadcast only on `Held`. Bumping your own transaction needs no call.
   - `HeldElsewhere`: another device drives it. Broadcast nothing, and ask again later: its attempt can become orphaned. A claim only a removed device closed answers this too: go by the chain.
   - `NeedsUser`: another device, or this one before a restore or a provider loss, may be claiming the swap. Ask the user whether one was, then call again with `userConfirmed`, and with `claimSeen` unless they say none was.
   - `TooLate`: too close to a reverse swap's timeout for a first claim. The Lightning payment fails back.
   - `Ended`: the lockup was spent, a reverse swap's payment failed back, or a submarine swap's invoice was paid. It holds after a restore and a provider loss too, from the swap's record, so keep `final_at`, `failed_back` and `preimage` written there.
2. `swapReadClaim` right before you ask bitkit-core to go on: pass `state == Held` as `claim_held`, and `mayBeLost`, or the user's answer, as `claim_may_be_lost`. For a first claim of a reverse swap, write its txid to `observed.claim_txid` and read the record again before it goes out.
3. `swapCloseClaim` once a spend of the lockup has 6 confirmations, whoever sent it: `Spent` with bitkit-core's `evidence_ref`, and `own` for your own transaction. `NeverBroadcast` gives the claim back when you broadcast nothing and won't; it answers `StaysOpen` where a claim may be public after all, and the attempt then ends with the spend.

While the Dispatch can't be reached, only the device that funded the swap goes on without the claim (Section 9.2).

A call that failed with a `keptBatch` may still take or give back the claim later. Until that write went out, all three calls answer `RetryLater`: broadcast nothing on an earlier `Held`, and call again.

### Selling with a request

`Paykit::send_request` (`sendRequest` in the bindings) signs a request under the app's selling label, writes its `payee_activity` record in the batch that queues it, and sends it (Paykit spec 8.1 step 1). An app that holds only labelled selling scopes, and more than one label, sets the label it sends under in its configuration (`sellingLabel` in the bindings' `WalletConfig`); otherwise the call is refused with `Refusal::Label`. The whole request message, metadata included, is at most 16 KiB of JSON (Paykit wire 4.1); a longer one is refused with `Refusal::MessageTooLarge` (code `message_too_large`) before anything is written or sent.

Give each request payment endpoints of its own, used for no other request and published nowhere else. A payment method's proof can show that money arrived at an endpoint without showing who sent it, so where several payers share an endpoint, one of them can claim another's payment of the same amount for its own request (Paykit spec 13). For Bitcoin, each payload is the bare address, invoice or LNURL, never a payment URI or a JSON object; `send_request` doesn't check it, so a wrong form shows only at the payer ([Payment Endpoint Payload](../specs/bitcoin-payment-proofs.md#payment-endpoint-payload)).

Write the order to the host's own store before calling `send_request`. When the call returns, store the request hash from `SentRequest::request` on the order (`request?.requestHash` in the bindings, where `request` is optional though `sendRequest` always sets it). `Paykit::payee_activity` (`payeeActivity`) answers an `ActivityList` (`PayeeActivityList` in the bindings): its `entries` are the records, each a `PayeeActivity` (`PayeeRequest` in the bindings) with its `record` key, payer, `request_hash`, `payment_reference`, `destination`, amount, label and `PayeeStatus`, and with the request's other signed terms: creation time, proposal expiry, payment deadline, accepted endpoint identifiers, conversion terms, recurrence and metadata. `acceptance_created_at_ms` is when the payer accepted it, by the payer app's clock. `stop_reason` is the reason the payer gave when it rejected or cancelled the request, if any: free text from the payer, never proof of a payment. `stopped_by` (`stoppedBy`) says who stopped a rejected or cancelled request, the payer or the payee; it doesn't say which of the identity's apps did. An app that has just joined calls `receive` first, which lists the records: until then `payee_activity` refuses with `records_not_listed`. A recurring request lists its Billing Periods in `periods`, each with its own `record` key.

Once a `receive` shows a record at `PayeeStatus::ProofReceived`, call `Paykit::confirm_payment` with its `record` key to credit it, or `Paykit::verify_payment` to check it without a receipt. A recurring request is credited by Billing Period instead (Paykit spec 8.2): each period's proof goes into that period's own record, so the request's own record stays at `PayeeStatus::Accepted` after its periods are paid. Credit each `periods` entry whose `paid` is true and `credited` is false by calling `confirm_payment` or `verify_payment` with that period's own `record` key; the same refusals apply. Call them when a `receive` shows a new proof, and again when the payment method reports news of that payment, rather than on a short fixed timer. `confirm_payment` runs every check `verify_payment` runs, so each refusal listed below can come from either call. `verify_payment` writes no receipt, but it is not a pure read: it reads the settlement's bucket at the Dispatch and can raise the `NoticeKind::CreditNeedsUser` and `NoticeKind::SettlementBucketFull` notices. Either call can refuse with:

- `Refusal::MaybeCredited` (code `maybe_credited`) when the wallet can't tell whether the settlement is credited already.
- `Refusal::DispatchUnavailable` (code `dispatch_unavailable`, `RetryLater`) while the settlement's bucket, or the record of a payment that another of your wallets credited, can't be read for now, as with the Dispatch out of reach. Nothing is credited, whatever the operator confirmed, and no notice is raised. Keep the order open and call again once the Dispatch answers: it says nothing of whether the payment is credited.
- `Refusal::SettlementBucketFull` (code `settlement_bucket_full`) when the settlement's bucket can't take its mark.
- `Refusal::HeldForUser` with `RecordUnreadable` (code `record_unreadable`) while the record's current write wasn't accepted, or when another of your wallets credited the payment and its record shows no receipt.
- `Refusal::PaymentTimeOutside` (code `payment_time_outside`) for a payment the method dates at a time the request doesn't allow.

`confirm_payment` can refuse further, when it writes the receipt. It refuses with `Refusal::Divergent` (code `divergent`) while this record, or another payee activity record of the same payer, is held as divergent: the `Refusal::Divergent` row under "Refusals" says how to release it. For a payment without a request it returns `None` then, with nothing for the user to confirm. It refuses with `Refusal::SettlementBucketFull` when the Dispatch refuses the bucket's write for its size (`too_large`). A quota refusal of that write (`quota_exceeded`) credits nothing and leaves the proof pending: call `confirm_payment` again once there is room, and it decides the credit anew. It fails then with the Dispatch's error, or with `PaykitError::SettlementNoticeUnavailable` (code `settlement_warning_unsaved`) when the warning for a new bucket that has no record slot can't be saved; the `PaykitError::SettlementNoticeUnavailable` row under "Notices and errors" and the `dispatch_quota_full` and `settlement_warning_unsaved` rows under "Wallet errors" say what to show. It fails with `PaykitError::Conflict` (code `conflict`) when the record keeps changing under the write: read the current state and call again. So a time from `verify_payment` doesn't promise that `confirm_payment` will credit the record.

For `maybe_credited` and `settlement_bucket_full`, a wallet shows the payment as received but unconfirmed and asks nothing. After either answer the host stops trying by itself: it calls again once at each start of the app, or when a `receive` brings a change of that payment's record. What another of the payee's apps knows can still decide a `maybe_credited`. A full bucket stays full, so only such a change of the record can decide a `settlement_bucket_full`. Only a shop operator should credit a requested payment by hand. `Paykit::confirm_payment_with` carries the operator's confirmation with `ReceiptDetails::with_maybe_credited_confirmed` or `with_unmarked_credit_confirmed` (`maybeCreditedConfirmed` or `unmarkedCreditConfirmed` in the bindings' `ReceiptDetails`, passed to `confirmPayment`). Pass each only after the operator confirms the corresponding risk, as described in "Crediting a payment exactly once". A payment method that names no settlement ID for a proof (`Rail::settlement_id` returns `None`) gives a requested proof no duplicate check: every such proof the method confirms is refused with `Refusal::MaybeCredited`, and raises a `CreditNeedsUser` notice naming its record and proof, until the operator confirms the credit. A merchant on such a method meets this on every sale. The `NoticeKind::CreditNeedsUser` row below says how to tie a notice to a record.

`Paykit::cancel_sent_request` (`cancelSentRequest`) cancels a request the identity sent and returns the cancellation's message ID (Paykit spec 8.1, Paykit wire 4.8). It refuses with `Refusal::Cancelled` (code `cancelled`) when the record holds a cancellation already, from either side. It doesn't check for a proof or a receipt: on a record that holds one, the cancellation is still sent to the payer, and the record keeps showing `PayeeStatus::ProofReceived` or `PayeeStatus::Receipted`. Otherwise the record then shows `PayeeStatus::Cancelled`, with `stopped_by` naming the side that cancelled. It doesn't say which of the identity's apps did: a host that needs to know records its own cancel calls. A proof that crosses the cancellation still counts as payment (Paykit spec 8.1, "Messages that cross"): the record shows `PayeeStatus::ProofReceived`, and the host credits it as above. A selling app waits before sending a replacement request because `PayeeStatus::Cancelled` isn't final and a payment already under way can still arrive.

A payer who has the payee blocked refuses the cancellation too. The app that cancelled keeps trying for 30 days, then gives it up. If the payer unblocks the payee later, a subscription goes on. The payer's next acceptance or proof of a Billing Period then makes that app send the cancellation again by itself, at the `receive` that brings the message, so at most the Billing Period paid by then is paid after the unblock. The same happens when the payer's app was removed before it read the cancellation: an app the payer approves later still shows the subscription, or its proposal, as open until its first acceptance or proof brings the cancellation. The host does nothing for it, and `cancel_sent_request` keeps refusing with `Refusal::Cancelled`. The payer's `receive` that brings the cancellation stops the later periods. A reply that only crossed the cancellation brings one more too. The second one changes nothing for the payer, so its host goes by the request's status, not by the number of cancellations.

A message the payer's apps haven't read when they are removed, such as in the payer's signer app, doesn't reach an app the payer approves later by itself:

- **A request:** the later app doesn't show it, and the payee isn't told. The record stays at `PayeeStatus::Requested`, which doesn't show that the request can't be paid any more: the later app may still get it when it asks the payee's app to send messages again. Whether to cancel it and send a replacement is the choice of the user or the shop operator. As after any cancelled request, wait first, since a payment under way can still arrive, and give the replacement a fresh reference. Both can be paid.
- **The cancellation of a one-time request the removed app had read:** the later app still shows the request as open, and it can be paid once. That payment counts, and the payee may refund it with a new request in the other direction.

A cancelled request that still waits to be delivered, such as one to a payer who hasn't admitted the identity yet, never goes, whichever of the identity's apps cancelled it (Paykit spec 8.1, "Cancelled before delivery"). When no try of it can have reached the payer, the cancellation isn't sent either, and `Paykit::message_delivery` answers `None` for both: the host has nothing to tell its user.

`PayeeStatus` has no expired state, and a sent request stays `PayeeStatus::Requested` after its proposal expiry. The proposal expiry bounds when the payer may start paying a one-time request, or accept a recurring one (Paykit spec 7.1, Paykit wire 4.5). The payee credits by the payment deadline instead, so a payment started before the proposal expiry can arrive, and be credited, after it. A payment the method dates after the request's payment deadline is refused with `Refusal::PaymentTimeOutside`; without a payment deadline, no deadline limits when a payment is credited. The host may show an order as expired from the times it put in the `RequestDraft`, and may cancel it, but nothing requires either. Never treat the proposal expiry alone as proof that no payment will come. For a cutoff on when the payment may be made, set a payment deadline on the draft: `with_payment_deadline_ms` for a one-time request, `with_period_deadline_s` for each Billing Period of a recurring one. The deadline is checked against the time the method dates the payment, not against when the proof arrives: a proof of a payment dated by the deadline can still arrive, and be credited, later.

Give each order a Payment Reference of its own, used by no other order of the identity's selling apps: it is how the host finds a request again. After a crash between the call and the host's write of the request hash, reopen the wallet and call `receive` before deciding anything. A batch the client kept survives a restart, and a read sends the kept batches again before it reads the feed; a read that can't send one reports `AppEvent::KeptBatchesWaiting` (`DeliveryEvent::KeptBatchesWaiting` in the bindings), and the request may still land later. A read that stops (`report.stopped` set, `stopped` on the bindings' `WalletReceiveReport`) may have sent none and may report nothing about them, and one that leaves some for the next read sets `report.more` (`more`). `PaykitError::MaybeSent` (code `maybe_sent`) from `send_request` leaves the same doubt, so follow the same steps after it. Then look in `payee_activity` for a record with the order's `payment_reference`. If there is one, the request is recorded: store its `request_hash` on the order, and don't send the request again. If there is none, the steps after a stop, below, say when the order counts as not sent. Sending again is then the choice of the user or the shop operator, never the host's own. A replacement, also for a cancelled request, needs a fresh reference: save it on the order before sending the replacement, and keep the first request's hash, since a proof for it can still arrive. With the reference reused, the cancelled request is the only match after a crash, and the host would take the replacement for sent. `payee_activity` also lists payments without a request the identity received, which have neither.

In the wallet bindings, a host that stops waiting for `sendRequest`, as when the user leaves the screen, doesn't stop the call: it goes on, and the request is sent unless something refuses it. So never take a wait that ended for a request that wasn't sent. While the wallet stays open, call `payeeActivity`: it has its turn after the calls made before it, `sendRequest` included. The entry with the order's `paymentReference` is the request: store its `requestHash` on the order. With no such entry, the call failed or its batch is still kept: follow the steps after a stop during the call, below, before showing the order as not sent.

What a call to `send_request` that returned says about the request, one-time or recurring:

| The call returned | The request |
| --- | --- |
| A `SentRequest`, whatever its delivery | Recorded and queued, or kept to be (`MessageDelivery::Kept`). It goes out by itself: never send a second one. |
| The error `PaykitError::MaybeSent` (`OutcomeUnknown`, code `maybe_sent`) | The store failed and couldn't say whether it is recorded: it may be recorded and may still go out. Follow the steps below before showing it as not sent. |
| Any other error: `Storage`, `RetryLater`, `NotSent`, `NeedsUser`, `Permanent`, `Recovery`, or `OutcomeUnknown` with another code | It doesn't exist and never goes out: a step before it failed. The call can be made again once the cause is gone. |

After a stop during the call, or `maybe_sent`:

- Show the order as not sent only once a `receive` since then has succeeded, read to the end of the feed (`report.more` and `report.stopped` both unset, `more` and `stopped` false in the bindings) and reported no kept batch waiting, and `payee_activity` still shows no record with the order's reference, its `complete` is true and its `left_out` (`leftOut` in the bindings) is zero. The host never sends the request again by itself. When the user or the shop operator sends a new one, it gets a fresh Payment Reference. Sent sooner, the second request can reach the payer beside the first, and both can be paid.
- A record doesn't always mean the payer gets the request. This concerns only a batch whose first send is recorded and whose answer isn't. When the host reopens the wallet about 30 days or more after that first send, the client can no longer tell whether the batch was applied: it drops it, with the message it would have queued, and reports `AppEvent::KeptBatchDropped` (`DeliveryEvent::KeptBatchDropped` in the bindings). The record can still show, at `PayeeStatus::Requested`, for a request that never went out. Cancel it with `cancel_sent_request` before sending another in its place. A batch saved but never sent has no such limit: it can still be delivered later.
- `payee_activity` leaves out a record this app holds but can't open or bind, and the first request's record can be one of those. The `left_out` of the same answer counts them: while it isn't zero, don't show the order as not sent. The count doesn't tell what a record holds: a request, a Billing Period or a payment without a request. A later `receive` can open a record that waits for its key, but some never open. The count covers the records this app holds: a write the Dispatch client didn't take and keeps no record of is in neither the list nor the count. The client reports some such writes with `AppEvent::WriteFlagged` (`RecordEvent::WriteFlagged` in the bindings), but not all.

### Crediting a payment exactly once

Which payment-method output a proof names is the integrator's to check: Paykit names no payment method and checks no method's outputs. The wallet's `Rail::verify` checks the evidence and returns the time it dates the payment. `Rail::settlement_id` returns the identifier of the settlement the proof pays, 1 to 1,024 bytes. For Bitcoin and USDT, return exactly the identifier their documents define: for an on-chain Bitcoin payment the byte `01` and the output script, for a Lightning payment the payment hash ([Bitcoin payment proofs](../specs/bitcoin-payment-proofs.md#the-settlement-id)), and for USDT the one in [USDT payment proofs](../specs/usdt-payment-proofs.md#the-settlement-id). All of the payee's apps find a settlement's mark by this identifier. Two apps that name the same settlement differently, or one app that names it differently after an update, could credit it twice.

`Paykit::confirm_payment` credits a payment by storing its signed receipt, the settlement the receipt is for and the settlement's mark in one batch. The record and the mark are shared by the payee's own apps: once either is visible, no other credit of the settlement is made, whether for another request, a Billing Period or a payment without a request. This holds whatever the payment method can say then of the earlier proof. A repeat for the same occurrence returns its existing receipt, also on another of the payee's own apps whose payment method can't tell of the payment, such as the second till of a shop. It credits nothing then. That app must have received the credit, and its method must not name another settlement for the proof; while the receipt doesn't verify or the record is held as divergent, the app's own method decides, as for a first credit. A provider loss can hide an earlier mark from the app deciding. When the SDK can't tell whether the settlement was already credited, it refuses with `Refusal::MaybeCredited`; when the settlement's bucket is full, or the Dispatch refuses the bucket for its size, with `Refusal::SettlementBucketFull`. While the bucket can't be read for now, it refuses with `Refusal::DispatchUnavailable` instead, unless a mark it holds already decides: no confirmation credits the payment then, and the same call decides again once the Dispatch answers. After a quota refusal of the bucket nothing is credited, as "Selling with a request" says. No confirmation credits it by hand: while the quota is full, a call with `with_unmarked_credit_confirmed` fails with the Dispatch's quota error too, and once room has freed, the call credits the payment with its mark. For `MaybeCredited` and `SettlementBucketFull`, a wallet shows the payment as received but unconfirmed and asks nothing. Only a shop operator should credit it by hand. Show the operator the risk and retry with `Paykit::confirm_payment_with` only after explicit confirmation. Use `with_maybe_credited_confirmed` for the first refusal and `with_unmarked_credit_confirmed` for the second. Keep each confirmation for the same record. A credit can need both when the bucket is full and an earlier credit can't be ruled out. The first is still refused when the app takes no current bucket from the Dispatch's answer, or when a bucket seen before is gone with no provider loss to explain it. A credit without a mark can duplicate a credit made elsewhere.

`None` from `verify_payment` or `confirm_payment` means the call credits nothing. Only a `None` that comes with `NoticeKind::SettlementCreditedElsewhere` means the settlement the proof names is credited to another occurrence already: the wallet raises that notice once per record and proof, and the record stays `PayeeStatus::ProofReceived` with no receipt. Any other `None` doesn't say why. For a payment without a request, the settlement's bucket may be out of reach for now. The payment method may not confirm the payment, or the proof may fall outside the request's terms, such as a Payment Endpoint Identifier the request excludes or an app other than the one it requires. A proof that names a version of this app's own Private Payment List is credited only for an endpoint that version offered its sender (Paykit spec 8.4, "Only what it offered"); for any other the proof stays where it is, with no notice. A receipt the wallet retained may also credit this occurrence already, for example after a restore or a provider loss left the record without its receipt. Don't tell the user the payment failed on a `None` alone. When two occurrences present one settlement, for example when a payer's app sends one payment's proof for two requests, either occurrence may be credited, whichever credit applies first. Whether one transfer can pay two occurrences is the payment method's rule, which `Rail::verify` and `Rail::settlement_id` apply. Don't keep retrying the record that lost: show the notice instead.

### Payments without a request

A payment without a request is credited only to a sender its payment method states paid it (Paykit spec 8.4, "Who paid"). The user is never asked who paid. The method says for each endpoint whether it can state who paid there: `Rail::states_payer`, `false` unless implemented, and `EndpointSupport.statesPayer` in the bindings. One method can state it on one endpoint and not on another. Where it can't, the payer stays unknown: the wallet opens no record for such a proof and gives it no receipt and no notice. It keeps the proof only when it is of a payment to a single-use endpoint of a list this app sent its sender, to ask `verify` whether the payment arrived, which decides when the next list goes (see "Single-use endpoints"). So `verify` must answer for a payment without a request on every endpoint the host offers as single-use, also where the method can't state who paid. An endpoint the host doesn't list counts as one where the method can't state it. The wallet credits no payment without a request to such an endpoint either, also one whose record the merchant's other wallet opened: `confirm_payment` and `verify_payment` return `None`, with no receipt, mark or notice, and so do they where the method states that the record's payer didn't pay it, or can't say now, until it states that the payer did.

Set it only for an endpoint whose payments show who made them, such as a transfer signed with a key that the proof ties to the payer's identity. Paykit then asks `Rail::paid_by` (`PaymentMethod.paidBy` in the bindings) whether the proof's sender paid, once `verify` has confirmed the payment. The sender it names is always the proof's `payer`:
- `true`: the sender paid. The payment can be credited.
- `false`: the sender didn't pay. The wallet drops a proof that waits for its record for good, with no notice, and doesn't ask again. A record that is already open stays and isn't credited, and the wallet may ask again. Never answer `false` for a payment the method can't judge yet.
- An error, a thrown callback or no answer within 10 seconds: not now. The proof waits, and the wallet asks again after a later `receive`, for at most 30 days. This is the answer when the method can't tell now, for example because its source can't be reached.

A method that hands payments on to other methods, such as a router, answers both questions for the method that owns the endpoint: it returns that method's `states_payer`, and passes `paid_by` on with the same check and sender. Where a Rust `Rail` states the payer of an endpoint but doesn't implement `paid_by`, the answer is "not now" and the proof waits.

On an endpoint whose payer the method states, a proof opens its `payee_activity` record only once it is verified (Paykit spec 8.4, "Opened once verified"). Until then the wallet keeps it, within the same bounds as other replies kept before their record, and judges it again after each `receive`. `Paykit::waiting_proofs` lists the proofs that wait, in the order the inbox accepted them, with why each waits (`ProofWait`):
- `NotConfirmed`: the payment method doesn't confirm the payment yet, or the proof names a version of this app's own Private Payment List that didn't offer its sender that endpoint.
- `MethodUnavailable`: the payment method can't answer now, whether the payment or who paid.
- `SenderHeld`: the sender is blocked or flagged, or the copy of the lists isn't known yet.
- `Opens`: the method confirms the payment and states this sender paid it. The record opens at the next `receive`, or now with `verify_payment` or `confirm_payment` on its `record`.
- `OpeningPending`: a kept batch that opens the record waits to be sent.

A proof whose payment the method confirms while stating its sender didn't pay it isn't listed: the wallet keeps nothing of it, with no notice, whatever else holds its opening, such as a block of its sender. A proof whose settlement the payment method can't say now is left out of the list: one kept with no record yet, and one kept under its record while the method answers `NotNow`. It shows again once the method names its settlement. A record that is open stays in `payee_activity` whatever the method can say; `confirm_payment` returns `None` for it until the method answers. A proof that doesn't open its record within 30 days of its acceptance is given up, the host told with `NoticeKind::MessageGivenUp`.

A payment without a request is never credited by hand, and raises no `CreditNeedsUser`: `with_maybe_credited_confirmed` and `with_unmarked_credit_confirmed` don't credit it (Paykit spec 8.1 step 4). Where its credit can't be made with its mark now, `confirm_payment` returns `None` and its record keeps the proof without a receipt. While the barrier can clear, the record is credited once it can be, as while the settlement's bucket can't be read for now, or while a record of the same payer is divergent, whatever the user confirmed of it, or was and still waits for the confirmation a credit of one of that payer's requests asks for; where it can't, a full bucket, a refusal for the value limit, or a payment not dated after a provider loss's declaration plus its residual window, the record stays without a receipt.

### Sharing a Private Payment List

Each counterparty gets a Private Payment List of its own: the host chooses its endpoints, and one call, `Paykit::publish_list_to(recipient, endpoints)` (`publishListTo` in the bindings), sets that counterparty's list and shares it (Paykit spec 8.4). In the bindings, `publishListTo` and the two calls below, `withdrawListFrom` and `sendListAgain`, store the choice, sign and queue the list or withdrawal, and return: they wait for no contact that can't be reached. The next `flush` sends it, so call `flush` after the last of them ("Sending queued messages"). In Rust, `Paykit::queue_list` does this, and the three methods themselves also have it sent at once. The set is the whole list the counterparty gets: include the shared details for other assets in each set. Each endpoint says whether it is single-use (`single_use`, `singleUse` in the bindings; see "Single-use endpoints", below). The call changes only that counterparty's version, counter, answers and delivery state; no other counterparty's list moves. The same set again sends nothing new for that counterparty, so the host may call it freely; the call still does work already owed to it, such as answering a list request that waits for its answer. An empty set is refused with `Refusal::Usage`: withdraw instead.

For many counterparties, such as after an import or when the shared details change, call `queueLists` once in place of those calls, with a `ListCall.Publish` or `ListCall.Withdraw` for each, and then `flush` once. Each does what its own method does. The wallet reads the counters of all lists together and writes eight lists in a request, so 200 lists take fewer than 30 requests. A Rust host makes one `ListsCall` and calls `Paykit::lists_turn` until it is done. The answers come in the order of the calls:

- **With a `msgId`:** the list or the withdrawal is queued in that message, now or by an earlier call for the same set. `messageDelivery(msgId)` tells what became of it ("When the user signs out" has how to read it).
- **With neither `msgId` nor `error`:** there is nothing to send, as for a withdrawal from a counterparty that never got a list.
- **With an `error`:** the call failed for this counterparty, as its own method would have, such as for a blocked one, and keeps no other from being made. After `OutcomeUnknown`, `Storage`, `Recovery` or `Closed` the message may be queued all the same. After any other error this call queued none. The code `conflict` says that a later call changed what this counterparty is to have before this one was made: the later choice stands. If the error names a `keptBatch`, the list goes by itself, and as for contacts a later `BatchRefused` with that `batch_id` holds for all the lists of its request.

After any error, make the call again. Calling again is safe only with the last wanted choice of each counterparty: an earlier one would replace it. A choice signed already isn't signed again, and has the same message as its answer. Of two calls for one counterparty, the second follows the first. The wallet's other calls, such as a payment or a `receive`, wait for eight lists at most, and go before the rest. As a rule, a Dispatch that doesn't answer is waited for once in the whole call. If the wallet is closed meanwhile, each list decided before keeps its answer, whether it was queued or refused, and each of the others has the error `Closed`. Cancelling the call stops it only in Kotlin, after the eight lists under way; a cancelled Swift task doesn't, and the rest goes on until the wallet is closed.

Call `publish_list_to`, or make one `ListsCall` for several counterparties:

- **Adding a counterparty:** `publish_list_to` with its set, such as the shared details and an address or invoice reserved for it.
- **Its reserved address was paid, its invoice was paid, or the invoice nears expiry:** the same call with the new set, before the invoice expires. The SDK never invents payloads; it answers the counterparty's list requests from the set it holds, so an expired invoice stays in that set until the host replaces it.
- **A list that ages:** no call. A list lasts 30 days. Once less than half of that is left, a `receive` queues for the counterparty a newer version from the set the SDK holds, and the next `flush` sends it, so replace a paid address or invoice in the set as above and no renewal carries it again. One `receive` renews at most 20 lists, the oldest first; the next ones renew the rest. A list whose renewal failed is tried again after the others. A newer version, renewed or set by the host, takes the place of the one before it: if that one is still queued and never left the app, the SDK takes it back and tells the host nothing. A blocked counterparty's renewal goes after the unblock, and neither a list of unknown delivery nor one with a single-use endpoint is renewed (Paykit wire 4.13, "Renewal"; "Single-use endpoints", below).
- **Removing a counterparty:** `withdraw_list_from` (`withdrawListFrom`). Its set is erased at once, so choosing it again needs a fresh set. Versions still queued are taken back. The counterparty then gets an empty list, unless the app can tell that no version ever left it: then nothing is sent. What each earlier version offered stays in the app's local state and backups until 30 days after that version's expiry, to check late proofs with (Paykit spec 8.4, "Only what it offered").
- **Blocking a counterparty:** no call for a counterparty already chosen. The SDK holds its lists while it is blocked. A set changed meanwhile is kept; the first `receive` after the unblock queues the newest set, and the next `flush` sends it.
- **A first share that is refused:** sharing with a counterparty not chosen yet (after adding it, after a withdrawal or after a restore) is refused with `Refusal::HeldForUser` while it is blocked and with `Refusal::NotNow` while the deny list's copy isn't known. That refusal stores nothing, so no `receive` sends the list later: call `publish_list_to` again once sharing is allowed, after the unblock or after a `receive` has read the lists (Paykit spec 8.1, "Blocked counterparties"; 8.4).
- **At app start and after a restore:** call `publish_list_to` for each counterparty with its current set; an unchanged set sends nothing new. After a restore, give each counterparty new payloads for its single-use endpoints: the ones it had may be paid. A restore carries no set: until the host sets a counterparty's list, that counterparty is owed only the withdrawal the restore requires, and setting one counterparty's list changes nothing for another.
- **A change to the shared details:** call `publish_list_to` for each counterparty with its new set.
- **Two installations that share an App ID,** such as an old phone and a restored one: only the one that published a counterparty's newest version renews that list and answers the counterparty's list requests. Once the other published or withdrew a list there, this one drops the requests it holds from that counterparty, because it can't tell a replaced list from a withdrawn one and its older set could put back what the other ended (Paykit spec 8.4.1). Publishing the same set again sends nothing then either: only a changed set or a withdrawal from this installation goes, and makes its version the newest.

If the client gives up delivery of a nonempty list with an unknown outcome, show nothing. The contact's wallet asks for the list when it needs it. Publishing the same set again returns `Refusal::ListDeliveryUnknown`. A changed set, a reply to the contact's request or a first withdrawal can still go through (Paykit spec 8.4, "Publishing", and 9). A set with a single-use endpoint whose delivery ended so isn't refused and doesn't go again, not for the contact's request either: publish its next set ("Single-use endpoints").

If delivery of the withdrawal is unknown, ask the user nothing. While the contact's wallet considers the earlier list usable, it may pay those endpoints without asking for another list. Until `payable_until_ms`, keep the endpoints able to receive and keep watching them. `None` means there's no known time limit.

Repeating `withdraw_list_from` returns `Refusal::ListDeliveryUnknown` and sends nothing. Only `send_list_again` sends another withdrawal, and it takes the refusal's value (the exact refusal in the bindings' `sendListAgain`) as the user's confirmation. So offer it where the user withdraws the list again by hand, never as a question of the wallet's own.

#### Single-use endpoints

Mark an endpoint `single_use` when its payload is reserved for one payment by this counterparty, such as an on-chain address or an invoice. Leave a payload that can be paid again, such as a BOLT12 offer, unmarked. Paying a single-use endpoint uses up the whole list for the payer, so its next payment to this contact waits for a newer list (Paykit spec 8.4, "Reusable and single-use endpoints").

The list isn't used up by a payment that the payer's own payment method reported failed (`Failed`: no money moved, and none will), nor by one that never started: it ended before the method was called, or the method refused the call. The user's Try again then pays the same list at once, a request, a Billing Period or a payment without a request, and the contact is asked for nothing. The wallet asks the method about the failed payment again first (`payment` in the bindings, `Rail::payment` in Rust), so keep that answer right. The list stays used up while the payment is open or in doubt, as after a call that got no answer, where only the user said it failed, where another of the user's apps made it or marked it paid, after a restore, and once the method shows it paid after all (Paykit spec 8.4, "After a definite failure").

The SDK signs a set with a single-use endpoint once. No list request, restore, age or unknown delivery signs it again, because the counterparty may have paid it already. So the host replaces it:

- **When to set a new one:** when its address or invoice receives a payment, before its invoice expires, and before the list itself expires, 30 days after it was signed.
- **Which counterparties wait for one:** after a `receive`, call `lists_waiting_for_endpoints` (`listsWaitingForEndpoints` in the bindings). It names each counterparty whose single-use list needs a new set, with one reason: `Used` (its payment proof or its list request says the list is used up, which doesn't show that money arrived), `Expiring` (less than half of its 30 days is left, or none), `Requested` (it asked for a new list) or `NotDelivered` (the list never arrived, or may not have). For each, take new payloads and call `publish_list_to`; the counterparty then leaves the answer. The reason is for logs: the step is the same for each, and the user is asked nothing. The call makes no request and changes nothing. It leaves out a blocked counterparty until the unblock, a withdrawn one, one whose newest list another installation of the app published, and, after a restore, one whose list the host hasn't set since. A counterparty that pays gets its next list each time, however often it pays: once the payment method's `verify` confirms the payment to its list, the next `receive` has it named. Without a confirmed payment, its proofs and requests bring one new set only, so it can't use up the wallet's addresses; a further one waits until a payment from either of its last two lists shows, or this one nears its end (Paykit spec 8.4, "Answering a list request"). While a request waits, each `receive` asks `verify` again about the last unconfirmed proof for each single-use endpoint of those lists; it asks nothing about a blocked counterparty's. A counterparty whose Dispatch refuses every list is named `NotDelivered` for the first one only, until a list arrives; before that it comes back as `Requested` when it asks for a list, within the same limit, or as `Expiring`. An address paid without a proof or a request shows only in the wallet's own history, so keep setting a new list when the wallet sees such a payment.
- **New payloads in every changed set:** any change to such a set, in the shared details too, needs a new payload for each single-use endpoint. An address the counterparty saw in the last list may be paid already, and a newer list would offer it again as unused. An address another counterparty has would make it unclear who paid. A changed set that offers one again, or the same one under two identifiers, is refused with `Refusal::EndpointReused`, naming the endpoint's identifier (`endpoint_reused` in the bindings); nothing is stored or sent. Marking the same payload reusable instead doesn't change that. The same set again, unchanged, is never refused.
- **Never reuse a payload:** the SDK compares only with the sets it holds now. It can't tell that an address was in an earlier set, in a set withdrawn since or in one from before a restore, so take each one new from the wallet.
- **After a restore:** the SDK holds no set, and a wallet restored from an older backup may not know the addresses it gave out after that backup. Take ones that can't be among them, such as addresses further ahead than any it may have given out.
- **Invoices last as long as the list:** give an invoice in such a set an expiry of 30 days where the wallet can. A shorter one needs a new set, with a new address, each time it nears its expiry.

### Sharing a Private Payment List from several selling apps

A selling app that publishes a Private Payment List keeps a counter for each recipient and generation of its own identity. Another app holding the unlabelled selling scope (`paykit_request`) can write that counter. When `publish_list_to` or `withdraw_list_from` has to reserve a new list version and the counter holds another app's write, the call is refused with `HeldForUser`, a withdrawal included: with `PublicationConflict` (code `publication_conflict`) when that write verifies, and with `Unresolved` (code `held_unresolved`) while the counter can't be verified, as when the Dispatch client flagged a write to it. In Rust the conflict's text names the app that wrote the counter; a binding host gets the code only. A flagged write is reported first as `AppEvent::WriteFlagged` (`WalletEventData::Record { event: RecordEvent::WriteFlagged { .. } }` in the bindings), which names the app that wrote it: look at that event before revoking anything. With another app's verified write on the counter, retries give the same refusal throughout the same generation; an unverified counter may clear on a later read. The refusal holds publication to that one recipient; other recipients are not affected. To stop that recipient paying this app's list now, revoke this selling app in the signer and enroll it again. That ends this app's lists for every recipient, not only this one, once they read the payee's current identity document, at most 10 minutes later. Otherwise the list lapses at its signed expiry or 30 days after the recipient accepted it. Revoke the app that made the foreign write too.

### When a contact's new list arrives

`receive` reports each Private Payment List it takes as `AppEvent::MessageReceived` with the kind `paykit.private_payment_list` and the contact as `sender` (`InboxEvent.MessageReceived` in the bindings). A payment or Billing Period that was refused with `Refusal::WaitingForList` can go once it has come: on that event, try the waiting periods of that contact again. The event isn't kept after the call returns, so also try the waiting periods at app start. A payment the user started by hand isn't made again on its own: show that it can be paid now.

### Receive events the host acts on

`Paykit::receive` returns the events of its read in `ReceiveSummary::report.events`; `NativeWallet::receive` returns them in the report's `events`. Handle them in order. Among them, three need the host:

- `AppEvent::ProtocolDeferred`: a prerequisite was missing for this input, such as an Allowance record that doesn't read yet. The input stays unprocessed. Make the prerequisite available, then call `receive` again. Until a `receive` no longer reports it, what the wallet shows isn't complete: don't take a missing request, answer or proof as absent.
- `AppEvent::StoreFailing`: the host's store keeps failing for an input. The client keeps the input; repair or free storage, then call `receive` again.
- `AppEvent::SeenMarksIncomplete`: after a restore, the marks of records this app had seen were missing, unreadable or too large to keep, so a record it saw before is now checked as new. Show or log it.

These three are not kept after the call returns. A crash before the host handles them, or a Paykit error after the read, can lose them; `SeenMarksIncomplete` is held in memory from the restore until the first `receive`, so a crash before that first `receive` loses it too. Duty events are kept until acknowledged and can be read again with `unacknowledged_events`.

Other calls can read the feed too: the first outgoing call after a restore, a payment by hand while a message from that payee still waits to be judged, an edit of the app record, `propose_allowance`, `block` and `flush`, among others. What such a read brings is recorded at once, but its events come only in the report of the next `receive`, and until then they are kept in memory. If the app ends first, they are lost, except the duty events. So after such calls, call `receive` before you close the wallet or the app goes to the background, and at each start show the wallet's lists as they are now, without waiting for an event.

`AppEvent::RecordEditsHeld` is a duty event the wallet takes for Paykit: it tells and clears Paykit's held record change at the open as above, works out the held accepted kinds again at the first `receive` that reads, and then acknowledges the event for `"paykit"`. A held change of another protocol named in it is that protocol's to read and clear.

`AppEvent::MessagesHeldAtRestore` (`WalletEventData::Recovery { event: RecoveryEvent::MessagesHeldAtRestore { held } }` in the bindings) is a duty event the wallet takes for Paykit: `held` counts the messages this restore newly held, and Paykit decides each as "Messages held at restore" says, acknowledging the event for `"paykit"`. The host acts on the receive summary's `held_messages` and on the deliveries it is told of, not on this event.

`AppEvent::RestoreLeftBehind` counts, in `record_edits` (also in the bindings), the unsigned changes of the app's record the restore couldn't hand to a protocol: they didn't read, or belong to no protocol this app registers. They are gone and never signed. Show the user that a change of the app's record made before the restore wasn't kept, with the record as it stands, so the user can make it again, then acknowledge the event.

### Withdrawing public endpoints and paying offline

To stop offering public endpoints, call `set_public_endpoints` with an empty set while publication is on, and check the result. `Published` means the Homeserver holds the record without them. After a load, a withdrawal waits for a read to the end of the feed, as "Publish a public endpoint" says: a removal signs the whole record too, so it builds on the record it reads afresh. While that read is owed, the call is refused with `NotNowReason::RecordReadOwed`: the call makes the reads itself, so call `receive` and withdraw again later. The refusal lasts while the feed has entries not read yet, a read stops, or a listing of the app's shared records is still owed or waits for a scope key. A read stopped for good, such as by the app's removal, returns the client's refusal instead. While every read stops, the withdrawal can't go through this device. For any other result, check that the withdrawal is visible before going further. Turn `publishes_record` off only if the app should stop publishing its record on the Homeserver altogether; it still gives its app record to the Dispatch. Until the withdrawal is visible, the old endpoints expire, or the app is revoked, a payer can still pay the endpoints it read before.

With the own Dispatch unreachable, `pay_without_request` can still pay a reusable public endpoint the user picked explicitly, with `PaymentMode::Public` and, in the payment's options, the endpoint's app as `list_app`, its identifier as `endpoint` and the payload hash the user reviewed as `expected_payload_hash`. It needs the app's own identity document confirmed within the last 60 seconds, an own certificate that hasn't expired, a copy of the deny list read within the last 10 minutes, and the payee's identity checked. A payment that `stopWaitingForDispatch()` ended isn't paid so. Once the Dispatch is back, call `resume_payments`: it records the payment the method made offline, and never sends that payment again.

### Reply grants and push

The host manages the identity's reply grants through the Dispatch App that `Paykit::manage_contacts` gives: it makes a restore's first read if one is owed, and answers `ScopeMissing` in an app without `paykit_manage_contacts`. `App::allow_list` lists the peers, each grant's origin, when it was given and when the peer last sent through it, so check the app's own outgoing activity separately; `App::remove_reply` removes a grant and keeps a peer the user keeps for another reason. Pruning is the host's policy: for example, check once a day and remove a grant only after it has been idle in both directions for 180 days, never for a peer the user keeps or an exchange that is unfinished or uncertain.

Push is registered through the Dispatch App (Dispatch spec 9; Dispatch wire 8.1, 8.3). In Rust, call `App::register_push(&relay, relay_url, device_token)` with an `HttpPushRelay` for the reference relay or the host's own `PushRelay`, and while the user wants alerts, call it again for a new device token or another relay. `App::rotate_push_key` replaces the push key, `App::reregister_push` registers again with the saved setting after a provider change, and `App::unregister_push` stops pushes to this device. If a push call was interrupted or the relay failed, and the user still wants alerts, call `register_push` with the current device token. It finishes a registration and a rotation alike. If the user turned alerts off, call `unregister_push` until it succeeds, whichever call was interrupted. Each holds the app until it is done, the relay's answer included: a host with other calls for the app meanwhile makes them in turns with `App::push_turn`, and asks the relay between two turns. `App::push_handles` and `App::take_device_push_handles` share the handles with the app's other devices through the host's own device sync.

In the wallet bindings, the host makes a `WalletPushRelay` value from the relay's `https://` origin on port 443 and the platform, and passes it to the push calls. Any other origin fails the call with `InvalidInput` (`push relay origin`) before anything is sent. The platform is `PushPlatform.Fcm`, or `PushPlatform.Apns` with an optional `ApnsEnv`, where null leaves the relay's default. The relay's requests go through the wallet's own HTTPS transport. `registerPush(relay, relayUrl, deviceToken)` registers the device token with a relay URL on the relay's origin and returns the registration's `relayUrl` and the number of `handles` the service keeps; while the user wants alerts, call it again for a new token or another relay. A relay URL that isn't `https` on port 443 or names another host than the relay origin fails with `InvalidInput` (`relay_url`), and a device token that is empty, over 4096 bytes or holds ASCII whitespace or a Unicode control character fails with `InvalidInput` (`device_token`), before anything is sent: the registration in place stays as it is. These are the Dispatch client's own checks; the relay may refuse other tokens, such as by platform, and that refusal comes as `push_relay_refused` after the start. `rotatePushKey` with a relay origin on another host than the relay URL of a registration that is set fails with `InvalidInput` (`push relay origin`) the same way. A registration that isn't set yet, after an interrupted registration, and `reregisterPush`, which repeats the saved inputs, aren't checked: the Dispatch client keeps those inputs to itself, so a mismatch there is refused only after the start. The relay is asked only after the service has started the registration, so after a `push_relay_refused` the previous registration may no longer be active and the saved setting holds the refused inputs: if the user still wants alerts, call `registerPush` again with correct ones, since `reregisterPush` would repeat the refused ones. After a `push_relay_quota_exceeded`, call `rotatePushKey`: registering again at the same relay URL keeps the push key. `reregisterPush(relay)` repeats the saved setting after a provider change or a `PushRemoved` the host didn't ask for. It returns the registration as it stands when it is already set, and null when nothing is saved; then call `registerPush` if push is still wanted. `rotatePushKey(relay)` replaces the push key, each time it is made; one that was interrupted before it changed anything leaves the key as it was. It is refused with `push_not_registered`, with nothing sent, when the app keeps none at the current service: if the user still wants alerts, call `registerPush`, which also finishes a registration interrupted before it got one. `unregisterPush()` stops pushes to this device and deletes the saved setting. When a first read is owed, after a restore or with feed continuity unverified, each of these four calls makes it itself before it writes, as Paykit's own outgoing calls do. When that read fails, the call fails as the read does, such as `transport`, and while it can't settle yet, the call is refused with `client_not_now`; either way the call changes nothing at the relay or the service. `registerPush`, `reregisterPush` and `rotatePushKey` are also refused with `client_not_now` when the registration at the service kept changing through each of the Dispatch client's four starts, such as when another device of the same App ID registers or a rotation runs at the same time. It comes as `RetryLater`: go on later, as after an interrupted call. The wallet's other calls, payments among them, go on while a push call waits for the relay, and between its steps at the service. A step is at most one write, with a look at the wallet's own entry right before it where it needs one. A payment needs the wallet more than once, so it can wait for more than one step, but never for the relay. Only the first read that a restore owes is made whole before another call goes on. Of two push calls the later one stands, in the order the host makes them. An `unregisterPush` or another registration that comes while a registration waits for the relay goes ahead of it: the earlier call then changes nothing any more, and is refused with `client_not_now` too, or fails as the relay does, such as with `push_relay_unavailable`. So before making a registration again, check that the user still wants alerts, and don't repeat one that the app itself replaced or took back. `shutdown` and `leaveDispatch` end a push call that waits with `Closed`. Cancelling the Kotlin coroutine of a registration ends it after the step under way; cancelling a Swift task doesn't. `unregisterPush` goes on without its caller, unless the wallet closes. If a push call was interrupted or the relay failed, and the user still wants alerts, call `registerPush` with the current device token. It finishes a registration and a rotation alike. If the user turned alerts off, call `unregisterPush` until it succeeds, whichever call was interrupted. If the wallet closed, do so at the next start. A push call that ends with `push_relay_unavailable`, or with `OutcomeUnknown` at the service, such as `transport_no_answer`, was interrupted too: reconcile covers payments and doesn't apply to push, and each step is safe to repeat. Don't use `reregisterPush` for this: it repeats the setting saved last, so it can answer with the registration before the interrupted one, under its old token. The device token and the push key never appear in errors or `Debug` output, and the bindings never return the push key.

The bindings report these changes in a later receive report, and don't keep them after it: `WalletEventData::Delivery { event: DeliveryEvent::PushRegistered { handles } }` once the registration is set, and `DeliveryEvent::PushRemoved` once it is removed, after which the host registers again if push is still wanted. Rely on each call's return value, not on the event. The bindings don't expose the Dispatch's device-handle sync (`push_handles`, `take_device_push_handles`), so only one installation of an App ID gets pushes. After a restore on another device, call `registerPush` there if the user still wants alerts: its registration replaces the one of the copy left behind. That copy can't replace or remove it: `registerPush`, `rotatePushKey` and `unregisterPush` answer `paused` there ([When another copy of this app takes over](#when-another-copy-of-this-app-takes-over)). Until that copy finds out, `reregisterPush` can still return the registration it saved, which gets no more pushes.

Of Paykit's messages, only a Payment Request, an Allowance proposal, a cancellation and the end of an Allowance ask for a push, and only when first sent (Paykit spec 5). Payment lists, acceptances, rejections, period details, proofs and receipts don't: the app gets them when it next reads the feed. An extension's messages ask for one too.

A push only wakes the app: it can arrive twice or not at all. Read the feed with `receive` for the payment's state; never take it from the push.

### Other apps of the identity

A wallet that approved itself with `approveOwnEnrollment`, restored its signer with `restoreOwnSigner` or took over signing with `takeOverSigning` is the identity's signer, so other apps ask it to join the identity: a shop connecting its server, for example. `WalletHost` has the calls for them. Each takes the identity secret, opens the signer records this device already holds and closes them again. None creates a signer, and the wallet can stay open.

- `reviewApp(identitySecret, link)` checks the request in a sign-in link and returns a `ReviewedApp`. Its `summary()` holds what to show: the App ID, the scopes and Dispatch permissions as typed values, the Homeserver capabilities, the identity's own Dispatch origin, and whether the app is listed already (`renews`). `grantPaths` lists the files and folders the app asks for beside its own record and backup folder, each with its `access`. Show every one as it is written, and whether the app may only read it or also change it. A path that ends in `/` means everything in that folder: say so. `purpose` says what a path is for when a protocol added it. Where it is missing, say that the app asks for the path itself. The one yes covers them all: ask nothing extra. `clientId` is text the app chose and nobody verified: show it only as what the app calls itself. Which apps the user may approve is the wallet's choice. Nothing is signed or sent. A link whose relay isn't public HTTPS is refused here, with `InvalidInput`, since `approve` would never contact it. Keep the link out of logs: it holds the sign-in secret.
- `approve(identitySecret, grants)` on that `ReviewedApp` is the user's yes, and the only thing they are asked. "Approve an app" below says what it does and what its answers mean.
- `resumeAppApprovals(identitySecret, grants)` finishes what `approve` left and does the signer's periodic work. Call it at every start of the app and when it comes to the front; "Approve an app" recommends how often. An app can also be removed there without `revokeApp`, because it left when the user signed out of it. So read `apps` after the call, and for each app that has turned to `Removed` since you last looked, revoke every Homeserver grant of the identity that names its `appRecordPath`: the signer revokes no grant.
- `apps(identitySecret)` lists the identity's apps, the wallet's own included, with their scopes, their certificates' expiry and their standing. The signer keeps no names: store the name the user knows an app by.
- `revokeApp(identitySecret, appId)` removes an app for good. Show which app it is and that it can come back only with new keys, and call it once the user confirms. Then do what is left: revoke every Homeserver grant of the identity that names the returned `appRecordPath`, at once and whatever the `standing`, since the signer revokes no grant and the app can write there until then; and while the `standing` is `Revoking`, call it again later until it answers `Removed`, which it does once the new `identity.json` is published. Go by this answer: `apps` already shows `Removed` once the Dispatch took the removal. The removed app learns of it only from the published `identity.json` ("After the signer removed this app"). `Revoking` means the Dispatch or the Homeserver couldn't be reached or the Dispatch allows an unconditional retry.

  On `NotSigner` or `SignerRestoreRequired`, leave the grants alone. `apps` returns the same error. Even if this device's signer kept the revocation, it may not be in force and the identity's current signer may still list the app. With `NotSigner`, have the user remove the app where the identity signs. With `SignerRestoreRequired`, call `restoreOwnSigner` at once, then `revokeApp` again.

  After any other error, look the app up in `apps` to see whether the signer kept the revocation. Unless the app is still `Listed`, revoke the grants that name its `appRecordPath` at once. Call `revokeApp` again to finish once the cause is fixed. A rate limit returns an error with the delay in `retryAfterMs` when set (Dispatch spec 6.4). Wait that long before calling again. `Recovery` means that an alarm holds the publication back until it is dealt with, and calling again before that changes nothing: with the code `stopped`, offer what "Starting the account again after a provider loss" says for an alarm of this device's signer. With the code `account_start_unfinished` nothing was revoked: finish the start first, as "A start that was cut off" there says. On `RetryLater` with the code `homeserver`, call `revokeApp` again. The write may have timed out while republishing a lost removal. If the error persists, check that the session may write `identity.json`.

Where another app signs for the identity, `readAppRequest(link)` still tells which app asks, by its App ID and with no identity secret, so the wallet can recognize one it knows; whether the request can be approved is for the identity's signer to say. Its `requestHash` names exactly this request: where the app's service signs a statement about the request, such as which account it is for, use the statement only if it names the same hash.

`NotSigner` means this device doesn't sign for the identity: another app or device does, or the wallet hasn't approved itself yet. Send the user to where the identity signs. Where another installation signs, `takeOverSigning` is something the user may start to sign here again, never as a question that pops up and never automatically (Dispatch spec 4.3). `SignerRestoreRequired` means that this device's signer records are behind, or no longer read or verify. These calls don't know the saved signer ID, so the wallet calls `restoreOwnSigner` with it, at once and by itself, and then makes the call again: no button and no question, as under "Replacing the signer". While the signer's enrollment, a take-over of signing, a recovery, a hand-over or an erasure is unfinished, the calls are refused: repeat the call that started it. For an unfinished start of the account the code is `account_start_unfinished`. For an unfinished enrollment or take-over of signing the refusal is `RetryLater` with the code `dispatch_unavailable`, and calling these again doesn't finish it. Any other step the user confirmed earlier and that stopped, such as another app's approval or a restore of this signer's own records, doesn't hold them back: `revokeApp` finishes it first, since the signer takes one step at a time. Once `completeEnrollment` installed the wallet, its own app is refused with `ApprovalRefused`, in a review and in a revocation. Before that, never pass the App ID that `beginEnrollment` returned to `revokeApp`.

The calls that take the identity secret take turns, and don't wait for the wallet's own work. One waits at most 5 seconds for another to end, then fails with `Storage` and `InUse`: make it again later.

#### Approve an app

The round is the same for a shop's server and for another wallet of the identity. Only what the asking app runs differs:

1. **The app asks.** It starts its own Pubky sign-in, attaches its signed app request to the sign-in link and shows the link, as a QR code or to open on the same device. A shop's server does that with the Dispatch client (`ApprovalLink::attach`), another wallet with `beginEnrollment`, `prepareEnrollment` and `dispatchAuthUrl`.
2. **This wallet reviews.** Read the link with the Pubky client that will make the grant, then call `reviewApp`. A link that either refuses can't be approved: show nothing to accept. Show the `summary()` and ask the one question, whether to approve the app.
3. **This wallet approves.** On the yes, call `approve`, once. It does the rest, and `resumeAppApprovals` finishes it where the process stopped or something couldn't be reached.
4. **The app joins.** Its sign-in gives it its session with the Homeserver, and it reads its approval from the relay: a shop's server with `ApprovalLink::inbox` and then `Paykit::join`, another wallet with `dispatchAwaitApproval`, `acceptApproval`, `dispatchAckApproval` and `completeEnrollment`, in the order the [bindings' README](../paykit-ffi/README.md#receive-the-approval-from-a-separate-signer-app) gives.

Another wallet joins with keys and a certificate of its own, and doesn't become the identity's signer: its calls here answer `NotSigner`. It can be revoked like any app.

`approve` lists the app in the identity's `identity.json`, delivers its approval to it over the relay the link names, then asks `grants`, the host's `GrantApprover`, for the app's Homeserver grant (Dispatch spec 12.1; Dispatch wire 3.10.1). Paykit brings the relay's HTTPS client, so the host sets up nothing for it. The host's own Pubky client makes the grant: `approveGrant(link, clientId, capabilities)` approves the Pubky grant of the link as the identity, for exactly those capabilities and that client, and sends nothing else for the link.

- Return once the Homeserver confirmed the grant.
- Throw `GrantError.NotSent` only when nothing left the device. Paykit asks again later.
- Throw `GrantError.Unknown` for a timeout, a lost connection and any other failure after sending. Paykit never asks again, so one approval gets at most one grant.

Give `approveGrant` a time limit of its own, for example 30 seconds, and throw `GrantError.Unknown` when it is over. The Pubky SDK's client has no limit on a request unless the host sets one (`request_timeout`), so set it. Paykit waits less than a minute for the call, and never cancels it: a call that takes longer goes on to its end, its answer is lost, and the grant counts as unknown. Never call `WalletHost` from `approveGrant`.

An approval takes a few seconds, and can take more than a minute on a bad network. Don't hold the user for it: show that the app is being connected, and let them leave after a few seconds. The call goes on without them, and what the process didn't finish is finished by `resumeAppApprovals`. To see how it went, read `apps`: an approved app is `Listed` there. How the grant went is what `approve` or a later `resumeAppApprovals` answers.

One `ReviewedApp` is one yes of the user, and the yes stands for one hour (Dispatch wire 3.10.1). Once the signer starts on it the review is used up, whatever `approve` answers. A second call, also a second tap while the first call runs, is refused with `InvalidInput` and the field `review`, and changes nothing. A call refused before that leaves the review usable: for its identity secret, with `Reentrant`, with `Storage` and `InUse` because another call held the signer for 5 seconds, or with `Recovery` and the code `stopped` because the signer holds an alarm, which refuses `reviewApp` too. Make that call again when the user taps again. `Recovery` with the code `account_start_unfinished` approved nothing and uses the review up: finish the start first ("A start that was cut off" under [Starting the account again](#starting-the-account-again-after-a-provider-loss)), then review the link again, show the `summary()` and ask the user again. Everything after the yes is for `resumeAppApprovals`, which keeps to that hour. Approving the same link again is a new yes, so never do it without asking the user. While the first approval is pending it starts a new hour. Within the hour it is still the same approval, with at most one grant, and the answer says how it stands. After the hour it starts a new approval.

What each `AppApprovalOutcome` means:

- `Completed`: the app is approved and its grant was made. Show it as connected.
- `Pending`: the yes is saved, and something couldn't be reached. Show that the app is still being connected. `resumeAppApprovals` goes on with it for one hour from the yes.
- `Unconfirmed`: the app is approved, and whether its grant was made isn't known. Say that the app may be connected already: the user checks there, and signs in from it again if it isn't.
- `Dropped`: the approval ended without a grant, because the hour is over, the app was revoked, what the user was shown changed, another app was given its selling label meanwhile, the relay can't take it, or the signer raised an alarm once the approval may have been sent. Say that the app wasn't connected. To try again, the user signs in from the app, or reviews the same link again, and approves again. If `approve` then answers `ApprovalRefused`, the app is likely listed already and never joined: the first case below.

After any error but `Storage` this yes isn't kept, and the user reviews the link again and approves again once the cause is gone. An approval that an earlier yes to the same link saved may still be kept, and goes on within its own hour. After `Storage` the yes may be kept: fix the store and leave it to the next `resumeAppApprovals`. If that names no approval for the app and `apps` doesn't list it, nothing was kept.

`ApprovalRefused` has several causes, and the bindings don't tell them apart. Look for them in this order:

- `apps` shows the app as `Listed`, and it never joined, as after a `Dropped` approval: it can't be approved again before it joins, and reviewing its link again changes nothing. If the app got its approval, let it join. Otherwise the user revokes it with `revokeApp`, and the app asks again with new keys, which makes a new link.
- What the user was shown changed since the review: review the link again and show the new `summary()`.
- The identity has no room for another app: the user revokes one they no longer use.
- The secret is another identity's, or the signer is in an erasure: finish that first.

`Permanent` with the code `label_taken` means that another connected shop uses the selling label this one asks for: a label belongs to one app at a time (Paykit spec 3.1). `reviewApp` answers it, and so does `approve` where the other app was given the label since the review. Nothing was approved. `failure.takenLabel()` holds the `label` and the `appId` of the app that has it, as `apps` lists it. We recommend showing which shop that is, and what the user can do:

- Disconnect that shop first, with `revokeApp` as above, then review the new shop's link again. Never disconnect it automatically: it can come back only with new keys.
- Or keep it, and have the new shop ask with another label, which makes a new link.

A shop that was installed again with new keys is another app, so its old entry has to be disconnected first. The same App ID that renews with the label it holds is approved as before.

`resumeAppApprovals` asks the user nothing and needs no screen. Start it in the background, and don't hold the app's start for it. It answers each approval it found unfinished, by App ID, with the same outcomes; an `Unconfirmed` one is answered at each call until its hour is over, so tell the user once. Then it does the signer's periodic work: it finishes a step that stopped, renews the certificates of the identity's apps, the wallet's own included, answers the apps' key requests, and publishes `identity.json` again where the Homeserver lost it (Dispatch spec 3.2). `periodicWorkError` says why that work stopped, if it did; the approvals' answers stand, and the next call tries again. On a device that isn't the identity's signer the call answers `NotSigner` from the device's own records, with no network request: there is nothing to do or to show. On `SignerRestoreRequired`, from the call or in `periodicWorkError`, call `restoreOwnSigner` as under "Replacing the signer", then this again. `signerId` is this device's present signer ID: save it in the wallet's backup if it differs from the saved one, since the app may have lost the answer of a restore. An error of the call itself (`Storage`, `NotSigner`, `RetryLater`, `SignerRestoreRequired` or `UpdateRequired`) ends all of it: it gives no outcome of the approvals it had already finished, and does no periodic work. On the signer's device every call reads the network, also with nothing due: about a dozen small requests one after another, up to four at the identity's Dispatch and nine through the host's `WalletHomeserver`. We recommend one call at every start, and on a return to the front only when the last one was an hour ago or left a `Pending` approval or a `periodicWorkError`: the periodic work is rarely due, so more calls mostly cost battery and data.

### When the user signs out

This is for the wallet bindings. When the user signs out of the identity, or disconnects the wallet from it, call `leaveDispatch(limitMs)` on the open wallet, once, before the host drops its Homeserver session. The Dispatch stops serving the app, and Paykit deletes the app's keys and its state in the store, this wallet's copy of its payment records included (Dispatch spec 12.3). The user's tap on sign-out is the confirmation, so ask nothing more. If the app shows a text of its own at sign-out anyway, and the wallet published payment details, we recommend that the text says that contacts may still see the old payment details for a short time.

That ends the app for good, as when the user deletes the profile: delete its store, the backup of it and its keys afterwards (the backup only on `Left`, below). For a sign-out that the user can undo, the host may keep the app instead. That choice is the host's:

- **Signing out.** While the network works, withdraw the lists with one `queueLists` call, which holds a `ListCall.Withdraw` for every contact the wallet shared a list with, and the public endpoints (`removePublicEndpoint`) that the wallet published, call `flush`, since that sends the withdrawals, call `unregisterPush` so that the phone gets no more notices for this identity, then `shutdown()`. If one of these calls answers `paused`, another copy of the app has taken over ([When another copy of this app takes over](#when-another-copy-of-this-app-takes-over)): call `shutdown()` all the same, and leave the lists, the endpoints and the push registration to that copy. Stop the feed loop first: `shutdown()` doesn't end a `feedWait` that is still waiting. It does end the sends under way: a `flush` that waits for them fails with `Closed`, and what they would have sent stays queued. What couldn't be sent by then goes only once the wallet is open again. Keep the store and its backup, protected like the identity key.
- **While the user is signed out.** Nothing opens that store or calls `receive` on it, in the background either: a host that pays what a `receive` shows, such as under an Allowance, would still pay. The app stays one of the identity's apps, and messages to it wait at the Dispatch (Dispatch spec 6.3).
- **Coming back.** Open the same store with `load`, however long it took. Calling `receive` until its report no longer says `more` catches up, and what fell due meanwhile is handled as after a phone that was switched off. Publish the endpoints and lists again, and register for pushes. If `receive` fails with `dispatch_cert_expired`, the certificate ran out: the identity's signer renews it, with `resumeAppApprovals` where this library is the signer, and the next `receive` takes it. A signer stops after two renewals in a row that the app didn't take. `resumeAppApprovals` in the same app goes on with the wallet's own certificate all the same, since the wallet is back. For a wallet that another app signs for, the user renews it there, or removes it there and connects it again. If another app of the identity was reading meanwhile, the Dispatch may have dropped messages for the silent one (Dispatch spec 6.3): `receive` reports it as `Missed`, and a wallet that holds `paykit_contacts` asks its counterparties to send again what is unfinished.
- **Removed meanwhile.** The user can remove the silent app in the app that signs for the identity. Every call that needs the approval then answers `app_removed` ("After the signer removed this app").

When the user deletes the profile, withdraw the lists and call `flush` in the same way before `leaveDispatch`: a withdrawal that is still queued when the app leaves is never sent.

To tell which contacts got their withdrawal, ask `messageDelivery` for the `msgId` of each answer of `queueLists`. Ask once `flush` has returned, or once the host stops waiting for it, and before `shutdown()` or `leaveDispatch`:

- `Accepted`: the contact's Dispatch has taken the withdrawal.
- `Queued` or `WaitingForAdmission` with `tries` above 0: it was tried, and no try is known to have succeeded. The `lastError` of `Queued` says why where the wallet knows, such as `rate_limited` when the contact's Dispatch takes no more messages for now. The contact can still have it, since an answer can get lost.
- `Queued` with `tries` at 0: no try has failed yet. Its try is still under way or hasn't begun, such as while the contact's Dispatch asked the wallet to wait after another message. A blocked contact gets its withdrawal like any other.
- `Kept`: the user's own Dispatch hasn't taken the withdrawal yet, so it can't be sent.
- `CertificateNotCurrent`: the contact's Dispatch refuses the wallet's messages until the wallet's own certificate is current again.
- `Failed`: it won't be tried again.
- No answer: the wallet keeps nothing of this message any more, so say nothing about it.

An answer without a `msgId` and without an `error` is of a contact that has no list to take back. Everything but `Accepted` and `Failed` goes on whenever the wallet is open and `flush` is called, and ends with a `leaveDispatch`.

The rest of this section is about `leaveDispatch`.

The call answers within `limitMs`, and never takes longer than 5 seconds, also while the wallet is busy or the network is down. The leave takes its turn after the wallet calls made before it, and what isn't done when the time is over is stopped:

- `Left`: the app's keys and state are gone from this device, and the Dispatch serves it no more. A wallet that publishes its app record deletes the record first; where that failed, the identity's signer deletes it. The signer also removes the app from `identity.json` at its next run. Until then, and for up to ten minutes after, other people's wallets can still act on a public endpoint they read before. A wallet that was the identity's own signer leaves no signer behind: the next run comes only once the user signs for the identity again, here or in another app, which can be much later.
- `TakenOver`: another copy of the app took over ("When another copy of this app takes over"), whether the wallet already knew it or this call found it out. Only this device's keys and state are gone. The other device goes on under the same App ID, so a backup you keep for that App ID is the other device's: leave it. Never tell the user to remove the app here, since that would cut the other device off.
- `Pending`: it isn't known to have left, for example because the device is offline. Show no error. Another copy may have taken over without this one knowing, so leave the backup here too. The app may stay listed as one of the identity's apps until the user removes it in the app that manages their Pubky identity.

`Pending` is also the answer when the app's certificate had expired, since the Dispatch takes no leave then, and for a wallet that was just restored from a backup and signs out before its first `receive`: it took nothing over yet, so the device the backup came from goes on.

Whatever it answered, an error included, the wallet does nothing any more: it is closed, it releases its store, and its other calls, a `feedWait` that is still waiting included, answer `Closed`, except `appId` and `identity`, which still answer, and `shutdown()`. Finish the sign-out at once: call `shutdown()` and wait for it, let go of the wallet, then delete its store and the app's keys. `Pending` can come a moment before the store is released, such as while a call of the host's own store holds it up: `shutdown()` returns once it is released, at once if it already was. To let go of the wallet, call `close()` in Kotlin and `uniffiDestroy()` in React Native, and drop the last reference in Swift. A call your app was already given, such as `pay`, runs to its own end, and Paykit no longer uses its answer. The leave doesn't stop a call of the `WalletHost`, such as `resumeAppApprovals`: let one that is running answer, which it does within its own limits, before you delete the store, since that holds the signer's records too.

Keep nothing of the wallet and don't try the leave again at the next start. The saved `signerId` of a wallet that signs for the identity isn't part of this: keep it beside the identity key wherever you keep that. Signing in again never brings the old app back: it is a new enrollment with a new App ID.

A leave deletes none of the identity's shared records. Payment requests, subscriptions and Allowances stay at its Dispatch, and so does its deny list of blocked counterparties, so a new enrollment of the same pubky lists them again. The step "Read before offering a payment" under "After the signer removed this app" applies to the new wallet too, and so does the paragraph after those steps: a payment the old app left open shows `MayBePaid`. After a `Pending` leave it can show `BeingHandledByOtherWallet` first, until that attempt is orphaned, such as once the user removes the old app.

An Allowance the old app executed pays nothing automatically in the new one: its view names the old App ID as `executor_app_id`, `confirmation_needed` stays false, and a payment under it is refused for good. The user ends it and sets up a new one. A subscription accepted under the old Allowance doesn't move to the new one: its later periods are paid by hand ("Scheduling a Billing Period").

### Thread stack for a Rust host

Paykit's calls are deeply nested futures. They run on the stack of the thread that polls them, on top of the host's own frames. The repository's figures are approximate: the deepest of the SDK's flow tests, its own frames included, needs under 0.6 MiB of stack in a release build and under 1.75 MiB in a debug build on Linux x86_64, as the note on the wallet bindings' thread stack size says (`paykit-ffi/src/runtime.rs`), and the stack budget of the SDK's enrolled-restore test records about 1.5 to 1.6 MiB in a debug build on macOS arm64 (`paykit-sdk/tests/flows/common.rs`). The figures differ with the compiler and the target. Give each thread that polls Paykit 4 MiB, as the wallet bindings do: set it with `std::thread::Builder::stack_size`, or with `thread_stack_size` on a Tokio runtime builder for the threads that runtime starts. `thread_stack_size` covers only the runtime's own threads: a future passed to `Runtime::block_on` or run by `#[tokio::main]`, and every task of a current-thread runtime, is polled on the calling thread, so either spawn Paykit's calls onto a multi-thread runtime or create the calling thread with `std::thread::Builder::stack_size`. A stack overflow aborts the process; it isn't an error the host can catch.

The Kotlin and Swift wallet bindings run every wallet call on their own runtime threads, each with a 4 MiB stack, so their hosts set nothing.

### Calls into the host that take too long

This is for the wallet bindings. Paykit waits for an async call into the host for a fixed time: 30 seconds for `pay`, 10 seconds for `payment`, `allowanceHistory`, `verify`, `paidBy` and each `WalletHomeserver` call, and less than a minute for `approveGrant`. Past it the wallet call goes on or answers without that answer. `pay` holds up no other wallet call: the wallet serves them while the method pays, and only the payment's own call waits. Paykit never cancels the host's call: it may go on after Paykit stopped waiting, and after the wallet closed. A late answer is thrown away, except `pay`'s, which the wallet records.

- **Answer a callback only when its request is really over.** Limit the request itself, never only the waiting for it. If a `put` callback gives up while its request still runs, Paykit takes that write as ended and starts the next one, and the old one can still land last.
- **End a Homeserver `get` after its `limit_ms`.** It says how long this read may take, 10 seconds at most and often less. Paykit reads from only so many contacts' Homeservers at once, so a read that goes on past its limit can make other contacts wait.
- **A callback may take longer than Paykit waits.** Paykit then treats the outcome as unknown, and later writes of that file wait for the call to end.
- **Give every request some limit of its own.** A write that never ends blocks every later write of that file until the app restarts.

A Homeserver `put` or `delete` that Paykit stopped waiting for may still take effect, so its outcome is unknown and Paykit makes the write again later. It starts a write of a file only once the earlier ones of that file have ended, so a late one never lands over a newer one. A write that doesn't get its turn within the 10 seconds isn't made and counts as timed out. The [bindings' README](../paykit-ffi/README.md#threads-waiting-and-the-payment-method) has the details.

## After a restore or a provider loss

### Restoring a backup

The restore asks nothing about the previous device; when the user says that device is lost or stolen, the host doesn't restore but has the signer revoke that app and approve a new one.

If your app was closed before it noted that a restore was done, call `restore` again with the same backup. Where that restore is in the store and the app there still runs, nothing is restored again: the wallet opens as `load` opens it, with what it did since, and nothing is held anew.

After `Paykit::restore`, call `receive` or `Paykit::read_first_after_restore`
before using the Dispatch App directly, including for push registration.
Paykit's own outgoing calls make that first read themselves.

Until a read completes with the wallet's own `identity.json` confirmed, every
open request is held. Once a page settles the first read,
`App::restore_held_cursor` reports the result.

- `Clean` releases this restore's hold on requests and Allowances. A previous
  hold can still apply, for example after a missed feed item. A later page
  marked `Ahead` overrides a clean result.
- `Ahead` and `Unknown` keep every open request covered by the hold until
  the user confirms it or evidence shows it ended. The app also holds
  every Allowance it had at restore. If a later `Ahead` overrides `Clean`,
  it holds every Allowance it has at that point. The hold does not cover
  Allowances the user accepts or confirms after that.

Even after a clean restore, an app that executes an Allowance must
[check whether it can resume](#resuming-an-allowance-after-a-restore-or-a-provider-loss)
before paying automatically.

For `Ahead` or `Unknown`, Paykit sets a time bound when the first feed
read with a page from the current service completes. This can be the read
that revealed the problem. Paykit checks `identity.json` again to confirm
the page's generation. If it cannot confirm it, every open request stays
held and the next read tries again.

The bound is the highest service time verified by then (Paykit spec 7.2).
A request stays on hold if its acceptance time is unknown. To fall outside
the hold, the inbox must have accepted it after the bound and its
`created_at` must be at least five minutes past the bound.

A request past the bound can still be an old one sent again. For such
requests, the wallet can automatically pay a one-time request or accept
a recurring one only if the inbox accepted it within five minutes of its
`created_at` in either direction. Outside that window the request shows
`manual_only` and an automatic attempt returns `Refusal::NotAutomatic`.
The user can still pay or accept it manually. The same rule applies after a
missed feed item.

Call `finish_reconcile` (`finishReconciliation` in the wallet bindings) after
**every** `receive`, even after an earlier call returned `Done`. A missing
record key can arrive later. See [Payment and delivery progress](#payment-and-delivery-progress).
Reconciliation requires no user input. Check the report for resolved outcomes,
obligations in doubt and whether the certificate lacks `paykit_pay`. If the
call skipped payer obligations, payments still wait for an app with
`paykit_pay` to reconcile them.

The restore takes the receive keys this app registered since the backup as its own, and asks the user nothing about them (Dispatch spec 12.4). `AppEvent::RegisteredElsewhere` tells of them once: tell the user that another device used this app, and that they can remove the app in their signer if that wasn't them. The copy left on that device pauses, as the next section says.

A payment refused with `Refusal::HeldAfterRestore` is for a request the payee may have cancelled. Show the hold; `confirm_possibly_cancelled` with that exact hold releases it on the user's confirmation. In the bindings, a new payment takes the refusal in `PaymentOptions.confirmedRefusals`; for one already started, call `confirmPossiblyCancelled` with the request's `id` and that refusal (or its `held`), then `resumePayments`.

### Lists that aren't complete yet

`requests`, `recurringRequests`, `payee_activity`, `receipts` and `allowances` answer at once from what the device has, also before the wallet has reached the Dispatch. Their `complete` says whether that is every record. It is false after a restore and in a newly added wallet until a `receive` has listed the shared records, and again for a while when a renewed certificate reads more, when its keys aren't there yet, or when a feed item was missed. It is false too after a loss of the Dispatch, until the records are listed at the new one. In a paused app it stays as it was, since that one lists nothing more.

A restored wallet shows from its backup each payment that it knew, made or received, with its receipt and details, and each subscription accepted, but no payment that had moved to the Homeserver by then, nor one for a Billing Period of a subscription whose acceptance hadn't reached it yet. It lacks what came after the backup, every request that nobody has paid, and those that another app sent under a label, such as the orders a shop's server manages. While `complete` is false:

- Show the entries, and nothing as missing: no order as not sent, no payment as not received, no Billing Period as due or unpaid. Another wallet of the user may have paid it.
- Show an entry's status as the last one known. A request shown open or expired may have been paid or cancelled since.
- Decide nothing by a list. Accept, end or judge no Allowance by its entry. A program that acts on a list, such as a payment server that goes by `payee_activity`, looks at `complete` first and waits for a `receive` that makes it true. No call refuses the list for it.
- Read the lists again after each `receive`.

The calls that pay, accept, decline, cancel or credit never go by a list: each decides by the records, and is refused while it can't. `request`, `recurringRequest` and `allowance` answer for one record and are refused `records_not_listed` until then, so a detail screen shows the entry of the list. After a loss of the Dispatch they can already answer for a record that is there while the list isn't complete, and a `not_found` from them says nothing yet. `payments` is complete at any time as far as this device's own payments go.

Payments that moved to the Homeserver come last. The wallet learns from the Dispatch where they are, so until it has reached that once since the restore they are missing, and `not_loaded` (`notLoaded`) says no more than that there may be some: it is 1. The first complete `receive` makes `complete` true and the count exact, and the `updateHistory` calls load them ([Records of finished payments](#records-of-finished-payments)).

### When another copy of this app takes over

A backup restored on another device, such as the user's new phone, makes a second copy of the app with the same keys. Only one of them goes on: the one that registered a receive key last (Dispatch spec 3.6). Every restore registers one before anything else, so the restored copy takes over. The copy left behind pauses once it finds that out: at its next `receive`, at its first write or backup after a load, or when it registers a key or leaves. A copy that kept running may still act until then.

In the copy left behind:

- Any call can find it out: after a load the app looks before its first write or backup, which is then refused as below. The `receive` that finds it out reports `AppEvent::RegisteredElsewhere` (`AccountEvent.RegisteredElsewhere` in the wallet bindings), with the service's time of the registration where it is known. From then on `receive`, a payment, every send and every backup is refused with `AppRefusal::Paused` (code `paused`). Nothing is paid or sent. A payment already with the payment method goes on there; its outcome is recorded once this copy is taken back, and by the other copy when it reconciles.
- `Paykit::paused` (`paused` in the bindings) tells it at any time, with no request. Ask it right after a load and after any call refused as `paused`, and show a status such as "Payments now run on your other phone". There is no question to answer, and no prompt.
- An open swap goes on in the other copy, which reads the same records. This copy starts and funds none and broadcasts no first claim of a reverse swap. It starts no refund either; it only keeps bumping a claim or refund it already broadcast (`specs/swap/spec.md` Section 9.2).
- What the wallet held stays readable, such as `requests` and `payments`, but no longer changes. A copy that paused before it had listed its shared records, as soon after a restore, or that missed a feed item, may lack some of them: the `complete` of `requests`, `allowances`, `receipts` and `payee_activity` stays false then ([Lists that aren't complete yet](#lists-that-arent-complete-yet)). One that hadn't listed them refuses `request` and `allowance` as `paused` too.

The user can take this device back, when they choose to: offer it as an action beside the status, never as a prompt. The host then calls `Paykit::restore` (`WalletHost.restore`) with this app's ID and the app's newest backup, over the same store. A paused copy takes no backup, so the newest one is the other copy's: fetch it from the Homeserver first. The restore keeps what only this store holds, such as the proof of a payment not sent yet, and the other copy pauses in its turn. It then goes as any restore: `receive`, `finish_reconcile`, and the lists below.

A user who doesn't recognize the other copy removes the app in their signer and approves a new one. Taking the device back isn't enough then: whoever holds the other copy could take over again.

The copy that goes on publishes its Private Payment Lists again, as after any restore ("At app start and after a restore", in the lists section): the payment destinations of the copy left behind are on a device that no longer receives.

### When a server's older store is put back

This is for Rust hosts, such as a payment server whose database went back to an earlier copy. What the app did after that copy looks to a load like another copy's work, and pauses it. When the host knows that its own store went back, and that no other instance of the app runs, it opens the store once with `Paykit::restore_from_store` (`Paykit::restore_from_store_with_protocols` for an app with other protocols) instead of `Paykit::load`. It takes the same arguments as the load, needs no backup and keeps the App ID (Dispatch spec 12.4). It ends a pause too, so a server that finds itself paused after such a change shuts the app down and opens it this way.

It then goes as any restore: `finish_reconcile` after each `receive`, which finds the payments made since that copy on their claims. Nothing is paid before its first `Done`. On an error the store has lost nothing it held, though the restore itself may be done by then: call it again. Later starts use `Paykit::load`. Never call it at every start, nor while another instance may run: two copies would take over from each other.

### Stores and backups of another version

Paykit's local state carries a schema version, 11 in this release. State of another version, such as an earlier development build or release candidate wrote, is never read or converted. Stores and backups made by the earlier release candidate are refused as follows.

- `Paykit::load` and `Paykit::attach` refuse a store holding such state as a corrupt store (`StoreError::Corrupt`, a `Storage` failure with `Corrupt` in the wallet bindings). They refuse before Paykit interprets any record's contents or writes any of its own state, and before anything is sent. The Dispatch client's own load runs first, and its own load housekeeping may already have written to the client's own state, such as checking stored deletions or settling saved record edits. The answer doesn't tell a newer version's state from a damaged store, or from an older version's. Don't delete the store on it: it can hold the only copy of the evidence of a payment. A host that meets this first makes sure that it runs the newest version of itself, and keeps the store as it is. It starts anew only when the user chose that, or in a development build: from a separate empty store, with a backup this version made restored into it where there is one.
- `Paykit::restore` refuses a backup holding such state, or a restore in place over an installation holding it, with `AppError::InvalidData` (`backup_unusable` in the wallet bindings). It refuses before anything at all is written, and before anything is sent: a backup's Paykit layer is checked before the Dispatch client's restore starts. Nothing was written, so keep the installation and open it as before; if the installation is itself of another version, its load says so. If recovery is what is needed, use a backup this version made, into a separate empty store if the existing store can't be opened. Discarding an installation that still opens can lose payment journal entries and proofs held only on this device (Paykit spec 7.2). The wallet bindings don't tell which side a restore refused, so on a refused restore a host tries loading the existing store first.

A store failure while the restore reads the installation comes as that store failure (a `Storage` failure in the wallet bindings), and the same restore may be retried. Neither answer tells state of another version from damaged state.

### Resuming an Allowance after a restore or a provider loss

A restored app that executes an Allowance pays nothing automatically under it until it can account for every attempt since the backup. Where the payment method keeps a complete history that survives the restore, the restored state holds no earlier resume confirmation, and the ledger's continuation since the backup can be verified, that history answers and nothing is asked. Otherwise the user confirms a resume, with a complete history too (Paykit spec 8.3, Resuming on confirmation). The Allowance's view shows `resume_needed` from local state, and a payment under it is refused with `HeldForUserReason::AllowanceNotResumedAfterRestore`.

Call `allowance_resume(record)`. It reads the own `identity.json`, the Allowance record and its ledger afresh. It writes only what any read of the Allowance writes: it clears this installation's ledger preparations found refused or never sent, raises the rollback alarm on a rollback it sees, and ends a resume confirmed since the restore that it finds behind the ledger, so the Allowance's view shows `resume_needed` again. Beside a complete history with no resume confirmed since the restore, it first checks Resuming the same executor: that check is an ordinary recording read of the ledger, which can change the stored executor checkpoint and keep the payments it sees made. The read of the checkpoint a confirmation would keep, which follows, keeps only that an obligation is settled, where it reads its claim so. Where the offer would also confirm the Allowance, it refuses as `confirm_allowance_executor` refuses from local state, before anything is offered: `Refusal::RecoveryNeeded(PayerPassOwed)` until the first `reconcile` after the restore has run (run it, then call again), or a missing scope. It answers:

- `AllowanceResume::Offered(offer)`: show `offer.usage`, the lifetime amount and the current period of each period limit. Every attempt the ledger lists that isn't `done` is counted spent there, and once confirmed it stays spent and its obligation is never paid automatically again, even if the payment method later reports it failed: the user can still pay it by hand. Where `offer.confirms_allowance` is set, the restore wasn't clean: say also that the backup may be older than an end of the Allowance. This one confirmation covers both. Once the user confirms, pass the offer unchanged to `confirm_allowance_resume(offer, UserConfirmed)`.
- `AllowanceResume::NotOffered(reason)`: show the reason. `NotHeld` means no resume waits for the user; it rules out only the resume prompt, so read the Allowance again and, where `confirmation_needed` is set, ask the user and call `confirm_allowance_executor` with the current hold. `HistoryUnreadable` means the payment method's complete history can't be read now: try again later. `NoLastingLookups` means the payment method keeps no lasting history, so the Allowance can't pay automatically with it, restored or not: the user pays by hand. `UsageNotEstablished` beside a complete history can clear once `receive` has brought this installation the proofs of payments another installation of the App ID made, as can `Refusal::NotNow` with `RecordsNotListed`: receive, then call again; if it stays, treat it as the other reasons. For the other reasons the user ends the Allowance and authorizes a new one, or pays by hand. A recovery notice or rollback alarm is resolved in the signer first. A restored copy that last saw a claim with an attempt still open, and reads it again only after the Dispatch has deleted it (400 days after its last entry, for a claim pinned to no deadline), raises no alarm: it never learns how that attempt ended, so the attempt stays in doubt and its obligation is never paid automatically (Dispatch spec 6.3; Dispatch wire 6.8).

`confirm_allowance_resume` reads everything again, the own `identity.json` included: a Homeserver that can't be read then refuses with `Refusal::IdentityUnavailable`, nothing kept, and the host tries again. If either write changed, the hold changed, the figures differ from those shown (a period passed, or an entry left a rolling window) or a condition no longer holds, it answers `ResumeOutcome::Changed` with what stands now, and keeps nothing: show the new figures and ask again. It answers `ResumeOutcome::Resumed` once the resume is kept, together with what its read saw of this installation's own attempts: the payments it saw made, and the attempts the history listed; where the offer also confirmed the Allowance, that hold is lifted too. What refuses that second part from local state is checked before the resume is kept. It reads the service again after the resume is kept, though, and if that read fails or finds something new, it is refused and the resume stays kept. Read the Allowance's view again before offering anything. Where the Allowance is unchanged, the view shows `confirmation_needed` and no `resume_needed`, and `allowance_resume` answers `NotHeld`: follow `confirm_allowance_executor` as usual. Where an end or another change landed meanwhile, follow what the view shows, and call `confirm_allowance_executor` only where `confirmation_needed` is still set: an Allowance that ended or expired can't be lifted by a confirmation, and `allowance_resume` then answers `Inactive`, or `GrantChanged` for a grant that changed.

In the wallet bindings, `allowanceResume(record)` answers `AllowanceResume.Offered` with an `offer` (its `usage`, `confirmsAllowance` and an opaque `token`) or `AllowanceResume.NotOffered` with a `ResumeUnavailable` reason. Pass `offer.token` unchanged to `confirmAllowanceResume(token, true)` once the user confirms; it answers `ResumeOutcome.Resumed` or `ResumeOutcome.Changed` with what stands now. `AllowanceView.resumeNeeded` is the view's flag.

Every later restore asks again; attempts counted spent before stay spent. After the resume, another installation of the same App ID can still write: an attempt it makes stays reserved until it is `done`. If it moves the ledger on by more than one write before this app reads it, the payment is refused with `AllowanceNotResumedAfterRestore` again and a new resume is offered. This release offers a resume only while the Allowance record is the exact write the backup kept: any later write of it answers `GrantChanged`.

#### After a provider loss

An app that executes an Allowance keeps its own record of what it paid when the identity's provider is lost, so it can go on. The calls are the same: `resume_needed` is set, `allowance_resume` offers the figures, and `confirm_allowance_resume` takes the user's one confirmation, which covers a `missed` item or an unclean restore too (`confirms_allowance`). What differs:

- `offer.usage` counts everything this app's own state shows: the ledger it accepted last, each ledger write it prepared whose result it never learned, and each attempt in its journal. What the new provider holds only adds. An attempt still open at the loss is counted spent, for good, and the ledger lists it as paid from then on. Its request isn't shown as paid for that.
- The confirmation writes: the app's grant and that ledger, together. If the answer is lost, call `confirm_allowance_resume` again with the same offer: it answers `Resumed` once the first one is known to have applied, and nothing is written twice. One that reaches the service only later, after a minute, a period's end or the Allowance's expiry, is refused: `Changed` then has the figures to show again, or says why none are.
- `AllowanceExecutionHeld` from `allowance_resume` means that the record or its ledger can't be written over yet. Where `divergent_records` lists one of them, show it and confirm it first. Where it stays after further reads, as with an Allowance record another app of the identity brought that this one never held, the user ends the Allowance and sets up a new one.
- Automatic payment goes on for requests that come after the loss. One from before it stays with the user. So does a Billing Period of a subscription accepted before it, until the user goes on with that subscription by paying one of its periods by hand (Possible payment before a provider loss).
- Say in the prompt that a payment another copy of this app made shortly before the loss may not be in the figures. New payments stay within the limits.
- Only the payment method's own lookups answer afterwards, never the wallet's complete history: a method that keeps no lasting history gets `NoLastingLookups`.

`NotOffered` is final here with these reasons:

- `ProviderLoss`: this copy can't tell what was spent, since it was restored and not resumed before the loss, or another copy of the app was resumed after it.
- `GrantChanged`: the record holds another grant or write than the one this copy's figures are of, as when another copy was resumed after an earlier loss.
- `NoExecutorState`: this app holds no state of its own to go on from.
- `NoLastingLookups`: as above.

`resume_needed` is then false, and a payment and `resume_allowance_executor` still answer `AllowanceNotResumedAfterRestore`, which no retry clears: show the reason, and offer the user to end the Allowance and set up a new one.

An Allowance accepted before the loss but never granted here has nothing to resume. `resume_needed` is false, and a payment and `resume_allowance_executor` answer `Refusal::NotAutomatic`, which no retry clears either: the user ends it and sets up a new one, or pays by hand.

### Starting the account again after a provider loss

When the Dispatch loses an account's data for good, or shows data that contradicts what it showed before, every app of the identity stops once it reads that, so that nothing is paid twice. No wait ends that: the user has the account start again, at a new generation, in the app that signs for the identity (Dispatch spec 12.6, 12.8). In the wallet bindings:

1. After each `receive`, one that failed included, and after `load`, ask `accountLoss()`. It sends no request. It answers nothing while the Dispatch works, in an outage of any length, while the operator may still bring the data back, and in a wallet another copy took over from. Otherwise it answers an `AccountLoss`. In a wallet the user removed from the identity it fails with `app_removed`, as `receive` does.
2. While it answers a loss, offer the start: in a pop-up the user can close, and in the app's settings. Remove both once it answers nothing. Meanwhile fund no swap. The device that funded an open one claims or refunds it as while the Dispatch can't be reached, and goes on raising the fee of a claim or refund already sent (swap spec 6, 9.2).
3. When the user taps it, call `WalletHost.startAccountAgain(identitySecret, signerId, dispatchOrigin, loss)`, with the signer ID saved in the wallet's backup, the Dispatch address the app sets identities up at and the `AccountLoss` as it came. The tap is the confirmation: ask nothing more, and never call it without one.
4. Save the `signerId` it returns, and show its `cutOff` and `recordsReplaced`, as after a restore of the signer ("Replacing the signer").
5. Call `receive`, and `finishReconciliation` after each one, as always; in a wallet that runs `swap`, `finishSwapReconciliation` too, until it answers `Done`. Then ask `accountLoss()` again.

It works from whatever the device holds, a new phone with only the wallet's backup and the identity key included, and where the public `identity.json` or the signer's backup is missing. On a new phone with the wallet's backup, restore the wallet first, so that `accountLoss()` can answer.

**A Dispatch that lost all it knew of the account.** It gives no notice then: it says that it doesn't hold the account, and `accountLoss()` answers nothing, so there is no pop-up. While the wallet's calls answer `dispatch_not_found`, show the same entry in the settings. Its tap makes the same call with no `loss`.

**When this device's signer can't go on.** The signer compares the identity's files by itself, so it can stop where the wallet doesn't, and `accountLoss()` then answers nothing. `approveOwnEnrollment`, `restoreOwnSigner`, `takeOverSigning`, `startAccountAgain` with no `loss` and the calls for the identity's other apps then answer with `Recovery` and the code `stopped`. They change nothing then, but for `revokeApp`: it can answer so after the Dispatch took the removal, so look the app up in `apps` and revoke its Homeserver grants as "Other apps of the identity" says. While they answer so, offer one action, "Set up again", in a pop-up the user can close and in the settings:

1. On the tap, call `WalletHost.surveyAccountStart(identitySecret, signerId, dispatchOrigin)`, with the arguments `startAccountAgain` takes. It reads only. Its `cutOff` names the apps that would have to connect again, as things stand at that moment.
2. Show those apps and what the start costs, and let the user confirm. The account starts anew also where the Dispatch still serves it: messages and records it held that the apps hadn't fetched yet stay behind and are asked for again, a payment still open or in doubt needs a look from the user, and each Allowance and subscription from before needs one approval.
3. Call `startAccountAgain` with the `loss` the survey answered, unchanged. Then go on as in steps 4 and 5 above, and make the refused call again, but `approve` only on a new yes of the user. The `cutOff` of this answer counts, and is what the host shows in the end: an app can be in it that the survey didn't name, when a copy changed or went missing in between.

Never offer it for an outage or for a call that was cut off: the same call made again finishes those, and they don't answer `stopped`. After a failure of the start, call it again with the same `loss`. If it answers `stopped` then, the account that was started again went back too: survey it anew and let the user confirm that one.

**The phone that signed is gone.** The user taps to manage the pubky on this device, which may hold the identity key only. That button calls `startAccountAgain` with no `signerId` and no `loss`, and asks nothing more. That call decides by itself. Where the Dispatch serves the account, it takes over signing, as `takeOverSigning` does. Where the Dispatch says that the account is gone for good, it starts the account again and signs here from then on, whichever installation signed before. Save the `signerId` it returns. The wallet then enrolls here as on a first use. A phone that comes back no longer signs: with its saved `signerId`, `startAccountAgain` returns `NotSigner` there. Its wallet goes on as an app of the identity, unless `cutOff` named it here because the signer's backup was missing: then it enrolls again. Never call it with no `signerId` for anything but this button: it takes signing from the installation that has it. If the button's call answers `stopped`, offer "Set up again" as above: call `surveyAccountStart` with no `signerId` too, and pass the `loss` it answers with the same missing ID.

With no `loss`, the call asks the identity's Dispatch, and starts the account again only on a signed answer that the account is gone for good, or that shows an earlier version of it than a Dispatch had confirmed. That is an older version than `identity.json` on the Homeserver, which is written only after the delivery. A later version in the signer's backup, another `identity.json` of the same version and an alarm of this device's signer start nothing: where the signer can't go on over them, the call answers `stopped`. So it does where the Dispatch refused a start this device made for good and took a later one from another. In an outage, on an answer no one signed, or while the operator may still bring the data back, it starts nothing. An identity whose first set-up stopped half way has lost nothing: the call finishes that set-up. Where the Dispatch serves the account, it only signs here, as the calls in "Replacing the signer" do. That is so too where the operator had the data back after a start that was cut off: the account goes on with its messages and records, and no other start is made. The address the host gives counts only where nothing else names the identity's Dispatch: not `identity.json`, the signer's backup or this device's records.

**A start that was cut off.** Once this device's signer began a start, it does nothing else until that start is finished: the calls for the identity's other apps answer `Recovery` with the code `account_start_unfinished`. The user confirmed the start already, so ask nothing: call `startAccountAgain` with the saved `signerId` and no `loss`, which finishes it, and then make the refused call again. With no `signerId` saved, make no call by itself: `startAccountAgain` without one may take signing over from another installation, so leave it to the button under "The phone that signed is gone". Only `approve` is never made again by itself: its yes counts for one hour, and finishing the start can take longer. Review the link again, and ask the user again. If the start fails again, handle its answer as below.

An app that doesn't hold the identity key can't make the call. While `accountLoss()` answers a loss there, show a status that points the user to the app that signs for the identity.

Its answers, beside those of the calls in "Replacing the signer":

- `RetryLater`, or `OutcomeUnknown`: show that it didn't work yet, with a button to try again. The same call finishes what it began. It doesn't start the account twice. Where every copy of `identity.json` is older than the loss, each call gets one generation further, until one is past it. Where an account that was started again is lost too, the call waits as long as the operator may still bring that one back.
- `Recovery` with the code `dispatch_recovery_required`, only with no `loss`: the operator may still bring the data back, and nothing changed. Show it as a failure, and let the user try again.
- `Recovery` with the code `stopped`, with no `loss` or with one that a start since has ended: nothing changed. Where no copy of `identity.json` is left and the Dispatch doesn't know the identity, `approveOwnEnrollment` sets the identity up, as on a first use. Otherwise this device's signer can't go on: offer "Set up again", as above.
- `NotSigner`: another app signs for the identity, such as Pubky Ring. Nothing changed. Point the user to that app, which offers the same start, and leave out the button here.

Where no copy of `identity.json` is left anywhere, not on the Homeserver, in the signer's backup or on the device, the identity key alone starts the account that the Dispatch says is lost. The new one then lists no app, and `cutOff` can't name them: the wallet itself enrolls again, as on a first use, and so does every other app.

A wallet that enrolls again, here or because `cutOff` names it, may be the only one that holds its open swaps. Keep its old store until every swap in its `swapRecords()` is final, and treat those swaps as "After the signer removed this app" says for a provider loss. Where the old store is gone, `swapRequestList` to the providers the wallet used finds them (swap spec 6, 9.3).

Money, contacts and history stay. What changes for the user:

- A payment from before the loss is made only by hand, after a warning, as the next section says. For a subscription, the first such payment confirms it, and its later periods go on as before.
- A new request gets the same warning until about 40 minutes after the start, or after the wallet enrolled, if that was later, since an app that hadn't stopped yet may have paid it at the lost account. A later one is paid as ever.
- An Allowance from before the loss pays nothing until the user resumes it once, in the app that pays under it (After a provider loss, above). One that offers no resume is ended and set up anew.
- After the start, an open swap from before the loss goes on under swap spec 6 and 9.3: the user confirms a new claim or refund first. One that wasn't funded yet never is.

Recommended wording, for the host to adapt:

- The pop-up, and the entry in the settings: "Your payment service lost your account's data. Your money, contacts and history are safe. Start your account again to go on paying and being paid." Buttons: "Start again", "Later". For `DataContradicts`, the first sentence can be "Your payment service shows wrong data for your account, so payments are paused."
- "Set up again", where this device's signer can't go on: "This device and your payment service don't agree about your account. Set your account up again to go on. Your money, contacts and history are safe. Check payments that are still open, and approve automatic payments and subscriptions once more." Where `cutOff` names apps: "Connect these apps again afterwards:" and their names. Buttons: "Set up again", "Later".
- While it runs: "Starting your account again..."
- Afterwards: "Your account works again. Automatic payments are off until you resume them."
- On a payment from before the loss: "This may already be paid, or cancelled since. Check before you pay it again." Buttons: "Pay anyway", "Cancel". The next section has the text for a period of a subscription.
- On `NotSigner`: "Another app manages your account, such as Pubky Ring. Open it to start your account again."
- On a failure: "This didn't work yet. Nothing is lost. Try again."

A Rust host does the same with the Dispatch's signer: `Signer::survey_provider_loss_with_key`, then `Signer::declare_provider_loss_with_key`. Choose the store, close the signer and get the user's confirmation as the Dispatch signer host guide's [Provider loss with the identity key](https://github.com/pubky/pubky-dispatch/blob/1ef2e97be878133c892bf40727bcf1e5d2213a56/docs/signer-host-guide.md#provider-loss-with-the-identity-key) says.

### Possible payment before a provider loss

After the identity's provider is lost, a one-time request that was payable before the loss may have been paid by another own app at the old provider, or cancelled by the payee in a message that was lost. So may any Billing Period of a subscription from before the loss, one that hasn't started included, since it can be paid early. An empty claim at the new provider doesn't show it wasn't.

- A payment by hand of such a request or period is refused `Refusal::MayBePaid`, its doubt showing the loss (`before_loss`). When the user tries to pay, show the `may_be_paid` warning: it may already be paid, or cancelled by the payee. Only on the user's consent, pass that same doubt back (`PayOptions::with_may_be_paid_confirmed`) for one attempt. For a one-time request that consent records nothing and lifts nothing else; an attempt that fails leaves the doubt as it was. Confirming to pay a period early isn't that consent.
- For a period of a subscription, use one text, whichever period it is: "This payment may already have been made, or the subscription cancelled since. Later payments may also have been made in advance. If you pay, the subscription goes on as before." The first payment made over it is the user's confirmation of the subscription: ask nothing else, before or after. From then on the periods that start after the loss's window (`uncertain_until_ms`, 35 minutes after the loss was declared) are ordinary ones in this wallet: no warning, and automatic payments go on. A period that started before the window's end shows the warning each time and is never paid automatically. The text must name later payments: one made in advance before the loss, by an installation that never brought its records, is paid again when it is due.
- Another wallet of the user's asks once for itself, and a newer loss asks again. A cancellation from the payee that arrives later ends the subscription as usual.
- Don't ask the user to say whether the request was paid before the loss. `confirm_not_paid_before_loss` records the user's statement, through this wallet, that a one-time request was not paid before that loss; it does nothing for a Billing Period. Before calling it, account for what Paykit can't see: every original app of the identity, through a verified report or a signed removal (`recovery_members`, which needs the recovery scope, lists the original and removed apps and the reports it could verify; an original can have neither), and every funding account and submission that could have paid it. A report from one installation, an empty claim at the new provider, or a reminder from the payee is not that accounting.
- A payment this wallet handed to its payment method before the loss stays `PayOutcome::Uncertain` when the method can't tell its outcome, and the request isn't paid again while it does. The user closes it with `resolve_attempt` (`resolve_confirmed_attempt` in the bindings, with the attempt of the `payments` entry). When the new provider doesn't have the payment's claim, that call is refused `NotNow` (`read_again`) until the loss's window is over (`uncertain_until_ms`), since another wallet of the user's may still bring the claim: call `receive`, then try again after it. A payment made offline and not recorded yet has no claim, and doesn't wait. Closing it as paid is also refused `NotNow` while another wallet of the user's has a payment of the same request open, such as one started after the loss: try again once that one has ended. A second payment this wallet started itself doesn't hold it: if that one still waits for its handoff, it then pays nothing. Once the payment is closed as failed, the request can be paid again, by hand and over the doubt of the loss as above.
- Nothing else the user states or confirms releases an automatic payment, or a repeat of an earlier payment on resume. A subscription paid under an Allowance also waits for that Allowance after the loss ("Request and Allowance status").

After the loss, each wallet holding `paykit_pay` that followed it rewrites the identity's block floor at its next receive while the floor is below its loss bound, the end of the loss's window plus the 5-minute clock tolerance, or below a higher floor it saw before the loss, whoever wrote it. Once one wallet has, another writes nothing if the floor already reaches both its own loss bound and the highest floor it saw before the loss; otherwise it rewrites the floor up to them. No one acts. A one-time request created before that floor plus the 5-minute clock tolerance is paid only by hand; one created later may be paid automatically again, under the same checks as any automatic payment, an Allowance's included. Until the floor is rewritten, an automatic payment of a one-time request answers `NotNow` (`read_again`): call `receive`, then try again. A wallet added after the loss can't tell when the loss was declared: it keeps, in its backup too, the service time of the first answer it verified, plus 35 minutes, as the end of the loss's window. A request or subscription from before that time is in doubt there as above, whatever floor it reads; until it has that time, every payment is in doubt. It never rewrites the floor for that loss. A wallet keeps one such time, the latest of its join-time one and those of the losses it follows, and never moves it earlier.

### Records shown divergent

A shared record the Dispatch shows divergent pauses the payments, credits and ordinary writes that depend on it; a cancellation or a rejection can still be written. `divergent_records` lists them: show each, and pass each observation the user confirms to `confirm_divergent`. While `writes_waiting` is set, keep calling `receive`. For a credit, confirm the observation the credit's own refusal returns. Automatic payment waits until the record is no longer divergent. A pending Allowance proposal shown divergent is left out of `allowances`, holds back no other proposal, and shows there again once the user confirms it. It isn't accepted while it is divergent: the user rejects or withdraws it, and either side can propose again. A divergent block floor isn't listed: a wallet holding `paykit_pay` rewrites it at its next receive, and a one-time request created before the rewritten floor is paid only by hand.

### Replacing the signer

The wallet that holds the identity key can restore the signer on a new installation with `Signer::restore_new`, on the user's confirmation, from the identity key in the new installation's keyring and the signer's encrypted backup on the Homeserver; exporting the key and importing it there are the wallet's. That call takes the role from whichever installation signs: a Rust host makes it only when the user asked to sign from the new installation, never by itself at sign-in. To restore the same signer, a Rust host calls `Signer::restore_own` with the signer ID saved in the wallet's backup. Only call `Signer::take_over_signing` when the user starts the take-over, as [Backup and restore](https://github.com/pubky/pubky-dispatch/blob/1ef2e97be878133c892bf40727bcf1e5d2213a56/docs/signer-host-guide.md#213-backup-and-restore) in the Dispatch signer host guide says. Once the old installation sees its successor, `Signer::status` reports `ManagedBy` with the new installation: show which installation signs now, and stop offering signer actions on the old one.

In the Kotlin and Swift bindings, a wallet carries on as the signer by itself only while the identity's signer is still the one it had: after `approveOwnEnrollment`, or a call for the identity's other apps, returns `SignerRestoreRequired`, call `restoreOwnSigner` with the signer ID saved in the wallet's backup, then make the refused call again, once. The app makes this call by itself and asks the user nothing, since it never takes signing from another installation: where the identity's signer is neither the one with that ID nor this installation, it answers `NotSigner` and changes nothing. A wallet with no saved ID has no automatic call: only `takeOverSigning`, which the user starts. Show progress for a few seconds, then let the user go on: the call goes on without them.

It restores from the signer's backup on the Homeserver, and with the identity key alone where that backup is missing, damaged or old. It replaces records on this device that no longer read or verify. Each restore over records that are missing, damaged or behind gives this installation a new signer ID. So of two copies of one installation, such as an old phone beside the one it was copied to, only the one restored last signs.

After a failed restore, keep the saved ID and make the same call again. The signer can have its new ID by then: a host that uses the Dispatch's signer itself reads `Signer::install_id`, `installId()` in that signer's own bindings, after a failed restore too, and saves it.

`NotSigner` means that another installation signs, such as Pubky Ring after the user moved signing there. Show as a status that another installation manages the identity, with `takeOverSigning` as something the user may start, never as a question that pops up and never automatically (Dispatch spec 4.3). For a phone that is gone, the one button of "Starting the account again after a provider loss" does this too, and also goes on where the account is lost. A take-over the user started that stopped part way is finished by the next call, an automatic one included.

Both calls return a `LocalSigner`:

- `signerId`: save it in the wallet's backup as soon as the call returns, also when it is unchanged.
- `cutOff`: the App IDs of the apps that were disconnected, because no copy of their newest certificate was found, or the copies disagree about it. Each has to connect again, this wallet's own app too if it is among them. Usually it is empty. Show it as a status in the list of apps, at once: no later call names these apps again.
- `recordsReplaced`: this device's signer records no longer read or verified and were replaced, by this call or by an earlier one that failed; a later answer can say it once more. An app's removal or approval that wasn't finished may be lost with them. Show that as a status in the same list, never as a question.

What the errors of the two calls mean:

- `RetryLater` with the code `homeserver`: the Homeserver couldn't be read or written. Try again later.
- `RetryLater` with the code `dispatch_unavailable`: the service gave no usable answer about the account, its answers changed while they were read, or an earlier step of the signer isn't finished, such as a first enrollment, which `approveOwnEnrollment` goes on with. Try again later. The signer can't tell a service that fails for now from one that no longer serves the account, so this can also last.
- `OutcomeUnknown`: a request went out and no usable answer came back, so the service may have taken it. Make the same call again, with the saved ID: it goes on from what the service holds.
- `Recovery` with the code `dispatch_recovery_required`: the service lost the account's data. Neither call helps while it says so. The account starts again as "Starting the account again after a provider loss" says: once `accountLoss()` answers a loss, or with the button for a phone that is gone, which makes that call from the start.
- `UpdateRequired`: a newer version of the signer, in this app or another one, wrote what this version would build on. Nothing it wrote was changed. Tell the user to update the app; the updated one makes the same call. `approveOwnEnrollment` and the calls for the identity's other apps answer it too, also where this device's own signer records are a newer version's. From `revokeApp` it can come once the Dispatch has stopped serving the app: `apps` shows whether it has.
- `Recovery` with the code `stopped`: trying again doesn't help. One cause is an alarm of this device's signer, which "Set up again" ends ("Starting the account again after a provider loss", "When this device's signer can't go on"). Another is that neither the Homeserver nor this device has a copy of the `identity.json` that the identity signed: such an identity needs `approveOwnEnrollment`, which sets it up, also over records of an earlier set-up here that no longer read. That call stops the same way at a signer's file on the Homeserver that doesn't read, since it can be another installation's: it goes on once the user, sure that no other installation signs, had `identity.json` and the signer backup removed there. A third is that the service holds an older version than the one seen elsewhere, and building on it may undo what came after: "Set up again" goes on there too. Show that signing can't be restored here now, keep the saved ID, and let the user go on: an app enrolled here goes on working.

Don't go round between the two calls. Where `approveOwnEnrollment` answers `SignerRestoreRequired` again after that `stopped`, this device's signer records don't read and show more than a first set-up, or are another identity's, and with no signed copy to go on from neither call writes over them. The wallet then goes on by itself, once, as a new installation does: it enrolls with a `WalletHost` and a `WalletEnrollment` on another, empty `WalletStore`, and restores there where it is asked to. It keeps the earlier store and asks the user nothing. Where that ends the same way, signing can't be restored here now. The same goes for a `dispatch_unavailable` that stays, where no app of the identity was ever enrolled on this device.

### After the signer removed this app

The user can remove an app of their identity at any time in the app that signs for it, such as Pubky Ring. Only `Refusal::AppRemoved`, the code `app_removed`, says that this happened to this wallet: the identity's newest `identity.json`, verified, no longer lists it (Dispatch spec 12.2). `receive` returns it from the first call that reads the published removal, and from then on every call that needs the approval returns it before it does anything, also after a restart and with no network. The binding calls that return a `PaymentResult`, such as `payRequest`, always give it as that result's `Error` decision and never throw it. The call that finds the removal goes no further, and what it finished before that stands: a payment that `resumePayments` settled first is still in `paymentOutcomes()`. It is final: this app never becomes current again. The user can still sign out: `leaveDispatch` answers as for any wallet.

The wallet reads that document through the host's Homeserver reader. A signer app that removes an app usually revokes the app's Homeserver session too. When the session is refused for a path under `/pub/`, read it publicly, also for the user's own identity. A reader that fails there hides the removal, and `receive` keeps returning `dispatch_not_current`.

Nothing else is a sign of a removal: not `dispatch_not_current`, `gone`, a report with `stopped` set or `AppEvent::Removed`. A Dispatch that lost its data gives them too, and so does one that took a removal the signer app hasn't published yet. Delete nothing then, and tell the user of no removal. Show that payments are paused and keep calling `receive`: it returns `app_removed` once the removal is published. If the signer app was interrupted, it finishes the removal the next time it resumes its work. If the Dispatch lost the identity's data, follow the recovery steps.

On `app_removed`:

1. **Tell the user once.** Show it as the wallet's state, such as "Bitkit was disconnected in Ring", with one action, "Connect again". Stop the automatic calls of this wallet: `feedWait`, `receive`, `resumePayments` and `reconcile`.
2. **Keep the wallet's store.** The calls that only read it still work, such as `payments()`, `paymentOutcomes()` and `messageDelivery`. So does `backup()`: after a restart, the first one reads the Dispatch once. Take from them what the host still shows, such as payment outcomes it hasn't shown yet. A message that is still `Queued` never goes out from this wallet: show it as not sent, except the proof of a payment, which the new wallet replaces (step 4). One that is still `Kept` never goes out again either, but may have arrived before the removal: show that its delivery is unknown.
3. **Connect again as a new app.** Save a new random enrollment reference and have the user approve it in the signer app, as at the first enrollment. It makes new keys and a new App ID. Never open the earlier reference for this: it opens the removed app again. The new app starts with no public endpoints, shared Private Payment Lists or push registration: set them up as for a new wallet.
4. **Read before offering a payment.** In the new wallet call `receive` until its report has no `records_unlisted`. Only then show a request as unpaid: before that, the wallet may not have read the payments of the removed app. A request the removed app paid shows `Paid`, and paying it is refused `already_paid`. The payee may not have the proof of such a payment, for example because the app was removed before sending it. Another current app of the user, such as the new wallet, then sends a new one by itself in `receive`, within 30 days of the first proof (Paykit spec 7.3). The host does nothing for it and shows nothing. It never pays again, and the payee counts the payment once. An Allowance the removed app executed pays nothing automatically in the new wallet either ("When the user signs out"). Then call `reconcile` once in the background. It reads what the Dispatch knows of every payment, which the records don't tell for one the removed app left open. No screen has to wait for it: a payment always reads that for its own request first.

A payment that was still open at the removal shows `MayBePaid` in the new wallet once `reconcile` or a try to pay it has read it, also after a restart, and paying it is refused `may_be_paid_reconcile`. Show that it may already be paid and ask nothing: the wallet never pays it again by itself. Only if the user opens it and chooses to pay it by hand, show once the warning that it may already be paid. On the user's yes, call `resolveConfirmedAttempt` with `Unknown` for the attempt `reconcile` listed, pay, and pass the `may_be_paid` refusal this returns back in `confirmedRefusals`, with no second question. The payment is refused `already_paid` if the payment method knows the earlier one was paid.

In a wallet that swaps, take the open swaps from `swapRecords()`, which still answers, and stop what would start one. Keep bumping a claim or refund already broadcast, which needs only the chain. Start neither from the removed wallet: it can no longer record a claim, and it may not learn that the provider already paid a submarine swap's invoice. The new wallet, which reads the same records, claims a reverse swap before its timeout, and refunds a submarine swap that was never paid after it. Say so when offering "Connect again" with a swap open. If no claim of a reverse swap was ever broadcast, its Lightning payment fails back; once one was, the provider can keep that payment and refund itself after the timeout, so the claim has to confirm. A submarine refund has no deadline (`specs/swap/spec.md` Section 9.2).

After a provider loss, the removed wallet's store can hold the only copy of a swap. Keep that store until every swap in it is final. The removed wallet starts no claim and no refund, so the money in such a swap waits for the new wallet, which needs its record first (`specs/swap/spec.md` Section 9.2). Rebuild it as soon as the new wallet has read its records: a reverse swap has to be claimed before its timeout.

Take each record from the old store's `swapRecords()`, and compare it with what the new wallet's `swapReadRecord` answers. Write it there with `swapWriteRecord`, with no `read`, changed as below, where the new wallet:

- has no record of the swap;
- has one with no contract, while the old store's holds the contract;
- has one that lacks what the old store's holds of these: a txid in `observed`, the `preimage`, the Paykit attempt in `paykit` (a record rebuilt from the provider's list has none), `unfunded` or `failed_back`;
- has one that isn't `disputed`, while the old store reads its own as `divergent` or `disputed`.

The write adds what the new wallet's record lacks and keeps what it holds. Change the old store's record first:

- **It holds a contract**, so money may be locked: set `recovered` to `true`; the call refuses it otherwise. Keep everything else, `funding_started`, `observed` and the Paykit attempt above all. The new wallet then goes on with the swap as with any it reads: it claims a reverse swap before its timeout, and refunds a submarine swap that was never paid after it. The payment stays `Pending` until the chain, the preimage or the user shows its end, unless the record already says that nothing was funded.
- **It holds no contract:** set `disputed` to `true`. Otherwise it would read as a swap nobody funded, and its payment as failed once the quote expires, so the bindings set it too where the new wallet has no record. Another device may have held a contract, so ask the provider with `swapRequestStatus`, and if one comes, write it with `recovered: true`. Only a record that holds a refusal which verifies as the provider's shows its end: write that one unchanged.
- **The old store reads it as `divergent`, or it is `disputed` already:** set `disputed` to `true` as well, with or without a contract, and whatever refusal it holds.
- **It is compacted:** it is final. Write it unchanged, also where it reads as `divergent`: a late lockup is refunded or claimed from it. Do so also where the new wallet's `swapReadRecord` answers one that isn't compacted and is `uploaded`, `recovered`, `disputed` or `uploadCurrent`: the compacted copy replaces it.

On a record written with `recovered` or `disputed`, the bindings set `uploaded` and drop `final_at` and a mark that the swap pays no Paykit request, since neither can be relied on after the loss. Show a swap as open until its record is written. If a write fails, keep the old store and try again: without the record, nobody claims or refunds the swap.

The payee may never get a proof of a payment that was open at the removal. A payee whose payment method watches a single-use endpoint still sees that payment by itself.

## Notices and errors

Read `notices` by their stable identities. Acknowledge each through its matching SDK API
after recording or showing it.

Notices through a restore. The identity notice `FloorRaiseWaiting` isn't restored:
the restored wallet tells it again while the raise stays unwritten, at a later receive. A restore onto a fresh store brings back the
backup's notices. A restore in place, over the installation that kept running after the
backup, keeps, kind by kind:
- `PaidAfterFailed`, `HeldWithoutPay` and the Allowance notices
  (`AllowancePlacementExpired`, `AllowanceAcceptanceBeforeLoss`,
  `AllowanceWithdrawalConfirmed`): the installation's where it holds one, else the
  backup's, so one raised after the backup isn't lost;
- the settlement notices, `PossiblyDelivered`, `ListDeliveryUnknown` and
  `DroppedMessagesLost`: both sides', merged;
- `MessageGivenUp` and `BlockedMessagesLost`: the backup's, except that a held stop the
  installation told keeps its notice. One raised after the backup is lost.

A notice the host acknowledged after the backup, which acknowledging deleted, can be
listed again after the restore: the same occurrence comes back with the same `id` and
`raised_at_ms`, and the host may skip one it recorded acknowledging with both.
`NoticeKind::PublicEndpointChangeNotPublished` can be told again for the same change, with the
same `id`, and a restore keeps each one either store holds. A notice
raised again is a new occurrence with the same `id` and a later `raised_at_ms`, such as a
`HeldWithoutPay` whose hold started again, or an identity notice told again while its
hold stands: show it as the table below says. Handle Dispatch
duty events from `ReceiveSummary::report`. Call `receive` on startup, after a
feed wake, and after another call that can have read the feed, before the app ends
([Receive events the host acts on](#receive-events-the-host-acts-on)). It returns
one bounded report. Use `more` to decide when to read another
page. `ReceiveSummary::report.more` says the read stopped on one of its per-call
budgets, such as its feed pages or the kept batches it sends again, or for a call that waited,
with more to do now. Nothing it left is lost or reordered: the next read goes on from there. Handle
each summary's events first; then, while `report.more` is set and `report.stopped`
is not, call `receive(None)` again without waiting. If `stopped` is set, inspect the
reported event: reading again does nothing until it is dealt with. The loop ends at
the first summary with `more` unset or `stopped` set; a host that caps its rounds
reads the rest at its next wake.

After days away a read handles many messages, and the wallet serves one call at a time. A Rust
host whose user may act meanwhile keeps one `WaitingCalls` beside the wallet, takes `add()` for
each call that has to wait, drops the `WaitingCall` it returns once that call has the wallet,
and reads with `Paykit::receive_until_called`. While a call waits, that read ends after the
message in hand and says `more`: run the calls that wait, then read on at once. The same goes
between two contacts whose Private Payment Lists the read publishes, answers or renews at its
end: the other lists stay owed, and the next read goes on with them, so a contact whose list
fails keeps no other from its turn. Don't count the read itself. The Kotlin and Swift wallets
do this by themselves in `receive`.

If
`records_unlisted` says the listing has more to read, call `receive(None)` again. The wallet can still be listing
collections after the Dispatch has finished its feed read. An explicit `reconcile`
can also run its own listing. Follow the action named in its
`NotNow` result to resume that scan. A `receive` whose Kotlin wait the
host cancels runs to its end, but its report is lost, and later reports don't
repeat its duties. A cancelled Swift task still gets its report. Acknowledging a later duty would confirm them unseen. So after a
receive that failed or whose report was lost, read and retain committed duties from
`wallet.unacknowledged_events()` before the next acknowledgement, and show them.
Wait for a later successful `receive` so the SDK can process its duties, then
acknowledge with `Paykit::acknowledge_events` up to the last duty among those
you listed before that `receive` and those in its report. Do so also when that
report has no duty: the listed ones come back at every start until they are
acknowledged. A duty first listed after that `receive` began waits for the next one.
One duty waits longer: an `AppEvent::StoredEntryDropped` for
`WaitingReason::Admission` that is still unacknowledged after that `receive` isn't
counted yet, because the 64 losses of dropped messages the app keeps are full.
Acknowledge only up to the duty before it. Then acknowledge the `DroppedMessagesLost`
notices and call `receive` again before that duty: once it is acknowledged, the message
is never counted. The SDK acknowledges each duty it takes by itself, so a duty left to the host
never holds back one the SDK took. Show the host's duties, and acknowledge each
once the user has seen it. Two are only logged, with their counts, and
acknowledged, since the user can't answer them: `AppEvent::ListsUnverified` after
a restore or a provider loss (kept peers or reply grants not verified yet, or
lists the backup left out) and `AppEvent::ListsDiffer` (Dispatch spec 12.5, 12.6).
Use the app-wide `App::ack_events` only after the
other responsible protocols have handled their duties too.

The wallet deletes no activity record and no Private Payment List (Paykit spec 6). It
writes one that is deleted again only for a request that comes again, a newer list,
what its user does by hand, or a proof or receipt that comes late (Paykit spec 6.1). A
payee's wallet also keeps its own copy of each receipt it issued or verified:
`Paykit::retained_payee_receipts` lists them for the payment history. A payer's
wallet lists the receipts it received with `Paykit::receipts(ReceiptsOf::All)`
(`receipts` in the bindings), those of payments without a request included. They are
read from the identity's records, so another of its wallets lists them too, and they
stay once `payments` no longer shows the payment. As the other lists, it has a
`complete`, a `left_out` and a `not_loaded` beside its `entries`.
Both list the receipts of records that moved to the user's Homeserver too
([Records of finished payments](#records-of-finished-payments)).
For a one-time request, continue calling `receive(None)` after a restart or
backup restore, so the next scheduled poll can report the new cursor to the
service.

| Case | What to show or do |
|---|---|
| `NoticeKind::PaidAfterFailed` | Show that a verified receipt arrived for an attempt previously shown as failed. |
| `NoticeKind::HeldWithoutPay` | Show that the open attempt needs a wallet with `paykit_pay`. |
| `NoticeKind::MessageGivenUp` | Show the message or request whose effect or delivery was given up. Acknowledgment can also retire the stored entry. A kept message (a stored entry, a reply kept before its record, one kept over a divergent record) is given up 30 days after its acceptance when its record can't take it or the Dispatch has answered its write. One whose write the client keeps to send again (on a rate limit, a full account, a stale timestamp, or an answer before the first send) is never given up while the client keeps that batch, which may still land: it waits, with any cancellation kept beside it, and lands with the batch, or is decided once the client drops it, at most about 30 days after the batch's first send (`KEPT_BATCH_ANSWER_MS`). The client reports its kept batches (`AppEvent::KeptBatchesWaiting`). A stored entry is listed by `App::parked_entries` until it is written or given up (a reply kept before its record isn't), and a request shows `RequestStatus::Unrecorded`; Paykit raises no notice of its own for a message that waits. |
| `NoticeKind::AllowancePlacementExpired` | Ordinary placement expired. The wallet still holds evidence of a possible Allowance conflict. Acknowledge the notice after showing it. The hold survives acknowledgment and restart. |
| `NoticeKind::AllowanceAcceptanceBeforeLoss` | Show that the identified acceptance cannot open a budget after the payer’s declared provider loss. The proposing wallet withdraws only its verified original pending write. An uncertain read or a later lifetime keeps that record intact. The seller ends its matching accepted Allowance when the withdrawal arrives. |
| `NoticeKind::AllowanceWithdrawalConfirmed` | The seller returned its signed end for the proposal and acceptance this wallet withdrew. The notice identifies that end. The original Allowance stays closed after acknowledgement and reopen. |
| `NoticeKind::StopNotRecorded` | The record no longer shows the user's stop. `Notice::stop` names what it was for, as the call that stops it again takes it: `StopSubject::Request` for a request the user was asked to pay (`cancel_request` or `reject_request`), `StopSubject::SentRequest` for one the user sent (`cancel_sent_request` with its `record`), `StopSubject::Allowance` for an Allowance (`end_allowance` with its `record`). Show that request or Allowance as still open, and let the user stop it again with that call. A counterparty can have several open at once, so go by the subject, never by the counterparty alone (Paykit spec 7.2). |
| `NoticeKind::RequestsNotRecorded` | A request of `counterparty` wasn't recorded: the wallet already holds as many requests not yet accepted as Paykit allows, 128 of that sender or 512 of all senders together, as `request_count` says (`RequestCount::Sender` or `RequestCount::AllSenders`). Nothing of the request was kept, and the sender gets no reply. It is told once per sender, and again only after the wallet has recorded a request of that sender since. For the count of all senders, `most_counted` names up to 8 senders holding the most counted requests: offer to block one that floods, which frees its share as soon as the block is written. Blocked senders, and the Allowees of the user's own Allowances in force, don't take from the count of all senders. A request stops counting once it is paid or the user accepts it, or 30 days after the wallet's inbox accepted it. Paying or accepting a request also frees the sender's earlier ones. Rejecting, cancelling or letting a request expire doesn't free it. The same message sent again is a duplicate and isn't recorded, except after a restore that lost the wallet's record of having taken it, when it is judged again: to be paid, the sender makes a new request once there is room (Paykit spec 8.1, "Requests not yet accepted"). Each notice is its own, by the time it was raised: acknowledging one never removes a later one. |
| `NoticeKind::PossiblyDelivered` | Reconcile the original message with its recipient using its ID and signed hash. Acknowledging the notice records that the host has seen it. It authorizes no send or replacement. |
| `NoticeKind::ListDeliveryUnknown` | For a nonempty list, show nothing. The contact's wallet asks when it needs the list. For a withdrawal, ask nothing. Keep the earlier endpoints able to receive and watch them until the refusal's `payable_until_ms`. Repeating `publish_list_to` with the same set or `withdraw_list_from` returns `Refusal::ListDeliveryUnknown` and sends nothing. A changed set still goes. Acknowledging the notice authorizes nothing. |
| `NoticeKind::BlockedMessagesLost` | Show the affected counterparty and acceptance-time range. Consult the payment method for payments that may have been among the lost messages. |
| `NoticeKind::SettlementBucketFull` | A wallet needn't ask anything. A warning from a bucket read has no payer. Explain to the shop operator that issuing a receipt without a mark can let the merchant's other wallets credit the same settlement again. The exception is a notice raised by a quota refusal of a new bucket, when `confirm_payment` fails with the Dispatch's `quota_exceeded` naming `record_keys`: the credit then waits for room, and can't be made by hand, so offer no receipt without a mark. `with_unmarked_credit_confirmed` has no effect on it. Call `confirm_payment` again once there is room. |
| `NoticeKind::SettlementMarksChanged` | Show the bucket and the own app that signed its current value. The wallet checks the current write again and restores the retained marks that fit. |
| `NoticeKind::SettlementCreditedTwice` | Show the conflicting occurrence marks. Acknowledging the notice records that the user saw it. Every retained mark continues to prevent another credit. |
| `NoticeKind::SettlementCreditedElsewhere` | Show that the settlement a record's proof names is already credited to another occurrence, so that record keeps its proof and gets no receipt. `Notice::settlement` is `SettlementSubject::CreditedElsewhere`, naming the record key and the proof's hash, and `counterparty` is the payer. The wallet may know this before its payment method checks the proof, so the notice doesn't say the proof is valid. Don't retry the credit; acknowledge the notice after showing it. |
| `NoticeKind::DuplicatePaymentProof` | Show the payee that the payer sent a proof of a second payment for a one-time request or a Billing Period whose record holds a proof already. `Notice::settlement` is `SettlementSubject::DuplicateProof`, naming the record key, and `counterparty` is the payer. The record keeps its first proof and can only be credited by that one, once. The SDK doesn't check the second proof: look in the payment method whether that payment arrived too, and settle it with the payer outside Paykit. If the record isn't credited, for example because the first payment was too small or too late, the second one may be the payment that was right; the record still can't be credited by it. Told once per record. Acknowledge the notice after showing it. |
| `NoticeKind::CreditNeedsUser` | A wallet shows the payment as received but unconfirmed without prompting. Only a shop operator should decide whether to credit the settlement or requested proof by hand. `Notice::settlement` holds the subject (`WalletNotice.settlement` in the bindings) and `counterparty` the payer whose proof first raised it; `attempt_id`, `msg_id` and `request_hash` are unset. `SettlementSubject::RequestedProof` names the payee activity record and the proof's hash, when the payment method names no settlement ID. `SettlementSubject::Tag` is a blinded settlement tag, when the method names one, and names no record. The wallet keeps one `Tag` notice per settlement and raises none for another record that presents the same settlement, even after it is acknowledged, so one notice can stand for several records: tie it to records through the `verify_payment` or `confirm_payment` calls refused with `Refusal::MaybeCredited`. The two don't match one to one: a `MaybeCredited` refusal can come with no new notice, and a call that carries the operator's confirmation can raise a notice and not be refused. Acknowledging the warning leaves the credit decision open. |
| `NoticeKind::DroppedMessagesLost` | Show the counterparty and the acceptance-time range for which the wallet stopped requesting dropped replies. Check the payment method for any payment whose outcome is still unknown. Acknowledge the notice after showing it. With 64 distinct loss windows retained, an input that would add another waits for space. |
| `NoticeKind::FloorRaiseWaiting` | Log the pending block floor raise or rewrite. The wallet writes it later, once it has the key and the Dispatch accepts the write. Until then, an unblocked sender's one-time requests wait and it is asked nothing, and while the raise of a restore that isn't clean or of a missed item waits, no one is asked to re-send. Payments by hand, Billing Periods and payments without a request go on. The wallet tries again at the next receive, and from its second unwritten try in a row after a wait of one minute, doubling to ten; the wait ends early when the floor record changes, the floor becomes readable or a new raise is owed. The notice can recur on reopen and clears when the write succeeds. |
| `NoticeKind::PublicEndpointChangeNotPublished` | A change of the wallet's public endpoints saved while the Dispatch couldn't sign it wasn't published after a restart or a restore; each held change is a notice of its own. Withdraw again each endpoint in `endpoints_withdrawn` with `remove_public_endpoint`; show `endpoints_offered`, `endpoints_changed` and the current endpoints, and make those offers and payload changes again only when the user asks; with all three lists empty, show the current endpoints. Acknowledge it; acknowledging it again is no error. |
| `PaykitError::Client` | Handle the enclosed Dispatch outcome. Preserve any kept batch and its ID. `AppError::Ahead`: the Dispatch client kept and sent nothing of the call, so `receive`, then make the call again if it is still needed. A payment call that failed this way can leave its attempt open in the journal: call `Paykit::resume_payments` after `receive` and before paying again. Until then, a payment of the same request or Billing Period is refused with `PaymentInProgress`; a payment without a request is not refused and starts a new attempt. |
| `PaykitError::Lib` | Use the rule error to distinguish invalid input from invalid network or shared data. |
| `PaykitError::Rail` | Preserve any unresolved attempt unless the method established definitive refusal. |
| `PaykitError::PublicEndpointChangePending` | Keep the previously signed offer visible with a pending change. Resolve the reported signing refusal and check the resulting publication. |
| `PaykitError::SettlementNoticeUnavailable` | Show the bucket warning from this error if the host has yet to show it. The store could not save or check the notice. Nothing was credited and the proof stays pending: call `confirm_payment` again once there is room. The service code is available through `code()`. |
| `PaykitError::Homeserver` | Retry discovery when the Homeserver is available. If the user is waiting, explain that discovery could not finish. |
| `PaykitError::Refused` | Follow the specific refusal below. |
| `PaykitError::Conflict` | Read the current state and decide again. |
| `PaykitError::MaybeSent` | The request may be recorded and may still go out. Look for its Payment Reference before showing it as not sent ("Selling with a request"). |
| `RailError::Unavailable` | Preserve the open attempt. Submission may have happened. |
| `RailError::Refused` | Use only when the method establishes that this call cannot submit a payment. |
| `RailError::InvalidSelection` | Correct the rail implementation's endpoint selection. |
| `RailOutcome::Paid` | Supply the verified payment proof. |
| `RailOutcome::Failed` | Report only a definitive failure. |
| `RailOutcome::Pending` | Leave the attempt open while its result is unknown. |
| `PublicAppFailureReason::Homeserver` | Retry reading the affected app's Homeserver record. |
| `PublicAppFailureReason::Refused` | Exclude the unusable record. Its rule failure can help diagnose the lookup. |
| `PublicAppFailureReason::Expired` | Wait for a current record from that app. A public record reaches its limit at any finite signed deadline or at the maximum age in the payee's signed identity document (90 days by default). |
| `PublicAppFailureReason::OverBound` | This app's endpoints did not fit within the lookup bounds. Use the reason when explaining an incomplete lookup. |

## Messages held at restore

A restore holds the Paykit messages it can't tell are still wanted: those the backup's outbox carried, and, at a restore in place, those only the store it replaces still owed. The receive summary's `held_messages` counts, best effort, those released and withdrawn in that receive (`withdrawn` counts carried lists too), and those still held after it. `still_held` is null when the wallet couldn't list them; then the host does nothing, and the next receive reports. Paykit decides them only after a read of its own has read the whole feed, its records are listed with nothing left owed, and their scope keys are held, with nothing stopping the wallet. Until then they stay held. A held message ends at the earlier of the client's own deadline and 30 days after its signing, less the clock tolerance, judged on the service time the reads verified. It is then given up and told, at the first receive the client can act on: a stopped wallet does nothing, delivering nothing either, until it can. A withdrawal or give-up is told as `DeliveryUnknown`, or as `MessageUndelivered` for one never tried or a re-send of a message the counterparty already accepted, in the next receive's report. For `DeliveryUnknown`, show the original as possibly delivered and reconcile it with the counterparty or the current records (Paykit spec 7.2, 9).

A stop or a proof is released with its original bytes while the record, read afresh and not paused as divergent, still holds it: a stop with no stop of the counterparty's, a proof with no receipt for its attempt. It still passes the normal delivery checks, and it adds no reply grant. While the record can't be read, waits for a key, is paused until the user confirms it, or has a counterparty's stop or receipt kept and not placed in it yet, the message stays held. An original that can't be read, or whose body doesn't parse, is withdrawn and told.

After a restore, Paykit decides the held messages of its own kinds that the restore itself holds (Paykit spec 7.2). A message the host held with `hold_message` in the backup, or at a restore in place in the store it replaces, gets no restore hold: Paykit skips it, and it stays queued under the host's hold. On a message held both ways, such as one the host held after the restore, Paykit's release lifts only the restore's hold, and its withdrawal ends the delivery and every hold with it. One exception: the first time it decides held messages after the restore, Paykit also withdraws a carried Private Payment List that the restore doesn't hold, whether the host holds it or nothing does, unless the host's choice since the restore made that exact issue the current one, and records the fresh withdrawal owed to its recipient first. A list the restore holds is withdrawn like every other held list. A host's hold of a message (`hold_message`) or of its counterparty (`hold_queued`) never stops Paykit giving up a queued message that Paykit spec 8.1 ("Messages already queued") has it give up past its 30 days, before a restore or after one: that rule checks neither hold. For the restore's own decisions, then, a host holds a counterparty (`hold_queued`), not one of Paykit's messages (`hold_message`), and releases or withdraws Paykit's messages only through Paykit. The bindings offer no hold of one message. In a wallet that runs `swap`, the bindings' `finish_swap_reconciliation` decides swap's held messages as swap spec Section 9.3 says, with no call of the host's: it withdraws each held `swap.status_request` and `swap.list_request` the swap no longer keeps open, such as one for a compacted record, and leaves the others to the next `flush`. That `flush` writes the provider's reply grant again, before it sends the request, only where a `swap.swaps` record read then shows a swap that still needs the provider, and never for a provider the user blocked. A request whose grant can't be written then waits for the next `flush`. The restore has already withdrawn each `swap.commit` made before it, held or not; one stopped before that leaves it to the next load. A swap request the wallet makes itself waits, held, until a `flush` has written that grant, so the host calls `flush` after it. A request a `flush` doesn't deliver waits, held, for the next one, which checks it again. For one made while the wallet reconciles after a restore the grant needs the same evidence, also once reconcile mode is over, or for a listing the user's choice, which the host passes as `userChose`.

| Held message | What happens and what the host shows |
| --- | --- |
| Payee or payer cancellation, or request rejection | Released while the record holds it. A cancellation of a subscription that Paykit sent again, since the payer may have missed the first, goes while the record holds that first one. When the record shows the counterparty's own stop, it is withdrawn and nothing more is needed. When the record no longer shows it and the request is still open, it is withdrawn with `StopNotRecorded`, whose `stop` names the request, and the user may stop that request again. |
| End of an accepted Allowance | Released while the Allowance record holds it, judged as an end the app made unless the user's origin is known. For a conflicted Allowance it is withdrawn with no notice: an end is never sent for one. When the record no longer shows it and the Allowance is still open, it is withdrawn with `StopNotRecorded`, whose `stop` names the Allowance's record, and the user may end that Allowance again. |
| Payment proof | Released while the payer's record holds it and no receipt for its attempt. With a receipt recorded it is withdrawn and nothing is owed. When the record holds neither, it is withdrawn and told as every withdrawal is, as `DeliveryUnknown` or, never tried, as `MessageUndelivered`: reconcile the payment with the payee. |
| One-time or recurring Payment Request | Withdrawn. Show the original first. If the payer never answered, the user may authorize a new request. |
| Period details | Withdrawn. The payee may issue new details for an open period. The payer may ask for the originals by re-send request. |
| Receipt | Withdrawn. The payer may ask for the receipt retained in the payee record by re-send request. |
| Acceptance reporting a payment | Withdrawn and told as every withdrawal is, and never signed again: the payee gets the payment's proof, which carries what it needs, and credits by it (Paykit spec 7.2). The payment finishes on its proof. |
| Subscription acceptance | Withdrawn. The user may accept again if the payer record still has no response. |
| Private Payment List request | Withdrawn. The payer asks for a list at its next need. |
| Re-send request | Released at a restore in place where the replaced store still owed it. Any other is taken out of the outbox and told nowhere: no event, no notice, and not in `held_messages`. The wallet asks the contact again itself for messages it dropped. |
| Allowance proposal | Withdrawn. Show the possibly delivered original before the user authorizes a new proposal. |
| Allowance acceptance or rejection | Withdrawn. The user may answer a still-pending proposal again. A rejected proposal can remain pending at the proposer until withdrawn or the retained rejection arrives. |
| Proposer's withdrawal | Withdrawn. The late-withdrawal duty still applies, and the user may withdraw again (Paykit spec 8.3.1). |
| Executor notice | Withdrawn. Executors read the Allowance record themselves. |
| Empty or nonempty Private Payment List | Withdrawn and told, as every withdrawal is. A fresh empty withdrawal is owed and goes once the app holds plain `paykit_request`. Until that withdrawal is reserved, the list's `ListDeliveryUnknown` notice also stands, and the list calls report `Refusal::ListDeliveryUnknown`; the receive that reserves it removes the notice as superseded, so a host may not see it. Show the previous list, reapply the user's withdrawals, then call `publish_list_to` again for each counterparty with its set. |
| Extension message | Withdrawn. The extension's owner may send again through its own call. |

## The payment method's choice of endpoints

`select_endpoints` gets every Payment Endpoint a payment may take and answers which of them the method pays (Paykit spec 7.2). Put each candidate in one of three places:

| Place | When | With nothing payable |
|---|---|---|
| In `payable`, best first | The method pays it | |
| In `undecided` | The method can't tell now and may in a moment: its node starts, or has no connection | The payment ends as one to try again, and the payee is asked for nothing |
| In neither | The method doesn't pay it: an unsupported endpoint, an invalid address, a payment method switched off, an amount it can't send, or an endpoint that can't be paid any more, such as an invoice that has expired or that another payment already paid | The payment is refused, and the payee may be asked for a newer Private Payment List |

Each candidate says where the endpoint comes from (`source`) and what the payment is for (`paid_for`), so the method can leave out an endpoint it doesn't pay for that. A Bitcoin wallet leaves out a `Public` one for a `Request` or a `BillingPeriod`: anyone may pay a public address or invoice, so the payee credits no request for it (`specs/bitcoin-payment-proofs.md`, "What a payer's app doesn't pay").

- `Request`: the Payment Request's own endpoint.
- `PeriodDetails`: from the period details of the Billing Period paid.
- `PrivatePaymentList`: from a Private Payment List the contact sent.
- `Public`: one the contact publishes for anyone, in an app record.

Leave out what can't be paid any more, also after a payment to it failed. The wallet offers a failed payment's list again ("Single-use endpoints"), so an expired invoice kept in `payable` fails at every try. Once the method takes none of that list's endpoints, the list counts as used up, and the payee is asked for a newer one.

`requested_amount` is what the payee asked for, or the user entered, in its own asset: dollars for a dollar request. It isn't what an endpoint gets. Don't refuse a Bitcoin endpoint because it is in dollars: `transfer` gets the amount computed for that endpoint.

## The payment method's proof

A method reports a payment made with its proof, a JSON object the payer's app signs into the `paykit.payment_proof` message the payee receives (Paykit wire 4.10). The wallet accepts any proof that reads as an object, because the money has already moved: refusing it would leave a paid payment open for good. Keep a proof inside the limits that message has:
- Its whole message, proof included, is at most 16 KiB, and a proof that takes it over leaves the payment paid with its outcome unwritten.
- Keep its nesting shallow, well under 100 levels. The wallet's journal holds the proof a few levels down: a proof nested close to the decoder's limit of 128 is written, then can't be read back, and the wallet's payment list fails until the entry is gone.
- Paykit decodes the proof before it signs it, so a number can lose its spelling, and a large one its value: `1.50` is signed as `1.5`, and an integer above 2^64 changes value, for example 18446744073709551617 is signed as `1.8446744073709552e19`, which is 2^64. Write any number that must survive exactly as a string, for example `{"fee":"1.50"}`.
- Give each member once: a repeated member keeps only its last value.

## The payment method's settlement ID

`settlement_id` names the settlement a proof pays, for the payee's duplicate checks. Return `None` only for a proof that names no settlement: a proof of a payment without a request is then not credited, and a requested proof skips the duplicate checks and is credited only on the user's confirmation (`Refusal::MaybeCredited`). When the method can't say now, as when its own source can't be reached, implement `Rail::settlement_answer` and return `SettlementAnswer::NotNow`; the wallet bindings read a thrown `settlementId` that way. On an endpoint whose payer the method states (`Rail::states_payer`), a proof of a payment without a request is then kept as a reply before its record, under no record yet, and asked about again after each later `receive`: filed under its record once the method names its settlement, gone with no notice once it names none, and given up with `NoticeKind::MessageGivenUp` 30 days after its acceptance. Past those 30 days it is still kept while the copy of the payee's records may lack some (`records_unlisted`), and while the client keeps a batch that would write it; it is given up once neither holds. It never fails a receive, even when the method fails on it every time, and it counts and is dropped under the bounds on kept replies as any kept reply is: its sender is asked for it again. A requested proof is credited by nothing until the method answers: `verify_payment` and `confirm_payment` return `None` meanwhile, and ask the user nothing (Paykit spec 8.4, wire 1.5). The ID is 1 to 1,024 bytes: the wallet takes an empty or longer one as `NotNow`, so a method whose own names are longer returns their hash. The ID of a known payment never changes, not with an update of the app or the method either: the wallet finds the receipts it kept by the ID the method named when it took them, so a payment that comes back under another ID reads as another payment and can be credited again (Paykit spec 13). Keep a fixed test for each kind of proof the method makes, with a known proof and the ID it must give. The payee's record keeps the ID with the receipt, shared with the identity's other apps, so what the method can say later of a credited proof neither holds nor allows another credit. When the method names none for a proof the user credits by hand, the record says so, and only an app whose method does name that settlement refuses it to another occurrence.

## The payment method's time tolerance

The method declares `payment_time_tolerance_ms` with its declaration. The payee credits a request only on evidence dated at or after the request's `created_at` less this tolerance. Choose it to cover the method's time precision (at least 1,000 ms for times in whole seconds), the skew of the clock that dates the evidence, and the method's own timestamp rules. Two hours is a conservative early tolerance for a Bitcoin block timestamp. A block timestamp ahead of real time can also put a payment made in time past a deadline, and no tolerance covers that. A Lightning method that reads its own node's settle time needs a few minutes. The tolerance never widens a deadline. The time `verify` returns decides credit, so return the time the payment's evidence dates it, never a placeholder.

## Refusals

| Case | What to show or do |
|---|---|
| `Refusal::NotFound` | Refresh the request or record view. |
| `Refusal::ScopeMissing` | Obtain the required scope from the signer. |
| `Refusal::Label` | Select a selling label the app holds. |
| `Refusal::Rejected` | Show that the request, or the Allowance, has already been rejected. It is final. |
| `Refusal::HeldAfterRestore` | Show the exact hold and possibility of cancellation. Confirm only the hold shown. |
| `Refusal::Cancelled` | Show that the request has already been cancelled. |
| `Refusal::AllowanceEnded` | Show the stop and close actions on this Allowance. It is final: a scheduler stops paying under it and does not retry. |
| `Refusal::AllowanceConflicted` | Show the conflict and close actions on this Allowance. It is final: a scheduler stops paying under it and does not retry. |
| `Refusal::AllowanceConfirmationNeeded` | Automatic payment under the named Allowance waits for the user, after a missed item, a restore until it is judged clean or the user confirms, or where the user rejected or withdrew the proposal and its acceptance applied all the same. The Allowance's `confirmation_needed` shows the same. Show the counterparty, terms and executor. In Rust, confirm with the refusal's `hold` or the displayed view's `hold`. A binding host gets only the `record` in the refusal. Read `allowance(record)` for the view to show, then pass that view's `hold` to `confirm_allowance_executor(hold, true)` once the user confirms. If that call answers `NotNow`, keep the confirmation with that `hold` and call it again later. If it answers `AllowanceConfirmationNeeded` again, a newer restore, missed item or provider loss has set another hold: show the Allowance again and ask the user again. An Allowance granted before a provider loss answers `HeldForUser` with `AllowanceNotResumedAfterRestore` instead. |
| `Refusal::AlreadyPaid` | Show the existing paid state. |
| `Refusal::BeingHandledByOtherWallet` | Show that another own wallet holds the attempt. Once that attempt is orphaned, the payment is refused `Refusal::MayBePaid` without a doubt (`may_be_paid_reconcile`) instead, and the request shows `RequestStatus::MayBePaid`. Once that attempt is reconciled as not paid, a request past its deadline is then refused `Refusal::DeadlinePassed`, after the user confirms any doubt that remains. |
| `Refusal::MayBePaid` | Show the exact doubt. Carry it back only after the user confirms it and the SDK supplied a confirmable doubt. |
| `Refusal::LossChanged` | Display the current provider-loss doubt before asking again. |
| `Refusal::DeadlinePassed` | Show the expired deadline and stop the old attempt. |
| `Refusal::Recurring` | Use subscription and Billing Period APIs for this request. |
| `Refusal::MaybeCredited` | A wallet shows the payment as received but unconfirmed and asks nothing. Only a shop operator should credit it by hand after confirming the risk of a second credit. A bucket that can't be read for now is `Refusal::DispatchUnavailable` instead. |
| `Refusal::PaymentTimeOutside` | The payment method verified the payment, but at a time the request doesn't allow: before the request less the method's declared tolerance, or past its payment deadline or its destination's or rates' validity. Nothing is credited or receipted, and nothing is recorded: the request stays `ProofReceived`, and `verify_payment` or `confirm_payment` refuses the same way again. Show the funds as received and the request as unpaid, for the user to settle with the payer. |
| `Refusal::SettlementBucketFull` | A wallet shows the payment as received but unconfirmed and asks nothing. Only a shop operator should authorize a receipt without a mark through `ReceiptDetails::with_unmarked_credit_confirmed`. |
| `Refusal::Subscribed` | Show that the recurring request is already accepted. |
| `Refusal::AlreadyAccepted` | No answer was recorded or sent. A rejection may still have set `manual_only`, where an automatic payment of the request was waiting: nothing automatic follows then. The one-time request or the Allowance proposal is accepted already, by this app or another own app: offer to cancel the request (`cancel_request`) or to end the Allowance (`end_allowance`). |
| `Refusal::NotSubscribed` | Wait until the payer accepts the recurring request. From `period_destination_preview`: what the period is paid to, or its rate, comes only after the user accepts. |
| `Refusal::ManualOnly` | Not this automatic payer's to pay. An occurrence marked to be paid by hand only: no wallet's policy and no Allowance's executor pays it; leave it for the user. From `pay_period_automatically`, a Billing Period funded under an Allowance: leave it for that Allowance's executor (`pay_period_under_allowance`). From `pay_period_under_allowance`, a Billing Period funded under no Allowance: leave it for the wallet's own policy or the user. |
| `Refusal::NotAutomatic` | Show why this payment can't be made automatically: the window or dated subscription, or, under an Allowance, a request outside its terms, a lifetime limit used up with nothing reserved that could come back, or an Allowance that expired after the payment was reserved and before its first handoff. An Allowance set up before a provider loss and never granted here gets its own reason: it can't be granted now, so the user ends it and sets up a new one. An obligation with an earlier attempt that isn't settled, and that a confirmed resume counted spent or that may be another installation's, is held from automatic payment too. After a restore or a missed item, a request that may be an old one sent again gets its own reason too, for its payment and for a recurring request's acceptance under an Allowance (`manual_only` on the request, [Restoring a backup](#restoring-a-backup)). It is final for automatic payment, except that the attempt that may be another installation's stops holding it once the executor's own payment method says that attempt failed; the user may still pay or accept by hand. |
| `Refusal::PeriodNotStarted` | Show when this Billing Period starts. If the payer chooses to pay early, call `pay_period` for that period with `PayOptions::with_early_payment_confirmed` (`earlyPaymentConfirmed` in the bindings). After a payer-provider loss, a subscription from before it may already have paid this period early: the payment is then refused `MayBePaid`, with the warning to show. |
| `Refusal::AttemptedPeriodsFull` | Wait for an existing period attempt to finish or reconcile its outcome before starting another. |
| `Refusal::Destination` | Show the failed destination check and refresh when the payee has a usable endpoint. When its text says the device clock is behind, the destination expired by the service's time: tell the user the device clock is behind. |
| `Refusal::AttemptFailed` | The attempt was recorded failed before handoff. Show its enclosed refusal. |
| `Refusal::NoDestination` | Show why no endpoint could be used, including failed public app reads if available. When its text says the device clock is behind, a destination expired by the service's time: tell the user the device clock is behind. |
| `Refusal::UnsupportedEndpoint` | Ask the user to choose a compatible endpoint or payment method. Under an Allowance, also a request whose endpoints a rate prices, each of them: an Allowance never pays at a rate, and the user can pay by hand. A request that also takes the Allowance's own asset at no rate is paid there automatically. |
| `Refusal::EndpointReused` | No dialog. The changed set offers a single-use payload again, or twice: take a new payload for each single-use endpoint and call `publish_list_to` again ("Single-use endpoints"). |
| `Refusal::NoPrivateLists` | Tell the user that this contact, or the app of theirs chosen, sends no Private Payment Lists, and waiting brings none. Offer the contact's public endpoints only as a separate choice; a request of theirs can still be paid. |
| `Refusal::WaitingForList` | Show that a newer Private Payment List was requested. A public destination is a separate user choice. After a provider loss, a list from before it pays nothing automatically and none of its single-use endpoints, so the wallet asks for a newer one; the user can still pay a reusable endpoint of it by hand (Paykit spec 6, A list from before a provider loss). For about 45 minutes after the loss was declared, or after an app added since joined, no list request goes, since the list that answered it would count as from before the loss too. It is queued meanwhile, and goes by itself with a `flush` once the wallet has read a service time past that (Paykit spec 8.4, No usable list). When `device_clock_behind` is set, a list expired by the service's time while the device clock is behind it: tell the user the device clock is behind. A list in `held_lists()` waits because its record was deleted, doesn't read, or is absent: the SDK never creates a held list's record over an absent key, since an absence can be a delete the service forgot. After a delete, or over an absent key, it can wait indefinitely; the payee's public endpoints or a request's own destination remain the way to pay. |
| `Refusal::ListDeliveryUnknown` | If `UnknownListDelivery::withdrawal()` is false, show nothing. The contact's wallet asks when needed. If true, ask nothing. The withdrawal stands. Keep the earlier endpoints able to receive and watch them until `payable_until_ms()`. |
| `Refusal::Transfer` | Show the actual transfer quote and return that exact quote only on confirmation; a quote that changed since is refused again with a new one, unless the transfer now passes the check on its own. |
| `Refusal::PricedByRate` | Obtain authorization for this exact quote from the user or their bounded policy (Scheduling a Billing Period). |
| `Refusal::IdentityUnavailable` | Refresh the required identity before retrying. |
| `Refusal::IdentityUnconfirmed` | Ask for explicit confirmation before using a public destination without Dispatch confirmation. |
| `Refusal::PaymentInProgress` | Wait for the existing attempt before rejecting the request or cancelling a one-time one. A payment under way never refuses a subscription's cancellation. |
| `Refusal::NotCurrent` | Refresh authority and reconcile the existing attempt under the current provider and certificate. |
| `Refusal::AppRemoved` | The user removed this app in the signer app. Say so once and offer to connect again, as under "After the signer removed this app". |
| `Refusal::NotNow` | Wait as its `NotNowReason` names, then call again: a later call, a read or the signer coming online clears it. |
| `Refusal::HeldForUser` | Show the counterparty, request or record its `HeldForUserReason` names: the user unblocks it, confirms the paused record or pays by hand, or it waits for the record's repair or the loss steps. It holds that one item, not the wallet. |
| `Refusal::RecoveryNeeded` | Run the wallet's recovery step its `RecoveryReason` names: `reconcile` for the payer pass owed since a restore. A missing `paykit_recovery` scope comes as `ScopeMissing`, and its key not stored yet as `NotNow` with `ScopeKeysAwaited`. |
| `Refusal::Usage` | Correct the supplied API input, such as a payment under an Allowance asked of an app that isn't its executor. |
| `Refusal::MessageTooLarge` | Shorten what the call was given, such as a request's metadata, endpoints or rates, a reason, a receipt's metadata, or the asset of a payment without a request (at most 64 bytes), and make the call again. Nothing was written or sent. |
| `Refusal::RecordHeld` | A payer record with payment history lost to deletion permanently holds that obligation. For a temporarily unreadable record, resume when it can be read or repaired. |
| `Refusal::DispatchUnavailable` | Show the own Dispatch as unavailable and keep payment actions waiting. From a payment, directly or as an `AttemptFailed` cause, it means nothing was paid, not a payment in flight: retry the payment once the Dispatch answers. If the retry is refused with `PaymentInProgress`, call `Paykit::resume_payments` and retry once the earlier attempt is resolved; the resume records it failed when the Dispatch takes that write. From `verify_payment` or `confirm_payment` it means nothing was credited: keep the order open and call again once the Dispatch answers. |
| `Refusal::Blocked` | Show that the contact is blocked and offer to unblock them. |
| `Refusal::Divergent` | Show the returned records and the exact confirmation asked for. Run receive while the record still has writes waiting. A credit refused this way is released only by confirming, with `confirm_divergent`, the records this refusal returns (`may_hold_credit`): a record confirmed as `divergent_records()` lists it doesn't count for a credit, and one still owed that confirmation may be missing from that list. Then ask for the credit again. |

## Wallet errors

The Kotlin and Swift wallets report a failed call as one of six cases, each carrying a `WalletFailure` with a stable `code`. The enrollment, restore and store failures keep their own cases (`InvalidInput`, `NotJoined`, `NotSigner`, `Storage` and the enrollment cases) and are not in this table. A `Storage` failure stops the wallet as a whole. A pay call returns it only when the method made no payment; one that paid, or may have, comes as an outcome. After one from `resumePayments`, a payment may already have been made by the method, so don't pay again: fix the store, then call `resumePayments`, which reports it.

| Case | What it means |
|---|---|
| `NeedsUser` | Show a status on the affected item unless the host handles the code silently. Ask only if the instructions below for that code and call require a user decision. The bindings accept the same `failure.refusal()` in `confirmedRefusals` only for `held_after_restore`, `blocked`, `may_be_paid`, `transfer` and `priced_by_rate`. For `period_not_started`, set `earlyPaymentConfirmed`. For `attempt_failed` with one of those causes, the corresponding refusal is `attemptedFailure()`. |
| `RetryLater` | Waiting, or a later call such as `receive`, changes it with no user action. Wait `retryAfterMs` when it is set. |
| `OutcomeUnknown` | The call may have taken effect. Reconcile before trying again. For `allowList` (`GET /allow`), the read failed and nothing changed at the Dispatch. You can repeat that read. |
| `NotSent` | No payment was made and no message went out. Fix the cause, then make the call again. An attempt's own writes may have happened: a failed attempt is stored closed, and a retry can pay the same single-use endpoint again ("Single-use endpoints"). |
| `Permanent` | Final: trying again gives the same answer. Never confirmed. |
| `Recovery` | The wallet as a whole is stopped: an alarm, a recovery notice, another copy of the app, its certificate or its authority. Stop Paykit actions and follow the recovery steps. A hold on one record is never `Recovery`. |

Two codes are provisional: `usage` and `not_automatic`. The SDK gives these refusals a text reason only, and one variant covers reasons of different cases. Until each carries a typed reason, they take the case that never retries by itself and never pays twice: `usage` comes as `NotSent` and `not_automatic` as `Permanent`. Every reason of a refusal kind comes as the same case, so a host may branch on the kind alone. Their codes stay, and the typed reasons will add codes.

`resumePayments` visits every payment the wallet keeps. Before any entry's own work, it asks the method's history about every payment this app left at the paying stage that is neither restored nor offline, which needs no Dispatch, and records one the method made with its proof. A restored or offline entry does any lookup in its own step: a restored one reads its claim first, and an offline one keeps its own order. A failure of one entry short of a wallet-wide stop leaves that entry for the next resume, reported as its outcome: `PaidOutcomeUnwritten` when the method reported it paid, `Pending` otherwise. The next entry goes on. When the failure is a wait, which may pass by itself, such as the network, the Dispatch busy or a conflict, a `NotNow` of Paykit, a method that can't tell now, or the wait for the wallet's own `identity.json`, nothing more is said, and every outcome reached is in the result; `payments()` shows the entries the wallet still keeps, as a finished one may be pruned in the same resume. A failure that is no wait, which the next resume would meet again until the user or the host acts, such as a permission the certificate lacks or a wallet that reconciles (`dispatch_client_hold`), comes as the call's error once every entry is visited, and nothing is pruned then. So does the Dispatch client's `NotNow` (`client_not_now`, `RetryLater`), whose reason may last: `receive`, then resume again; handle it by its code, and read `payments()` for the outcomes the call reached. An owed acceptance that can't be placed now stays owed for the next resume; its outcome is written already, so it reports none. A wallet-wide stop ends the call at once, wherever a step meets it, with nothing written or pruned after it: an alarm, a store failure, an app that stopped, left, is gone, is no longer current or whose certificate expired, a recovery notice the app holds or the Dispatch's answer that the account awaits a recovery, or a pause because another copy of the app took over. The work before the entries (the first read) and after them (rechecking failed attempts, the Allowance ledger, the kept batches, pruning) can fail the call with its own error too; handle it by its code. A call that returns a stop carries no outcome, so a payment it made or finished is not in its answer. `payments()` lists every payment the wallet keeps with its stage and `paidByMethod`, which tells a payment the method made, its outcome written or not, from a failed one. After a store failure, a payment may already have been made by the method: don't pay again. Fix the store, read `payments()`, then call `resumePayments`, which finishes every payment still open and reports its outcome. After the Dispatch's answer that the app is no longer current, a payment may likewise have been made already: `payments()` lists it at `RailPaid`, paid by the method with its outcome unwritten. The app writes nothing more (Paykit spec 7.3), and it must be approved again before it can report that payment or pay.

Every reason of `NotNow` is `RetryLater`, of `HeldForUser` `NeedsUser`, and of `RecoveryNeeded` `Recovery`. `attempt_failed` takes its cause's case, whatever it is: read `attemptedFailure()` for the cause. `waiting_for_list` is `NeedsUser` when the device clock is behind.

Three rules override a code's case. A failure with a `keptBatch` comes as `OutcomeUnknown`, unless its case is `Recovery`: the wallet sends that batch again by itself, and the outcome shows once it is answered. A pay that may have been sent never comes as an error, whatever stops the wallet after the method's call: it comes as `PaidUnreported` once the journal holds the method's word that it paid, and as a pending or uncertain outcome otherwise. The journal keeps the payment, and the resume after the recovery settles it. The next call that meets the stop returns it, such as `receive`.

A failure whose `dispatchRefusal` is `KeptBatchesAhead` and that has no `keptBatch` comes as `NotSent`, unless its case is `Recovery`. In Rust it is `AppError::Ahead`: a batch kept from an earlier call had to be sent again first, and that resend failed, so the Dispatch client kept and sent nothing of this call. Its `code` and `serviceCode()` are those of the failed resend, such as `transport_no_answer` or `dispatch_unavailable`, or `kept_batches_ahead` when that resend went through, a further batch is still kept, and this call was built on what was there before the resend: make it again at once then. The case governs where that code's row gives another: a `transport_no_answer` here comes as `NotSent`. Call `receive`, which sends the earlier batch again first, then make the call again if it is still needed. A payment call that failed this way can leave its attempt open in the journal: after `receive`, call `resumePayments` (`resume_payments` in Rust), which finds the attempt never reached the Dispatch and closes it, then pay again. Until then, a pay of the same request or Billing Period is refused with `payment_in_progress`. A payment without a request is not refused: it starts a new attempt. With a `keptBatch`, the same refusal is the `kept_batches_ahead` row: this call's own batch was kept, so don't make the call again.

A failure that comes once the request may have left the device comes as `OutcomeUnknown`, also without a `keptBatch`: a timeout, an answer whose signature doesn't verify, an answer too large to take, one the service gave before reading the request, and one that doesn't read or verify. A failure met by the resend of a batch kept from an earlier call is different: with no `keptBatch`, it comes as `NotSent`, as the rules above say, since nothing of this call was sent. So does one that `keepPeers` or `removePeers` met before it wrote a contact, such as in the read of the lists: each contact it is given for wasn't written. The failure doesn't say which request it was, and some requests the Dispatch client sends outside a kept batch are safe to repeat only while the first is outstanding: a message the service no longer holds is appended again, and a late connect request can reopen one that was declined. Only a failure that sent nothing comes as a case that calls again. Push relay registration is the exception: a relay timeout or an answer that doesn't read comes as `RetryLater` (`push_relay_unavailable`), because repeating it is safe: the push key stays. A push call's own `OutcomeUnknown` from the service, such as `transport_no_answer`, is safe to repeat too, and reconcile, which covers payments, doesn't apply to it. If a push call was interrupted or the relay failed, and the user still wants alerts, call `registerPush` with the current device token. It finishes a registration and a rotation alike. If the user turned alerts off, call `unregisterPush` until it succeeds, whichever call was interrupted. If repeated retries leave handles that fill the relay's quota, the relay answers `push_relay_quota_exceeded`, and `rotatePushKey` clears it. Otherwise a Dispatch client failure comes as `RetryLater` exactly when the same call may pass later with no one acting, by the SDK's table that `resumePayments` applies (`PaykitError::is_wait` in Rust); an error answer that needs another step first, such as a `receive`, a key bundle or a limit that frees, comes as `NotSent`, since it applied nothing.

| Code | From | Case | What the host does |
|---|---|---|---|
| `held_after_restore` | `Refusal::HeldAfterRestore` | `NeedsUser` | Show the hold and that the request may be cancelled; on the user's yes pass the refusal back. For a payment already started, pass it to `confirmPossiblyCancelled`, then call `resumePayments`, or `swapFundPayment` again. |
| `blocked` | `Refusal::Blocked` | `NeedsUser` | Show that the contact is blocked and offer to unblock them. |
| `may_be_paid` | `Refusal::MayBePaid` with a doubt | `NeedsUser` | Show the doubt; on the user's yes pass the refusal back. |
| `may_be_paid_reconcile` | `Refusal::MayBePaid` without a doubt | `NeedsUser` | Show that the request or Billing Period may already be paid. Use `reconcile` to find the attempts. Offer to resolve them only when the user opens the payment. Pass each decision and its attempt handle to `resolveConfirmedAttempt`. |
| `transfer` | `Refusal::Transfer` | `NeedsUser` | Show the amount asked beside the amount and asset the payment method would transfer, or that it can't tell; on the user's yes pass the refusal back. |
| `priced_by_rate` | `Refusal::PricedByRate` | `NeedsUser` | Get the user's authorization for this quote; then pass the refusal back. |
| `loss_changed` | `Refusal::LossChanged` | `NeedsUser` | Show the current provider-loss boundary and ask again with it. |
| `list_delivery_unknown` | `Refusal::ListDeliveryUnknown` | `NeedsUser` | For a nonempty list, show nothing. The contact's wallet asks when needed. For a withdrawal, ask nothing. Keep the earlier endpoints able to receive and watch them until `payableUntilMs`. |
| `divergent` | `Refusal::Divergent` | `NeedsUser` | Show the records; `confirmDivergent` with the observation shown, then `receive`. |
| `maybe_credited` | `Refusal::MaybeCredited` | `NeedsUser` | A wallet shows the payment as received but unconfirmed and asks nothing. Only a shop operator should credit it by hand after confirming the risk of a second credit. |
| `settlement_bucket_full` | `Refusal::SettlementBucketFull` | `NeedsUser` | A wallet shows the payment as received but unconfirmed and asks nothing. Only a shop operator should authorize a receipt without a mark. |
| `period_not_started` | `Refusal::PeriodNotStarted` | `NeedsUser` | Show when the period starts; pay early only on the user's choice, with `earlyPaymentConfirmed`. |
| `identity_unconfirmed` | `Refusal::IdentityUnconfirmed` | `NeedsUser` | Ask before paying a payee, or requesting a swap quote from a provider, whose Dispatch couldn't confirm its apps; then set `unconfirmedIdentityConfirmed`. |
| `scope_missing` | `Refusal::ScopeMissing` | `NeedsUser` | Ask the user to approve the missing scope in their signer. |
| `not_subscribed` | `Refusal::NotSubscribed` | `NeedsUser` | The recurring request isn't accepted: the payer accepts it, and the payee waits for that. From `period_destination_preview`: what the period is paid to, or its rate, comes only after the user accepts. |
| `allowance_confirmation_needed` | `Refusal::AllowanceConfirmationNeeded` | `NeedsUser` | Show the view from `allowance(record)`. Once the user confirms, pass its `hold` to `confirm_allowance_executor(hold, true)`. |
| `no_private_lists` | `Refusal::NoPrivateLists` | `Permanent` | The contact, or the app of theirs chosen, sends no Private Payment Lists: say so and stop waiting for one. Paying a public destination is a separate choice. |
| `waiting_for_list` | `Refusal::WaitingForList` | `RetryLater` | No Private Payment List of the contact can be paid now, and a newer one was asked for: pay once it arrives ("When a contact's new list arrives"). Paying a public destination is a separate choice. |
| `waiting_for_list_clock_behind` | `Refusal::WaitingForList` with `device_clock_behind` | `NeedsUser` | The payee's list expired by the service's time while the device clock is behind it: tell the user to correct the clock; a newer list from the payee also clears it. Paying a public destination is a separate choice. |
| `payment_in_progress` | `Refusal::PaymentInProgress` | `RetryLater` | Wait for the open attempt, or `resumePayments`, then call again. |
| `being_handled_by_other_wallet` | `Refusal::BeingHandledByOtherWallet` | `RetryLater` | Another own wallet holds the attempt; read again later. Once that attempt is orphaned, the payment comes as `may_be_paid_reconcile` instead, and the request shows `MayBePaid`. Once that attempt is reconciled as not paid, a request past its deadline is then refused `Refusal::DeadlinePassed`, after the user confirms any doubt that remains. |
| `identity_unavailable` | `Refusal::IdentityUnavailable` | `RetryLater` | `receive` refreshes the identity; call again after it. |
| `attempted_periods_full` | `Refusal::AttemptedPeriodsFull` | `RetryLater` | Wait for an open period attempt to finish. |
| `no_destination` | `Refusal::NoDestination` | `NotSent` | No endpoint could be used; the payment result's public failures name the payee apps that couldn't be read. Pay again when the payee has one, or choose another destination. |
| `unsupported_endpoint` | `Refusal::UnsupportedEndpoint` | `NotSent` | The payee offers endpoints, and the payment method pays none of them. Choose an endpoint or method that pays it. Under an Allowance, also when a rate prices every endpoint: offer the payment by hand. A payment naming a destination the user was shown answers `destination_changed` instead. |
| `endpoint_reused` | `Refusal::EndpointReused` | `NotSent` | The changed set offers the single-use payload under `identifier` again, or twice: take a new payload for each single-use endpoint, then publish the set. |
| `destination` | `Refusal::Destination` | `NotSent` | The destination failed its check before any attempt was made. Pay again when the payee has a usable endpoint for this request; a request whose destination names an app that is gone needs a new request from the payee. As the cause of `attempt_failed`, the check failed after the attempt was recorded and nothing was handed off; for a public endpoint, the payee replaced or withdrew it, or its record expired: read the payee's public endpoints again and ask the user again. |
| `label` | `Refusal::Label` | `NotSent` | Send under a selling label the app holds. |
| `recurring` | `Refusal::Recurring` | `NotSent` | Pay a recurring request by its Billing Periods. |
| `attempt_failed` | `Refusal::AttemptFailed` | as its cause | The attempt was written and failed before money moved, and nothing was paid. It comes as the case of `attemptedFailure()`, and follows that refusal's row; a confirmation passes `attemptedFailure()` back. |
| `not_found` | `Refusal::NotFound` | `Permanent` | Refresh the view. |
| `rejected` | `Refusal::Rejected` | `Permanent` | Show that the request is rejected. |
| `cancelled` | `Refusal::Cancelled` | `Permanent` | Show that the request is cancelled. |
| `allowance_ended` | `Refusal::AllowanceEnded` | `Permanent` | Show the Allowance's stop and close actions. |
| `allowance_conflicted` | `Refusal::AllowanceConflicted` | `Permanent` | Show the conflict and the Allowance's close actions. |
| `already_paid` | `Refusal::AlreadyPaid` | `Permanent` | Show the paid state. |
| `deadline_passed` | `Refusal::DeadlinePassed` | `Permanent` | Show the expired deadline. |
| `payment_time_outside` | `Refusal::PaymentTimeOutside` | `Permanent` | Show the funds as received and the request as unpaid, to settle with the payer. |
| `subscribed` | `Refusal::Subscribed` | `Permanent` | The recurring request is already accepted; only cancelling is left. |
| `manual_only` | `Refusal::ManualOnly` | `Permanent` | Final for this automatic payer: the period is marked manual-only, or is funded under an Allowance its executor pays. The user can still pay it by hand. |
| `unknown` | a refusal the bindings don't recognize | `Permanent` | Show it; never retry or confirm it. |
| `not_current` | `Refusal::NotCurrent` | `Recovery` | Refresh authority and reconcile the attempt under the current provider and certificate. |
| `app_removed` | `Refusal::AppRemoved`, from every call that needs the approval | `NeedsUser` | The user removed this app in the signer app. Say so once and offer to connect again: "After the signer removed this app" has the steps. |
| `record_held` | `Refusal::RecordHeld` | `NeedsUser` | One request's payer record is held: it doesn't read, or can't be rebuilt. Show it for that request; other requests go on, and nothing retries it. It goes on once the record reads again; having it written again needs a call these bindings don't offer yet. A record whose payment history was lost to a delete holds that obligation for good, and the refusal doesn't yet say which of the two it is. |
| `certificate_refused` | `AppRefusal::Certificate` | `Recovery` | The certificate of an approval or a backup lacks a scope or a permission one of the app's protocols needs, or holds a scope none of them owns. Nothing was written: get a suitable certificate from the signer. |
| `records_unlisted` | `NotNowReason::RecordsUnlisted` | `RetryLater` | Make the call `retry` names again; it continues the listing. |
| `records_not_listed` | `NotNowReason::RecordsNotListed` | `RetryLater` | `receive`, which lists the shared records, then call again. The lists answer meanwhile, with `complete` false. |
| `scope_keys_awaited` | `NotNowReason::ScopeKeysAwaited` | `RetryLater` | The signer stores the certificate's keys when it is next online; tell the user if it stays. |
| `value_awaits_key` | `NotNowReason::ValueAwaitsKey` | `RetryLater` | The signer stores the record's keys when it is next online; call again then. Only what this record holds waits, such as one request: everything else goes on. |
| `floor_unreadable` | `NotNowReason::FloorUnreadable` | `RetryLater` | The block floor can't be read now: the payer's records not listed yet, a key awaited, a kept floor write, or the Dispatch not answering. A later `receive` clears it with no one acting. Until then one-time requests are paid only by hand. |
| `endpoint_change_untold` | `NotNowReason::EndpointChangeUntold` | `RetryLater` | A change of the public endpoints saved earlier and not signed couldn't be told yet, for a reason other than a store failure, an alarm or a reload the store asks for, which come as themselves. Nothing of the app record is signed until it is. A call tries the telling before it reads and can end on it when it is a `receive`, when it makes a restore's first read (every write that waits for that read does, a `block` included), when it lists the app's shared records, such as `reconcile`, and when it proposes an Allowance. Such a call reads nothing at the Dispatch until the change is told, unless the client itself stopped the app, or the app left or is gone, which its read then reports. The next `receive`, or the next of those calls or of the calls that sign, tries again with no one acting. |
| `record_read_owed` | `NotNowReason::RecordReadOwed` | `RetryLater` | The first edit of the app record after a load waits for a read to the end of the feed, since another device of the app may have signed a newer record (Dispatch spec 4.2, Paykit spec 4). Only `setPublicEndpoint`, `removePublicEndpoint`, `setPublicEndpoints` and `updateOwnRecord` answer it, after up to four reads of their own: wrap no call in a `receive` and a repeat for it. Keep the edit and make it again after a later `receive`. The refusal lasts while the feed has entries not read yet, a read stops, or a listing of the app's shared records is still owed or waits for a scope key. It also lasts while the record's base is unread ("Publish a public endpoint"), but under a renewed certificate the app refused the calls answer `record_renewal_refused`, since only the signer ends that. A read that stops for good, such as at the app's removal, returns the client's refusal, such as `gone`, instead. |
| `record_renewal_refused` | `NotNowReason::RecordRenewalRefused` | `RetryLater` | The app refused the renewed certificate its signer issued last, so its own record can't change until the signer's next renewal. Only the record waits: payments, messages and `receive` go on, except after a restore whose first read waits too ("Publish a public endpoint"). Only `setPublicEndpoint`, `removePublicEndpoint`, `setPublicEndpoints` and `updateOwnRecord` answer it. The user has nothing to do: keep the edit, and make it again after a `receive` that takes a later renewal (`AccountEvent.CertificateTaken`). A `receive` alone doesn't end it. |
| `floor_raise_waiting` | `NotNowReason::FloorRaiseWaiting` | `RetryLater` | A block floor raise left unwritten waits before it is tried again: call again later. |
| `no_service_time` | `NotNowReason::NoServiceTime` | `RetryLater` | `receive`, which verifies a service time, then call again. |
| `read_again` | `NotNowReason::ReadAgain` | `RetryLater` | What the call relies on isn't verified or changed, or, before an automatic payment or an acceptance under an Allowance, a message from the payee waits to be judged or the feed isn't read to its end: `receive` until its report says neither `more` nor `stopped`, then call again. |
| `earlier_write_unresolved` | `NotNowReason::EarlierWriteUnresolved` | `RetryLater` | Call again once the earlier write is answered, after `receive`. |
| `pending_proposals_full` | `HeldForUserReason::PendingProposalsFull` | `NeedsUser` | Eight of this wallet's Allowance proposals to the counterparty are pending: show them; one answered makes room, and a conflicted one counts until the user discards or withdraws it. |
| `allowance_ledger_full` | `HeldForUserReason::AllowanceLedgerFull` | `NeedsUser` | The Allowance ledger has no room for this payment: show it; earlier payments' outcomes resolving may make room, or not. The user may pay by hand. |
| `call_again` | `NotNowReason::CallAgain` | `RetryLater` | Make the same call again. |
| `wait_ended` | `NotNowReason::WaitEnded` | `RetryLater` | The host ended the wait of a payment or an Allowance call that only read (`stopWaitingForDispatch`): it wasn't made, nothing was paid, and nothing of it goes out later but a request for a newer list. Say that the Dispatch can't be reached, and let the user make the call again. |
| `allowance_limit` | `NotNowReason::AllowanceLimit` | `RetryLater` | The Allowance limit has no room now; pay when its window rolls or an earlier attempt still reserved comes back failed. |
| `answer_outcome_unknown` | `HeldForUserReason::AnswerOutcomeUnknown` | `NeedsUser` | Whether the earlier Allowance answer was delivered isn't known: show it; a `receive` may learn it, or its delivery may have failed for good. |
| `public_endpoint_changed` | `HeldForUserReason::PublicEndpointChanged` | `NeedsUser` | The payee replaced the public endpoint the user reviewed (`expected_payload_hash`), or the one a public payment was planned on: no attempt, activity record or journal entry was made and nothing was paid; the newer signed record is kept, so an older copy isn't taken as current after a restart. Read the payee's public endpoints again, show the current one and pay it only once the user chooses it. A replacement or a withdrawal found after the attempt is recorded comes as `attempt_failed` for `destination` on its first handoff, and an endpoint withdrawn before the attempt is recorded as `no_destination`; ask again on those too. A repeat after a handoff that may have paid stays open instead. |
| `destination_changed` | `HeldForUserReason::DestinationChanged` | `NeedsUser` | A payment, of a request or without one, named the destination the user was shown (`request_destination_preview`, `period_destination_preview`, `contact_destination_preview`), and that can't be paid as shown any more: the payee replaced its list, a single-use endpoint was used, a list expired, the method would transfer another amount than the one shown, the method pays nothing the payee offers any more, or the name was never one the payee offered. No attempt, activity record or journal entry was made and nothing was paid. Preview again, show the destinations listed now and pay one only once the user approves it. |
| `not_now` | a `NotNowReason` the bindings don't know | `RetryLater` | Call again later. |
| `counterparty_blocked` | `HeldForUserReason::CounterpartyBlocked` | `NeedsUser` | The deny list holds the counterparty: the user unblocks it, then call again. |
| `held_from_automatic` | `HeldForUserReason::HeldFromAutomatic` | `NeedsUser` | A block or a pause holds the request from automatic payment: the user unblocks or confirms the record, or pays it by hand. So does the user's own rejection or cancellation of the request that isn't recorded: the user answers it again, accepts it, pays it or cancels it. |
| `held_for_user` | a `HeldForUserReason` the bindings don't know | `NeedsUser` | Show `reason()` to the user. |
| `attempt_check` | `HeldForUserReason::AttemptCheck` | `NeedsUser` | Inside `attempt_failed`, or by itself from a payment made while the own Dispatch is unreachable: a check before money moved failed and nothing was paid. A new payment is the user's decision once the check can pass, for a certificate expiring soon after the signer renews it. |
| `reload_required` | `HeldForUserReason::ReloadRequired` | `NeedsUser` | The host reloads the wallet before editing its record. Show nothing. |
| `dispatch_client_hold` | `HeldForUserReason::DispatchClient`, from a swap commit or the opening of a swap's payment while the wallet reconciles too | `NeedsUser` | The Dispatch client holds the attempt. The bindings carry no subtype: tell the user the wallet holds payments for now, finish a reconciliation or a display read the host started, and check the device clock; then make the call again. |
| `held_unresolved` | `HeldForUserReason::Unresolved` | `NeedsUser` | A hold on one request, publication or delivery that no wait clears as far as the wallet can tell: show `reason()`. |
| `payer_pass_owed` | `RecoveryReason::PayerPassOwed` | `Recovery` | `reconcile` with pay runs the payer pass owed since the restore. |
| `activity_base_changed` | `HeldForUserReason::ActivityBaseChanged` | `NeedsUser` | After a provider loss another write sits at this record's version: show it for that request; it goes on once the loss steps run or a write the app takes replaces it. |
| `cancellation_order_unknown` | `HeldForUserReason::CancellationOrderUnknown` | `NeedsUser` | After a provider loss the order of this request's cancellations is unknown: show it for that request; the loss steps decide it. |
| `publication_conflict` | `HeldForUserReason::PublicationConflict` | `NeedsUser` | Writes conflict at one publication counter for this recipient: publication to it is held while the other app's write stands, until a write of the bound publisher replaces it. Show it for that recipient. |
| `record_unreadable` | `HeldForUserReason::RecordUnreadable` | `NeedsUser` | One held record doesn't read, or holds no receipt of a payment another of your wallets credited: show it for that request; it goes on once the record is rewritten or recovered. For a new Allowance: pending proposals that don't read may fill the limit of eight with this counterparty; it goes on once one of those that read is answered or withdrawn, or one of the others is written again. |
| `allowance_not_resumed_after_restore` | `HeldForUserReason::AllowanceNotResumedAfterRestore` | `NeedsUser` | After a restore this installation can't account for the Allowance's attempts since the backup, or a provider loss came since the Allowance's grant. Read `allowance_resume(record)` (`allowanceResume` in the wallet bindings): where a resume is offered, show its figures and confirm it on the user's confirmation (Resuming an Allowance after a restore or a provider loss). Where it isn't, show the reason: the user ends the Allowance and sets up a new one, or pays by hand. Don't ask the user to confirm the Allowance itself. |
| `allowance_execution_held` | `HeldForUserReason::AllowanceExecutionHeld` | `NeedsUser` | This app's execution of the Allowance is held, as the message names: take it up with `resumeAllowanceExecutor` where this app should execute it, show the Allowance record for the user to confirm, or offer payment by hand. |
| `recovery_needed` | a `RecoveryReason` the bindings don't know | `Recovery` | Show `reason()` and follow the recovery steps. |
| `already_accepted` | `Refusal::AlreadyAccepted` | `NotSent` | The one-time request or the Allowance proposal is accepted already: offer to cancel the request or to end the Allowance. After a rejection, read the request again: `manual_only` may be set. |
| `usage` | `Refusal::Usage` | `NotSent` | Provisional. A value given breaks a Paykit rule: fix the call. |
| `message_too_large` | `Refusal::MessageTooLarge` | `NotSent` | The message would be over the 16 KiB its recipient takes: shorten what the call was given, such as a request's metadata, endpoints or rates, a reason, a receipt's metadata, or the asset of a payment without a request. |
| `not_automatic` | `Refusal::NotAutomatic` | `Permanent` | Provisional. Not paid or accepted automatically: the user can still pay or accept it by hand. |
| `stopped` | `AppRefusal::Stopped`, from a payment too | `Recovery` | The wallet stopped on an alarm: show `restoreState().alarm`, and offer what `accountLoss()` answers ([Starting the account again](#starting-the-account-again-after-a-provider-loss)). `receive` ends the alarm once the signer publishes a later generation. From `approveOwnEnrollment`, `restoreOwnSigner`, `takeOverSigning` or a call for the identity's other apps it is this device's signer that stopped: the same section says what to offer. |
| `left` | `AppRefusal::Left`, from a payment too | `Recovery` | The app left its identity: enroll again. |
| `paused` | `AppRefusal::Paused`, from a payment too | `Recovery` | Another copy of this app took over, such as one restored on another device (Dispatch spec 3.6): this one pays, sends, reads and backs up nothing until it is restored on this device. Show it as a status ("When another copy of this app takes over"). |
| `gone` | `AppRefusal::Gone` | `Recovery` | The app isn't current or its account is gone, and no removal is proven. Delete nothing and call `receive` again: it returns `app_removed` once a removal is published ("After the signer removed this app"). Where the account is gone, enroll again. |
| `recovery_required` | `AppRefusal::RecoveryRequired`, from a payment too | `Recovery` | A recovery notice holds writes. `receive` clears a notice that isn't permanent; for one that is, offer what `accountLoss()` answers ([Starting the account again](#starting-the-account-again-after-a-provider-loss)). |
| `alarm` | `AppError::Alarm` | `Recovery` | Show the alarm, and offer what `accountLoss()` answers ([Starting the account again](#starting-the-account-again-after-a-provider-loss)). |
| `chain` | `ClientError::Chain` | `Recovery` | The service signed a head that doesn't verify: handled as a rollback alarm. |
| `own_recovery_required` | `ClientError::OwnRecoveryRequired` | `Recovery` | A recovery notice holds writes to this service. `receive` clears one that isn't permanent; for one that is, offer what `accountLoss()` answers ([Starting the account again](#starting-the-account-again-after-a-provider-loss)). |
| `approval_refused` | `AppRefusal::Approval` | `Permanent` | The approval doesn't pass its checks: ask for a new one. |
| `label_taken` | the signer's `ScopeTaken`, from `reviewApp`, `approve` and `approveOwnEnrollment` | `Permanent` | Another connected app of the identity holds the selling label asked for, and nothing was approved. `takenLabel()` names both. The user disconnects that app first, or the new one asks with another label; never disconnect it automatically ("Approve an app"). |
| `backup_naming_key` | `AppRefusal::BackupNamingKey` | `Recovery` | The backup's naming key couldn't be authenticated (Dispatch spec 12.4): restore from a backup carrying a signed part, ask the signer for a fresh key bundle, or recover with the identity key and approve the app again. |
| `client_not_now` | `AppRefusal::NotNow`: a read or an answer still owed, a counterparty's `identity.json` not read, a push registration that kept changing, or that a later push call went ahead of | `RetryLater` | The Dispatch client waits: `receive`, then call again. The client gives its reason as text only, and one comes back until the counterparty acts: one whose `identity.json` equivocated, which `AccountEvent.PeerEquivocation` reported, is refused until it publishes a newer version. If the code keeps coming after a `receive`, show it instead of calling on. After a push call, show nothing and go on as after an interrupted one: an `unregisterPush` may have gone ahead of it, so call `registerPush` only if the user still wants alerts. |
| `push_not_registered` | `AppRefusal::NotNow` from `rotatePushKey` with no push key at the current service | `NotSent` | There is no push key to replace, and nothing was sent. If the user still wants alerts, call `registerPush`, which also finishes a registration interrupted before it got one. |
| `backup_outdated` | `AppRefusal::NotNow` from `WalletHost.restore` | `NeedsUser` | The installed wallet keeps later answers, or a later list recovery, of a provider loss than the backup (Dispatch spec 12.6). Nothing changed: open the installed wallet with `load`, or restore a later backup. |
| `backup_unusable` | `AppError::InvalidData` from `WalletHost.restore` | `NeedsUser` | The backup, or the installed state it was restored over, doesn't verify, doesn't read or is of another version. Nothing was written: open the installed wallet with `load` if there is one; otherwise restore another backup, or restore into an empty store. |
| `device_clock_off` | the signer's `ClockOff` | `NeedsUser` | The device's clock is too far from the Dispatch's to sign an approval: ask the user to set it, then approve again. |
| `account_start_unfinished` | the signer's `Recovering`, from a call for the identity's other apps | `Recovery` | A start of the account that this device's signer began isn't finished yet: call `startAccountAgain` with the saved `signerId` and no `loss`, asking nothing, then make the call again. With none saved, make no call by itself. After `approve`, review the link again and ask the user again ([Starting the account again](#starting-the-account-again-after-a-provider-loss)). |
| `swap_quote_used` | a swap commit, or the opening of a swap's payment, for a quote that has a record, or that this attempt's commit was made for already | `Permanent` | One commit goes to a quote, and the record can be of this wallet's own commit whose answer was lost. Read it first, with `swapReadRecord`: if it names this attempt, go on with that swap. With no record, the commit's record was lost with its provider: wait for its recovery. Ask for a new quote only once the attempt was ended with `swapFailPayment`, or if none was opened: otherwise both swaps can be funded. |
| `swap_not_fundable` | funding evidence for a swap whose record nobody funds on | `NeedsUser` | The swap was resolved, recovered, disputed, or uploaded after a provider loss. This call funded nothing, but the swap may have been funded earlier, so don't pay another way on this answer: show it, and end a waiting attempt with `swapFailPayment` past the funding deadline, on a disputed record only once the user resolved the swap, and not where `swapFailPayment` answers `swap_resolved`. |
| `swap_resolved` | `swapFailPayment` for a swap that the user resolved whose record holds no contract, or is disputed and holds a recovered one or shows a claim, a preimage or a reverse swap's lockup | `NeedsUser` | Nothing proves that the swap wasn't funded, so the attempt stays open: show it. |
| `swap_record_unreadable` | a swap call whose record this build can't read | `NeedsUser` | The record is damaged, or a newer version of the app wrote it. It is neither written over nor funded on: ask the user to update the app. |
| `swap_not_offered` | `swapQuote` for a swap no current app of the provider offers over HTTPS | `Permanent` | Nothing was sent to the provider: ask another one, or for an amount within its limits. |
| `swap_quote_unanswered` | `swapQuote`, or `swapOffers`, when the provider's endpoint or its app records couldn't be reached, its Homeserver served an older app record than before, or it answered no quote | `RetryLater` | Nothing was agreed: ask another provider, or this one again later. |
| `swap_quote_invalid` | `swapQuote` for an answer that fails a check | `Permanent` | Ask another provider. Nothing was agreed. |
| `swap_provider_equivocated` | `swapQuote`, or `swapOffers`, for a provider that signed two bodies of one version of its `identity.json` | `RetryLater` | Ask another provider: the wallet acts on this one again only once it has published a newer version, which no wait of the wallet's brings. |
| `kept_batches_ahead` | `AppRefusal::KeptBatchesAhead` | `OutcomeUnknown` | The call's own batch, named by `keptBatch`, was kept unsent behind earlier kept batches. The wallet sends them in order right after the call, or over its next reads: follow `more` on `receive`, then reconcile. Don't make the call again. A restore doesn't carry kept batches, so after one, reconcile decides. A `KeptBatchesAhead` refusal with no `keptBatch` comes as `NotSent`, mostly under the failed resend's code, as the rules above say. |
| `client_usage` | `AppRefusal::Usage`, `ClientError::Usage` | `NotSent` | A value given breaks a Dispatch rule: fix the call. |
| `carried_too_large` | `AppRefusal::CarriedTooLarge` | `NotSent` | Acknowledge the duty events acted on, then restore again. |
| `duties_too_large` | `AppRefusal::DutiesTooLarge` | `NotSent` | The backup wouldn't fit beside the duty events it carries: acknowledge the duty events acted on, then back up again. |
| `deny_list_full` | `AppRefusal::DenyListFull` | `NeedsUser` | After a provider loss the new service's deny list has no room for `over` of the app's deny entries: ask the user which peers to unblock, then follow the recovery again. |
| `wont_deliver` | `AppRefusal::WontDeliver` | `Permanent` | The message can no longer be delivered safely. |
| `expired_unsent` | `AppError::ExpiredUnsent` | `RetryLater` | The batch was retired before it was sent, and nothing of it applied: call again. |
| `store_after_kept` | `AppError::Store` behind a kept batch | `OutcomeUnknown` | The commit failed after the call's batch was kept: it may have applied. Reconcile before trying again. |
| `maybe_sent` | `PaykitError::MaybeSent` from `sendRequest` | `OutcomeUnknown` | The store failed around the write that records the request and still couldn't be read, so the request may be recorded and may still go out. Look for its Payment Reference as after a stop ("Selling with a request") before showing it as not sent. |
| `protocol_store` | `AppError::Protocol` behind a kept batch | `OutcomeUnknown` | Paykit's store failed after the call's batch was kept: it may have applied. Reconcile before trying again. |
| `transport` | `TransportError::Connect` | `RetryLater` | No connection could be made, so nothing was sent: call again later. |
| `transport_no_answer` | `TransportError::Timeout` or another transport failure | `OutcomeUnknown` | The request may have reached the service and taken effect, and no answer came: reconcile before trying again. You can repeat `allowList` (`GET /allow`) because it changes nothing at the Dispatch. |
| `transport_first_send_unavailable` | `TransportError::FirstSendUnavailable` | `NotSent` | A guarded first send couldn't be timed: the device clock is too far from the service's, or went back. Nothing was sent: correct the device clock, then call again. |
| `transport_first_send_expired` | `TransportError::FirstSendExpired` | `NotSent` | A guarded first send passed its deadline and was never released: make the call again. |
| `transport_refused` | `TransportError::Refused` | `NotSent` | Nothing was sent: the transport may not connect to the Dispatch origin (Dispatch spec 6.1; Dispatch wire 7.1, 8.2). The wallet bindings use a built-in HTTPS transport the host can't configure: a Dispatch origin must be `https` on port 443, and every address of its host must be public. It checks the addresses the current network's DNS returns, so the same call may pass on another network. A counterparty's origin comes from its `identity.json`, which the host can't change: show that the counterparty can't be reached. For `approveOwnEnrollment`, check `dispatchOrigin` against this rule before the first call. After this refusal, `approveOwnEnrollment` with the same origin goes on once it can connect, and with another origin it sets the identity up there. A Rust host's own transport may allow another port where the operator permits (Dispatch wire 7.1), but must still refuse a host with an address that isn't public (Dispatch wire 8.2). |
| `transport_answer_too_large` | `TransportError::TooLarge`, `PushRelayError::Transport(TransportError::TooLarge)` | `OutcomeUnknown` | The answer is larger than the endpoint's cap or the wallet's transport takes, neither of which the host sets. The request went out, so it may have taken effect: reconcile before trying again. The same call gets the same answer; report it. For a push call the answer came from the push relay: the push setting is kept and reconcile doesn't apply. The relay keeps answering too large: if the user still wants alerts, register with another relay, with a `WalletPushRelay` for its origin and then `registerPush` with its relay URL, or ask the relay's operator. |
| `transport_invalid_request` | `TransportError::InvalidRequest` | `NotSent` | The host's transport couldn't build the request: fix the transport. |
| `push_relay_refused` | `PushRelayError::Refused`, `PushRelayError::Transport(TransportError::Refused)` or `PushRelayError::Transport(TransportError::InvalidRequest)` | `NeedsUser` | Show nothing. The host corrects the device token, relay origin or relay URL and, if the user still wants alerts, calls `registerPush` again. The relay refused registration after the service started it, so the previous registration may no longer be active. The saved setting holds the refused inputs and `reregisterPush` would repeat them. In `registerPush`, and in `rotatePushKey` for a registration that is set, the wallet bindings refuse a relay URL off the relay origin, and a token the Dispatch client's relay refuses for every platform, as `InvalidInput` before the service is reached; this answer is then the relay's own refusal, such as of a token by platform, or the transport's. In the wallet bindings the relay is reached through the wallet's built-in HTTPS transport, which the host can't configure: the relay origin must be `https` on port 443 with a host whose every address is public, and the relay URL must be on that origin. Whether every address is public can depend on the current network, such as a captive portal or filtering DNS: the same inputs may pass on another network. A Rust host with its own transport may instead allow the relay origin in that transport or fix the transport. |
| `push_relay_quota_exceeded` | `PushRelayError::Refused` with status `429` (the relay's `quota_exceeded`) | `NeedsUser` | Show nothing. The host calls `rotatePushKey` because the relay has no room for more handles under the current key. Registering again at the same relay URL keeps the push key and is refused again. |
| `push_relay_unavailable` | `PushRelayError::Unavailable`, or a transport failure other than `TransportError::Refused`, `TransportError::InvalidRequest` and `TransportError::TooLarge` | `RetryLater` | The push relay couldn't register the device now: wait `retryAfterMs` when it is set, then, if the user still wants alerts, call `registerPush` with the current device token, which goes on under the same push key. Unlike other failures after the request may have left the device, this one is safe to repeat. The bindings cap the relay's `retryAfterMs` at one hour, so a relay can't stop pushes with a huge wait. A relay answer larger than the Dispatch client takes from a relay, though smaller than the transport's cap, comes here too. |
| `account_not_answering` | `AppError::NotAnsweringAsAccount` | `RetryLater` | The service doesn't answer for the account yet: call again later. |
| `invalid_data` | `AppError::InvalidData`, `ClientError::Core` | `OutcomeUnknown` | Data from the store or from the call's answer doesn't verify or doesn't read. The request may have gone out and taken effect: reconcile before trying again. The same data gives the same answer until what serves it changes; show it and report it. |
| `display_read_pending` | `ClientError::DisplayReadPending` | `NotSent` | A signed display read is owed first, and nothing was sent: `receive`, then call again. |
| `bad_service_signature` | `ClientError::BadServiceSignature` or an unreadable signed header, at any status | `OutcomeUnknown` | An answer the pinned service key doesn't verify, from an intermediary such as a proxy, or after the service changed its key: nothing of it was used, its status included. The request went out, so it may have taken effect: reconcile before trying again. `receive` follows the newest `identity.json` and its key; if the answer stays, report it. |
| `stale_answer` | `ClientError::StaleAnswer` | `RetryLater` | A public read outside its window: call again. |
| `body_unread` | `ClientError::BodyUnread`: `too_large`, `rate_limited` or `not_found` before the service read the request | `OutcomeUnknown` | Such an answer binds the request without its body, so it counts as no answer (Dispatch wire 7.1): reconcile before trying again, after `retryAfterMs` when it is set. |
| `invalid_response` | `ClientError::InvalidResponse` | `OutcomeUnknown` | The call's answer doesn't read. The request went out, so it may have taken effect: reconcile before trying again. |
| `body_over_cap` | `ClientError::BodyOverCap` | `NotSent` | The request is over its cap: make a smaller one. |
| `unpinned` | `ClientError::Unpinned` | `NotSent` | No pinned service key: enroll first. |
| `dispatch_bad_request` | Dispatch answer `bad_request` | `Permanent` | The service refused the request as malformed. |
| `dispatch_bad_signature` | Dispatch answer `bad_signature` | `Permanent` | The service refused the request signature. |
| `dispatch_stale_timestamp` | Dispatch answer `stale_timestamp` | `RetryLater` | Call again: it is signed with a new timestamp. |
| `dispatch_not_admitted` | Dispatch answer `not_admitted` | `NotSent` | The recipient doesn't admit this sender now. Nothing applied; send again once the recipient admits it, for example after it adds the contact. |
| `dispatch_permission_missing` | Dispatch answer `permission_missing` | `NeedsUser` | The certificate lacks the permission: ask the user to approve a wider one in their signer. |
| `dispatch_not_current` | Dispatch answer `not_current` | `Recovery` | The Dispatch doesn't take this app, and no removal is proven: the identity's document can't be read from the Homeserver, or still lists the app. Delete nothing, show that payments are paused and call `receive` again: it returns `app_removed` once it reads a published removal ("After the signer removed this app"). Recover where the Dispatch lost the identity's data. |
| `dispatch_cert_expired` | Dispatch answer `cert_expired` | `Recovery` | The certificate expired: get a new one from the signer. |
| `dispatch_not_found` | Dispatch answer `not_found` | `Permanent` | The service holds no such object. From `receive`, it doesn't hold the account: offer the start in the settings ([Starting the account again](#starting-the-account-again-after-a-provider-loss)). |
| `dispatch_conflict` | Dispatch answer `conflict` | `RetryLater` | The state changed and nothing applied: a later call reads it again. |
| `dispatch_stale_epoch` | Dispatch answer `stale_epoch` | `NotSent` | Nothing applied: call again after `receive`. |
| `dispatch_stale_generation` | Dispatch answer `stale_generation` | `NotSent` | Nothing applied: call again after `receive`. |
| `dispatch_stale_key` | Dispatch answer `stale_key` | `NotSent` | Nothing applied: call again after `receive`. |
| `dispatch_stale_identity` | Dispatch answer `stale_identity` | `NotSent` | The `identity.json` delivered isn't the newest the service holds. Nothing applied: call again after `receive`, which reads the current one. |
| `dispatch_identity_needed` | Dispatch answer `identity_needed` | `NotSent` | Nothing applied: call again after `receive`. |
| `dispatch_moved` | Dispatch answer `moved` | `NotSent` | The account moved. Nothing applied: call again after `receive`. |
| `dispatch_too_large` | Dispatch answer `too_large` | `NotSent` | The request is over a size cap of the service. Nothing applied; make a smaller one. |
| `dispatch_rate_limited` | Dispatch answer `rate_limited` | `RetryLater` | Wait `retryAfterMs`, then call again. |
| `dispatch_quota_wait` | Dispatch answer `quota_exceeded` naming `inbox`, `sender_share`, `claims` or `claim_share` | `NotSent` | Nothing applied. The limit frees as the recipient's apps read their feed, or as the service deletes old claims, 30 days after their deadline or 400 days after their last entry; no later call by itself frees it. A claim with an open or unknown attempt is never deleted by age, so this app's doubtful attempts may need the user's answer first. Call again once the limit has freed. |
| `dispatch_quota_open_attempts` | Dispatch answer `quota_exceeded` naming `open_attempts` | `NeedsUser` | This app holds the most open attempts it may. Nothing was paid. Call `resumePayments`, which writes the outcomes that free a slot, and let the user resolve doubtful attempts. Then the payment can be made again. |
| `dispatch_quota_full` | Dispatch answer `quota_exceeded` naming `storage`, `record_keys`, `kept_peers`, `reply_peers`, `deny` or `invite_codes` | `NeedsUser` | `quotaLimit()` names the limit, which frees once something is removed. For `kept_peers`, `reply_peers` and `deny`, a wallet that holds `paykit_manage_contacts` removes it, on the user's choice, with `removeKeptPeer`, `removeReply` or `unblock`. These bindings have no call for `storage`, `record_keys` or `invite_codes`: the user removes something, such as records, through another app; invite codes also free as they expire or are used up. Then call again. |
| `dispatch_quota_connect_requests` | Dispatch answer `quota_exceeded` naming `connect_requests` | `NotSent` | The recipient has its pending connect requests full. Nothing applied; ask again much later, as the recipient may never answer them. |
| `dispatch_quota_final` | Dispatch answer `quota_exceeded` naming `attempts` | `Permanent` | Final: no more attempts fit this obligation's claim. |
| `dispatch_quota_exceeded` | Dispatch answer `quota_exceeded` naming a limit the bindings don't know, or none | `NeedsUser` | Show it to the user; it is never retried by itself. |
| `dispatch_staged` | Dispatch answer `staged` | `RetryLater` | Call again later. |
| `dispatch_unavailable` | `Refusal::DispatchUnavailable`, Dispatch answer `unavailable` | `RetryLater` | The own Dispatch is unavailable: the call paid and credited nothing. Call again once it answers. |
| `dispatch_unknown_wait` | `ClientError::UnknownCode` with the status `408`, `425`, `429` or `5xx` | `RetryLater` | The service refused the request with a code this version doesn't know, under a status that asks for a later try (Dispatch wire 7.6): call again, after `retryAfterMs` when it is set. Log `serviceCode()`. |
| `dispatch_unknown_refusal` | `ClientError::UnknownCode` with any other `4xx` status | `OutcomeUnknown` | The service refused the request with a code this version doesn't know (Dispatch wire 7.6). It says nothing of an earlier send of the same request: reconcile before trying again, and never take a payment as not made on it. An update of the app may know the code. Log `serviceCode()`. |
| `dispatch_recovery_required` | Dispatch answer `recovery_required` | `Recovery` | The account awaits a recovery. `receive` clears a notice that isn't permanent; for one that is, offer what `accountLoss()` answers ([Starting the account again](#starting-the-account-again-after-a-provider-loss)). |
| `public_endpoint_change_pending` | `PaykitError::PublicEndpointChangePending`, a refusal of the Dispatch client | as its cause | The edit is saved, and is published once what stopped its signing clears. It comes as `Recovery` when the client stopped for a recovery. While only an answer of the Dispatch is awaited, it comes as `RetryLater`. Otherwise it comes as `NeedsUser`: the user or another own app acts first, such as renewing a sibling's record whose policy expired; for the client's `NotNow`, call `receive` first, since a later read may settle it. |
| `method_unknown` | `RailError::Unavailable` from a lookup or endpoint selection | `RetryLater` | The method couldn't answer now: call again later. |
| `method_not_submitted` | `RailError::Refused` | `NotSent` | The method refused the call. |
| `method_invalid_selection` | `RailError::InvalidSelection` | `Permanent` | Fix the method's endpoint selection. |
| `invalid_input` | `paykit_lib::Error::Validation` | `NotSent` | A value given breaks a Paykit rule: fix the call. |
| `invalid_protocol_data` | other `paykit_lib::Error` | `Permanent` | Network or stored data breaks a Paykit rule. |
| `conflict` | `PaykitError::Conflict` | `NotSent` | Read the current state, decide again, then call again. |
| `homeserver` | `PaykitError::Homeserver` | `RetryLater` | The Homeserver couldn't be read now: call again later. |
| `settlement_warning_unsaved` | `PaykitError::SettlementNoticeUnavailable` | `NeedsUser` | The Dispatch refused a new settlement bucket for lack of a record slot, and the wallet couldn't save or check that bucket's warning. Show the warning for `settlement_bucket()` if the host has yet to show it; it grants no consent to issue another receipt. `settlement_warning_outcome()` says what this call did to the warning: `Failed` when it wrote none, and when its lookup of an earlier warning failed, whether one is saved already is unverified; `OutcomeUnknown` when the store can't tell the outcome of its lookup or its write: it may be saved, by this call or an earlier one. Nothing was credited: call `confirm_payment` again once there is room. `service_code()` and `quota_limit()` give the Dispatch's answer. |
| `unclassified` | a Paykit failure the bindings don't know | `OutcomeUnknown` | Reconcile before trying again. |
| `client_unclassified` | a Dispatch client failure the bindings don't know | `OutcomeUnknown` | Reconcile before trying again. |
| `method_unclassified` | a method failure the bindings don't know | `OutcomeUnknown` | Reconcile before trying again. |
