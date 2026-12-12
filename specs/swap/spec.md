# Swaps on Pubky Dispatch (`swap` protocol, v1)

**Status.** Draft for review on
[pubky/paykit-rs#302](https://github.com/pubky/paykit-rs/issues/302). It is the fourth draft of
[coreyphillips/pubky-swap#142](https://github.com/coreyphillips/pubky-swap/pull/142)
(`docs/SWAP_PROTOCOL.md` at `79d3904`), moved onto Pubky Dispatch at
[`009bd93`](https://github.com/pubky/pubky-dispatch/tree/009bd939bc1e9a7e20a1db794373975252b520ea),
the revision `paykit-rs` pins, and corrected for the 20 points of the spec review on `#302`
([comment](https://github.com/pubky/paykit-rs/issues/302#issuecomment-7606511550)). It is outside
Paykit v0.2 conformance: `swap` is a sibling protocol of Paykit on the Dispatch, not part of Paykit.
How a swap pays a Paykit request is Paykit's, in
[`../v0.2/capabilities-and-routing.md`](../v0.2/capabilities-and-routing.md) Section 4.2.

It cites the Pubky Dispatch spec as "Dispatch spec N" and its wire format as "Dispatch wire N", both at
`009bd93`.

## Decisions

| | Decision |
| --- | --- |
| S1 | The protocol is named `swap`. Its kinds are `swap.<name>`, its app record member `protocols.swap`, its collection `swap.swaps`, and its scope roots `swap` and `swap_provide` (Dispatch spec 1, 3.3). It covers Bitcoin swaps between Lightning and an on-chain HTLC that settle by one hash (`atomicity: hash`). Swaps that settle otherwise, such as Orchestra's (`provider_trusted`) or Arkade's VHTLCs (off-chain, or `point` locks), are not this protocol. |
| S2 | Two scopes: `swap` for owners (wallets), `swap_provide` for providers. |
| S3 | Quotes come from the provider's quote endpoint, named in its signed app record: HTTPS, which every wallet supports, or iroh, which a wallet may support. Everything that creates or changes a swap travels over the Dispatch. |
| S4 | Every signed object is a message signed over its exact bytes, as the Dispatch signs messages (Dispatch spec 5.2, 13.2): nothing is canonicalized or rebuilt. A reply names what it answers by the message hash in `refs`. This replaces the third draft's `terms_hash`, `commit_hash` and `contract_hash` (its Section 13.1) and their JCS preimages. |
| S5 | Public prices are optional and indicative. The signed quote sets the terms. |
| S6 | The owner keeps each swap in its own store and in the `swap.swaps` collection on its own Dispatch, written before the commit is sent. A finished swap's record is compacted after 30 days, never deleted (Section 6). |
| S7 | The provider sends `swap.status` on every state change, with `notify` when the owner has to act. |
| S8 | Paying a Paykit request with a swap is Paykit's (S8 of `#142`); this protocol gives it what Section 10 lists. |
| S9 | Bitkit moves from today's iroh wire straight to this one. Swaps funded on today's wire finish there (Section 12). |
| S10 | `liquidity/1` stays a separate protocol for now. |

## 1. Terms

| Term | Meaning |
| --- | --- |
| **Owner** | The identity whose wallet starts the swap and receives its result. Its app holds `swap`. It is the user's own Pubky identity. |
| **Provider** | The identity that quotes and funds swaps. Its app holds `swap_provide`. |
| **Reverse swap** | The owner pays Lightning (a hold invoice) and receives on chain: the provider locks coins the owner claims with the preimage. |
| **Submarine swap** | The owner pays on chain (a lockup) and receives Lightning: the provider pays the owner's invoice and claims the lockup with its preimage. |
| **Lockup** | The on-chain HTLC output, `p2wsh` or `taproot_boltz` (its lock profile), claimable with the preimage or refundable after `timeout_block_height`. |
| **Quote endpoint** | The provider's request and reply endpoint for quotes, named in its app record (Section 4). |
| **Frame** | The signed wrapper that carries `swap.rfq`, `swap.quote` and `swap.refusal` on the quote endpoint, where the Dispatch doesn't (Section 4). |

## 2. Scopes and Dispatch permissions

| Scope | Held by | Sends | Receives | Dispatch permissions | Shared Data Key |
| --- | --- | --- | --- | --- | --- |
| `swap` | Owner apps | `swap.rfq` (quote endpoint), `swap.commit`, `swap.status_request`, `swap.list_request` | `swap.quote` (quote endpoint), `swap.contract`, `swap.status`, `swap.list`, `swap.refusal` | `claims.read`, `claims.write`, `reply.add` | Yes, for `swap.swaps` |
| `swap_provide` | Provider apps | `swap.quote`, `swap.refusal` (quote endpoint), `swap.contract`, `swap.status`, `swap.list`, `swap.refusal` | `swap.rfq`, `swap.commit`, `swap.status_request`, `swap.list_request` | `lists.read`, `lists.manage`, `reply.add` | No |

- **Verifiers check the permissions.** A `swap` app's certificate holds at least `claims.read`, `claims.write` and `reply.add`; a `swap_provide` app's at least `lists.read`, `lists.manage` and `reply.add`; and exactly the union of every scope's needs when the verifier knows every scope in it (Dispatch spec 3.2, "Several protocols in one certificate").
- **The owner needs `reply.add`** to write its reply grant for the provider before its first append, so the provider's answers are admitted (Dispatch spec 7, Reply grants). A wallet holding Paykit scopes has it anyway, so first contact is tested with a wallet holding `swap` alone.
- **The provider's `reply.add`** registers and withdraws invite codes; **`lists.read`** shows whether an owner is admitted or denied; **`lists.manage`** prunes reply grants (Section 4).
- **One certificate.** A wallet holds `swap` beside its Paykit scopes under one App ID. Its signer issues `swap` only once it knows this protocol's scope table (Dispatch spec 3.2, Approval). An app enrolled before that gets `swap` through a renewed certificate its signer approves, which adds the scope and its permissions (Dispatch spec 3.2, Renewal); until then it can't swap.
- **No messages between own apps.** No `swap` kind is sent between own apps; own apps share state through `swap.swaps` and the claim (Dispatch spec 7, Own apps).

## 3. Discovery: the provider's app record

The provider publishes its quote endpoint, and optionally indicative prices, in its app record (Dispatch spec 4.2), on its Dispatch and on its Homeserver, so a wallet reads it without being admitted. A wallet reads it as any public app record (Dispatch spec 4.3): the provider's `identity.json` from the Homeserver and from the provider's Dispatch, the higher version of the two, then the records of the apps it lists, each trusted for at most the identity's record age limit after its `updated_at`.

```json
"accepts": ["swap.commit", "swap.status_request", "swap.list_request"],
"protocols": { "swap": {
  "v": 1,
  "network": "bitcoin",
  "quote": { "https": "https://swap.example.com/swap/v1/quote" },
  "edges": [ {
    "from": "btc-lightning-bolt11", "to": "btc-bitcoin-p2wpkh",
    "min": "25000", "max": "5000000",
    "lock_profiles": ["taproot_boltz", "p2wsh"],
    "indicative": { "base": "0", "ppm": "5000", "onchain": "1500" } } ],
  "features": ["swap-list-v1"] } }
```

- **`quote`** names `https`, a URL, or `iroh`, the provider's iroh node key on `pubky-swap/direct/1`, or both.
- **`https`** must be `https:`, on port 443, with a host whose every address after DNS resolution is globally reachable, connected to the address checked, and no redirects followed: the rule Dispatch spec 6.1 applies to Dispatch origins, which this protocol applies to its own URL. A wallet that finds the URL breaks it skips the provider.
- **Edges** are exact Payment Endpoint Identifiers of the normative table, version `1` (`specs/payment-endpoint-identifier.md` Section 7): `btc-lightning-bolt11` on one side and one of `btc-<network>-{p2tr,p2wpkh,p2sh,p2pkh}` on the other. An edge naming another identifier, such as `btc-bitcoin-p2wsh`, is ignored. Amounts are integer satoshi strings.
- **`indicative`** is a fee formula, `base + floor(a * ppm / 1e6) + onchain`, to rank providers before asking. It binds nothing. A provider that prices per owner leaves it out.
- **`network`** is `bitcoin`, `testnet`, `signet` or `regtest`, and must match the edges.

## 4. Quotes and first contact

The Dispatch admits no unsolicited first message (Dispatch spec 19, decision 1), so the RFQ and the quote go to the provider's quote endpoint, outside the Dispatch.

1. **Compare.** The wallet reads the app records of the providers it knows and asks those whose edges fit. It writes nothing to any of them over the Dispatch.
2. **Ask.** `swap.rfq` goes to the quote endpoint in a frame: over HTTPS as a `POST`, over iroh as one `direct/1` request.
3. **Quote.** The provider verifies the RFQ's frame (below), then answers `swap.quote` or `swap.refusal` in a frame. A quote to an owner its lists don't admit carries an `invite` on the frame (below).
4. **Commit.** The user picks one quote. The wallet writes its record (Section 6) and its reply grant, and appends `swap.commit` to the provider's inbox, presenting the code in `Dispatch-Invite-Code` if it has one. From here on everything goes over the Dispatch.

### 4.1 The frame

```json
{ "v": 1, "kind": "swap.frame",
  "message": "<base64url of the message JSON bytes>",
  "sig": "<base64url Ed25519 signature>",
  "cert": { "body": "<base64url>", "sig": "<base64url>" },
  "invite": "<invite code, on a first-contact swap.quote only>" }
```

- **`message`** is a message with the Dispatch's common fields (Dispatch spec 5.3): `v`, `kind`, `msg_id`, `created_at`, `from`, `to`, `refs` and `body`. Its bytes are kept exactly, so its hash, `hash(message JSON bytes)` (BLAKE3, Dispatch wire 1.5), names it in `refs` as an inbox message's would.
- **`sig`** is the sender app's signing key over `lp("swap/v1/frame", recipient identity, message JSON bytes)`, the recipient being the identity the frame is for, which a reader always takes as its own identity, never from the message: the fields of a Dispatch message signature (Dispatch spec 5.2), under this protocol's label (Dispatch spec 13.2).
- **`cert`** is the sender app's certificate in the Dispatch's carrying form (Dispatch wire 2.2).
- **`invite`** sits outside the signed message, so the owner drops it once used and the stored quote still verifies.
- **Not sealed.** TLS or iroh protects the channel. Over HTTPS the answer is `200` with one frame as `application/json`.
- **Kept messages travel as kept.** A Dispatch message carried inside another message, such as the stored contract in `swap.status`, is not re-signed into a frame: it travels as the owner keeps it (Section 6, Kept messages), the sender app ID, the signature under the Dispatch's message label, the JSON bytes and the certificate, and is verified as a Dispatch message. Only the quote endpoint's messages, which never travel on the Dispatch, are frames.

### 4.2 Checking a frame

A reader checks, in order, stopping at the first failure:

0. A frame is at most 12,288 bytes, over HTTPS and iroh alike, checked before it is parsed; the endpoint answers a larger request with HTTP `413` or by closing the iroh stream.
1. The frame is strict JSON (Dispatch wire 1.1), `v` is 1 and `kind` is `swap.frame`, and `message` parses as strict JSON; its `from` is read only to find the key to check against, and trusted only after step 5.
2. The certificate's body is at most 2,614 bytes, before anything else is read of it; then it verifies with the identity key of the message's `from.identity`, names `from.app_id`, and passes every reader check of Dispatch wire 3.1.
3. The certificate hasn't expired now.
4. `sig` verifies with the certificate's signing key.
5. The message is strict JSON, `v` is 1, `from.identity` and `from.app_id` match the certificate, `to` is the reader's own identity, and `kind` is one the quote endpoint carries in this direction: `swap.rfq` to a provider, `swap.quote` or `swap.refusal` to an owner. An owner also checks that the answer's `from.identity` is the provider it asked and its `refs[0]` is its RFQ's hash.
6. **Standing now:** in the sender identity's `identity.json`, read as Dispatch spec 4.3 says and at most 10 minutes old, the certificate is listed for the app, or is an earlier certificate of a listed app whose renewal is open (`until: null`). A closed renewal or a removed app fails: a frame has no acceptance time to judge them by.
7. The certificate holds the sending scope, `swap` for `swap.rfq` and `swap_provide` for `swap.quote` and `swap.refusal`, and the Dispatch permissions Section 2 requires for it.
8. The body passes its kind's checks (Section 5).

A stored frame is checked again later only historically (Section 6, Verified on use). A request that fails steps 0 to 5 gets an HTTP error (`400`, `401` or `413`) or a closed stream, never a signed `swap.refusal`: the provider signs nothing about a request it hasn't authenticated.

**An unattended provider never acts on the Homeserver copy alone.** Dispatch spec 4.3 states this for a reader acting on public app records; this protocol applies it to the standing check of a frame's sender: if the owner's Dispatch copy of `identity.json` can't be read, the provider answers `swap.refusal` with `identity_unconfirmed`, and registers nothing.

### 4.3 The provider's rules

- **Verify every RFQ.** The provider checks every RFQ's frame before it prices, registers a code or answers anything but a refusal. Per-owner pricing, allowlists and rate limits use the verified owner.
- **Deny first.** It checks its deny list before quoting: a denied owner gets `access_denied`.
- **Fresh RFQs only.** It refuses an RFQ whose `created_at` is more than 5 minutes from its clock, whose `respond_by` has passed, or whose (`from.identity`, `msg_id`) it saw in the last 10 minutes, with `invalid_request`.
- **Invite codes.** When its lists show neither a reply grant nor a kept peer for the owner, it registers a code for this quote with `invite_code.put`: at least 16 random bytes (Dispatch spec 7, Registering), `max_uses: 1`, `expires_at` the quote's `valid_until` (Dispatch spec 7, "One per visit"). A quote to an admitted owner carries none.
- **Bearer codes.** A Dispatch invite code names no identity (Dispatch wire 6.2), so anyone holding it can redeem it. The code travels only in the quote frame, over TLS or iroh, to the verified owner. A commit from any identity other than the quote's `to` is refused (`invalid_request`), and the provider withdraws an unused code once the owner's commit is accepted. A stolen code costs the owner its first-contact admission, not funds: the owner asks for a new quote.
- **Quotas.** It limits quotes per client address and per verified owner, and live codes per owner. Its Dispatch holds at most 1,000 live codes by default (Dispatch spec 6.3); past that it answers `busy`.
- **Pruning.** Once a day it removes the reply grant of each owner that isn't a kept peer, whose last admitted append (`last_used`, or `at` when `last_used` is unset, as after a first-contact redemption, Dispatch wire 7.4.6) is at least 180 days old, to whom it sent nothing in that time, and with whom it holds no swap whose record it must still keep (Section 8). A pruned owner comes back with a new code.

### 4.4 The owner's rules

- **Reply grant every time.** Before the first append of each swap, the owner writes `allow.put` with `reason: "reply"` for the provider. It is idempotent, and a `swap`-only wallet can't read its lists to see whether another own app pruned the grant.
- **The code where it's needed.** An owner holding a code presents it with `GET /directory` and `PUT /peers` at the provider's Dispatch before its first append, which spend no use (Dispatch wire 7.2), and with its first `swap.commit`. A first append refused before the Dispatch commits it (`409 stale_key`, `409 identity_needed`, `429`, `503`) spends no use (Dispatch wire 7.4.3, step 7), so the owner retries it with the same code. Once an append carrying the code is accepted, the owner sends without it.
- **iroh beside HTTPS.** HTTPS is the baseline. A provider on a home node with no public HTTPS endpoint names iroh; a wallet that doesn't speak iroh skips it.

## 5. Message kinds

Every message has the Dispatch's common fields (Dispatch spec 5.3). A reply names the message it answers as `refs[0]`, `hash(message JSON bytes)`. The common `created_at` is the Dispatch's (Dispatch wire 1.6); in bodies, amounts are integer satoshi strings, times are integer Unix seconds, and block heights and counts are integers. `quote_id` and `swap_id` are UUID v4 in lowercase hyphenated form; `dir` is `reverse` or `submarine`. Unknown body members are ignored. Each kind's body below lists its members. A commit, contract, refusal or request is at most 6,144 bytes of JSON, and a quote frame at most 12,288 bytes (Section 4.2). A kept message is then at most about 12 KiB (8,192 bytes of base64url and a certificate of at most 2,614 bytes, carried as Dispatch wire 2.2 says), so one listing entry, its quote frame base64url-encoded too, stays under 41,000 bytes, inside the Dispatch's message cap for the most target apps an identity can have (Dispatch wire 5.1), and a `swap.status` carrying a contract fits too.

| Kind | From, to | Carrier | `refs[0]` | Body |
| --- | --- | --- | --- | --- |
| `swap.rfq` | owner to provider | quote endpoint | none | `dir`, `from`, `to`, `amount_sat`, `respond_by` |
| `swap.quote` | provider to owner | quote endpoint | the RFQ | `quote_id`, `dir`, `from`, `to`, `amount_sat`, `service_fee_sat`, `onchain_fee_sat`, `total_sat`, `fee_rate_sat_vb`, `htlc_timeout_blocks`, `required_confirmations`, `fund_within_secs`, `lock_profiles`, `valid_until` |
| `swap.commit` | owner to provider | Dispatch | the quote | `quote_id`, `lock_profile`, `payment_hash`, `owner_ref`, and `claim_pubkey` (reverse) or `refund_pubkey` and `invoice` (submarine) |
| `swap.contract` | provider to owner | Dispatch | the commit | `quote_id`, `swap_id`, `lock_profile`, `onchain_amount_sat`, `timeout_block_height`, `provider_pubkey`, `lock`, and `invoice` (reverse: the hold invoice) |
| `swap.status` | provider to owner | Dispatch | the commit, or the `swap.status_request` it answers | `quote_id`, `swap_id`, `state`, `detail`, optional `reference`, optional `claimable`, optional `preimage`, optional `contract` |
| `swap.status_request` | owner to provider | Dispatch | none | `quote_id` |
| `swap.list_request` | owner to provider | Dispatch | none | optional `after`, optional `limit` |
| `swap.list` | provider to owner | Dispatch | the `swap.list_request` | `swaps`, optional `next` |
| `swap.refusal` | provider to owner | either | the request it refuses | `code`, `reason` |

- **The quote binds the owner.** Its `to` is the owner, and the commit's sender must be that owner, so a quote is no use to anyone else. Its body's `from`, `to`, `dir` and `amount_sat` repeat the RFQ body's and must match them. `fee_rate_sat_vb` is the rate the on-chain fee was priced at, which the owner uses to size its claim (Section 7.1).
- **Pricing.** Submarine: `amount_sat` is the owner's invoice amount, the lockup is `total_sat`. Reverse: `amount_sat` is the lockup, before the owner's claim fee; `total_sat` is the hold invoice.
- **Checking a contract.** Before it records a contract, and so before funding anything, the owner checks that it answers the commit (`refs[0]`) and the quote, and that:
  - `quote_id` and `lock_profile` are the commit's, and `onchain_amount_sat` is the quote's `amount_sat` (reverse) or `total_sat` (submarine);
  - the quote's `total_sat` is `amount_sat + service_fee_sat + onchain_fee_sat` in both directions, within what the user accepted;
  - `timeout_block_height` is the tip plus the quote's `htlc_timeout_blocks`, within 3 blocks either way;
  - a reverse hold `invoice` is on the quote's network, pays `payment_hash`, asks exactly `total_sat`, and has a final CLTV delta of at most `htlc_timeout_blocks + 72` blocks (Section 7.1, Timing);
  - a submarine commit's `invoice` is on the network, pays `payment_hash`, asks exactly `amount_sat` and has a final CLTV delta of at most 48 blocks, leaving at least 24 of the 72 route blocks (Timeout and confirmation bounds, below) for its hops; the provider checks the same at commit, and the owner again before funding. The provider also refuses at commit (`invalid_destination`) an invoice it can't route to under the cap of Section 7.2, judging the route's expiry at the earliest height it could pay (the tip plus `required_confirmations`), since only it knows its routes. The 48-block cap is stricter than `check_submarine_invoice_cltv` in `swap-common`, which bounds the delta by the time left to the timeout.
- **`lock`** is the lockup the provider built: `{address, script}` for `p2wsh`, `{address, swap_tree}` for `taproot_boltz`. The owner derives the lockup from its own key, `provider_pubkey`, `payment_hash` and `timeout_block_height`, and refuses a contract whose `lock` differs. `p2wsh` is the witness script `OP_IF OP_SIZE <32> OP_EQUALVERIFY OP_SHA256 <payment_hash> OP_EQUALVERIFY <claim_pubkey> OP_CHECKSIG OP_ELSE <timeout_block_height> OP_CHECKLOCKTIMEVERIFY OP_DROP <refund_pubkey> OP_CHECKSIG OP_ENDIF`, with compressed keys and minimal pushes. The claim key is the receiver's (the owner's in a reverse swap, the provider's in a submarine one) and the refund key the funder's. It is `swap-common`'s `build_htlc_script` (`htlc.rs` at 93b9cb0) with the preimage size check added: without it the owner of a reverse swap could claim with a preimage longer than 32 bytes, which no Lightning node accepts, so the provider could never settle the hold invoice. `taproot_boltz` is `BoltzTaprootSwap` (`taproot.rs` at 93b9cb0), whose claim leaf already checks the size; a later revision writes it out here.
- **`invoice`** in the contract is the hold invoice as BOLT11 text. The contract is sealed to the owner, so it needs no separate encryption; the third draft's `invoice_blob` (its Section 13.1) goes, and with it the duplicate member.
- **Whole satoshis.** `btc-lightning-bolt11` counts millisatoshis (`unit = 11`); this protocol quotes whole satoshis, so an invoice whose amount isn't a whole number of satoshis is refused (`invalid_destination`).
- **Funding deadline.** The owner funds within `fund_within_secs` of the contract's acceptance, or never: it broadcasts a submarine lockup, or starts paying a reverse hold invoice, only before then. Past that it sets `unfunded` (Section 6) and funds nothing. The provider's own `fund_within_secs` window starts only once the owner has funded.
- **Submarine invoice lifetime.** The owner and the provider each refuse a submarine invoice that expires sooner than `2 * fund_within_secs + 600 * (required_confirmations + 6)` seconds after the commit, which covers the owner's funding deadline, the confirmations and the provider's payment window, so it can't expire before the provider pays. Since the owner's deadline counts from the contract, not the commit, the owner also checks before it broadcasts the lockup that the invoice still has `fund_within_secs + 600 * (required_confirmations + 6)` seconds left; with less, it sets `unfunded` and funds nothing.
- **Timeout and confirmation bounds.** A wallet refuses a quote whose `htlc_timeout_blocks` is below 72 or above 288, or whose `required_confirmations` is below 1 (2 on `bitcoin`) or leaves fewer than 36 blocks between the lockup's expected confirmation and `timeout_block_height - CLAIM_ABORT_MARGIN`, so a claim always has time to confirm. On a submarine swap it also refuses one that leaves fewer than 102 blocks between the lockup's expected confirmation and `timeout_block_height`: 30 for the provider's claim margins (Section 7.2) and 72 for the outgoing payment's route and final CLTV delta, so a valid quote stays payable. A submarine lockup holds the owner's coins until `timeout_block_height`, at most 291 blocks after the contract (288 plus the 3-block tolerance above), and then until the refund confirms; a reverse swap's Lightning payment can be held for at most the hold invoice's final CLTV delta, `htlc_timeout_blocks + 72` (360 blocks at most), plus its route's deltas.
- **`state`** is the leg status (`pending`, `in_transit`, `delivered`, `refunded`, `failed`, `delivery_failed`), `detail` the provider's swap state (`created`, `lockup_pending`, `lockup_confirmed`, `invoice_pending`, `invoice_paid`, `claim_pending`, `claimed`, `refunded`, `expired`, `failed`). `state: pending` with `detail: created` means the commit is admitted and its contract is being made. `claimable: true` is set once a reverse lockup has `required_confirmations`. `reference` is a txid.
- **`preimage`** only on a submarine swap, from `invoice_paid` on. It gives the owner nothing against the provider: the lockup's claim also needs the provider's key. The owner checks it against `payment_hash`. A reverse swap's preimage is the owner's and never travels.
- **`swap.status` answers a status request with the contract.** The provider answers `swap.status_request` with a fresh `swap.status` that carries, in `contract`, the first `swap.contract` it sent for that quote, as the owner keeps it (Section 4.1, Kept messages travel as kept). A fresh message is judged at its own acceptance (Dispatch spec 11); the stored contract inside it is checked historically (Section 6), so a renewed or replaced provider certificate doesn't make an old contract unverifiable. With no contract yet, `contract` is absent and `state` is `pending`.
- **`swap.list`** carries `swaps`, each `{quote_id, swap_id, dir, state, detail, owner_ref, quote, commit, contract}` and, on a submarine swap once known, `preimage`: `quote` as the frame the owner got, base64url of its exact bytes, `commit` and `contract` as kept, so the owner can check the whole chain from quote to contract. `limit` is 1 to 16, 10 when absent; `after` is the opaque `next` of the previous page. The owner gets only its own swaps, newest first. The provider fills a page only while the message fits `65,372 - 88n` bytes for `n` target apps (Dispatch wire 5.1) and ends the page early when the next swap wouldn't.
- **`owner_ref`** is required: 1 to 63 bytes of printable ASCII. Bitkit's is `bitkit-swap-v4:` and 43 base64url characters.
- **Status requests.** The provider answers a `swap.status_request` only for a quote it issued to the sender; for any other `quote_id` it answers `swap.refusal` with `not_found`, retiring nothing. For its own quote to the sender it answers `swap.status`, or `swap.refusal` with `not_found` when the quote was never committed, which retires it (Section 9.1). It keeps the `quote_id` of every quote it committed, with the owner it was issued to, beyond its 30-day retention, and once the rest is gone answers that owner with `retention_expired`, never `not_found`.
- **Refusal codes** are those of `pubky-swap`'s `CLIENT_ADAPTERS.md`, "Refusal codes" (`not_found`, `access_denied`, `unsupported_route`, `amount_below_minimum`, `amount_above_maximum`, `liquidity_unavailable`, `rate_limited`, `pricing_unavailable`, `quote_expired`, `invalid_destination`, `invalid_request`, `unsupported_protocol`, `internal_error`), plus `busy` (no new owner can be admitted now), `identity_unconfirmed` (Section 4.2) and `retention_expired` (above). `pending` is a status, never a refusal. A wallet acts on `code`, never `reason`.
- **No owner signature** beside the Dispatch's: the message signature binds the commit to the owner's app and identity, and the owner keeps it (Section 6).

## 6. State on the owner's side

**Collection `swap.swaps`** on the owner's Dispatch (Dispatch spec 10.3). Policy: read scope `swap`, write scopes `[swap]`, no create or delete scope, and `"permanent": {"generation": null}`, so no app can delete a swap's record and a missing one raises the rollback alarm (Dispatch spec 10.3.1). Natural key: `lp("swap/v1/swaps", provider identity, quote_id)`, the identity as 32 raw bytes and `quote_id` as its 16 raw UUID bytes. Its collection ID is `derive("pubky-dispatch/v1/collection-id", identity, naming_key, "swap.swaps")` and every `record.put` carries `id_inputs.blinded_key = record_blind(C, natural key)` (Dispatch spec 10.3, 13.3). Value:

```json
{ "v": 1, "provider": "<pubky id>", "dir": "reverse", "quote_id": "<uuid>",
  "quote": "<base64url frame>", "quote_checked_at": "2026-12-11T11:58:00.000Z",
  "commit": "<kept message>", "contract": "<kept message>", "recovered": false,
  "swap_id": "<uuid>",
  "lockup": { "address": "<bech32>", "lock_profile": "p2wsh", "amount_sat": "251200",
              "timeout_block_height": 870144 },
  "state": "in_transit", "detail": "lockup_confirmed", "state_at": "2026-12-11T12:00:00.000Z",
  "owner_ref": "bitkit-swap-v4:<43 base64url chars>",
  "observed": { "funding_txid": "<hex>", "claim_txid": "<hex>" },
  "compacted": null,
  "preimage": "<hex, submarine only>",
  "refusal": null, "unfunded": false, "failed_back": false, "user_resolved": false,
  "paykit": { "attempt_id": "<base64url, 16 bytes>", "claim_key": "<base64url, 32 bytes>",
              "pay_to": { "address": "<bech32>", "amount_sat": "250000" } },
  "final_at": null }
```

- **Written before sending, committed before sending.** The owner writes the record with the quote and the commit to its own store and to `swap.swaps`, and appends `swap.commit` only once a verified answer shows the write committed. It writes the contract and the lockup it derived into the record, in a write that carries a `server_time_in` condition ending at the quote's `valid_until` (Dispatch wire 6.3), so the Dispatch refuses it once the quote has expired by its own clock, and funds nothing until a verified answer shows that write committed, so any own app or restored wallet that finds the swap funded also finds its contract. A `409 conflict` on that fence carries no record (Dispatch wire 7.6): it means the quote expired, so the app stops, never records that contract itself, and never funds. Only the app that wrote the commit records its contract under the fence, and only that app funds it (One funder, below). Another own app that receives the contract leaves its recording to that app; if that app never records it, the quote expires with no contract and nothing is funded.
- **Kept messages.** Each Dispatch message is kept as the signed plaintext and the sender's certificate from the inbox entry (Dispatch spec 8.2): `{"app_id", "sig", "msg", "cert", "accepted_at"}`, with `sig` and `msg` (the exact JSON bytes) in base64url, `cert` in the Dispatch's carrying form (Dispatch wire 2.2) and `accepted_at` the Dispatch's time. The owner's own commit is kept the same way before it is sent, with `accepted_at` null. The quote is kept as its frame, without `invite`, with the time it was checked in `quote_checked_at`; a quote met only in `swap.list` is judged at its own `created_at`, within the Dispatch's 5-minute clock tolerance.
- **`refusal`** is `{"message", "request"}`: the kept `swap.refusal` to the commit, with `request` null, or the kept `swap.refusal` with code `not_found` with, in `request`, the kept `swap.status_request` it answers. Both are verified like any kept message: `refs[0]` names the commit or the stored request, and that request names this `quote_id`. It counts only while the record holds no contract: a refusal or `not_found` that arrives after a contract was recorded changes nothing, and the swap goes on from the chain.
- **`unfunded`** is set to `true` by the funding app when it stops before funding a swap with a contract, as Paykit's checks before the handoff or the funding deadline (Section 5), in either direction, can; that app never funds it afterwards. Together with `refusal`, and a missing contract once `valid_until` has passed in a record last written live (Final, below), it is the evidence that nothing was funded. Set past the timeout under Final (below), by any own app, it says instead that nothing can pay the payee any more; either way it answers `Failed` for the Paykit attempt.
- **`failed_back`** is set to `true` by the funding app of a reverse swap once its own Lightning payment of the hold invoice failed back, as its Lightning method's record of that payment shows, before it answers anything for the swap's Paykit attempt. It counts as evidence only once a fresh read of the swap's claim, after that write committed, shows no claim possibly broadcast (Record before revealing, below). From then on no app claims the lockup: the provider was never paid, and the lockup is its to refund (Section 7.1).
- **`paykit`** names, for a swap that pays a Paykit request, the Paykit attempt, the claim key of the obligation it pays, and the payee's exact output (`pay_to`), so another own app or a restored wallet can find the claim and build the exact-out claim of Section 7.1. `pay_to` is a hint only: before using it an app checks it against the payee's Payment Endpoint as it verifies it itself (Paykit spec 6: no own app can redirect a payment by writing shared state), and refuses to claim to an output that doesn't match. A record rebuilt from a provider's listing has no `paykit` (Section 9.3): its reverse claim pays the owner. The user can mark such a record as paying no Paykit request, which sets `paykit` to `{"attempt_id": null}`.
- **Verified on use, historically.** Before acting on a record an app verifies each kept message: the certificate verifies for its identity and was unexpired at the message's acceptance time (for the quote, the time it was checked; for the owner's commit, its own `created_at`), the signature verifies, the message names this swap (`quote_id`, and `refs[0]` linking contract to commit and commit to quote), and its sender is the record's provider (for the quote and the contract, with a certificate holding `swap_provide`) or owner (for the commit, holding `swap`). A contract the owner first meets inside `swap.status` or `swap.list` is checked the same way, its time being its own `created_at`, which must fall between the commit's `created_at` and the quote's `valid_until`, each widened by the Dispatch's 5-minute clock tolerance (Dispatch spec 11); it is recorded only if it also passes the contract checks of Section 5, the timeout judged against the chain's height at that `created_at`, not today's tip. Recorded before `valid_until`, its write carries the same `server_time_in` fence. One met only after `valid_until` is recorded only after a provider loss (Section 9.3): when the app rebuilds a record lost with the Dispatch provider, or when the record holds no contract and its current version was filled from an upload (Dispatch spec 12.6 step 3) or holds `user_resolved: true` (Several devices, below). It writes that contract without the fence and with `recovered: true`. Otherwise a record written as a live write without a contract past `valid_until` stays as it is, final and unfunded, whatever contract arrives later; nobody funds a recovered contract, since only the app that wrote a contract under the fence funds it, so the record only lets the owner claim or refund a swap that may already be funded. The sender's standing was checked once, when the message was recorded, and is not checked again against later `identity.json` versions (Dispatch spec 8.2). So a provider's later renewal, key replacement or removal leaves its stored quote and contract valid evidence. Before broadcasting anything, the app still checks the provider app is current if it has to talk to it.
- **No secrets.** Reverse preimages and per-commit keys never enter a record or a message; they derive from the wallet seed and `owner_ref`. A submarine `preimage` does enter the record once known: it is the payee's, not the owner's secret, and it is the completion evidence a restored or second device needs after the provider's retention ends.
- **Several devices.** Every write is compare-and-swap on the version read (Dispatch spec 10.3). On `409 conflict` the app merges its change into the record the answer carries and writes again:
  - `provider`, `dir`, `quote_id`, `quote`, `quote_checked_at`, `commit`, `contract`, `recovered` (absent until the contract is written, and written with it), `swap_id`, `lockup`, `owner_ref` and `paykit` are set once, except as compaction (below) replaces them. A write that would change one is a conflict the app doesn't apply: it stops acting on the swap and tells the user. `refusal`, once set, and `unfunded`, `failed_back` and `user_resolved`, once `true`, never change.
  - `state` and `detail` come from the `swap.status` with the later acceptance time, which `state_at` records in the Dispatch's time format (Dispatch wire 1.6).
  - `observed` keeps each txid once seen, `claim_txid` included before its claim is broadcast (Record before revealing, below); a replaced transaction gives way to the one that confirmed. `preimage` is set once and never removed.
  - A write over a record uploaded after a provider loss names it with `record_current`, never by its version alone (Dispatch spec 10.3, 12.6). On an uploaded record with no contract, the first write is recovery's: the app asks the provider (`swap.status_request`, then `swap.list_request`) and writes the recovered contract before any other change. Any own app holding the contract, in its own store or in a newer uploaded copy of this record, may instead write it, also as `recovered: true`, and never funds it again; after either, the record is a live write again and the claim's `observed.claim_txid` write follows as usual. A `not_found` or `retention_expired` there proves nothing about a swap that may have been funded before the loss, so it is never written into an uploaded record. Until then, and for good if the provider can no longer answer, it writes nothing else but `user_resolved: true`, which the user sets on confirming the swap never ran, only after the app has asked the provider as above and recovered no contract, and which counts as evidence of failure, like `refusal`, only while the record holds no contract; once set it still decides where a reverse claim pays (below), contract or not. Since `user_resolved` is written only on such an upload, a record without a contract that holds `user_resolved: true` still counts as an upload, whatever its current version: its missing contract is no evidence, it isn't final, and a contract recovered as above is still recorded. Once its Paykit attempt has resolved and the tip is past the latest timeout the quote allows, such a record is final, but it is never compacted, so a contract recovered later can still be verified and recorded. Once the adapter has answered `Failed` on it, a contract recorded later changes that answer only with evidence of payment (a preimage, or a claim paying `paykit.pay_to`), which the wallet evidence behind that answer rules out. A reverse claim an app builds for a record holding `user_resolved: true` always pays the owner, never `paykit.pay_to`, whatever any device has answered Paykit. The claim that confirms decides the attempt: one with no output paying `paykit.pay_to`'s exact address and amount answers `Failed` at 6 confirmations, and one broadcast earlier that pays it answers `Paid` as usual. Paykit reads `user_resolved` as `Failed` only once the wallet has accounted for any earlier funding (`../v0.2/capabilities-and-routing.md` Section 4.2 item 5).
- **Final, then compacted, never deleted.** A swap is final when it was refused, or a read whose Dispatch service time is past its quote's `valid_until` shows no contract recorded in a record whose current version is a live write, never one filled from an upload after a provider loss; or when, on a reverse swap, the owner's claim or the provider's refund has 6 confirmations, or `unfunded` is set (by the funder before paying, or past the timeout as below), or the funder set `failed_back` while no claim was possibly broadcast (Record before revealing, below); on a submarine swap, the provider's claim or the owner's refund has 6 confirmations, or `unfunded` is set (by the funder before broadcasting, or past the timeout as below); and its Paykit attempt, if any, is resolved. The owner's funder commits a submarine lockup's txid to `observed.funding_txid` before it broadcasts the lockup, and any own app records a reverse lockup's txid there once it sees it. Another app never finalizes a swap as unfunded on the funder's behalf, with one exception: on a submarine swap, once the tip is past `timeout_block_height`, the commit's invoice has expired, so nobody can pay it any more, no lockup was ever seen on chain and no `observed.funding_txid` is recorded, and the owner knows no preimage, any own app may set `unfunded`. Every own app keeps watching that lockup address after `final_at`, and refunds a lockup that confirms later. Likewise on a reverse swap: once the tip is past `timeout_block_height`, the hold invoice has expired, no lockup was ever seen on chain and no `observed.funding_txid` is recorded, and no claim was possibly broadcast (Record before revealing, below), any own app may set `unfunded`; a provider locks nothing after the timeout, since it could refund at once. On a reverse swap only, a lockup whose transaction a conflicting transaction with 6 confirmations has invalidated counts as never seen, so its recorded `observed.funding_txid` doesn't stop this exception. Both post-timeout `unfunded` writes say nothing can pay the payee, so Paykit answers `Failed` on them (`../v0.2/capabilities-and-routing.md` Section 4.2 item 6). Setting `unfunded` doesn't set `final_at`: the app sets `final_at` only once all of the above hold, the Paykit attempt included, which an absent maker's attempt reaches as any orphaned attempt does (Paykit spec 7.2). A record holds the quote frame and two kept messages, each with a certificate, about 10 to 24 KiB sealed, and records count against the identity's 64 MiB record quota as well as its 100,000 live keys (Dispatch spec 6.3, wire 9.2). So 30 days after `final_at`, an app compacts a final record: it replaces `quote`, `commit`, `contract` and `refusal` with their hashes in `compacted` (`{"quote", "commit", "contract", "refusal", "valid_until", "payment_hash", "provider_pubkey", "lock"}`, each hash the Dispatch hash of the exact bytes, `contract`, `refusal`, `provider_pubkey` and `lock` null when there was none, and `valid_until` and `payment_hash` the quote's and the commit's, and `provider_pubkey` and `lock` the contract's, so a late lockup can still be refunded or claimed), keeping every other member. A reader treats a compacted record as the full one: `compacted.contract` and `compacted.refusal` say whether a contract or a refusal was recorded, `compacted.valid_until` is the quote's, and a submarine `preimage` is checked against `compacted.payment_hash`. The permanent policy keeps the key; only its value shrinks (Dispatch spec 10.3.1). A compacted record seals to about 1.5 to 2 KiB, so a few tens of thousands of finished swaps fit one identity's quota beside its other records; a wallet doing more needs that quota raised, as with its live keys. The swap's claim has no deadline, so an app never deletes the record (Dispatch wire 6.8).
- **Seen marks** of `swap.swaps` continue across deletions (Dispatch spec 8.2): no rule here ends them, since records are never deleted.

**One funder.** Only the app that wrote the record's commit, and the contract under the fence, funds the swap, from its own store entry, and a restored app never funds a swap committed before its restore: it resumes only claim or refund. A swap that pays a Paykit request is funded only under Paykit's own attempt on the request (`../v0.2/capabilities-and-routing.md` Section 4.2).

**One driver.** Before it broadcasts a claim or a refund, an app takes the swap's claim (Dispatch spec 10.2). No app claims or refunds a swap whose claim another app holds open, except the funding device while the Dispatch is unreachable (Section 9.2; Departures, below).

- **Claim key:** `blind(lp("swap/v1/claim", provider identity, quote_id))`, with the same encodings as the natural key, so it can't collide with another protocol's claim keys on the identity.
- **`attempt`** with a fresh `attempt_id`, no `deadline`, and `orphan_after`, in whole seconds:
  - reverse: `max(3600, min(21600, 300 * max(timeout_block_height - tip, 0)))`: the lesser of 6 hours and half the time to the timeout, never below an hour; for an attempt opened before any claim was possibly broadcast, at most `300 * (timeout_block_height - CLAIM_ABORT_MARGIN - tip)` instead, with no one-hour floor (No late first claim, below). This is shorter than the driver may keep bumping, on purpose: orphaning only lets another own app take over (Taking over, below) if the driver's device is lost after revealing the preimage, and two drivers bumping claims of one lockup are safe, since at most one confirms. The original driver keeps bumping past it;
  - submarine refund: `86400`.
- **No late first claim.** An attempt for the first claim of a reverse swap gets an `orphan_after` that ends, counting blocks at 300 seconds so a fast run of blocks is covered, no later than `timeout_block_height - CLAIM_ABORT_MARGIN` (above), and none opens with less than 1,800 seconds of it, so from `CLAIM_ABORT_MARGIN + 6` blocks before the timeout. So an attempt that crashes before broadcasting is rarely orphaned inside the abort margin, and if it is, or its successor's user confirms late, the takeover exception (Taking over, below) keeps the successor from broadcasting, where a successor that must treat it as possibly broadcast would reveal the preimage.
- **Bumping reuses the attempt.** An app that bumps its own claim or refund keeps its open attempt; it writes no second `attempt`, which the claim would refuse (`409 conflict`).
- **Fresh identity first.** Immediately before it takes the claim, the app holds a Homeserver read confirming its exact current own `identity.json` less than 60 seconds old (Dispatch spec 4.3, "Before acting on a claim"). Bumping a claim or refund it already broadcast, and claiming or refunding when the Dispatch is unreachable (Section 9.2), never wait on that read or on the Dispatch: one lockup can be spent only once, so bumping is never unsafe, and stopping can lose the swap.
- **Record before revealing.** Before it broadcasts its first claim of a reverse swap, the app writes the claim transaction's txid to its own store and to the record's `observed.claim_txid`, and broadcasts only once a verified answer shows the record write committed; only the funding device driving offline (Section 9.2) broadcasts with the txid in its store alone, and only while it holds no attempt on the claim: an app that has written, or may have written, an attempt sends no first claim until the txid has committed to the record, and a device that broadcast offline commits that txid to the record before it opens any attempt. The abort rule below counts a claim as possibly broadcast whenever its store, the record, the mempool or the chain shows one, or another app holds an open or `unknown` attempt on the claim, or any attempt on it, the app's own included, is restore-uncertain, so neither a crash, a restore from an older backup, an evicted claim nor a takeover can make an app abort while the preimage may be public.
- **No attempt yet.** An app that finds a claim or refund of the lockup with 6 confirmations while the claim holds no attempt (after an offline claim, or a provider refund before any owner attempt) writes its own `attempt` first, then `done` on it. It records a spend already confirmed, acting on nothing. After a provider loss it does so only once its user confirms (Dispatch spec 12.6, step 5).
- **`done`**, basis `owner`, once its own transaction has 6 confirmations, with `evidence_ref` the Dispatch hash (BLAKE3, Dispatch wire 1.5) of that transaction's serialization with witness (BIP 144). Another own app that sees a claim or refund of the lockup with 6 confirmations writes `done` with basis `evidence` and the same `evidence_ref`, after checking the transaction spends the record's lockup (Dispatch spec 10.2 row 3). The Dispatch names the counterparty's confirmation as `evidence`; for a swap the chain's spend of the lockup is that confirmation, which the service doesn't interpret.
- **`failed`**, by the attempt's owner, only when nothing it broadcast can confirm: it broadcast nothing, or another transaction spending the lockup has 6 confirmations. A restored app never writes `failed` for an attempt the restore marked uncertain: this protocol declares no history authoritative across a restore (Dispatch spec 12.4, step 2), so only the chain's 6-confirmation spend settles it.
- **Failed back.** No app broadcasts a first claim of a reverse swap whose record holds `failed_back`; it reads the record fresh, from a verified Dispatch answer after taking the claim, immediately before that broadcast, never from a cached copy. The funding device claiming while the Dispatch is unreachable (Section 9.2) checks its own Lightning record of the payment instead.
- **Abort.** On a reverse swap whose Lightning payment hasn't settled, the driver broadcasts no first claim from `CLAIM_ABORT_MARGIN` (6) blocks before the timeout; when no claim was possibly broadcast (Record before revealing), it writes `failed`. Once any claim is broadcast the preimage is public, and the provider can settle the hold invoice with it, so the driver keeps bumping that claim until it or the provider's refund confirms, settled or not.
- **Taking over.** An app that finds the claim attempted by another app broadcasts nothing. Once the attempt is orphaned it may write `unknown` after its user confirms (Dispatch spec 10.2 row 6) and attempt itself, treating the earlier attempt as a possibly broadcast claim: it never aborts, and claims and bumps as Section 7.1 says. The one exception is a takeover inside `CLAIM_ABORT_MARGIN` blocks of the timeout while the payment is unsettled: if no `claim_txid` is in the record and the mempool and chain show no claim, the earlier driver, which held an attempt and so could broadcast only after that commit, never broadcast, so the successor opens no attempt of its own and broadcasts nothing (No late first claim); the provider's refund settles the claim on evidence. Both drivers then spend the same lockup; at most one transaction confirms.

**Departures from the Dispatch.** This protocol departs from four Dispatch rules on purpose, because a lockup can be spent only once, and stopping can lose the swap:
- **Offline driving.** The funding device claims or refunds while the Dispatch is unreachable, without the claim and without a fresh `identity.json` read (Dispatch spec 10.2, 4.3). Another device can't see that, so both may spend the lockup; at most one spend confirms.
- **Bumping.** An app bumps a claim or refund it already broadcast without waiting on the Dispatch or a fresh read.
- **Short reverse `orphan_after`.** A reverse claim's `orphan_after` is shorter than the longest the claim can take (Dispatch spec 10.2), so another own app can take over from a lost driver in time (Taking over, above).
- **Trusted record members.** An app trusts `unfunded`, `failed_back`, `user_resolved`, a missing contract past `valid_until` in a record last written live, `refusal`, `observed` and `compacted` as written by its own `swap` apps, though Dispatch spec 8.2 has apps trust no record for its writer alone. A `swap` app is part of the wallet that holds the swap's keys and funds, so one that lies can already spend. A funder that goes offline before publishing `failed_back` lets another app claim a lockup whose payment failed back; that costs only the provider, and Paykit never answers `Failed` without the published `failed_back`, so it can't pay twice. Paykit's `Failed` answer for a swap rests on this (`../v0.2/capabilities-and-routing.md` Section 4.2).

## 7. Flows

### 7.1 Reverse (owner pays Lightning, receives on chain)

1. The owner reads the providers' records, asks the fitting ones for quotes, and the user picks one. Quotes last at most 300 seconds.
2. The owner writes its record and its reply grant, and appends `swap.commit`, with the code on first contact.
3. The provider creates the hold invoice and appends `swap.contract`.
4. The owner checks the contract (Section 5), records it with the lockup, and pays the hold invoice.
5. Within `fund_within_secs` of the payment being accepted, the provider funds the lockup and sends `swap.status` (`in_transit`, `lockup_pending`, the funding txid in `reference`). At `required_confirmations` it sends `swap.status` with `claimable: true` and `notify`.
6. The owner checks the chain itself: the lockup pays at least `onchain_amount_sat` to the address it derived, with at least `required_confirmations`. `claimable` only tells it when to look. Then, unless its payment failed back (Section 6, `failed_back`), it takes the claim and claims. The provider sees the preimage, settles the hold invoice and sends `swap.status` (`delivered`, `claimed`) with `notify`.

- **Timing.** The hold invoice's final CLTV delta is `htlc_timeout_blocks + REFUND_CONFIRM_BLOCKS + LN_HOLD_EXPIRY_DELTA + REVERSE_LATE_PAYMENT_SLACK` = `144 + 18 + 24 + 30 = 216` blocks at the defaults (`pubky-swap` `timelock.rs`). It bounds how long the owner's Lightning payment can stay held. Once the payment has settled it bounds nothing: the claim then races only the provider's refund.
- **Before its first claim,** while the payment is unsettled, the owner broadcasts no claim from `CLAIM_ABORT_MARGIN` blocks before the timeout, and the hold invoice fails back.
- **Once a claim is broadcast,** the preimage is public and the provider can settle the hold invoice with it, so the owner never stops: its claim outbids an unconfirmed refund at any fee, past any fee cap, until its claim or the provider's refund confirms, since stopping forfeits the settled payment (the rule `capabilities-and-routing.md` Section 4.2 states).
- **Exact amount under fee bumps.** When the claim pays someone else, such as a payee, the payee's output stays exact. The owner sizes the lockup as the payee's amount plus a claim fee budget at a rate above `fee_rate_sat_vb`, and its claim pays the payee exactly and the rest of the budget to the owner as change above the dust limit. A bump lowers the change only, and never below the dust limit, so the change output stays and a child can always spend it. Past the budget, a child transaction spending the change adds the owner's own coins (CPFP). A wallet without on-chain coins has no CPFP: it sizes the budget for the highest rate it will pay, and a payee route whose budget can't cover it isn't offered. Building these claims in bitkit-core is part of its mainnet readiness (Section 12).

### 7.2 Submarine (owner pays on chain, receives Lightning)

Steps 1 to 3 are the same, with `refund_pubkey` and `invoice` in the commit and the invoice checks of Section 5. The owner records the contract and the lockup, then funds the lockup. At `required_confirmations` the provider pays the invoice within `fund_within_secs`, and only when a fresh read of the tip leaves room to claim: `check_submarine_before_pay` passes, and every outgoing HTLC's absolute expiry is at most `timeout_block_height - PROVIDER_MIN_CLAIM_WINDOW - 12`, the 12 blocks covering the confirmation of an unresolved HTLC's timeout spend, during which the payee can still settle on chain (BOLT 3, offered HTLC outputs), enforced on the HTLC itself, not as a limit relative to the tip when routing (the bound `submarine_cltv_budget` in `swap-common` `timelock.rs` at 93b9cb0 computes from one tip read), so the payee's settlement, which reveals the preimage, leaves at least `PROVIDER_MIN_CLAIM_WINDOW` (18) blocks to claim before the owner's refund opens, unless the HTLC's timeout spend stays unconfirmed past those 12 blocks, a risk that falls on the provider alone. With no budget left it doesn't pay. A payee settlement later still, past that margin, costs only the provider: an owner that hasn't learned the invoice was paid refunds after `timeout_block_height`, and the owner and payee lose nothing. An owner that learns it was paid, as below, before it broadcasts its refund never refunds. It then sends `swap.status` (`delivered`, `invoice_paid`) with `preimage` and `notify`, then claims the lockup. If the invoice is never paid, the owner takes the claim and refunds after `timeout_block_height`. **Once the invoice is paid, the owner never refunds**, even while the provider hasn't claimed: the lockup is the provider's. It counts the invoice paid when the provider's `swap.status` carries a preimage matching `payment_hash`, the provider's claim on chain reveals one, or, for an invoice of the owner's own, its Lightning node shows the invoice settled. Holding the preimage of its own invoice proves nothing: it had it before funding.

## 8. Status, wakes and retention

- **Every state change** goes to the owner's inbox as `swap.status`.
- **`notify`** only when the owner has to act or learn an outcome: `claimable`, `delivered`, and the terminal states. At most three per swap, well inside the Dispatch's 20 notifying writes a minute per sender (Dispatch wire 9.4).
- **Retention.** The provider stores each quote before it sends it, and keeps each swap's quote frame, kept commit, first contract and outcome, a submarine preimage included, for 30 days after the swap ends, answering `swap.status_request` and `swap.list_request` from them; after that it keeps only the committed `quote_id` with the owner identity it was issued to, so it still tells that owner `retention_expired` and anyone else `not_found` (Section 5, Status requests).

## 9. Recovery

### 9.1 The provider accepts the commit, but the owner misses the reply

- **A stable reference before sending.** The record names the swap by `quote_id` before the commit goes out, and committed before it (Section 6).
- **First, the inbox.** The contract waits in the owner's inbox until its apps' cursors pass it; an app that lags gets a `missed` item instead (Dispatch spec 6.3, 8.2).
- **Then ask.** With no contract or refusal within the time the owner allows, or after a `missed` item that may have covered it (Dispatch spec 8.2), the owner sends `swap.status_request`. `contract` in the answer settles it.
- **Or send the commit again,** when the append may not have been accepted: the same signed bytes and `msg_id`, so the contract's `refs[0]` always names the commit the record holds. The provider's Dispatch recognizes an exact envelope retry while it still holds the entry (Dispatch spec 6.1), and the provider app drops a re-sealed copy by its processed (sender, `msg_id`) pairs (Dispatch spec 11, wire 5.1). So once an append was accepted only `swap.status_request` recovers the contract, and the provider still keeps its own idempotency by `quote_id`. The provider refuses a different commit for a quote it has already committed (`invalid_request`).
- **What proves no swap.** Only a `swap.refusal` with `not_found` to an authenticated `swap.status_request` shows no swap exists, because a provider that answers `not_found` for a `quote_id` also retires it: any later commit for that quote, such as one still in flight, is refused (`quote_expired`). The owner records the answer as the swap's `refusal`. A `403 not_admitted` proves nothing: the provider's deny list, or a reply grant pruned after the code was spent, refuses the same way after a swap was created (Dispatch spec 7). An owner refused `403 not_admitted` with and without its code holds the swap as unknown, takes no new quote for the same payment, and tells the user.
- **Never a second swap for the same payment** while the first may exist.

### 9.2 The Dispatch is unreachable after funds are locked

Before it funds anything the owner holds, in its own store, the kept quote, commit and contract, the `owner_ref` and the lockup. Claim and refund need only the chain. The funding device broadcasts a first reverse claim offline only while it holds no attempt on the claim (Section 6, Record before revealing); a device stopped between its attempt and the `claim_txid` commit sends nothing and loses the swap to the timeout, its payment failing back:

- **Reverse.** The owner watches the lockup, claims once it has `required_confirmations` and at least `onchain_amount_sat` to the derived lockup, unless its own payment failed back, and broadcasts no first claim from `CLAIM_ABORT_MARGIN` blocks before the timeout while its payment is unsettled. Without the Dispatch it misses `claimable`, so it checks the chain whenever the wallet runs.
- **Submarine.** The provider's claim reveals the preimage on chain. With no claim by `timeout_block_height` and no preimage, the owner refunds.

Without the Dispatch the owner's devices can't take the claim, so only the device that funded the swap drives it (Section 6, Departures). A lost device while the Dispatch is unreachable loses a reverse swap to the timeout (the Lightning payment fails back), unless it had already broadcast a claim: that claim exposed the preimage, and if it then leaves the mempool, no other device knows to bump it, so the provider can settle and refund. This is the cost of the Offline driving departure (Section 6); a submarine refund has no deadline and waits.

### 9.3 Restore

- **A lost device isn't restored** (Dispatch spec 12.4, "First, is the previous device still yours?"). The user revokes its app and enrolls the new device as a new app (Dispatch spec 12.2, 12.1). The new app gets the naming key and the `swap` scope key in its approval, reads `swap.swaps`, verifies the kept messages (Section 6), re-derives each swap's secrets from the seed and `owner_ref`, and resumes.
- **A restore** (a device still held, or known wiped) first authenticates the naming key (Dispatch spec 12.4, step 1), then reads `swap.swaps` and the swaps' claims before anything else, in reconcile mode, which makes no new claim attempt until it has fetched the records and claims, marked uncertain any own attempt missing from its journal, and rebuilt its state (Dispatch spec 12.4).
- **Held messages.** After that first read the app releases or withdraws each `swap.commit`, `swap.status_request` and `swap.list_request` the restore held (Dispatch spec 12.4): every pre-restore `swap.commit` is withdrawn, whether the restore held it or the store and backup both still owe it, since a restored app never funds a swap committed before its restore (Section 6, One funder). Held `swap.status_request` and `swap.list_request` messages are released without re-adding a reply grant; the app writes the grant again only where a record it reads now shows a funded swap still in progress (the current evidence Dispatch spec 12.4 asks for).
- **After a provider loss,** every swap whose claim could have been attempted at the lost provider is uncertain: no automatic claim or refund attempt, and a manual one only after the user confirms (Dispatch spec 12.6, step 5). The chain settles it: a claim or refund of the lockup with 6 confirmations is `done` on evidence.
- **Swaps with no record.** A record commits before its commit is sent, so every swap has one, unless it was lost with a Dispatch provider (Dispatch spec 12.6). Those, and swaps made on today's iroh wire, are found through `swap.list_request` to the providers the wallet used, matched by `owner_ref`. Each listing entry carries the quote frame and the kept commit, with a submarine swap's invoice and refund key, so it rebuilds both directions, recording the contract as `recovered` (Section 6). A rebuilt record names no Paykit attempt: its reverse claim pays the owner, and Paykit's side waits for the user (`../v0.2/capabilities-and-routing.md` Section 4.2).

## 10. What paying with a swap needs (the Paykit side)

Paykit specifies how a swap pays a request (`capabilities-and-routing.md` Section 4.2). This protocol gives it:

- **A name before the commit:** `quote_id`, and the `swap.swaps` record naming the Paykit attempt in `paykit.attempt_id`, committed before the commit is sent.
- **The commit's idempotency** by `quote_id` (Section 9.1), used by Paykit's staged commit stage, never by the funding handoff.
- **Completion evidence the payer verifies itself:** a reverse claim's output to the payee with 6 confirmations, or a submarine preimage matching the payee's invoice, kept in `swap.swaps`.
- **What proves nothing:** a provider's `swap.status`, `swap.list` or `not_found` is never Paykit history, and a provider's failure status never lets the payer write `failed` once funds may have moved (`#302`).
- **The horizon:** `htlc_timeout_blocks` and `fund_within_secs` in the quote, from which Paykit sizes the attempt.

## 11. Security and privacy

- **Admission.** A provider's Dispatch admits an unknown owner only with a code from a quote it issued to that verified owner. A stolen code costs the owner admission, not funds (Section 4.3).
- **Abuse.** The provider verifies and rate-limits every RFQ before registering a code; both Dispatches rate-limit admitted senders (Dispatch spec 7).
- **Signatures.** The provider signs with its app's signing key, taken from its certificate. An app's signing key never changes: replacing it means a new app and the old one's removal (Dispatch spec 3.1, 12.1, 12.2). Kept messages stay verifiable through that (Section 6).
- **Who learns what.** The owner uses its own Pubky identity, not today's anonymous swap key, so the provider learns which Pubky profile swaps with it, and how much. The quote endpoint learns the client's network address and the owner each RFQ names, for every provider asked. The provider's Dispatch operator learns which identities commit to it (reply grants, invite code hashes and their use). The owner's operator learns that the owner writes to the provider (its reply grant), and, from the scope `swap` visible on every `record.put`, that it keeps swap records, how many and when (Dispatch spec 15). Contents are sealed.
- **Replay.** Receiving apps drop repeats by (sender, `msg_id`) (Dispatch spec 11); the provider dedupes RFQs for 10 minutes and keeps commits idempotent by `quote_id`.

## 12. Transition

- **Swaps funded on today's wire finish there.** The provider keeps answering the native `SwapMessage` wire over iroh for every swap created on it until the swap ends and its 30-day retention passes. Claims and refunds need only the chain.
- **Two identities in bitkit-core.** Today bitkit-core swaps under an anonymous key derived from the wallet seed (`bitkit/pubky-swaps/identity/v1`). New swaps use the user's Pubky identity on the Dispatch; the old key stays, for listing and status only, until no swap made under it is within its provider's retention. A wallet without a Pubky identity can't make new swaps.
- **Record before commit.** bitkit-core today writes `<swap_id>.json` only after the contract arrives, and keeps it out of the backup. It moves to writing by `quote_id` before the commit, in its own store and in `swap.swaps`.
- **Certificate renewal.** An existing Bitkit app adds `swap` through a renewed certificate its signer approves (Section 2). Pubky Ring, as a signer, issues `swap` once it knows this protocol.
- **Mainnet readiness** stays a separate step: exact-out claims with change and fee bumping (Section 7.1), `taproot_boltz`, and the submarine direction. Until then swaps stay off on mainnet, as today.
- **Retired** once no client uses them: terminal status over Homeserver DMs, the wake grant for `swap.claimable`, the Capability Descriptor under `/pub/paykit/ext/`, and the `paykit-cap/subkey/v1` delegation.

## 13. Open questions

1. **Bound invite codes.** A Dispatch invite code bound to one identity would remove the stolen-code case of Section 4.3. That is a Dispatch change, raised there if reviewers want it.
2. **More provider types.** A protocol per type, or one shared protocol for Lightning services (S10).

## Changes from the third draft

Each closes a point of the review on `#302`:

- **Collection and claim key (points 1, 2):**
  - the collection is `swap.swaps`, with opaque IDs and record blinds;
  - the natural key and the claim key are `lp` of the provider identity and the raw `quote_id`, under `swap/v1/` labels.
- **Frame checks (point 3):** the certificate size cap comes first; standing is judged now; the envelope checks are spelled out; `swap_provide` is required on `swap.refusal`.
- **Signing keys and restore (points 4, 5):**
  - a key change is app replacement;
  - kept messages verify historically;
  - lost devices enroll a new app, and restores authenticate the naming key, use reconcile mode and release held messages;
  - writes after a provider loss use `record_current`;
  - the 60-second identity check comes before broadcasting;
  - records are never deleted (Dispatch wire 6.8);
  - the privacy note covers visible scopes.
- **First contact (points 6, 7, 8):**
  - every RFQ is verified before a code is registered, and replay windows are set;
  - URL rules apply to the quote endpoint;
  - providers never fall back to the Homeserver copy of `identity.json`;
  - bearer codes are handled;
  - `403 not_admitted` proves nothing;
  - codes go with directory and peers reads, and a failed first append is retried with the code;
  - providers check their deny list, and pruning falls back to `at`;
  - owners write their reply grant every time.
- **Exact bytes (point 9):**
  - the JCS hashes give way to exact-bytes message hashes;
  - `invoice_blob` goes;
  - the frame signature input is pinned;
  - atomicity is `hash` only.
- **Wire shapes (points 10-13):**
  - `invite` moves onto the frame;
  - `body.owner` and `offer_id` go, and `fee_rate_sat_vb` is in the quote;
  - `swap.status_request` is answered by `swap.status` carrying the kept contract;
  - `swap.list` has a limit, string amounts, kept contracts and a page that fits the cap;
  - `owner_ref` is at most 63 bytes.
- **Fee bumping (point 14):** a settled claim never stops; the budget covers wallets without coins.
- **Timings (point 15):** `orphan_after` has a positive floor; attempts are reused; another app settles the claim on evidence; the 216-block arithmetic is corrected.
- **Submarine (point 16):** a minimum invoice lifetime; 6 confirmations; the preimage is kept in the record and blocks a refund; restore wording.
- **Identifiers (points 17, 18):** endpoint identifiers come from the normative table; amounts are whole satoshis only; S1 is scoped to Bitcoin L1 HTLC swaps.
- **Paykit and Bitkit (points 19, 20):**
  - Section 10 points at Paykit's staged seam;
  - Section 12 adds the two-identity cutover, writing the record before the commit, certificate renewal and the mainnet prerequisites.
