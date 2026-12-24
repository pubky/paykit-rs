# Bitcoin Payment Proof profile for Paykit v0.2

This document defines how a Bitcoin payment is addressed, proved and checked in
Paykit v0.2, on-chain and over Lightning. It is the payment method's own document:
Paykit carries the payload and the proof without reading them (Paykit wire 1.4,
4.10), and nothing here changes the [Paykit v0.2 specification](v0.2/spec.md) or its
[wire format](v0.2/wire-format.md).

It covers these identifiers of the
[identifier table](payment-endpoint-identifier.md#73-table-version-1):

| Identifiers | Proof type |
|---|---|
| `btc-<network>-p2wpkh`, `btc-<network>-p2tr`, `btc-<network>-p2sh`, `btc-<network>-p2pkh`, with `bitcoin`, `testnet`, `signet` or `regtest` as the network | `bitcoin-onchain-script` |
| `btc-lightning-bolt11`, `btc-lightning-lnurl` | `bitcoin-bolt11-preimage` |

`btc-lightning-bolt12` has no proof yet, so a payee can't credit a payment to it.

## Payment Endpoint Payload

The payload is the address, the BOLT11 invoice or the LNURL as text and nothing else:
no payment URI and no JSON object.

An address belongs to the network and has the form its identifier names. An endpoint
with any other address isn't usable.

| Form | Address on `bitcoin` | On `testnet`, `signet` | On `regtest` | Output script, in hex |
|---|---|---|---|---|
| `p2wpkh` | `bc1q`, 20-byte program | `tb1q` | `bcrt1q` | `0014` and the 20 bytes |
| `p2tr` | `bc1p`, 32-byte program | `tb1p` | `bcrt1p` | `5120` and the 32 bytes |
| `p2sh` | `3` | `2` | `2` | `a914`, the 20-byte hash and `87` |
| `p2pkh` | `1` | `m` or `n` | `m` or `n` | `76a914`, the 20-byte hash and `88ac` |

The first two are Bech32 and Bech32m
([BIP 173](https://github.com/bitcoin/bips/blob/master/bip-0173.mediawiki),
[BIP 350](https://github.com/bitcoin/bips/blob/master/bip-0350.mediawiki)). An app
publishes them in lower case and also accepts them all in upper case. A P2WSH address
has no identifier, so it is no payload.

A BOLT11 invoice and an LNURL are Bech32 texts too. An app publishes them in lower case
and also accepts them all in upper case.

- **A BOLT11 invoice** names its network in its prefix: `lnbc` for Bitcoin, `lntb` for
  testnet, `lntbs` for signet and `lnbcrt` for regtest. A payer's app pays only an invoice
  for its wallet's own network that hasn't expired. Paykit spec 7.2 step 1 says what it
  does with an invoice that fixes another amount.
- **An LNURL** is the `lnurl1` form of
  [LUD-01](https://github.com/lnurl/luds/blob/luds/01.md), for a service that takes
  payments ([LUD-06](https://github.com/lnurl/luds/blob/luds/06.md)). A Lightning address
  or an `lnurlp` URL is no payload. The invoice its service returns is paid under the same
  rules, and only if it names exactly the amount asked for.

## On-chain payments

**Everything one address receives is one settlement.** The proof names the address,
not the transaction, so it stays right when the payer raises the fee and another
transaction confirms in place of the first. This works because an address goes to one
payer, for one payment.
[What the payee's app ensures on-chain](#what-the-payees-app-ensures-on-chain) says what
that takes.

### The proof

The `proof` object of a `paykit.payment_proof` message:

```json
{
  "type": "bitcoin-onchain-script",
  "script": "0014751e76e8199196d454941c45d1b3a323f1433bd6",
  "txid": "1111111111111111111111111111111111111111111111111111111111111111"
}
```

| Member | Required | Value |
|---|---|---|
| `type` | yes | `bitcoin-onchain-script` |
| `script` | yes | the output script of the address paid, in lower-case hexadecimal digits, in the form the identifier names |
| `txid` | no | the transaction the payer sent, as 64 lower-case hexadecimal digits. Only a hint, for display or support: it may name a transaction that was replaced since |

A missing `type` or `script`, or any other spelling of them, makes the proof refused.
No check reads `txid` or a member not listed here.

The script stands for the address because it has one spelling, while an address can be
written in lower or in upper case. The script above is that of
`bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4`.

### The settlement ID

The settlement ID (Paykit wire 1.5) is the byte `01` followed by the bytes of the
script. For the proof above:

```text
010014751e76e8199196d454941c45d1b3a323f1433bd6
```

A proof whose `type` or `script` isn't as above for its identifier names no
settlement. The ID is 23, 24, 26 or 35 bytes long, so it never equals a Lightning
payment's, which has 32.

### The payee's checks on-chain

The payee's method checks in this order and stops at the first that fails. It has
three answers: the payment is **confirmed**, with its time; the proof is **refused**;
or the method **can't say yet**, and is asked again later.

| # | Check | Otherwise |
|---|---|---|
| 1 | The proof message names an on-chain identifier, and `type` and `script` are as above | refused |
| 2 | The payee gave the address to this payer for this payment, as below | refused |
| 3 | The expected amount is above zero, and its asset is exactly `btc` | refused |
| 4 | The chain source answers, and it is on the network the identifier names | can't say yet |
| 5 | The confirmed payments to the address add up to at least the expected amount | can't say yet |

**Check 2** depends on where the destination came from:

- **The request, or the period details that serve the period, name the address.** The
  method is handed that payload, and its script is the proof's.
- **They name none.** The wallet's own record shows that it gave this address to this
  payer in a Private Payment List. If the SDK hands over the payload that list offered,
  its script is the proof's too. The payer is the identity the SDK hands over, the
  verified sender of the proof message, never one the proof states.

If the wallet can't read its record now, it can't say yet. Only the app that gave out
an address has that record. Another app of the payee refuses such a proof, which
credits nothing and changes nothing for the first app.

**Check 5** adds up every output to the address in the current chain, whichever
transaction made it and **whether or not it was spent since**. An app that counts only
unspent outputs can no longer credit a payment once the payee has spent it.

A payment that passes them all is confirmed at the timestamp of its block, in
milliseconds. When several payments add up, it is the block with which the sum, taken
in chain order, first reaches the expected amount.

- **The expected amount** is the one the SDK hands over: the request's or the period's
  amount for this endpoint, rounded up once to whole satoshis (Paykit spec 7.2 step 1).
- **It can be in another asset** (check 3), and the SDK doesn't refuse that: a request in
  `usd` without a rate for this endpoint comes with its amount in `usd`. The method has
  nothing to compare the two by, so it refuses every asset but `btc`. Assets are compared
  exactly (Paykit wire 1.2).
- **It can be zero** (check 3), since a request may ask for `0` (Paykit wire 1.2). No
  payment shows that such a request was paid, so the method refuses it.
- **More than expected** is confirmed. **Less** remains money the payee received, and
  the app shows it as such. If the rest arrives at the same address, the sum is
  confirmed then.
- **Too early or too late** is for the SDK to decide from the confirmed time (Paykit
  spec 7.1, 8.2). The method declares a time tolerance of 2 hours, since a block can be
  dated before the moment it was mined. The tolerance lowers only the earliest time, the
  request's `created_at`. It never widens a deadline, the expiry of a destination in
  period details, or either end of a rate's window.

### How many confirmations a payment needs

This is the payee's setting. The default is 1, a transaction in the newest block of
the current chain. A payment needs at least 1, since an unconfirmed transaction has no
verified payment time. Check 5 counts only outputs with that many confirmations.

More confirmations make it less likely that a reorganization removes a payment already
credited. They don't change the payment's time.

### Naming someone else's address

Anyone can write any script into a proof, so the settlement ID alone says nothing about
who paid. A proof that names another payer's address is refused by check 2. A refused
proof credits nothing and marks no settlement (Paykit spec 8.1 step 4), so the payer it
belongs to is still credited, whichever proof came first.

### Addresses in a Private Payment List

A list's on-chain endpoint is `single_use` (Paykit wire 4.13). Paying it uses up that
list version, and the payer waits for the next one (Paykit spec 8.4).

- **An older list's address still counts.** Check 2 asks only whether this payer got
  the address, not whether the list was replaced or has expired since. A payment sent
  shortly before a newer list arrived, or confirmed after it, is credited like any
  other.
- **The next list has another address**, so the next payment is a settlement of its own.
- **A second payment to a used address** belongs to the settlement of the first. It
  shows as received and pays no other request or period.

### Public addresses

An address in an app record is the same for every payer, so no proof shows who paid it,
and it never passes check 2. The money shows as received, and a payer's app
[doesn't pay a request or a Billing Period there](#what-a-payers-app-doesnt-pay).

### What the payee's app ensures on-chain

1. **One address, one payer, one payment.** An address goes out in one request, in the
   details of one Billing Period, or in one version of one payer's list. It is never
   also a public address or one shown for receiving, and the wallet never sends its own
   change or funds to it: check 5 would count them as the payer's.
   - Given to two payers, it could credit the wrong one.
   - Used before, its older payment would count first: it could credit a request nobody
     paid, or date a new payment too early to count.
2. **An address that went out is never given out again**, also not after its request
   expired or was cancelled, its list was replaced, or the app was restored.
3. **Every list version has a new address**, marked `single_use`.
4. **A recurring request names an address only with `per_period_endpoints`** (Paykit spec
   8.2).
   - With it, the address serves only the first period, and the details of each later one
     bring a new address, since a list doesn't serve those. If the request names none,
     the first period is paid through the payer's list.
   - Without it, the request names none, and every period is paid through the payer's
     current list. An address in the request would serve every period, and only one
     would be credited.
   - An app whose only selling scopes are labelled can't publish lists (Paykit spec 3.4).
     Its own addresses serve every period of a recurring request only with
     `per_period_endpoints` and an address in the request. Otherwise a period without an
     address of its own is paid through the list of another own app, if one with
     `paykit_request` publishes one, and that app credits it.
5. **The wallet records whom it gave each address, and for what**, before the address
   goes out. It keeps the record for good, and its backup holds it. Without the record,
   a payment to a list's address can't be credited.
6. **A restored wallet finds a payment to any address it gave out.** Wallets usually
   stop looking after a number of unused addresses in a row, and addresses given out and
   not paid yet are unused. It looks at least as far as the last one it gave out.
7. **An address belongs to one payee identity and one network.** Paykit credits a
   settlement once within an identity, and the ID names no network.

### The payer's side

1. The app saves the script with the attempt before it sends the transaction.
2. The payment is made once the network has accepted the transaction. The proof goes out
   then, and only that one: raising the fee later needs no other proof.
3. A transaction that replaces it pays the same address at least the same amount. If it
   paid less, the payee couldn't credit it, while the payer's app already shows the
   payment as made.
4. A payment through a swap is made only under the conditions of
   [capabilities and routing](v0.2/capabilities-and-routing.md), Section 4.2.

Sending the proof again never pays again. It is credited once: only a payee's credit by
hand can be a second one, where the settlement's mark couldn't be written or a provider
loss hides the earlier credit (Paykit spec 8.1 step 4).

### Limits

- **Two payments to one address can't be credited apart**, such as two orders or two
  periods.
- **A reorganization** can remove a payment that was already credited, and a credit isn't
  taken back.
- **Mined after the deadline:** the payment doesn't count, even if it was sent in time. A
  block can also be dated up to about 2 hours ahead.
- **Restored from a backup older than a list:** the wallet has no record of that list's
  address, so a payment to it shows as received and isn't credited.
- **Never mined:** the payer's app has shown the payment as made and doesn't make it
  again. The payee sends a new request.

## Lightning payments

### The proof and the settlement ID

```json
{
  "type": "bitcoin-bolt11-preimage",
  "data": "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"
}
```

`data` is the payment's preimage, 64 lower-case hexadecimal digits. Both members are
required strings, and any other spelling makes the proof refused. Members not listed
here are ignored.

The settlement ID is the payment hash, the SHA-256 of the 32 bytes of the preimage. For
the proof above:

```text
630dcd2966c4336691125448bbb25b4ff412a49c732db2c8abc1b8581bd710dd
```

A proof under another identifier, or whose `type` or `data` isn't as above, names no
settlement.

### The payee's checks over Lightning

The answers are the same three as on-chain.

| # | Check | Otherwise |
|---|---|---|
| 1 | The proof message names `btc-lightning-bolt11` or `btc-lightning-lnurl`, and both members are as above | refused |
| 2 | The payment hash is that of an invoice the payee offered for this payment, as below | refused |
| 3 | The expected amount is above zero, and its asset is exactly `btc` | refused |
| 4 | The payee's node answers, and it has settled a payment with that hash | can't say yet |
| 5 | It received at least the expected amount, in millisatoshis | refused |

**Check 2** goes by the destination, as on-chain:

- **A BOLT11 invoice the request or the period details name:** the hash is that
  invoice's.
- **A BOLT11 invoice they don't name:** the wallet's own record shows that it gave this
  payer that invoice in a list. If the SDK hands over the invoice that list offered, the
  hash is that invoice's too.
- **An LNURL the method is handed,** from the request, the period details or a list: the
  payee's LNURL service issued the invoice for that LNURL. An invoice of another LNURL of
  the payee doesn't count, and neither does any other invoice of the wallet.
- **An LNURL it isn't handed:** the wallet's own record shows that it gave this payer, in a
  list, the LNURL that the invoice was issued for.

A public LNURL therefore never passes, like a public address or a public invoice.

If the wallet can't read these records now, it can't say yet.

**Check 5** compares with the request's or the period's amount for this endpoint, rounded
up once to whole millisatoshis (Paykit spec 7.2 step 1). An invoice without an amount is
checked like any other: what counts is what the node received.

The payment is confirmed at the time the payee's node settled it, in milliseconds. Only
that node's clock dates it, so the method declares a time tolerance of 5 minutes, with
the same effect as on-chain. A method declares one value for all its endpoints: one that
takes on-chain payments too declares 2 hours.

### What the payee's app ensures over Lightning

An invoice, like an address, is for one payer and one payment, since its payment hash is
one settlement. It belongs to one payee identity and one network.

1. **Each request, each period's details and each version of a payer's list has an invoice
   of its own**, with its own payment hash. In a list it is `single_use`.
2. **A recurring request names an invoice only with `per_period_endpoints`**, by the same
   rule as [an address](#what-the-payees-app-ensures-on-chain) (item 4): it serves only the
   first period, and the details of each later one bring a fresh invoice. Without it, the
   request can still name an LNURL, whose service issues an invoice for each payment.
3. **An LNURL in a request, in period details or in a list is for one payer**, and is never
   also public. That payer can pay with it more than once, since its service issues an
   invoice for each payment.
4. **The wallet records whom it gives each list invoice and each LNURL, and for what**,
   before it goes out. Its LNURL service records which LNURL it issued each invoice for,
   before the invoice goes out.
   The records are kept for good, and the wallet's backup holds them. An invoice or an
   LNURL of a replaced list still counts for its payer.
5. **A public invoice or LNURL credits no request.** One in an app record is the same for
   every payer and never passes check 2, and a payer's app
   [doesn't pay a request or a Billing Period with it](#what-a-payers-app-doesnt-pay).

**Whose payment it is.** Every node that forwards a payment learns the preimage, and it
learns it before the payer does. If a public LNURL could pay a request, such a node could
prove the payment first, for a request of its own to the same payee, and the payer who
paid would get no credit. An invoice or an LNURL given to one payer rules that out: check
2 refuses it for anyone else.

## What a payer's app doesn't pay

The payee would receive the money in each of these cases and could never credit it. So
the app doesn't offer the endpoint for them, and no payment starts:

- **A request or a Billing Period, to a public endpoint of this profile:** an on-chain
  address, a BOLT11 invoice or an LNURL from an app record. The app waits for the payee's
  list, or uses another endpoint. If the app has a request paid at public endpoints, the
  SDK offers the method these too. It says of each endpoint where it comes from, and what
  the payment is for, so the method leaves the public ones out of a payment for a request
  or a Billing Period.
- **A request or a Billing Period in another asset, such as `usd`, without an agreed rate
  for the endpoint.** The request's fixed rates agree one, and so do the rates in the
  period's details (Paykit spec 7.2, 8.2). Without one, the payer can still work out an
  amount in `btc` by hand, but the payee's method refuses the proof. Paykit spec 7.2 lets
  an app decline such a payment.
- **An on-chain address or a BOLT11 invoice this wallet already paid for another request or
  Billing Period.** The payee can credit it only once. A recurring request that names one
  without `per_period_endpoints` brings it back for every period (Paykit spec 8.2). The app
  says before acceptance that it can't pay such a request, unless the request names another
  endpoint it can use for every period, such as an LNURL. Repeating the same attempt is
  fine, and so is a new attempt for the same request or period after the first one
  definitely failed.
- **A request or a Billing Period of `0`.**
- **A request or a Billing Period, to `btc-lightning-bolt12`**, until it has a proof.

## Payments without a request

This profile doesn't state who paid (Paykit spec 8.4, Who paid), so a payment without a
request isn't credited, on-chain or over Lightning. The wallet shows it as received. It
can show the contact from its own record of whom it gave the address or the invoice. A
wallet whose method states who paid for other endpoints doesn't state it for these.

## Size

With the members above and no others, the larger proof is at most 187 bytes as compact
JSON. An app counts that when it checks,
before paying, that the whole Payment Proof message fits in 16 KiB (Paykit spec 5).

## Trust

The payee trusts its chain source for the outputs, the blocks and their timestamps, and
its own node for Lightning. The proof only says where to look: it isn't evidence that
the payer's keys signed a transaction.

## Vectors

[`fixtures/bitcoin-payment-proofs.json`](fixtures/bitcoin-payment-proofs.json) uses
made-up transactions, blocks and payments. It isn't evidence of a live payment.

| Member | Holds |
|---|---|
| `payloads` | on-chain endpoint payloads, with the script of each accepted one and `null` for a refused one |
| `settlement_ids` | proofs with their identifier, and the settlement ID in hexadecimal digits, or `null` where the proof names none |
| `given` | the wallet's record: whom it gave each address and invoice, and where. An invoice with an `lnurl` was issued for that LNURL, and `to` and `where` say whom the LNURL was given to |
| `chains` | what the chain source answers for each script: the network, the newest block's height, and every output, with the height and timestamp of its block, `null` for an unconfirmed one |
| `nodes` | the payments the payee's node has settled |
| `cases` | a proof with the payer, the payload the method is handed or `null`, the expected amount, the confirmations required and the source, and the payee's answer. A case that isn't confirmed names the check above that stops it |
| `credits` | proofs in the order they arrive, the answer to each, and whether Paykit credits it |
| `times` | confirmed on-chain times against a request's time, its deadline, and the expiry of a destination in period details or the window of their rates |
