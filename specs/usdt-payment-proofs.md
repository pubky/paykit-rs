# USDT Payment Proof profile for Paykit v0.2

This document defines how a payment in USDT on Arbitrum One is addressed, proved
and checked in Paykit v0.2. It covers one Payment Endpoint Identifier,
`usdt-arbitrum-address`, and is the payment method's own document: Paykit carries
the payload and the proof without reading them (Paykit wire 1.4, 4.10), and nothing
here changes the [Paykit v0.2 specification](v0.2/spec.md) or its
[wire format](v0.2/wire-format.md).

The identifier fixes what the proof never states:

| Fact | Value |
|---|---|
| Chain | Arbitrum One, chain ID `42161` |
| Token contract | `0xfd086bc7cd5c481dcc9c85ebe478a1c0b69fcbb9` |
| Asset | `usdt`, with 6 fraction digits |

The [profile for Paykit v0.1](erc20-payment-proofs.md) is a separate one. Neither
accepts the other's proofs.

## Payment Endpoint Payload

The payload is the payee's address on Arbitrum One and nothing else: `0x` and 40
hexadecimal digits.

- **An app publishes** the address with its
  [EIP-55](https://eips.ethereum.org/EIPS/eip-55) checksum, in an app record, a
  Private Payment List and a Payment Request alike.
- **An app accepts** that form, and an address whose letters are all lower case or
  all upper case.
- **An app refuses** everything else: letters of both cases with a wrong checksum,
  the zero address, `0X`, spaces around the address, a payment URI, and v0.1's JSON
  object with `chain_id`, `token` and `value`. An endpoint with a refused payload
  isn't usable.

Two addresses are the same when their 20 bytes are, whatever the case of their
letters.

## The proof

The `proof` object of a `paykit.payment_proof` message:

```json
{
  "type": "erc20-transfer-eip712",
  "chain_id": "42161",
  "transaction_hash": "0x1111111111111111111111111111111111111111111111111111111111111111",
  "receipt_log_index": "2",
  "signature": "0xe759813358b385229447268e7ad1b7b1c3a6d3fbc5e8974a24be9b15118792762d684d2682099c3f1ae8fc2ad34117c66fd917caab86f8d060cfedb0712a62351c"
}
```

Every member is a required string with one spelling:

| Member | Value |
|---|---|
| `type` | `erc20-transfer-eip712` |
| `chain_id` | `42161` |
| `transaction_hash` | `0x` and 64 lower-case hexadecimal digits |
| `receipt_log_index` | the position of the transfer in the receipt's whole `logs` array, counted from 0. It is not the RPC's `logIndex`, which counts within the block. Decimal digits without a leading zero, at most `4294967295` |
| `signature` | `0x` and 130 lower-case hexadecimal digits: 32 bytes of `r`, 32 of `s` and one of `v` |

A missing member, a JSON number or any other spelling makes the proof refused.
Unknown members are ignored. Which values of `r`, `s` and `v` are valid isn't a
question of spelling; [The signature](#the-signature) says which are. The token, the
recipient and the amount are not repeated here: the payee reads them from the chain.

## The signature

The account that sent the transfer signs
[EIP-712](https://eips.ethereum.org/EIPS/eip-712) typed data with its own key. The
domain has no `verifyingContract`:

```json
{"name": "Paykit ERC20 Payment", "version": "1", "chainId": 42161}
```

```text
EIP712Domain(string name,string version,uint256 chainId)
Erc20Payment(bytes32 transactionHash,uint256 receiptLogIndex,RequestBinding request)RequestBinding(string payer,string payee,string paymentAppId,string paymentRequestId,string paymentReference,string paymentEndpointIdentifier,string periodStartsAt,string periodEndsAt,string conversionQuoteId)
RequestBinding(string payer,string payee,string paymentAppId,string paymentRequestId,string paymentReference,string paymentEndpointIdentifier,string periodStartsAt,string periodEndsAt,string conversionQuoteId)
```

| Field | Value | What it stops |
|---|---|---|
| `transactionHash`, `receiptLogIndex` | the transfer, as in the proof | a signature for one transfer used for another |
| `payer` | the payer's Pubky ID: the identity that sends the proof message | another payer claiming the transfer, also with a proof that leaked |
| `payee` | the payee's Pubky ID | a proof sent on to another payee identity that takes payments at the same address |
| `paymentEndpointIdentifier` | `usdt-arbitrum-address` | |
| `paymentAppId`, `paymentRequestId`, `paymentReference` | `paykit-v0.2`, in each of the three | a v0.1 signature used here, or the reverse |
| `periodStartsAt`, `periodEndsAt`, `conversionQuoteId` | the empty string | |

A Pubky ID here is the 52 characters of the z-base-32 public key, without a prefix.
Both come from the SDK, which hands the method the two identities (Paykit spec 7.2).
The payee never takes them from the proof.

**Valid values:** `r` is from 1 to `n - 1`, `s` is from 1 to `n / 2` rounded down, and
`v` is 27 or 28, where `n` is the order of the secp256k1 curve. A signature with any
other value isn't valid, and neither is one from which no account can be recovered.

**The same fields serve all three kinds of payment:** a one-time request, a Billing
Period of a recurring request, and a payment without a request. The signature
doesn't name the attempt, the request or the period. The payer could sign again for
any of them, so naming them would stop nothing, and the proof message, which the
payer's identity signs, names them already.

An account with an EIP-7702 delegate still has its own key, and that key signs. Its
address then holds code, and a verifier doesn't treat it differently for that: it
always recovers the signer from the signature, and never asks a contract at the
address whether the signature is valid (ERC-1271).

A contract account without a key of its own can't make this proof, and neither can a
payment sent by an exchange. An app doesn't offer them as ways to pay this endpoint
through Paykit.

## The settlement ID

The settlement ID (Paykit wire 1.5) is the ASCII bytes of

```text
42161:<transaction_hash>:<receipt_log_index>
```

with the two members exactly as in the proof. A proof names a settlement only when its
proof message names `usdt-arbitrum-address` and every member is spelled as above. Any
other proof names none under this profile.

Nothing else decides it: a proof with an invalid signature, or one refused by a later
check, still names its settlement. Naming one credits and marks nothing.

One log is one settlement, so one transaction can pay several requests. The ID names
no block: the same transaction in another block after a reorganization keeps its ID.

## The payee's checks

The payee's method checks in this order and stops at the first that fails. It has
three answers: the payment is **confirmed**, with its time; the proof is **refused**;
or the method **can't say yet**, and is asked again later.

| # | Check | Otherwise |
|---|---|---|
| 1 | The proof message names `usdt-arbitrum-address`, and every member of the proof is spelled as above | refused |
| 2 | The signature is valid. The signer is the account recovered from it over the typed data, rebuilt with the payer and the payee the SDK handed over | refused |
| 3 | The chain source answers, is on chain `42161` and has the receipt of the transaction the proof names | can't say yet |
| 4 | The receipt's block is on the current chain, and as final as the payee requires | can't say yet |
| 5 | The transaction succeeded: the receipt's `status` is `0x1` | refused |
| 6 | The receipt has a log at `receipt_log_index`, the token contract emitted it, and it is a `Transfer(address,address,uint256)` event | refused |
| 7 | The event's recipient is the address the payee offered for this payment | refused; can't say yet while the method can't read which addresses it offered |
| 8 | The event's sender is the signer. The transaction's own sender doesn't matter: it can be a bundler | refused |
| 9 | The expected amount's asset is exactly `usdt` and the expected amount is above zero, and the event's amount is at least the expected amount. For a payment without a request, it equals that amount | refused |
| 10 | Neither this app nor another system whose record it reads counted the transfer [outside Paykit v0.2](#transfers-counted-outside-paykit-v02) | refused; can't say yet while the method can't read such a record |

A payment that passes them all is confirmed at the timestamp of its block, in
milliseconds.

- **The event (check 6)** has three topics and 32 bytes of data. The first topic is the
  hash of the event's signature,
  `0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef`, the other two are
  the sender and the recipient, each address after 12 zero bytes, and the data is the
  amount.
- **The recipient (check 7):**
  1. A payload that the SDK hands over decides alone, even if the payee offered other
     addresses. It comes from the request, from the period details the proof message
     names, or from what this app offered this payer at the Private Payment List version
     the proof message names (Paykit spec 7.2, 8.2, 8.4). If an app would refuse that
     payload ([Payment Endpoint Payload](#payment-endpoint-payload)), the proof is refused.
  2. Without a payload, the recipient is any address that this app itself offered for
     USDT, by the method's own record. This is for a public endpoint, or an offer the app
     no longer keeps. An address that another own app offered counts only if this app
     offered it too: otherwise that app checks the proof. So once the payee removes an
     app, its address counts only where a current app offers the same one.

  The check is never skipped: the payer could otherwise prove a transfer to an address
  of its own. If the method can't read its record now, it can't say yet. Whatever
  the method answers, the SDK credits no proof of a list version that this app knows it
  didn't offer this payer, or whose kept offer has no such endpoint (Paykit spec 8.4).
- **The expected amount** is the one the SDK hands over: the request's or the period's
  amount for this endpoint, or the `amount` the proof message states for a payment
  without a request.
- **The expected amount can be in another asset,** and the SDK doesn't refuse that. The
  payer writes the `amount` of a payment without a request, and a request in another
  asset without conversion terms comes with its amount in that asset (Paykit spec 7.2
  step 1). The method has no rate to compare the two by, so it refuses every asset but
  `usdt`: 0.001 `usdt` never pays 0.001 `btc`. Assets are compared exactly and
  case-sensitively (Paykit wire 1.2).
- **Amounts are compared exactly** (Paykit wire 1.2). The event counts millionths of a
  `usdt`, while a stated `amount` can have up to 18 fraction digits. No digit is cut
  off or rounded: a transfer of 5 doesn't pay 5.0000001. The event's amount has 256 bits,
  so an app compares with integers wide enough, or fails when one doesn't fit.
- **The expected amount can be zero,** since a request may ask for `0` (Paykit wire 1.2).
  No transfer shows that such a request was paid, so the method refuses it.
- **A request or a Billing Period** needs at least its amount. More is confirmed.
- **A payment without a request** needs exactly the `amount` the payer stated, since the
  payee records that as the amount paid (Paykit wire 4.10). 5 and 5.0000000 are equal,
  but a transfer of 5 stated as 4 is refused.
- **A transfer refused for its amount or its asset** remains money the payee received,
  and the app shows it as such.
- **Who paid:** the method declares that it states who paid (Paykit spec 7.2, 8.4).
  Checks 2 and 8 show it: the account that sent the transfer signed the Pubky ID of
  the identity that sent the proof message. So for every payment it confirms, the
  method states that this identity paid it. Without the declaration, the payee's app
  keeps nothing of a proof of a payment without a request.
- **Too early or too late** is for the SDK to decide from the confirmed time (Paykit
  spec 7.1, 8.2). The method declares a time tolerance of 2 hours, since an Arbitrum
  block can be dated before the moment it was made. The tolerance applies only to the
  time of the request: a payment can be dated up to 2 hours before it. A deadline, the
  expiry of a destination, and the start and the end of a rate interval are exact
  (Paykit wire 4.9).
- **A refused proof** credits nothing and marks no settlement. A payer who names
  another payer's transfer doesn't keep that payer's own proof from being credited.
- **Several payers** can pay one address the same amount at the same time. Each proof
  names one transfer, and its signature shows whose it is.

### How final a payment must be

This is the payee's setting:

- **On the current chain** is the default. The payment is confirmed as soon as its
  block is on the chain the source reports. The payee risks that a reorganization
  removes a transfer it has already credited, and a credit isn't taken back; waiting
  for `finalized` closes that.
- **`finalized`** confirms only a transfer in a block at or below the chain's
  `finalized` block, which follows Ethereum's finality and takes minutes.

After a reorganization, a bundler can also include the same payment in another
transaction, whose transfer has another settlement ID. Waiting for `finalized` closes
that too. [The payer's side](#the-payers-side) says what it means for a proof already
sent.

### One transfer, one payee

**A transfer is credited to one payee identity.** Within one identity, only one credit
with a settlement mark can apply to a settlement, whatever requests its proofs name
(Paykit spec 13, which names the exceptions). A credit the user confirms by hand, while
the mark can't be written or after a provider loss, can be a second one (Paykit spec 8.1
step 4).

This also holds between the payee's own apps, such as a wallet and a shop's payment
server that take payments at one address. The mark is one for the whole identity (Paykit
spec 6, Settlement marks) and derives from the settlement ID, so every app names it
[byte for byte the same](#the-settlement-id). It holds only for what Paykit credits: an
app takes a request as paid once Paykit has credited it, not because its own check
confirmed the transfer.

Between identities the signature doesn't ensure it: the payer holds the key and can
sign for two payees with the same address. An address should therefore belong to one
payee identity. A service that acts for several payees must not confirm a transfer
for one payee that it confirmed for another. It can keep the payee each settlement ID
was confirmed for, and refuse the proof for any other; it doesn't have to refuse a
shared address.

Two services that don't share such a record can't tell. If two payee identities use
one address at separate services, one transfer can be credited by both.

### Transfers counted outside Paykit v0.2

An app can have counted transfers to this address outside Paykit v0.2, such as for a
checkout of its own. It gave something for such a transfer, and no settlement mark shows
that. The account that sent it can still sign a proof of it, for a request that is open
now. So:

- **Never both at once.** While any app or system of the payee counts transfers to an
  address outside Paykit v0.2, that address isn't offered to v0.2 payers, whether in an app
  record, a list, a request or period details. They get a different address. Nor does any of
  them start to count transfers outside Paykit v0.2 at an address that was ever offered to
  v0.2 payers: it uses a new one. The two keep separate records, so both could count one
  transfer at the same moment.
- **Afterwards, what was counted stays refused.** Once that has stopped for good, the
  address is offered only if every own app that can credit a payment to it, such as the
  payee's wallet for a shop server's request, reads the settlement IDs of the transfers
  counted there, or if the payee can do without them, as below. Its method refuses a proof
  that names one of them (check 10), and can't say yet while it can't read the record. The
  record is kept for good, also in the backup.

**Without the record,** the address can be offered from 2 hours after the last transfer was
counted there, if no own app made a request before then that this address can pay: a request
takes no transfer dated more than the tolerance before it. An app that offers it earlier,
such as right after an update from Paykit v0.1, leaves one gap: the account that sent a
transfer counted in those last 2 hours can use it once more, for a request. Either way, an
older transfer can still be shown as a payment without a request, for which the payee gives
nothing (see below).

If nothing of the payee's ever counted transfers there, there is nothing to do here.

### What an address in use before allows

An address can also have transfers that no app counted: ordinary ones, from before the
payee took Paykit v0.2 payments there or sent by hand since. The account that sent one can
sign a proof of it, and nothing on the chain tells it apart. Nobody else can, and it is
credited once, as above.

- **For a request or a Billing Period,** a transfer counts only if it is dated no earlier
  than the request's time less the tolerance, and no later than its deadline. If the
  payee's user already gave something for it by hand, the payee loses one payment. Showing
  the user which request a transfer paid helps against that.
- **For a payment without a request,** there is no earliest time. The proof can show an old
  transfer as such a payment, with the transfer's own time and the identity that sent it.
  An app that gives something in return for a payment asks for it with a request.

An address used for one request only, and never before, rules both out.

## The payer's side

Before any money moves:

- **Zero:** the app doesn't offer this endpoint for a request or a Billing Period of `0`,
  and makes no payment of `0` without a request. The token accepts a transfer of zero, but
  the payee could never credit it (check 9).

- **Another asset:** the app offers this endpoint for a request or a Billing Period in
  another asset only if an agreed rate prices it in `usdt`: one of the request's fixed
  rates, or one in the period details (Paykit spec 7.2 step 1). Without such a rate it
  doesn't pay here by hand either. The payee could never credit that payment (check 9).
- **Without a request,** the app transfers exactly the `amount` its proof message will
  state.
- **Size:** the app checks that the whole proof message will fit ([Size](#size)).

Then:

1. The app saves the payer's and the payee's identity with the attempt before it
   sends the transfer.
2. It signs once the transfer is confirmed on the chain, when the transaction hash and
   the position of the log are known.
3. While it can't sign yet, the method's outcome is pending, never failed, and the
   transfer is never sent again.

Signing again for the same transfer gives a proof with the same settlement ID, and so
does sending a proof again. Neither pays again, and neither leads to a second credit
with a settlement mark ([One transfer, one payee](#one-transfer-one-payee)).

**A proof can't be replaced.** Once the method has returned a proof for an attempt, the
SDK doesn't ask it for another (Paykit spec 7.2), and the payee's record of a request or
a Billing Period stores only the first proof (Paykit spec 6). So if a reorganization
removes the transaction a proof names, and a bundler includes the payment in another
one, check 3 keeps answering "can't say yet". The payee has the money, but Paykit
doesn't credit it, not even by hand: that also needs the method to confirm the proof
(Paykit spec 8.1 step 4). The payee's app can show the money as received, and the two
settle it outside Paykit.

This is rare on Arbitrum One. An app that wants to rule it out returns the proof only
once the transfer is in a `finalized` block. Until then the outcome is pending, and the
app signs for the transfer that ended up on the chain. The longest completion time its
method declares must cover that wait (Paykit spec 7.2).

## Size

With the five members above and no others, the object is at most 319 bytes as compact
JSON. The whole Payment Proof message may have 16 KiB (Paykit spec 5). An app counts 319
bytes for the proof when it checks the size of the whole message before paying. The
spelling of a stated `amount` counts too, and leading zeros can make it long.

## Trust

The payee trusts its chain source for the receipt, the block and the finalized block.
The proof is a receipt lookup and an account's signature, not a proof of inclusion.

## Vectors

[`fixtures/usdt-payment-proofs.json`](fixtures/usdt-payment-proofs.json) uses public
test keys, and made-up receipts and blocks. It isn't evidence of a live transfer.

| Member | Holds |
|---|---|
| `payloads` | endpoint payloads, with the address of each accepted one and `null` for a refused one |
| `signed` | for each kind of payment, the proof message's members, the typed data, the domain separator, the struct hash, the digest, the signer and the settlement ID |
| `chains` | what the chain source answers |
| `cases` | a proof with the payer, the payee, the expected amount and the chain, and the payee's answer. A case that isn't confirmed names the check above that stops it. `settlement_id` is `null` where the proof names none. `payee_address` is the address in the payload the SDK hands over, or `null` where it hands over none. `offered_addresses` is the method's own record of what this app offered, or `null` while it can't be read; it decides only without a payload. `counted_outside` holds the settlement IDs that this app, or a system whose record it reads, counted outside Paykit v0.2, or `null` while it can't read them; a case without it is of a payee that never counted anything there |
| `one_credit` | one transfer proved twice, to one payee and to two payees of one service |
| `payer_offers` | whether the payer's app offers this endpoint for a request or a Billing Period, by the asset and the amount requested and the agreed rates |
| `times` | confirmed times against a request's time, its deadline, the expiry of its destination and its rates |

Signatures are deterministic (RFC 6979), so an implementation that signs that way
gets the same bytes. A verifier must accept any other valid signature that keeps the
rules above.
