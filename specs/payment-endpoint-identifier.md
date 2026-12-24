# Paykit Payment Endpoint Identifier Specification

| Field       | Value                                      |
| ----------- | ------------------------------------------ |
| Status      | Draft                                      |
| Version     | 0.2                                        |
| Last updated| 2026-12-10                                 |
| Repository  | <https://github.com/pubky/paykit-rs>       |

## Abstract

This document specifies the naming convention and normative per-identifier facts
for *Payment Endpoint Identifiers* in Paykit: short, structured strings that
name an unambiguous way for a payee to receive value. It defines:

1. The recommended three-segment identifier grammar and payload convention.
2. A versioned normative identifier facts table (Section 7) binding each
   listed identifier to its canonical asset, smallest unit, and network (where
   the identifier names one), together with an informative list of settling
   proof profiles, so independent wallets and routers agree on what an
   identifier means for automatic routing.

The intent is to give implementers and downstream bindings (Swift, Kotlin) a
single, consistent vocabulary to exchange, so that a payer and payee who
independently support "`btc-lightning-bolt12`" can recognise each other without
side-channel coordination.

## 1. Status of this document

Paykit's core protocol layer enforces only the structural syntax checks performed
by [`PaymentEndpointIdentifier`](../paykit-lib/src/identifiers.rs) (ASCII
alphanumeric, `-`, `_`, `.`; max 64 characters; no path traversal; reserved
Paykit storage values are rejected; Paykit wire 1.4). Paykit never executes a
rail and never interprets Payment Endpoint Payloads or verifies proofs on the
wire.

The three-segment naming convention in Sections 4-6 is recommended for
interoperability and required by Paykit v0.2 for requests with conversion terms
(Paykit wire 1.4).

Section 7 publishes the **normative identifier facts table** (`table_version`)
for `asset`, `unit`, and `network` per identifier. Routers choosing among
candidate routes automatically (such as `paykit-router`) MUST treat Section 7's
`asset`, `unit`, and `network` columns as normative: an identifier that is
absent from the table, or whose entry was added in a table version newer than
the reader supports, is ineligible for automatic routing. This table does
not alter Paykit v0.2 Allowances (Paykit spec 8.3, Paykit wire 4.15), which may
use any `terms.asset` and `allowed_payment_endpoint_identifiers` supported by
the wallet's payment method; user-initiated payments by hand likewise work for
any valid `PaymentEndpointIdentifier` the host's payment method supports.

The `settling_proofs` column and Section 7.4 are **informative** until
individual proof profiles and `paykit-features/1` are specified under
`specs/v0.2/`. The Paykit specification defines no proof format and no settlement
ID of its own (Paykit wire 1.5): each payment method's document does, today
[Bitcoin payment proofs](bitcoin-payment-proofs.md) and
[USDT payment proofs](usdt-payment-proofs.md).

## 2. Conformance

The key words **MUST**, **MUST NOT**, **SHOULD**, **SHOULD NOT**, and **MAY**
in this document are to be interpreted as described in [RFC 2119] when, and
only when, they appear in all capitals.

## 3. Terminology

- **Payment Endpoint Identifier** (or *identifier*): the string that names a
  Payment Endpoint type. Identifiers that follow this recommended convention
  use three segments, e.g. `btc-bitcoin-p2tr`. In the
  Paykit library this is represented by the `PaymentEndpointIdentifier` type.
- **Payment Endpoint Payload**: the UTF-8 payload stored alongside the
  identifier, describing the specific payee handle for a Payment Endpoint of
  that type. Paykit stores and transports this payload opaquely.
- **Asset**, **Rail**, **Endpoint Format**: the three positional segments of a
  Payment Endpoint Identifier that follows this recommended convention, defined
  in Section 5.
- **Segment**: one positional component of an identifier, delimited by `-`.

Paykit's higher-level terms (*Payment Method*, *Payment Endpoint*,
*Payment List*) are defined in the top-level [THESAURUS](../THESAURUS.md);
this specification does not redefine them.

## 4. Grammar

A Payment Endpoint Identifier following this recommended convention is a
three-segment string of the form `{asset}-{rail}-{endpoint_format}`.

```abnf
identifier      = asset "-" rail "-" endpoint-format
asset           = 1*segment-char
rail            = 1*segment-char
endpoint-format = 1*segment-char
segment-char    = %x61-7A / DIGIT         ; lowercase a-z or 0-9
```

The following rules apply:

1. All three segments MUST be present and non-empty.
2. Each segment MUST consist of one or more characters from the lowercase
   ASCII alphabet (`a`–`z`) and decimal digits (`0`–`9`).
3. The only separator between segments is the hyphen `-`. A segment MUST NOT
   itself contain a hyphen, underscore, dot, or any other punctuation.
4. Identifiers are compared byte-for-byte. Implementations MUST NOT perform
   case folding, Unicode normalisation, or alias resolution when matching.

## 5. Segments

### 5.1 Asset

The *asset* segment names the unit of value being transferred.

- For cryptoassets, use the lowercased ticker (`btc`, `usdt`, `eth`).
- For fiat, use the lowercased [ISO 4217] code (`usd`, `eur`, `gbp`).
- The asset segment MUST NOT encode the chain or token standard; the rail
  segment disambiguates those.

### 5.2 Rail

The *rail* segment names the settlement system carrying the asset. Examples:

- Base chain: `bitcoin`, `ethereum`, `solana`, `tron`.
- Bitcoin test networks (normative rail values, Section 7): `testnet`, `signet`,
  `regtest`.
- Layer-2 or off-chain: `lightning`, `liquid`, `arbitrum`.
- Fiat network: `sepa`, `ach`, `fps`.
- Custodial provider: `revolut`, `cashapp`, `wise`.

For on-chain Bitcoin endpoints, the rail segment MUST name the network explicitly
using one of the four normative values: `bitcoin` (mainnet), `testnet`, `signet`,
or `regtest`. Testnet4 defines neither a normative rail value nor a BOLT11
currency in table version 1 and is therefore not automatically routable.

When a rail is commonly written with an internal space or hyphen (e.g.
"Faster Payments"), collapse it to a single lowercase token (`fps`) rather
than introducing intra-segment punctuation.

### 5.3 Endpoint Format

The *endpoint format* segment names the handle format on that rail
(`p2tr`, `bolt11`, `bolt12`, `address`, `iban`, `tag`).

When a rail has a single canonical address format, use `address` rather than
inventing a more specific name. Reserve distinct Endpoint Format values for
rails that genuinely expose multiple incompatible formats (for example,
Bitcoin's `p2wpkh`, `p2tr`, and so on).

Whichever name is used, authors SHOULD still name it explicitly, so that
future formats on the same rail can be added as new identifiers without
ambiguity or breaking changes.

## 6. Examples

### 6.1 Valid

```
btc-bitcoin-p2tr
btc-lightning-bolt11
btc-lightning-bolt12
usdt-ethereum-address
usdt-tron-address
usdc-solana-address
usd-revolut-tag
eur-sepa-iban
gbp-fps-sortcode
```

### 6.2 Invalid

| Identifier                     | Reason                                  |
| ------------------------------ | --------------------------------------- |
| `Btc-bitcoin-p2tr`             | Uppercase characters are not permitted. |
| `usdt-ethereum`                | Endpoint Format segment is missing.     |
| `gbp-faster-payments-sortcode` | Rail segment contains an internal `-`.  |
| `usd-revolut-pay_link`         | Underscores are not permitted.          |
| `-btc-bitcoin-p2tr`            | Empty leading segment.                  |
| `btc--p2tr`                    | Empty middle segment.                   |

## 7. Normative Identifier Facts Table

For automatic routing and amount rounding to agree across independent
wallets, payer and payee MUST agree on three normative facts for each listed
Payment Endpoint Identifier: its `asset`, its smallest `unit`, and its
`network` (where the identifier names one). In Paykit v0.2, `paykit-sdk`
already relies on payer and payee agreeing on the smallest unit
(`Rail::fraction_digits` and `paykit_lib::amount_for_endpoint`; Paykit spec 7.2
step 1, Paykit wire 1.2). The `settling_proofs` column and Section 7.4 record
the intended proof-profile mapping **informatively** until those proof profiles
and `paykit-features/1` are specified under `specs/v0.2/`. Two of the direct
profiles, `bitcoin-onchain-script` and `bitcoin-bolt11-preimage`, are specified in
[Bitcoin payment proofs](bitcoin-payment-proofs.md).

### 7.1 Versioning and Automatic-Routing Eligibility

- **Table version (`table_version`):** a positive integer starting at `1`. Each
  row records the table version (`added_in`) that introduced it.
- **Immutability and profile evolution:** once published, an entry's `asset`,
  `unit`, `network`, and unadvertised direct rail proof profiles MUST NOT
  change. Introducing incompatible semantics or new direct rail proof
  requirements requires minting a new identifier (Section 9) rather than
  mutating an existing row, so an older payee never refuses an honest payment
  under an identifier both sides treat as eligible. Only explicitly advertised
  route proof profiles (requiring payee opt-in via `paykit-features/1`) may be
  appended to an existing row when `table_version` increments (or, if a later
  table version adds direct profiles, each profile MUST carry its own
  `added_in` version). Adding new identifiers increments `table_version` by 1.
- **Automatic-routing eligibility (routers):** a router supporting
  table version `V` (such as `paykit-router`) MUST treat an identifier as
  eligible for automatic route selection only if the identifier appears in the
  table with `added_in <= V`. This rule scopes automatic routers only and
  does not restrict Paykit spec 8.3 Allowances (Paykit wire 4.15), which remain
  governed by their `terms.asset` and `allowed_payment_endpoint_identifiers`.
- **Missing or newer entries:** an identifier that is missing from the table, or
  whose entry has `added_in > V`, MUST be treated as ineligible for automatic
  routing. A user-initiated payment by hand to that identifier still works
  if the host's payment method supports it.

### 7.2 Column Definitions

| Column | Status | Type | Meaning |
| --- | --- | --- | --- |
| `identifier` | Normative | string | Exact Payment Endpoint Identifier compared byte-for-byte (Section 4, rule 4). |
| `added_in` | Normative | integer | Table version (`>= 1`) in which this entry became normative. |
| `asset` | Normative | string | Canonical lowercase `Asset` code matching Paykit wire 1.2 (for example `btc`). |
| `unit` | Normative | integer (`0..=18`) | Decimal fraction digits of the smallest unit paid on this endpoint (`Rail::fraction_digits`): `8` for satoshis (`10^-8 btc`), `11` for millisatoshis (`10^-11 btc`). Payer and payee MUST use this exact value when rounding amounts (`amount_for_endpoint`, Paykit spec 7.2 step 1). |
| `network` | Normative | string or `-` | Normative settlement network named by the identifier (`bitcoin`, `testnet`, `signet`, `regtest`), or `-` (`null`) when the identifier is network-agnostic and the payload or wallet rail fixes the network (such as Lightning invoices/offers). |
| `settling_proofs` | Informative | list of strings | Planned proof profiles that settle a payment to this identifier once specified under `specs/v0.2/`. Direct rail profiles require no payee advertisement; route proof profiles marked *(if advertised)* will require payee opt-in in `paykit-features/1` (Section 7.4). |

### 7.3 Table (Version 1)

Current `table_version`: `1`

| `identifier` | `added_in` | `asset` | `unit` | `network` | `settling_proofs` |
| --- | --- | --- | --- | --- | --- |
| `btc-lightning-bolt11` | `1` | `btc` | `11` | `-` | `bitcoin-bolt11-preimage`, `routed-fill-v1` *(if advertised)* |
| `btc-lightning-bolt12` | `1` | `btc` | `11` | `-` | `bitcoin-bolt12-preimage`, `routed-fill-v1` *(if advertised)* |
| `btc-lightning-lnurl` | `1` | `btc` | `11` | `-` | `bitcoin-bolt11-preimage`, `routed-fill-v1` *(if advertised)* |
| `btc-bitcoin-p2tr` | `1` | `btc` | `8` | `bitcoin` | `bitcoin-onchain-script`, `routed-fill-v1` *(if advertised)* |
| `btc-bitcoin-p2wpkh` | `1` | `btc` | `8` | `bitcoin` | `bitcoin-onchain-script`, `routed-fill-v1` *(if advertised)* |
| `btc-bitcoin-p2sh` | `1` | `btc` | `8` | `bitcoin` | `bitcoin-onchain-script`, `routed-fill-v1` *(if advertised)* |
| `btc-bitcoin-p2pkh` | `1` | `btc` | `8` | `bitcoin` | `bitcoin-onchain-script`, `routed-fill-v1` *(if advertised)* |
| `btc-testnet-p2tr` | `1` | `btc` | `8` | `testnet` | `bitcoin-onchain-script`, `routed-fill-v1` *(if advertised)* |
| `btc-testnet-p2wpkh` | `1` | `btc` | `8` | `testnet` | `bitcoin-onchain-script`, `routed-fill-v1` *(if advertised)* |
| `btc-testnet-p2sh` | `1` | `btc` | `8` | `testnet` | `bitcoin-onchain-script`, `routed-fill-v1` *(if advertised)* |
| `btc-testnet-p2pkh` | `1` | `btc` | `8` | `testnet` | `bitcoin-onchain-script`, `routed-fill-v1` *(if advertised)* |
| `btc-signet-p2tr` | `1` | `btc` | `8` | `signet` | `bitcoin-onchain-script`, `routed-fill-v1` *(if advertised)* |
| `btc-signet-p2wpkh` | `1` | `btc` | `8` | `signet` | `bitcoin-onchain-script`, `routed-fill-v1` *(if advertised)* |
| `btc-signet-p2sh` | `1` | `btc` | `8` | `signet` | `bitcoin-onchain-script`, `routed-fill-v1` *(if advertised)* |
| `btc-signet-p2pkh` | `1` | `btc` | `8` | `signet` | `bitcoin-onchain-script`, `routed-fill-v1` *(if advertised)* |
| `btc-regtest-p2tr` | `1` | `btc` | `8` | `regtest` | `bitcoin-onchain-script`, `routed-fill-v1` *(if advertised)* |
| `btc-regtest-p2wpkh` | `1` | `btc` | `8` | `regtest` | `bitcoin-onchain-script`, `routed-fill-v1` *(if advertised)* |
| `btc-regtest-p2sh` | `1` | `btc` | `8` | `regtest` | `bitcoin-onchain-script`, `routed-fill-v1` *(if advertised)* |
| `btc-regtest-p2pkh` | `1` | `btc` | `8` | `regtest` | `bitcoin-onchain-script`, `routed-fill-v1` *(if advertised)* |

Notes on version 1 entries:

- `btc-lightning-lnurl` settles through a resolved BOLT11 invoice, so its direct
  settling proof profile is `bitcoin-bolt11-preimage`.
- **Deferred USDT entries:** USDT identifiers (such as `usdt-arbitrum-address`,
  `usdt-ethereum-address`, and `usdt-tron-address`) are intentionally omitted from
  table version `1`. `usdt-arbitrum-address` has its proof profile in
  [USDT payment proofs](usdt-payment-proofs.md); the others have none yet. They
  will be added in a later table version. Until then, wallets MAY still pay USDT endpoints manually or via host-supplied
  units, but USDT identifiers are not part of normative table version `1`.

### 7.4 Route Proof Leg-Binding Rule (Informative)

Paykit v0.2 core wire validation treats `paykit.payment_proof`'s `proof` object
as opaque and defines no proof format and no settlement ID on the wire (Paykit
wire 1.5 and 4.10); verification and settlement-ID extraction remain the
payment method's (`Rail::verify` and `Rail::settlement_id`). For Bitcoin and USDT
the settlement ID is the one defined in
[Bitcoin payment proofs](bitcoin-payment-proofs.md) and
[USDT payment proofs](usdt-payment-proofs.md#the-settlement-id). This subsection is
informative until the individual rail proof profiles, `routed-fill-v1`, and
`paykit-features/1` are specified under `specs/v0.2/`.

When those proof profiles and `paykit-features/1` are specified:

1. **Delivered-leg binding:** a route proof such as `routed-fill-v1` is
   expected to carry the settlement ID of the underlying rail leg that paid the
   payee, taken from that leg's delivery reference (for example, the output
   script paid for an on-chain delivery or the payment hash/preimage for
   a Lightning delivery), rather than inventing a route-only identifier. When
   the payee's payment method credits the proof, its `Rail::settlement_id`
   derives the same settlement ID bytes as its direct proof of that underlying
   delivery so Paykit's permanent `settlements` marks (Paykit spec 6 and 8.1
   step 4) prevent one payment from being credited twice across direct and
   routed proofs.
2. **Explicit payee advertisement:** a payee's payment method accepts a route
   proof profile (such as `routed-fill-v1`) only if the payee advertises that
   profile in `paykit-features/1`. Without that advertisement, the payee
   accepts only direct rail proof profiles for the endpoint's identifier.

## 8. Payload

Each identifier is paired with a *Payment Endpoint Payload* that carries the
actual receiving details. At the Paykit layer, this payload is opaque UTF-8
text. Paykit stores, publishes, and transports it without interpreting its
internal structure.

An Endpoint Format's own document can define its payload. The payload of a Bitcoin address,
`bolt11` or `lnurl` endpoint is the address, invoice or LNURL alone
([Bitcoin](bitcoin-payment-proofs.md#payment-endpoint-payload)), and that of
`usdt-arbitrum-address` the address alone
([USDT](usdt-payment-proofs.md#payment-endpoint-payload)): no payment URI and no JSON
object. The recommendations below are for a format without such a document.

For interoperability between clients that share this identifier convention, the
recommended payload convention is a JSON object encoded as UTF-8. Endpoint
Format-specific code MAY require that convention for a given identifier, but
the low-level Paykit library does not reject non-JSON payload strings.

### 8.1 Recommended JSON fields

- `value` *(string, recommended)*: the primary handle on the rail. This is the
  address, invoice, offer, IBAN, tag, or equivalent identifier that a payer
  needs in order to initiate a transfer.

### 8.2 Recommended field names

Beyond `value`, a JSON payload MAY contain any fields the Endpoint Format
requires. Additional fields MAY be of any JSON type (string, number,
boolean, array, or object), chosen to fit the data being represented.
Unknown fields MUST be ignored by receivers that do not recognise them.

The following field names are not required, but SHOULD be used where they
apply, to keep naming consistent across Payment Endpoint Payloads:

- `min` *(string)*: minimum amount the Payment Endpoint will accept, in the
  asset's major unit, represented as a decimal string to avoid
  floating-point rounding.
- `max` *(string)*: maximum amount the Payment Endpoint will accept, in the same
  form as `min`.
- Endpoint Format-specific identifying fields (for example `bic`,
  `beneficiary_name`, `memo`): named descriptively, in lowercase with
  underscores separating words.

Authors defining a new Endpoint Format MAY introduce further fields or may use a
non-JSON payload shape when that is the native representation for the rail.
Consistency with existing patterns is encouraged but not enforced.

### 8.3 What does not belong in the payload

Per-payment details (the specific amount being sent, a memo for a single
transfer, a label attached to one payment) belong in the *payment request*,
not in the Payment Endpoint Payload. The payload describes what the payee
accepts; the request describes a specific transfer.

### 8.4 Examples

```text
// btc-bitcoin-p2tr, whose payload is the address alone (bitcoin-payment-proofs.md)
bc1p...
```

```json
// btc-lightning-bolt12
{
  "value": "lno1...",
  "min": "0.0001",
  "max": "0.01"
}
```

```json
// eur-sepa-iban
{
  "value": "DE89370400440532013000",
  "bic": "COBADEFFXXX",
  "beneficiary_name": "Jane Doe"
}
```

## 9. Extending the format

New identifiers are introduced simply by using them, following the
conventions in Section 5. Before minting a new identifier, authors SHOULD
check whether an existing identifier already covers the case. Duplicate
names for the same semantic Endpoint Format harm interoperability.

For automatic routing, a new identifier becomes eligible only when added to the
normative identifier facts table (Section 7) under a new `table_version`. Until
then, it remains usable for manual payment.

Changes to an identifier's *meaning* after it is in use are a breaking
change for any payer that has already implemented it. Where a new variant
of a format emerges on the same rail, prefer a new Endpoint Format segment
(`bolt12` alongside `bolt11`) to redefining an existing one.

## 10. Relation to `paykit-lib`

In the reference implementation, a Payment Endpoint Identifier is stored
as a [`PaymentEndpointIdentifier`](../paykit-lib/src/identifiers.rs). The `PaymentEndpointIdentifier` constructor
performs structural validation (character set, length, reserved values,
path-traversal rejection) but does not enforce the three-segment shape
defined here. Callers that want to verify conformance to this
specification SHOULD apply `PaymentEndpointIdentifier::is_recommended_form`
on top of `PaymentEndpointIdentifier::new`.

Payment Endpoint Payloads are stored as [`PaymentEndpointPayload`](../paykit-lib/src/identifiers.rs)
UTF-8 strings. The reference implementation does not parse or validate payloads
as JSON at the Paykit layer.

The reserved identifier `private` is used internally by Paykit storage paths; it is rejected at
`PaymentEndpointIdentifier` construction and therefore cannot appear as
conforming identifiers under this specification either.

## 11. Security considerations

- Identifiers are untrusted input when received from a counterparty. Implementations
  MUST treat them as opaque tokens and MUST NOT interpret any segment as a
  filesystem path, URL component, or shell argument without prior
  validation. `PaymentEndpointIdentifier::new` already rejects path-traversal sequences;
  callers interpolating identifiers into storage paths MUST continue to
  route them through that validated constructor rather than using raw
  strings.
- Payload values may contain sensitive data (bank account numbers, real
  names, recovery-style invoices). Public Payment Lists are visible to any
  party that knows the payee's public key; authors MUST consider this when
  deciding which Payment Endpoints to publish publicly versus exchange privately. See
  Section 8.4 of the [Paykit specification](v0.2/spec.md#84-paying-without-a-request).
- Byte-for-byte comparison (Section 4, rule 4) is a security property as
  well as a correctness one: case-insensitive or normalising matchers can
  cause a payer to treat two distinct identifiers as equivalent and select
  the wrong Payment Endpoint.

## 12. References

- [RFC 2119]: Key words for use in RFCs to indicate requirement levels.
- [RFC 5234]: Augmented BNF for Syntax Specifications: ABNF.
- [ISO 4217]: Codes for the representation of currencies.
- Paykit [README](../README.md): protocol overview and vocabulary.
- Paykit contributor guide [AGENTS.md](../AGENTS.md): repository-level
  conventions referenced by this document.

[RFC 2119]: https://www.rfc-editor.org/rfc/rfc2119
[RFC 5234]: https://www.rfc-editor.org/rfc/rfc5234
[ISO 4217]: https://www.iso.org/iso-4217-currency-codes.html
