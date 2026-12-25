# Paykit Capabilities, Swap Integration, and Paykit Router (v0.2)

**Status.** Non-normative draft architecture and breakdown for
[pubky/paykit-rs#448](https://github.com/pubky/paykit-rs/issues/448) under
[pubky/paykit-rs#430](https://github.com/pubky/paykit-rs/issues/430). **Outside Paykit v0.2
conformance** (`conformance.md`): this document is not frozen and places no requirements on a
conforming Paykit v0.2 implementation. Any change that alters Paykit v0.2 protocol rules, wire
formats, or test vectors MUST land in its own `specs/v0.2/` specification PR on `master` before
code builds on it. The `#229` design review settled the two core capability boundaries (App record
as authoritative static capability manifest, and thin generic `paykit_ext:<prefix>` transport with
profile adapters owning lifecycle outside `paykit-sdk`). Current status of upstream and split items:

1. **Paykit Inbox v0.2 core** ([pubky/paykit-rs#426](https://github.com/pubky/paykit-rs/issues/426),
   [pubky/paykit-rs#446](https://github.com/pubky/paykit-rs/issues/446)): merged to `master`
   (`specs/v0.2/`, `paykit-lib`, `paykit-sdk`, `paykit-ffi`).
2. **Normative payment endpoint identifier table**
   ([pubky/paykit-rs#733](https://github.com/pubky/paykit-rs/issues/733)): published in
   [`specs/payment-endpoint-identifier.md`](../payment-endpoint-identifier.md) Section 7 (version
   1 covering Bitcoin on-chain networks and Lightning, plus the `routed-fill-v1` delivered-leg
   binding rule; USDT entries wait for v0.2's USDT proof profile).
3. **Paykit Router preference-mode specification and crate**
   ([pubky/paykit-rs#449](https://github.com/pubky/paykit-rs/issues/449)):
   [`specs/router/router-modes.md`](../router/router-modes.md) and the `paykit-router` crate
   (outside Paykit v0.2 conformance) have landed on `master` with `cheapest`, `fastest`, and
   `most_private` ranking and Bitcoin/token candidate adapters.
4. **Sibling Pubky Dispatch `swap` protocol**
   ([pubky/paykit-rs#302](https://github.com/pubky/paykit-rs/issues/302),
   [coreyphillips/pubky-swap#142](https://github.com/coreyphillips/pubky-swap/pull/142)): tracked as
   its own sibling Protocol on Pubky Dispatch, with Paykit pointing to swap state opaquely.
5. **Open Paykit v0.2 spec alignment items (`paykit-features/1` and `allowance-route/1`):**
   static Payee `paykit-features/1` app-record declarations and `allowance-route/1` (including
   its reliance on `paykit_ext` / opaque `metadata` and any `allowance_route_flows` collection)
   remain draft proposals that require dedicated `specs/v0.2/` specification PRs on `master` before
   any wire, vector, or `allowance-route/1` code lands.

---

## 1. Architectural Boundary and Repository Split

Paykit never holds or moves funds and never executes a rail (Paykit spec 1, 7.2; Paykit wire 1.4;
with per-identifier asset, unit, network, and proof facts published normatively per `#733`). Routing
(the Paykit Router), swap negotiation engines, bridge APIs, and chain or L2 settlement logic stay outside
`paykit-lib` and `paykit-sdk`. They integrate with Paykit through three clean seams:

1. **Paykit Protocol, Paykit Library (`paykit-lib`), and Paykit SDK (`paykit-sdk`) in
   `pubky/paykit-rs`:**
   - **Multi-protocol App certificates (`ProtocolSet`):** one wallet App ID holds Paykit scopes
     beside sibling Pubky Dispatch protocol scopes such as `swap` (Paykit spec 3.2, "Several
     protocols in one certificate" and "Own-app lifecycle"; Pubky Dispatch spec 3.2, 8.3).
   - **Static Paykit capability discovery:** `protocols.paykit.capabilities` on an App record
     advertises payable `endpoint_identifiers` for apps holding `paykit_pay` (Paykit spec 4; Paykit
     wire 3.2), and static Payee feature declarations such as `paykit-features/1` are proposed as a
     dedicated `specs/v0.2/` update in Section 2.2.
   - **Normative identifier facts (`#733`):** versioned identifier table in
     [`specs/payment-endpoint-identifier.md`](../payment-endpoint-identifier.md) Section 7 defining
     asset, unit, network, and settling proof profiles, plus the `routed-fill-v1` delivered-leg
     settlement-ID binding rule (enforced by the Payee's `Rail::verify` and `Rail::settlement_id`,
     while Paykit v0.2 core wire validation keeps `proof` opaque per Paykit wire 1.5 and 4.10).
   - **Thin generic Extension kind transport:** `paykit_ext:<prefix>` and `<prefix>.<name>` carry
     authenticated, non-payment capability negotiation between admitted Counterparties, with
     outbound `paykit_contacts` and Deny list checks and a bounded 64-per-sender / 128-total unread
     pool (Paykit spec 3.1, 3.3; Paykit wire 4.1, 4.3).
   - **Paying order and Allowance coordination for routed fills:** Attempt lifetime (including
     per-attempt `orphan_after` horizons), exact-delivery transfer checks, duplicate-payment
     protection, staged commit/handoff coordination, and Executor coordination
     (`paykit_allowance_execute`) across direct and routed payments (Paykit spec 7.2, 7.3, 8.1,
     8.3).
2. **Sibling Protocols on Pubky Dispatch (such as `swap` in `coreyphillips/pubky-swap`):**
   - Extension kinds carry no Paykit payment semantics, name no destination, and may be evicted from
     the bounded unread pool under best-effort recovery (Paykit spec 3.3). Swap commitments and
     contracts carry invoices and HTLC lockup terms and require durable recovery records.
   - Following `#302` and `pubky-swap#142`, hash-locked swaps run as their own `swap` Protocol on
     Pubky Dispatch (`swap` and `swap_provide` scopes, `protocols.swap` App record member, `swap.*`
     message kinds, and an owner-scoped permanent `swap.swaps` collection (`../swap/spec.md`), where
     commits carry a `payment_hash` and edges are `atomicity: hash`; point-locked swaps are left for
     a future protocol extension with their own commit and contract fields), while Paykit defines
     only how a Paykit Attempt links to and settles through a swap (Section 4.2).
3. **Paykit Router (`paykit-router` in `pubky/paykit-rs`) and Wallet Route Adapters:**
   - **Shared router crate (`paykit-router`):** a fourth crate in the `pubky/paykit-rs` workspace
     beside `paykit-lib`, `paykit-sdk`, and `paykit-ffi`, shipping in the same release as
     `paykit-ffi` (Kotlin/Swift) and the browser SDK (`#542`) so wallets get routing by upgrading
     Paykit rather than tracking a separate dependency.
     `paykit-lib` and `paykit-sdk` do not depend on `paykit-router`: they remain the protocol, and
     routing stays a layer above them. `bitkit-core`'s `paykit_route` module migrates into
     `paykit-router`, and Bitkit consumes routing from Paykit like any other wallet.
   - **Wallet rail and provider adapters (such as `synonymdev/bitkit-core`):** host-supplied
     adapters for direct rails, Allowances, Pubky swaps, Orchestra swaps, Spark service legs, and
     Arkade swaps plug into `paykit-router`'s `plan` / `execute` flow and Paykit's `Rail`
     (`paykit-sdk/src/rail.rs`), keeping each protocol's lifecycle in its own adapter rather than in
     `paykit-sdk`.

| Component | Normative / Code Home | Owns |
|---|---|---|
| Core payment coordination, Allowances, App record Paykit member, `paykit_ext:<prefix>` transport, SDK routing hooks | `pubky/paykit-rs` (`specs/v0.2/`, `paykit-lib`, `paykit-sdk`) | Scopes, claims, `payer_activity` / `payee_activity` / `allowances` / `allowance_ledgers` / `settlements`, Paying order, `Rail` trait & SDK routing hooks |
| Normative identifier facts & `routed-fill-v1` leg-binding rules (`#733`) | `pubky/paykit-rs` (`specs/payment-endpoint-identifier.md`) | Versioned table of asset, unit, network, and settling proof profiles for automatic routing |
| Shared multi-rail router (`plan`, `execute`, preference modes `#449`) | `pubky/paykit-rs` (`paykit-router`; its bindings alongside `paykit-ffi` and the browser SDK `#542` are still to come, Section 6) | `cheapest` / `fastest` / `most_private` route planning, hard eligibility gates using `#733` identifier facts, quote ranking, single-route confirmed execution |
| `swap` Protocol on Pubky Dispatch and HTLC engine | `specs/swap/spec.md`; engine in `coreyphillips/pubky-swap` | `protocols.swap` offers, direct RFQ/quote + one-use Invite code, `swap.*` messages, `swap.swaps` collection, claim/refund execution, seed restore |
| Wallet rail and provider adapters | Host wallets (for example `synonymdev/bitkit-core`: `pubky_swaps`, `usdt`, `arkade`) | Local balances, rail execution, `swap` / Orchestra / Spark / Arkade provider adapters feeding `paykit-router` |
| Seller feature advertisement and Payee-side routed proof verification | `pubky/paykit-server` (and any Payee `Rail`) | Publishing `paykit-features/1` in seller App records, verifying `routed-fill-v1` proofs and extracting delivered-leg settlement IDs via `Rail::verify` / `Rail::settlement_id` |

---

## 2. Capability Discovery, Extension Transport, and Multi-Protocol Composition

### 2.1 Join Once: One App Certificate Across Paykit and Sibling Protocols

A wallet running Paykit, swaps, and capability profiles joins once: one signer approval produces one
App ID and one App certificate listing every protocol's required scopes explicitly (Paykit spec 3.1,
3.2; Pubky Dispatch spec 3.2):

- Paykit scopes: `paykit_pay`, `paykit_request`, `paykit_settlements`, `paykit_contacts`,
  `paykit_manage_contacts`, `paykit_allowance`, `paykit_allowance_execute`, and optional
  `paykit_ext:paykit-cap` (up to 8 extension scopes).
- Sibling protocol scopes: `swap` (requiring `claims.read`, `claims.write`, and `reply.add` on
  Pubky Dispatch) for swap owners, or `swap_provide` (requiring `lists.read`, `lists.manage`, and
  `reply.add`) for swap providers (`coreyphillips/pubky-swap#142`).

`pubky-dispatch-client` already supports running multiple protocols under one App ID and
certificate. On `v0.2`, `Paykit::join`, `Paykit::load`, and `Paykit::restore` register Paykit alone;
multi-protocol hosts use `Paykit::join_with_protocols`, `Paykit::load_with_protocols`, and
`Paykit::restore_with_protocols` (which take the registration callback to register sibling protocols
into the `ProtocolSet`), or `Paykit::attach` for an already constructed Dispatch `App`. Paykit
validates its own scope and permission rules while retaining every sibling protocol owner without
granting foreign protocols authority over Paykit kinds, collections, or duties (Paykit spec,
"Protocol ownership and lifecycle", and Section 3.2). `paykit-ffi` widens its enrollment from Paykit
alone once a second protocol has a Rust implementation.

### 2.2 Static and Dynamic Capability Discovery

Paykit v0.2 replaces separate capability signing-key delegations and `/pub/paykit/ext/` Homeserver
manifests with the certified App Signing key and App record
(`/pub/pubky-dispatch/v1/apps/<app_id>.json` and Dispatch Directory; Pubky Dispatch spec 4.2, Paykit
spec 4):

1. **Public static Paykit declarations (`protocols.paykit.capabilities` and Payee features):**
   - Today on `master`, `protocols.paykit.capabilities` lists only `endpoint_identifiers` (the Payment
     Endpoint Identifiers the app can pay to; Paykit wire 3.2), and `paykit-sdk` writes none unless
     the app holds `paykit_pay` (`capabilities_for` in `paykit-sdk/src/own_record.rs`; Paykit spec 4,
     "Renewing a certificate"). A labelled selling app such as `paykit-server` holds
     `paykit_request:<label>` without `paykit_pay` or `public_endpoints`; under Paykit spec 4 ("What
     is public"), an app publishes its record on the Homeserver when it has public endpoints or when
     another protocol it takes part in needs public data, so a labelled selling app participating in
     Paykit alone currently publishes no Homeserver record.
   - **Spec change required in a dedicated `specs/v0.2/` PR on `master`:** add static Payee feature
     declarations (`paykit-features/1`: supported optional request members, rate selectors, and
     accepted route proof profiles such as `routed-fill-v1` per `#733`) either as a dedicated
     Payee-eligible member under `protocols.paykit` (for example `protocols.paykit.features`) or by
     widening `protocols.paykit.capabilities` in `specs/v0.2/wire-format.md` Section 3.2 and lifting
     the `paykit_pay`-only and Homeserver publication restrictions in Paykit spec 4 so selling apps
     holding `paykit_request` or `paykit_request:<label>` can publish and advertise
     `paykit-features/1`. For an App record with empty `public_endpoints`, Paykit requests no
     deadline; the record's signed `expires_at` is the earliest finite deadline requested by any
     sibling protocol on the app, or `null` when none requests one, and remains bounded by
     `identity.json`'s `record_max_age` (Paykit wire 3.2).
2. **Public swap provider offers (`protocols.swap`):**
   - Published on the provider's App record and Homeserver under `protocols.swap` (`pubky-swap#142`
     Section 3): network, direct `quote` endpoint member naming `https`, `iroh`, or both (framed as
     a signed frame under `swap/v1/frame`, swap spec Section 4.1), indicative `edges` (`from` and
     `to` as exact Payment Endpoint Identifiers, `min`, `max`, optional `indicative` fee formula,
     `lock_profiles`, `atomicity: hash`), and supported features such as `swap-list-v1`. Timing and
     settlement parameters (`fund_within_secs`, `htlc_timeout_blocks`, `required_confirmations`)
     are carried in the signed `swap.quote`, not in `protocols.swap`.
   - **Contacts-only swap providers:** omit public fees or omit Homeserver publication altogether;
     admitted Contacts receive the App record through the Dispatch Directory and obtain
     contact-scoped quotes directly.
3. **Private dynamic capability offers (`paykit_ext:paykit-cap`):**
   - Capabilities that must not be public (contact-specific pricing, `allowance-route/1` provider
     availability, `payjoin/1`, `credit-route/1` headroom, and deferred `conditional/1`) are
     exchanged only with admitted Counterparties as Extension kinds under `paykit_ext:paykit-cap`,
     narrowed by each app's self-signed `accepts` list so adding a new profile kind requires no new
     Signer approval (Paykit spec 3.1, 3.3).

### 2.3 Thin Generic Extension Transport in `paykit-sdk`

`paykit-lib` on `v0.2` implements `ExtensionPrefix`, `ExtensionKind`, Check 8 scope validation, and
Check 10 `check_body_handling` (`paykit-lib/src/bodies.rs`). `paykit-sdk` on `v0.2` already ships
`AppScopes::extension` (`paykit-sdk/src/approval.rs`), the thin, profile-agnostic extension API
(`paykit-sdk/src/extensions.rs`), and multi-protocol composition (`join_with_protocols`,
`load_with_protocols`, `restore_with_protocols`, `attach` in `paykit-sdk/src/paykit.rs`):

- **Registration:** the host declares the exact `ExtensionKind`s this app accepts via
  `PaykitConfig::with_extension_kinds`; `paykit-sdk` includes them in the App record's `accepts`
  when the certificate holds matching `paykit_ext:<prefix>`.
- **Outbound send:** `send_extension` requires `paykit_ext:<prefix>` and explicit
  `paykit_contacts` in the sender's current App certificate, plus a complete Deny list copy showing
  the recipient is not blocked (Paykit spec 3.1, "Outbound authorization"; Paykit wire 3.1, 4.1).
  Missing `paykit_contacts` fails closed before signing or queueing with `Refusal::ScopeMissing`.
- **Bounded intake and eviction:** unread extension messages sit in a local transactional pool
  bounded at 64 per sender and 128 total (Paykit spec 3.3). Eviction atomically removes the oldest
  eligible message, forgets its processed pair, and records a `DropMark` for best-effort
  `paykit.resend_request` recovery; if the required victim has an uncertain effect, intake requests
  the client admission wait instead of exceeding either bound.
- **Adapter ownership:** profile adapters consume raw verified extension messages and keep their
  own domain state, retries, and status machines outside Paykit's collections. `paykit_ext:paykit-cap`
  carries no collections of its own (Paykit spec 3.1); the single exception is the
  `allowance-route/1` flow reservation record, which lives in a proposed permanent
  `allowance_route_flows` Shared collection (Section 4.1.2, requiring a dedicated `specs/v0.2/` spec
  PR on `master`) because its compare-and-swap anti-replay
  guarantee couples directly to Section 8.3 Executor authorization.

---

## 3. Paykit Router (`paykit-router`) Model

The shared router lives in `paykit-router` (a fourth crate in the `pubky/paykit-rs`
workspace beside `paykit-lib`, `paykit-sdk`, and `paykit-ffi`, migrating `bitkit-core`'s
`paykit_route` module and shipping alongside `paykit-ffi` and the browser SDK `#542`). It
generalizes deterministic route selection across every rail and capability Paykit can use (`#430`,
`#449`) without adding routing dependencies to `paykit-lib` or `paykit-sdk`.

### 3.1 Router Flow (`plan`, then `execute`) and Inputs

```text
plan(payment_target, preference_mode, wallet_state, identifier_table, policy) -> RoutePlan:
  payment_target:
    counterparty          : Identity
    obligation_context    : OneTimeRequest | BillingPeriod | AllowanceAutoPay | Unrequested
    candidate_endpoints   : Vec<VerifiedPaymentEndpoint>   // Paykit spec 4, 7.2, 8.1, 8.4
    requested_amount      : PaymentAmount                  // Paykit wire 1.2
    conversion_rates      : Option<ConversionRates>        // Request fixed rates or Period details
    reference_rates       : Option<ConversionRates>        // Host's current rates; only compare spends (router-modes.md 2.1)
    excluded_routes       : Vec<RouteId>                   // Routes whose attempts failed for this payment (router-modes.md 3)
    payment_deadline_ms   : Option<u64>
    rates_expire_at_ms    : Option<u64>                    // `expires_at` of Period details' rates (Paykit spec 8.2)
    active_allowance      : Option<AllowanceContext>       // Terms, ceilings, allowed identifiers
  preference_mode:
    Cheapest | Fastest | MostPrivate
  wallet_state:
    spendable_balances    : Map<SourceBalanceId, Amount>   // Lightning, Spark, Bitcoin, USDT0, Arkade
    contact_capabilities  : VerifiedContactOffers          // Contacts' swap records & private offers
    public_swap_providers : VerifiedSwapRecords            // Public protocols.swap App records
    provider_adapters     : [SparkAdapter, OrchestraAdapter, ArkadeAdapter, AllowanceRouteAdapter]
    device_liveness       : ForegroundSession | BackgroundWake
  identifier_table:
    NormativeIdentifierTable                               // Versioned #733 table: asset, unit, network, proofs

execute(confirmed_plan, ...):
  // Runs ONLY the single route confirmed by the user (or authorized by a standing same-asset
  // Section 8.3 Allowance whose counterparty and asset match the Payee's Request):
  // 0. Check the route still fits its deadline with its whole `eta_s`
  //    (router-modes.md Section 3); if not, run nothing and plan again
  // 1. Write Paykit `attempt` with the route's `orphan_after` (Paykit spec 7.2 step 1)
  // 2. Commit with any provider (for example `swap.commit`) — does NOT release acceptance
  // 3. Run fresh pre-handoff checks (`final_payment_check`, `payment_fence`), then fund the
  //    committed leg / hand off to the payment method
```

- **`plan`** resolves candidate endpoints against the versioned `#733` identifier table, fans out
  RFQs to providers, and returns the winning route (with its unfunded quote and any other valid
  ranked quotes) for the review screen. Nothing commits or pays during `plan`.
- **`execute`** runs only the route the user confirmed: it writes the Paykit `attempt`, commits
  with the chosen provider, and funds. Each protocol's lifecycle stays in its own adapter, not in
  `paykit-sdk` (per `#229` opinion 5).
- **The `paykit-sdk` handoff seam (Code Slice A, landed in `#884`):** `Paykit::pay` writes
  `attempt`, runs `final_payment_check` and `payment_fence`, and calls `Rail::pay` in one step —
  releasing the Payee's acceptance if `Rail::pay` returns `Pending` or `Unavailable`
  (`paykit-sdk/src/pay.rs`). Running a provider commit inside `Rail::pay` would release acceptance
  on a lost commit answer (for a swap that may not exist, violating Paykit spec 7.2 step 2) and let
  a delayed contract push funding past the freshness checks that authorized it. `paykit-sdk`
  therefore has a staged routed-execution seam, with a per-attempt `orphan_after` (Section 4.2
  item 1). It writes and verifies the `attempt`, lets the provider adapter run its commit stage
  without releasing acceptance, and runs fresh `final_payment_check` / `payment_fence` checks
  immediately before the funding handoff.

### 3.2 Hard Eligibility Gates (All Preference Modes)

Eligibility checks run in two stages so providers that omit indicative pricing (Section 2.2 item 2;
`pubky-swap#142` Section 3) are not excluded before quoting:

#### Stage A — Pre-RFQ Discovery Gates (before sending any RFQ)

1. **Verified destination:** the Payee's Payment Endpoint comes from a verified, unexpired source
   whose publishing app is current in the Payee's `identity.json` with the scope required by Paykit
   spec 4 and 7.2: plain `paykit_request` for `public_endpoints` and Private Payment Lists, and
   plain `paykit_request` or a matching labelled `paykit_request:<label>` for Payment Requests and
   Period details.
2. **Normative identifier facts (`#733`) and network match:** the destination and source Payment
   Endpoint Identifiers resolve in the versioned `#733` normative identifier table (asset, unit,
   network where applicable, and settling proof profiles). An entry that is missing, or newer than
   the reader's table version, makes that identifier ineligible for automatic routing (manual
   payment still works). On-chain Bitcoin identifiers match the wallet's network (`bitcoin`,
   `testnet`, `signet`, `regtest`), BOLT11 invoices match the network, unexpired expiry, and exact
   or amountless value, BOLT 12 offers support the wallet's chain (Bitcoin when they list
   none), are not expired (an offer with no expiry never is), and name no amount
   or exactly the value in millisatoshis (an offer priced in another currency is not paid
   automatically), and EVM/token identifiers match the exact chain and token contract.
3. **Atomicity floor and assumption labels:** route atomicity (`min(leg.atomicity)`) meets
   `policy.atomicity_min` and, above each of the policy's amount thresholds, that threshold's
   stronger floor. Ordering from strongest to weakest: `direct` > `point` > `hash` > `escrow` >
   `attested` > `operator` > `credit_bounded` > `provider_trusted` > `fiat_attested`. Unknown
   classes are rejected, and so is `direct` on a route with a service leg: only a direct
   payment from the wallet's own balance is `direct`. Every `trust` and `via` label a leg
   carries is in the policy's allowlist for its kind: an unknown or unlisted label makes the route ineligible (`router-modes.md`
   Section 3.1).
4. **Liveness fit:** routes requiring background wake-ups (such as reverse HTLC claims) require
   push wake support; background Allowance auto-pay (`BackgroundWake`) excludes routes that require
   interactive foreground multi-step user confirmation. A route whose indicative
   `eta_s` misses its deadline (the payment deadline, the expiry of the Period details' rates
   that price it, or both; `router-modes.md` Section 3) is ineligible.
5. **Leg cap and indicative fee cap:** at most one leg initially (`allow_two_leg = false` until
   single-leg real-device recovery metrics are established); if a provider advertises an indicative
   fee, it must fit the profile cap (for example 5% on `swap`) and the host payment method /
   `paykit-router` fee policy (Paykit spec 7.2 leaves fee bounds to the payment method, which MUST
   bound fees especially for unattended Executor payments; `Rail` itself carries no fee field).
   Providers that omit indicative pricing proceed to quoting.
6. **Allowance and Deny list compliance:** Counterparty and any intermediate provider are absent
   from the Deny list; for `AllowanceAutoPay`, the Request comes from the Allowance's Counterparty,
   is in the Allowance's Asset, uses an allowed Payment Endpoint Identifier, and fits remaining
   period, per-payment, and lifetime limits (Paykit spec 8.3). Cross-asset routed fills to another
   Payee are not covered by a V1 same-asset Allowance and require explicit user confirmation unless
   a future widened Allowance term version explicitly authorizes that Payee and target asset
   (Paykit spec 16). In this version, a route with a `provider_trusted` or `fiat_attested` leg is
   ineligible for `AllowanceAutoPay` and stays payable by hand.

#### Stage B — Post-Quote Binding Gates (before ranking in `plan`)

Gates 3 and 6 run again on the binding quote's facts, so a quote whose atomicity or labels differ
from its indicative offer is held to the same floor and allowlists, and one that turns out
`provider_trusted` or `fiat_attested` stays manual-only for `AllowanceAutoPay`.

7. **Exact Payee delivery:** the binding quote (or direct rail transfer) delivers the exact
   `PaymentAmount` computed by Paykit spec 7.2 step 1 at the destination Payment Endpoint
   Identifier's precision, net of all provider, network, and claim fees. Any fee bump on a reverse
   swap claim transaction MUST come from the owner's change output / pre-reserved claim fee budget
   and, if that budget is exhausted, from a CPFP child adding wallet coins — never out of the
   Payee's output (`#302`, `pubky-swap#142` Section 7.1).
8. **Quoted fee cap, freshness, and balance sufficiency:** the binding quote's total fee fits the
   profile cap and the host payment method / `paykit-router` fee policy, `valid_until` is at least
   5 s ahead, and `debit + max_fee <= spendable_balance` for each source balance the route draws
   on, per asset: a route paying principal from one balance and fees (such as gas) from another
   needs both to cover their part. When the route has a deadline, its quoted `eta_s` is known
   and fits it (`router-modes.md` Section 3). This fee cap gates **route selection
   during `plan`**; it does NOT cap post-settlement reverse-swap claim recovery once the owner's
   Lightning hold invoice has settled (Section 4.2 step 1).

### 3.3 Preference Modes (`#430`, `#449`)

Once Stage A gates filter the candidate set, `plan` applies Stage B to the direct and locally
quoted candidates first, ranks those that pass, and sends no RFQ when the first ends discovery in
the user's mode (a route that cannot settle by its deadline does not pass;
`router-modes.md` Section 3). Otherwise it sends RFQs within
`policy.fanout_budget`, applies Stage B gates to the returned binding quotes, and ranks the
survivors in the user's preference mode. [`router-modes.md`](../router/router-modes.md) (`#449`)
specifies the three modes,
`Cheapest`, `Fastest` and `MostPrivate`: the facts each candidate carries, how direct and routed
candidates compare,
each mode's keys and tie-breakers, how each mode sends RFQs, and the thresholds and their
defaults.

**Frozen selection and refused-commit invariant.** `plan` never writes an `attempt` or commits with
a provider. `execute` always writes Paykit's `attempt` first (Section 4.2 step 1; Paykit spec 7.2)
before sending `swap.commit` or any provider commit, and execution and Reconciliation never silently
re-route to another leg or provider (Paykit spec 7.2, "No second execution"). If a provider
explicitly refuses the commit with an error proving no swap exists (`liquidity_unavailable`,
`rate_limited`, `access_denied`, `busy`, `invalid_destination`), nothing has been funded: `execute` closes that `attempt`
as `failed` and returns to review with a new `plan`, which may reuse the plan's other still-valid
quotes. `execute` never commits a different quote under the same `attempt`, since the user confirmed
one provider and one price. By contrast, `pending`, `internal_error`, and a lost answer do not prove
no swap exists (`pubky-swap#142` Section 9.1): the `attempt` stays open (`ATTEMPTING`), the wallet
queries with `swap.status_request` (closing as `failed` only on `not_found`), or, when the
append may not have been accepted, resends the same signed `swap.commit` bytes and `msg_id` with
the invite code it held (swap spec Sections 4.4 and 9.1), and takes no other quote meanwhile.

---

## 4. Capability Profiles and Route Mechanics

### 4.1 Contacts Allowances

Contacts Allowances cover two layers: native same-asset Paykit Allowances (`Paykit spec 8.3`) and
allowance-funded cross-asset/cross-rail routing (`allowance-route/1`).

#### 4.1.1 Direct Contact Allowances (Paykit v0.2 Native)

- **Authorization and state:** managed entirely in `paykit-lib` and `paykit-sdk` through
  `allowances` and `allowance_ledgers` Shared records, the Executor's signed `Executor grant`
  (`paykit/v1/executor-grant`), its local durable `Consent list`, and `executor_notice` messages
  between own apps (Paykit spec 8.3; Paykit wire 3.3, 4.15-4.17, 5.4, 5.5).
- **Router role during automatic execution:**
  1. When the Executor receives a qualifying `paykit.payment_request` or Billing Period occurrence
     from an Allowee Contact, `paykit-sdk` verifies every Section 8.3 precondition (active grant,
     Consent list, complete non-blocking Deny list copy, `block_floor` check, non-divergent records,
     no `manual_only` mark, complete authoritative ledger anchor, requested Asset == Allowance
     Asset, within all ceilings).
  2. `paykit-sdk` hands the allowed candidate Payment Endpoints (intersected with the Allowance
     terms' `allowed_payment_endpoint_identifiers`, Paykit wire 4.15) to `Rail::select_endpoints` /
     `Rail::transfer`. Because `Rail` receives no request metadata, counterparty,
     Allowance ID, or automatic-versus-manual flag (`paykit-sdk/src/rail.rs`), Code Slice A (landed
     in `#884`) adds an additive Executor routing/authorization hook so `paykit-router` receives the
     `AllowanceAutoPay` and `BackgroundWake` context needed by Gates 4 and 6.
  3. `paykit-router` evaluates direct and background-safe single-leg routes under the user's
     Allowance route preference (`Cheapest` by default) and enforces the host payment method's /
     router's automatic-payment fee policy (Paykit spec 7.2 step 1 leaves fee bounds to the payment
     method, which MUST bound fees for unattended Executor payments; `Rail` carries no fee field).
     Fees do not count against Allowance limits, which count the transferred `PaymentAmount` in the
     requested Asset.
  4. Manual override safety: if the user initiates a manual payment for the same request or Billing
     Period (for example choosing a `Fastest` swap route by hand), step 1's batch atomically writes
     `manual_only` on the occurrence record so no Executor can double-pay it (Paykit spec 8.3).
- **Shipped on `v0.2` and remaining integration work:** `Paykit::accept_allowance`,
  `Paykit::accept_executable_allowance`, and Section 8.3.1 initial ledger creation at zero already
  ship on `v0.2` (`paykit-sdk/src/allowances.rs`). What remains for `#448` is plugging
  `paykit-router` and the host payment method's fee policy into Executor execution, and any
  host-side ledger repair wiring.

#### 4.1.2 Allowance-Funded Cross-Asset Routing (`allowance-route/1`)

- **Purpose and authorization boundary:** lets a wallet fund a cross-asset payment (for example a
  `usdt` invoice funded from a `btc` Allowance granted to provider `P`) without widening Allowance
  terms V1 (`Paykit spec 16`). Because a V1 Allowance authorizes only requests from `P` in `btc`
  and never covers another Payee's `usdt` request (Paykit spec 8.3; Gate 6), **the user confirms
  each Payee-side routed payment during `execute`** (it is not unattended auto-pay on the Payee's
  request). Any future unattended cross-asset auto-pay requires a new, explicitly widened Allowance
  term version per Paykit spec 16 naming the authorized Payee (or Payee scope) and target asset so
  older executors continue refusing it.
- **Flow:**
  1. The owner grants a standard same-asset Paykit Allowance (for example in `btc`) to a Contact or
     designated provider `P`.
  2. For a cross-asset payment, `paykit-router` negotiates an RFQ and signed quote with `P` during
     `plan` over `paykit_ext:paykit-cap` (`profile: "allowance-route/1"`), bounded by wallet policy
     `max_cost_bps`. After user confirmation, `execute` writes the Payee's Paykit `attempt`,
     creates a permanent **flow reservation Shared record** in a proposed `allowance_route_flows`
     collection (requiring a dedicated `specs/v0.2/` spec PR on `master`), keyed by `flow_id` at version `{0, 0}` in state `open`
     (`{flow_id, contract_hash, quoted_debit, provider: P, payee_attempt_id, fund_by, state: "open"}`),
     where `fund_by` is the signed quote's `valid_until` plus the provider commit window, and
     commits with `P`. The `allowance_route_flows` collection uses a fixed Dispatch permanent
     policy (Dispatch wire 6.2): `read_scope = "paykit_pay"` (held by both the app running
     `execute` and the Executor, since `paykit_allowance_execute` requires `paykit_pay`, Paykit spec
     3.1), `create_scope = "paykit_pay"` (so a `paykit_pay` holder creates the reservation as
     `open`), `write_scopes = ["paykit_allowance_execute", "paykit_pay"]`, and
     `"permanent": {"generation": null}` (so the service refuses deletion and a terminal or bound
     flow can never be deleted or recreated at version `{0, 0}` as `open`, Paykit spec 6). Readers
     and the Executor enforce a strictly monotonic state machine over those scopes:
     - a plain `paykit_pay` writer (without `paykit_allowance_execute`) may only create the record
       at `{0, 0}` as `open` (fixing immutable `{flow_id, contract_hash, quoted_debit, provider,
       payee_attempt_id, fund_by}`) and compare-and-swap `open` -> `cancelled` (a terminal state,
       written when `P` explicitly refuses the commit or the user cancels before funding); readers
       ignore any other write from a plain `paykit_pay` writer;
     - only an Executor (`paykit_allowance_execute`) may compare-and-swap `open` ->
       `bound(funding_request_hash, funding_attempt_id)` -> `consumed`, or `open` -> `expired` (a
       terminal state, written when verified service time reaches `fund_by` or `payee_attempt_id`
       is no longer open) or `open` -> `cancelled`;
     - no writer may revert `bound`, `consumed`, `cancelled`, or `expired` to `open` or change the
       immutable flow fields.
     Storing the reservation in `allowance_route_flows` ensures the Executor app can read it even
     when another own app ran `execute`, and ensures it survives both Executor handoff and restore
     into a fresh store (Paykit spec 7.2).
  3. `P` sends a standard `paykit.payment_request` in `btc` carrying `{"paykit_cap": {"flow_id",
     "contract_hash"}}` in its open `metadata` member.
  4. **Flow-bound funding payment (via Code Slice A SDK hook):** `Rail` receives no
     request metadata, counterparty, or Allowance context (`paykit-sdk/src/rail.rs`), so Code Slice A
     (landed in `#884`) adds an Executor pre-execution authorization hook that passes the verified
     request hash, `metadata`, counterparty, and Allowance context to the host / `allowance-route/1`
     adapter before writing a funding attempt. The hook allows automatic payment of a `btc` request
     from `P` only when:
     - `metadata.paykit_cap` matches an `allowance_route_flows` reservation record for `P` at the
       exact `quoted_debit` whose state is `open` (or already `bound` to this exact
       `funding_request_hash`);
     - for an `open` reservation, verified service time is strictly before `fund_by` and the linked
       Payee claim still shows `payee_attempt_id` open (`ATTEMPTING`). If `fund_by` has passed or
       `payee_attempt_id` is no longer open, the Executor refuses to bind, transitions the
       reservation `open` -> `expired` via compare-and-swap, and does not auto-pay `P`;
     - before funding `P`, the Executor atomically transitions that permanent
       `allowance_route_flows` record via compare-and-swap from `open` to
       `bound(funding_request_hash, funding_attempt_id)` (and `consumed` once funded). Because the
       record uses `"permanent": {"generation": null}` and monotonic transitions persisted before
       funding, neither a delete/recreate nor a stale backup restored after funding can revert
       `flow_id` to `open` or authorize a second Allowance debit on a fresh request hash from `P`;
       and
     - every Section 8.3 Allowance check still passes.
     Any non-matching, `cancelled`, `expired`, or stale `open` request from `P` (missing
     `paykit_cap`, mismatched amount, reused `flow_id` with a different `funding_request_hash`,
     past `fund_by`, closed `payee_attempt_id`, or no matching open reservation) is never paid
     automatically; such a `paykit_cap` request is offered to the user for manual payment instead
     of being silently dropped. (Because Paykit wire 4.5 treats `metadata` as opaque to a plain
     Section 8.3 Executor, any deployment without this SDK hook is bounded only by the Allowance's
     own limits and must size the Allowance accordingly.)
  5. `P` delivers the target Asset to the Payee and returns a `routed-fill-v1` proof (`contract_hash`,
     delivered-leg settlement ID from its delivery reference per `#733`, provider signature, payer
     signature) which the payer sends in `paykit.payment_proof`. A Payee's `Rail` (such as
     `paykit-server`) accepts `routed-fill-v1` only if the Payee advertises that profile in
     `paykit-features/1`, and binds the delivered leg's settlement ID in `Rail::settlement_id` so
     one payment cannot be credited twice (`#733`).
- **Atomicity:** `provider_trusted` (`P` holds value between funding and target delivery).

### 4.2 Contacts Pubky Swaps (and Public `swap` Providers)

Builds on the route groundwork in `synonymdev/bitkit-core#182` and transitions from interim iroh
`direct/1` + delegated subkeys to the Pubky Dispatch `swap` protocol (`#302`,
`coreyphillips/pubky-swap#142`).

- **Contact vs. public providers:**
  - **Contacts Pubky swaps:** a provider identity in the user's Contacts (`swap_provide`,
    `pubky-swap#142` Section 1) is discovered through that provider's App record (`protocols.swap`).
    Because the owner wallet authenticates on Pubky Dispatch with its real Pubky Identity (`swap`
    scope under its wallet App ID, replacing `bitkit-core#182`'s unlinked seed-derived iroh key),
    Contact providers can restrict service to their Dispatch Allowlist, omit public pricing, and
    return contact-specific fees in `swap.quote`.
  - **Public swap providers:** discovered via Homeserver App records (`protocols.swap`). `swap.rfq`
    and `swap.quote` run over the provider's low-latency direct channel (HTTPS baseline, optional
    `iroh` for home-node providers). On first contact, when the provider does not already admit the
    owner (`pubky-swap#142` Section 4, step 3), `swap.quote` returns a short-lived, single-use
    Dispatch `Invite code` (`Dispatch-Invite-Code`) so only quoted owners can append `swap.commit`
    to the provider's Inbox (`Pubky Dispatch spec 7`).
- **Directions and Atomicity (`hash`):**
  - **Reverse swap (`btc-lightning-bolt11` -> `btc-{network}-{p2tr|p2wpkh|p2sh|p2pkh}`):** owner
    pays the provider's Lightning hold invoice; provider locks on-chain HTLC (`taproot_boltz` or
    `p2wsh`) within `fund_within_secs`; at `required_confirmations`, provider sends `swap.status`
    (`claimable: true`, `notify: true`); owner wakes and broadcasts the preimage claim paying the
    Payee's exact on-chain output. While the Lightning payment is unsettled, no first claim is
    broadcast from `CLAIM_ABORT_MARGIN` (6 blocks before timeout), except as swap spec Section 6,
    Abort, says, and none at all once the payment failed back (Failed back there); a claim already
    broadcast, and any claim once the payment settled on the owner's node, MUST keep bumping —
    lowering the change output within the pre-reserved claim fee budget first, then
    adding wallet coins via a CPFP child transaction if that budget is exhausted, never taking fees
    from the Payee's output — until either the claim or a provider refund confirms (`pubky-swap#142`
    Section 7.1), with `orphan_after` sized past the timeout to cover the bumping window (step 1
    below). Because stopping forfeits the already-settled Lightning principal, the `plan`-stage fee
    cap (Gate 8) does not halt post-settlement claim recovery.
  - **Submarine swap (`btc-{network}-*` -> `btc-lightning-bolt11`):** owner funds on-chain HTLC
    lockup naming the Payee's BOLT11 invoice hash in `swap.commit`; after `required_confirmations`,
    provider pays the Payee's BOLT11 invoice and claims the lockup, revealing the preimage.
    `btc-lightning-bolt11` counts in millisatoshis (`unit = 11`, identifier table version `1`)
    while `swap.rfq` quotes whole satoshis, so a Payee amount that isn't a whole number of
    satoshis is ineligible for a submarine route (Stage A); the router never rounds it. So is a
    Payee invoice whose final CLTV delta is over 48 blocks (swap spec Section 5), which the
    provider would refuse at commit.
- **Paying order and recovery link (`Paykit spec 7.2, 7.3`; `pubky-swap#142` Section 10):** a
  swap pays through the `paykit-sdk` staged seam (`#884`), in three parts with three owners: the
  commit stage belongs to the swap adapter, the funding handoff to the paying method
  (`Rail::pay`), and the completion evidence to the paying method's history (`Rail::payment_by`).
  The provider's word decides none of them. "The swap spec" is the swap protocol,
  [`../swap/spec.md`](../swap/spec.md).
  1. **Open the attempt with the swap's horizon.** `execute` calls the staged form of the payment,
     which writes and verifies the `attempt` before anything reaches the provider, with the
     horizon `h` as the attempt's `orphan_after`:
     - `Paykit::pay_request_staged`, `pay_period_staged` or `pay_without_request_staged`, with
       `PayOptions::with_orphan_after_s(h)`;
     - `Paykit::pay_under_allowance_staged` or `pay_period_under_allowance_staged`, whose
       Executor hook returns
       `ExecutorDecision::Allow(ExecutorPayOptions::default().with_orphan_after_s(h))`.

     `h` covers the longest the swap can still complete or fail, counted from the `attempt`, in
     whole seconds. It counts blocks at 900 seconds, one and a half times the mean interval, so a
     slow run of blocks doesn't end it early. It adds, in order: the wait for the contract, which
     ends at the quote's `valid_until` at the latest (`w = max(valid_until - service_now, 0)`,
     `service_now` the Dispatch's time from a verified answer read just before the attempt
     opens, so a device clock that runs fast doesn't shorten it); the time the SDK allows itself
     before the handoff (`PRE_HANDOFF_BUDGET_MS / 1000`); the owner's and the provider's funding
     windows (`2 * fund_within_secs`); and the quote's `htlc_timeout_blocks` `t` plus a
     margin `m`:
     - `h = w + max(orphan_floor_s(declaration), PRE_HANDOFF_BUDGET_MS / 1000 +
       2 * fund_within_secs + 900 * (t + m))`, with `m = 12` on a submarine swap and `m = 156`
       on a reverse swap. The owner pays a reverse swap's hold invoice with a CLTV limit of the
       invoice's final CLTV delta, at most `t + 72` blocks (swap spec Section 7.1, Timing), plus
       at most 72 blocks for its route, which bounds how long the payment can stay held; 12
       more cover the refund. `w` stays outside the maximum, so the funding handoff keeps its
       full budget after the contract wait whichever term is larger. Past the timeout the
       provider's refund (reverse) or the owner's refund (submarine) can be broadcast, and 12
       blocks cover its broadcast, fee competition and 6 confirmations. The value is never zero
       or negative, however close the timeout.
     - Past `h` the attempt is orphaned, not `failed`. On a reverse swap whose hold invoice has
       settled, the paying app keeps bumping its claim until the claim or the provider's refund
       has 6 confirmations (swap spec Section 7.1); another own app takes the attempt over
       only once its user confirms (Paykit spec 7.2; Pubky Dispatch spec 10.2 row 6).
  2. **The commit stage runs after the staged call returns.** The staged callback gets no handle
     on the wallet's Dispatch app, and the contract arrives only through `Paykit::receive`, so
     the callback does no Dispatch I/O. It stores `{attempt_id, provider, quote_id}` in the swap
     adapter's own durable store and returns `CommitOutcome::Pending`. After the staged call
     returns, the adapter works through `Paykit::app_mut` and `Paykit::receive`:
     - It writes the owner's `swap.swaps` record with `paykit.attempt_id` (swap spec Section 6),
       since Paykit's journal keeps no host data and another own app or a restored wallet finds
       the attempt only through that record. It sends nothing until a verified answer shows
       that write committed. If the Dispatch refused the write, no commit is sent and the
       adapter calls `Paykit::fail_staged_attempt`. If the write's fate is unknown (kept for a
       retry, or unanswered), it reads the record later: present, it goes on; absent once the
       kept write can no longer land, it fails the attempt the same way. So every swap that may
       exist has its record.
     - Then it appends `swap.commit`. Its idempotency is the adapter's, keyed by `quote_id`: a
       repeat after a crash or a lost answer re-sends the same commit, or asks with
       `swap.status_request`, as swap spec Section 9.1 says. It is never `Rail::pay`'s.
     - A `swap.contract` that answers this commit and verifies (its hash chain, the provider's
       signature, and the lockup or hold invoice the owner derives from it) is written into the
       record with a `server_time_in` condition ending at the quote's `valid_until` (Pubky
       Dispatch wire 6.3), so the Dispatch refuses it once the quote has expired, by the
       Dispatch's own clock. A contract whose write is refused is never funded. Once a verified
       answer shows the write committed, and the funding-started evidence below has committed,
       the adapter calls `Paykit::fund_staged_attempt`, which checks the attempt still has room
       before its `orphan_after` and renews its view after the contract came (Paykit spec 7.2,
       Waiting before the handoff): it reads the claim and the request record again, or the
       payment's own record for a payment without a request, and runs every check before the
       handoff anew, so a rejection, a cancellation, a passed payment deadline, an ended
       Allowance or a hold placed since the `attempt` stops it. Until that write commits the
       swap isn't funded, so another own app or a restored wallet always finds the contract of a
       swap that may be funded, and can derive its lockup.
     - Funding is bounded by the contract's funding deadline, not by `valid_until`: the owner
       funds within `fund_within_secs` of the contract's acceptance, in both directions (swap
       spec Section 5, Funding deadline), which `h` budgets. Before it calls
       `fund_staged_attempt` it commits the record's funding-started evidence (`funding_started`
       on a reverse swap, `observed.funding_txid` on a submarine swap, item 3) in a write fenced
       at that deadline (swap spec Section 6). Past it, or when the Dispatch refuses that write on
       its fence (a `409 conflict` with no record), the adapter never calls `fund_staged_attempt`; it sets `unfunded` in the record and fails the
       attempt.
     - Besides a refused record write and a passed funding deadline (above), the adapter calls
       `Paykit::fail_staged_attempt` only on proof that no swap exists and nothing was funded,
       after writing that proof into the record and seeing a verified answer, so a restored
       wallet reads it too: a `swap.refusal` to the commit with code
       `liquidity_unavailable`, `rate_limited`, `access_denied`, `busy` or `invalid_destination`; a
       `swap.refusal` with `not_found` to an authenticated `swap.status_request`; or a read whose
       service time is past `valid_until` showing no contract in the record, so none can be written
       any more.
     - Anything else leaves the attempt open: `pending`, `internal_error`, a lost answer, a
       timeout, and `403 not_admitted`, which can't prove absence, since the provider's deny
       list or a pruned reply grant refuses the same way after a swap was created (Pubky
       Dispatch spec 7).
  3. **Funding is the handoff.** `Rail::pay` funds the swap's leg with the attempt ID as its
     idempotency key: a reverse swap pays the provider's hold invoice; a submarine swap broadcasts
     the lockup. Its own idempotency is the funding method's: a Lightning payment of the same hold
     invoice can't be made twice, and the on-chain wallet keeps the lockup transaction under the
     attempt ID, so a repeat broadcasts the same transaction. For a submarine swap the adapter
     builds and signs the lockup and commits its txid to the record's `observed.funding_txid`,
     in a first write fenced at the funding deadline (item 2), before it calls
     `fund_staged_attempt`, and `Rail::pay` only broadcasts that stored transaction; a fee bump
     commits its new txid first too, without that fence (swap spec Section 6). The transfer checked in
     Paykit spec 7.2 step 1 is the payee's exact amount, which the swap delivers (swap spec Section
     7.1); the swap's fees and the claim fee budget fall under the router's fee cap (Section 3.2,
     Gate 8), not the transfer.

     When `fund_staged_attempt` stops before the handoff for good (a failed
     `final_payment_check`, `payment_fence` or budget check, or `Rail::pay` returning
     `RailError::Refused`) and has written `failed` for the attempt, the adapter writes that
     pre-funding stop into the `swap.swaps` record before anything else (its `unfunded` member).
     So does one that finds the attempt ended before its handoff and answers
     `PayOutcome::Resolved`: the SDK fails a waiting attempt itself once the wait can no longer
     end in a handoff, such as after a cancellation, a passed payment deadline or an ended
     Allowance, at a resume too (Paykit spec 7.2, Waiting before the handoff), and the adapter
     never funds it. For a staged attempt whose journal entry shows no handoff and no longer
     waits, finished, abandoned or still writing its pre-handoff `failed`, whatever the claim
     shows, `fund_staged_attempt` and `fail_staged_attempt` answer `PayOutcome::Resolved`, also
     once a resume has finished that entry, never a usage error, so an adapter that committed
     funding-started evidence before the call still records `unfunded`; an entry restored from a
     backup is still refused (item 7), and an attempt the journal shows handed off is never
     answered so. A hold or a transient stop, which leaves the attempt open, writes nothing; the
     adapter funds later, within the deadlines of item 2, or once the funding deadline has
     passed sets `unfunded` (item 2). So a restored wallet answers `Failed` rather than
     `Pending` for a swap nothing funded. A crash between the SDK's `failed` and that write
     leaves the swap `Pending` until the user resolves it. Since the funding-started evidence is
     committed before `fund_staged_attempt` (item 2), a hold, or a crash before `Rail::pay`,
     likewise answers `Pending` until the funder sets `unfunded` or the user resolves it: the
     payee's acceptance is released early, but nothing can be paid twice.
  4. **Funding is not completion.** A paid hold invoice or a confirmed lockup makes `Rail::pay`
     and `Rail::payment_by` answer `Pending`, so the attempt stays `ATTEMPTING` and no other own app
     pays the request.
  5. **Completion comes from the paying method's history.** `Rail::payment_by(attempt_id, maker)` answers
     from the swap adapter's own store, the `swap.swaps` record that names the attempt, the
     owner's own funding history and the chain. The wallet has one `Rail`, and the SDK asks it
     about every `failed` or `unknown` attempt on a claim, whatever method made it (Paykit spec
     7.2), so the swap adapter answers only for attempts it can place. The SDK reads `Ok(None)`
     within the history's retention as "never started" and writes `failed` (for an entry
     restored from a backup, only when the `Rail` declares its history survives a restore),
     and reads `Pending`
     as "running" and releases the payee's acceptance (Paykit spec 7.2 step 2), so for a swap's
     attempt the adapter answers:
     - `Failed` only as item 6 says. Its evidence lives on the owner's Dispatch, so a restored
       wallet reads it again. It trusts the record's members as written by the wallet's own `swap`
       apps, a deliberate departure from Pubky Dispatch spec 8.2 that the swap spec states (Section
       6, Departures). A missing contract counts as evidence only on a record whose current version
       the Dispatch accepted as a write, never on one filled from an upload after a provider loss
       (Pubky Dispatch spec 12.6 step 3), which carries no proof, nor on one with `user_resolved`
       set. A compacted record answers from `compacted` even as an upload: only a final record is
       compacted, so one compacted with no contract and no refusal shows the quote expired with
       nothing funded. The adapter never answers `Ok(None)` for a swap's attempt.
     - An attempt that neither the adapter's store nor a complete, readable listing of
       `swap.swaps` names isn't a swap's: the wallet's other methods answer for it. While the
       app can't list or read `swap.swaps` (it holds no `swap` scope key yet, or a record is
       unreadable), the adapter answers `Err(RailError::Unavailable)` for every attempt it
       can't place, since any of them may be a funded swap's.
     - `Err(RailError::Unavailable)` while the record holds neither a contract nor a refusal and
       `valid_until` hasn't passed: the commit may still be answered, and a `Pending` answer
       would release the payee's acceptance for a swap that may not exist.
     - `Err(RailError::Unavailable)` for a swap with a contract, not yet `Paid` or `Failed` as
       below, whose record shows no funding started (`funding_started`, or a submarine `observed.funding_txid`) while the funding
       deadline hasn't passed by the Dispatch's time: nothing may have been funded yet, and a
       `Pending` answer would release the payee's acceptance. Past the deadline it answers
       `Failed` (item 6). On a record filled from an upload or rebuilt after a provider loss
       (`uploaded`, `recovered`, or an upload as its current version), a contract without that
       evidence answers `Pending` instead: the upload may predate the write, and a rebuilt
       record never holds it. A record holding `user_resolved: true` whose attempt the adapter
       has answered `Failed` keeps that answer when a contract is recovered later, unless the
       record shows evidence of payment (swap spec Section 6, Several devices).
     - For a disputed record (swap spec Section 6, `disputed`) these answers come before every
       other in this item and item 6: `Paid` on the evidence below; `Failed` once the provider's
       refund of a reverse lockup, or a claim of it as item 6 says, has 6 confirmations, or once
       it holds `user_resolved: true` and the wallet has accounted for earlier funding as below,
       with a contract or without one; otherwise `Pending` with a contract, and
       `Err(RailError::Unavailable)` without one. An attempt that no record names answers
       `Unavailable` too while the copies of any record stand, and while any disputed record holds
       no `paykit`, since a copy dropped or not uploaded may name it. The user ends the second by
       marking that record as paying no Paykit request (swap spec Section 6, `paykit`). A `Failed`
       already answered on `user_resolved: true` stays, as above.
     - `Pending` for a swap whose funding started until it is `Paid` or `Failed`, however long:
       absence of a payment on chain or in a Lightning history can't prove a funded leg won't
       land, since a restored wallet may not hold the history and an unconfirmed lockup can
       still confirm.
     - `Err(RailError::Unavailable)` whenever it can't read the record or the funding history
       now, and for every attempt it can't place while the owner's records are being uploaded
       again after a provider loss (Pubky Dispatch spec 12.6), or while a record rebuilt after
       that loss (swap spec Sections 9.2, 9.3), other than one written as it is because it shows
       its end (Section 9.2 there), names no Paykit attempt, final or not, since a
       final one may be the swap that paid or refunded this attempt. The user ends that by
       marking the rebuilt record as paying no Paykit request (swap spec Section 6, `paykit`). The
       same answer holds for an uploaded record with no contract past `valid_until` (swap spec
       Section 6, Several devices). The user resolves that from a payee receipt, or by confirming
       the swap never ran, which writes `user_resolved: true` into the record. A confirmation alone
       is no evidence: the adapter answers `Failed` on it only while the record holds no contract
       or is disputed, and only after the wallet has accounted for earlier funding
       (Paykit spec 7.3), that is, the
       tip is past the latest timeout the quote allows, and: for a submarine swap, the commit's
       invoice has expired and the owner's on-chain history since the quote shows no spend,
       confirmed or unconfirmed, that it can't place; for a reverse swap, the owner's Lightning
       history shows no payment of the commit's `payment_hash` at all, failed back or not (where
       the record holds a contract, one that failed back is no bar), and
       neither the chain nor the mempool shows an output paying `paykit.pay_to`'s exact address and
       amount since the quote; and for either, where the record holds a contract, the wallet
       shows that nothing was ever locked, as swap spec Section 6, Several devices, asks before
       the word is written: no lockup means no claim that could still pay the payee. A wallet missing either history can't account for it. After that
       answer, a contract recovered later changes it only with evidence of payment, which this check
       rules out (swap spec Section 6, Several devices). Until then it answers `Pending` on a
       disputed record with a contract, as above, and `Unavailable` on any other. It never answers
       `Ok(None)` or `RailError::Refused` there: the attempt stays open. A resume keeps the entry
       for later and finishes the rest; a reconcile that asks about an attempt outside the journal
       stops with the error and runs again later.
     - **Reverse:** `Paid` once the claim transaction output paying the payee's exact address and
       amount has 6 confirmations, the depth at which the swap's own claim writes `done`
       (swap spec Section 6), so a reorg can't undo a settlement Paykit already marked
       final. The proof is the ordinary `bitcoin-onchain-script` proof of that address
       ([Bitcoin payment proofs](../bitcoin-payment-proofs.md)).
     - **Submarine:** `Paid` once the owner holds a preimage matching the payee's BOLT11 payment
       hash, from whichever comes first: `swap.status`, an answer to `swap.status_request`, the
       provider's claim on chain, or the `swap.swaps` record. The proof is the ordinary
       `bitcoin-bolt11-preimage` proof. Once a preimage is known, the owner never refunds the
       lockup, even while the provider hasn't claimed it.

     The SDK asks about an attempt through `Rail::payment_by`, with the attempt's maker: the
     App ID of the own app that wrote it, from the claim's `attempt` record or the app's
     journal. Every `Unavailable` answer above for an attempt the adapter can't place (no
     `swap` scope key yet, an upload in progress, an unmarked rebuilt record) is limited by
     it: the adapter leaves to the wallet's other methods an attempt whose maker it can show
     never held the `swap` scope, since only apps holding `swap` write `swap.swaps`. Showing
     it takes every certificate the maker held under its App ID (Pubky Dispatch spec 3.2,
     4.3): the current certificate alone doesn't show it, since a renewal may have dropped
     `swap` and left the earlier certificate only as a hash in `renewed`, which the signer
     may purge. It never answers `Ok(None)` for such an attempt: the adapter can't tell which
     path asks, and for an attempt this app journaled, within the history's retention, both
     the resume and the offline outcome read `None` as never started and fail the attempt,
     the resume writing it `failed` on the claim; for an entry restored from a backup, they
     do so only when the method declares that its history survives a restore. A maker it
     can't account for, a removed app included, counts as holding `swap`, and so
     does one with an earlier certificate the adapter can't read: it still answers
     `Unavailable`.

     For an Executor's allowance (`Rail::allowance_history`, Paykit spec 8.3), the swap adapter
     reports each swap's handoff at the exact amount delivered to the payee, `paykit.pay_to`'s
     amount on a reverse swap and the quote's `amount_sat` (the payee invoice's amount, kept
     in `compacted` too) on a submarine swap, never the swap's fees. It answers `None`, so the
     Executor treats the history as incomplete, whenever it can't read `swap.swaps` in full or
     would answer `Unavailable` above for any swap's attempt (an upload in progress, an
     unmarked rebuilt or disputed record, a funding history it can't read now). A swap that item 6 fails
     as "Nothing was funded" is not listed, as Paykit spec 8.3 says of a handoff that never
     happened: one with no funding started, or with `unfunded` set without `timed_out` (the
     funder stopped before the handoff, or the funding deadline passed). A swap with funding
     started and `timed_out` set is listed, since its leg may have been handed off, and so is a
     disputed one with a contract until the user's word fails it (item 5); a swap
     the adapter can't yet tell funded or not makes the answer `None`; and a swap's attempt is listed once, as the swap's handoff,
     never again under the method that funded it.

     The swap method declares (Paykit spec 7.2, "What a payment method declares"; `paykit-sdk`
     `RailDeclaration`) the values below. The SDK reads one declaration for the wallet's `Rail`,
     so the wallet declares `history_survives_restore = true` only when every method behind it
     does, and the shortest `history_retention_ms` of them all:
     - `history = true`, keyed by the attempt ID, which the adapter maps to its swap through its
       store or the `swap.swaps` record;
     - `history_survives_restore = true`: it never answers "never started" for a swap's
       attempt, and its `Failed` answers rest on the `swap.swaps` record, which a restored
       device reads again; every other answer it can't back with evidence it holds stays
       `Pending`. A provider's `swap.status`, `swap.list` or `not_found` is never this history:
       an empty or failed provider answer after a restore proves nothing about the payment;
     - `history_retention_ms` with no bound of its own: the record is written before the commit
       and never deleted, under a permanent policy (swap spec Section 6), so it is readable as
       long as the account is. A compacted record answers as the full one, from its
       `compacted` member.
  6. **Definitive failure (`#302`; swap spec Section 10):** the adapter answers `Failed`, or the
     SDK writes `failed`, only in these cases, each on evidence in the `swap.swaps` record or on
     chain, so a restored wallet reads the same answer; on a disputed record, only as
     item 5 says, and for an attempt ended before its handoff, below:
     - Nothing was funded:
       - the adapter failed the attempt on proof that no swap exists, or the quote expired with no
         contract in the record (item 2), outside uploads and `user_resolved` records (item 5);
       - the funder recorded `unfunded`: `fund_staged_attempt` stopped before the handoff, or
         found the attempt ended before its handoff (item 3), or the contract's funding deadline
         passed unfunded (item 2);
       - past the contract's funding deadline, the app that made the attempt ends one that its own
         journal shows waiting and never handed off (item 3), on a disputed record too: that app
         alone could fund it, so nothing was. An entry restored from a backup shows no such thing
         (item 7);
       - a read's service time is past the contract's funding deadline and the record shows no
         funding started (`funding_started`, or a submarine `observed.funding_txid`), on a
         record never filled from an upload or rebuilt after a provider loss (item 5): it can never
         be funded;
       - the user confirmed the swap never ran (`user_resolved`), on the wallet evidence item 5
         requires.
     - The leg was funded, but nothing can pay the payee. These never set `unfunded`:
       - a reverse swap's hold invoice payment failed back: the funder recorded `failed_back`
         (swap spec Section 6), and a fresh read of the swap's claim, after that write committed,
         shows no open, `unknown` or possibly broadcast attempt (swap spec Section 6, Record
         before revealing), outside any upload after a provider loss (item 5). From then on no app
         claims the lockup, so it can't pay the payee;
       - the provider's refund of a reverse lockup has 6 confirmations, read from the chain.
       - a reverse claim of the swap's lockup has 6 confirmations and no output paying
         `paykit.pay_to`'s exact address and amount (swap spec Section 6, Several devices).
     - Past the timeout, nothing can pay the payee: any own app, the funder included, set `unfunded`
       with `timed_out`
       under swap spec Section 6, "Final, then compacted, never deleted" (a submarine swap whose
       invoice has expired with no lockup ever seen on chain, or a reverse swap whose hold invoice
       has expired with no lockup ever seen and no claim possibly broadcast, in both with no
       `observed.funding_txid` recorded, which counts only on a record never filled from an
       upload or rebuilt; a reverse lockup that a
       conflicting transaction with 6 confirmations invalidated counts as never seen). The hold
       invoice may have been paid and be failing back, but no claim can reveal the preimage any
       more.

     A confirmed owner refund of a submarine swap is not failure: the provider may have paid the
     payee's invoice and failed to claim before the timeout, so a refunded submarine swap
     without a preimage stays open. Otherwise the attempt stays open and blocks automatic
     retries, and only a payee receipt or the user resolves it; the wallet shows the provider's
     failure status and a confirmed refund as context. On Bitkit the owner's Lightning payment
     runs on Spark, whose payment history must show a hold-invoice payment failed back before
     the funder records `failed_back`; until it does, a reverse swap stays open until the
     refund confirms.
  7. **Seed restore:** a restored wallet reads its `swap.swaps` collection, re-derives per-commit
     keys and preimages from `owner_ref` + seed, and reconciles the linked Paykit `attempt_id`.
     `fund_staged_attempt` and `fail_staged_attempt` refuse a restored journal entry, so a
     restored wallet never funds a commit staged before its backup: such an attempt resolves
     through `Rail::payment_by(attempt_id, maker)` at each resume and reconcile (item 5), or by the user.
     For a swap whose record was lost with a Dispatch provider (Pubky Dispatch spec 12.6), or a
     swap made outside Paykit, the `swap.list_request` listing fallback rebuilds swaps in both
     directions from the listed quote and commit, recording the contract as `recovered`, which
     nobody funds (swap spec Sections 6 and 9.3). The listing can't carry the payee's output or
     the Paykit attempt, which only the lost record held: a rebuilt reverse swap claims to the
     owner, and its Paykit attempt waits for the user (item 5). Nor can a restored wallet check
     a claim the lost device already made against the payee's output; a payee receipt resolves
     that attempt.

### 4.3 Orchestra Swaps

Integrates Flashnet Orchestra cross-chain / cross-layer conversion routes (building on
`synonymdev/bitkit-core#165`, `modules/usdt/orchestra.rs`, and `bitkit-usdt-service`).

- **Capabilities covered:** cross-asset and cross-chain routes (such as EVM/Tron USDT <-> Arbitrum
  USDT0 and Bitcoin/Lightning/Spark <-> stablecoin corridors supported by Orchestra), modeled as a
  wallet-local provider adapter or advertised by a provider under `cross-asset/1`.
- **Atomicity and trust:** `provider_trusted` (funds are sent to a provider-bound deposit address
  or bridge contract; Orchestra executes conversion/delivery or refunds to a verified source-chain
  address).
- **Protocol and router rules:**
  1. **Exact-out requirement for direct Payee delivery:** to pay a Payee's Payment Endpoint directly
     in one leg, the Orchestra quote MUST guarantee an exact delivered `PaymentAmount` after
     provider fees (such as fixed-output order modes). Standing-address deposit routes whose output
     is only an indicative estimate (or batched) MUST NOT auto-pay a Payee Request directly unless
     wrapped in an exact-out provider quote or confirmed as a wallet self-transfer first (Paykit
     spec 7.2 step 1). Even with an exact-out quote, Gate 6 keeps every
     `provider_trusted` route out of `AllowanceAutoPay` in this version: the user confirms it.
  2. **Strict chain and token pinning:** source and destination addresses and unit scaling (such as
     6-decimal Arbitrum USDT0 vs. 18-decimal BSC USDT, normalized to Paykit's exact decimal
     `PaymentAmount` via the `#733` identifier table) are validated before `attempt`; an EVM
     address is never reused on an unlisted chain.
  3. **Paying order and completion evidence:** write `attempt` with `orphan_after` covering the
     provider's maximum fill + refund SLA before funding the deposit. Provider order status (`in_transit`,
     `completed`) is treated as a hint only: the Attempt is marked `done` only when destination-chain
     settlement to the Payee's endpoint is verified (producing the destination rail's settling proof
     once defined -- v0.2's USDT / ERC-20 proof profile is deferred per `#733` -- or a
     `routed-fill-v1` proof bound to the delivered leg's settlement ID when advertised by the Payee),
     and marked `failed` only upon verified source-chain refund evidence proving non-delivery.

### 4.4 Arkade Swaps

> **Bitkit product note:** Bitkit parked its Arkade runtime in
> [synonymdev/bitkit-core#185](https://github.com/synonymdev/bitkit-core/pull/185) and
> [synonymdev/bitkit-android#1947](https://github.com/synonymdev/bitkit-android/issues/1947) after
> selecting Spark for Lightning. Arkade remains specified in this capability and router architecture
> so `#448`'s full route matrix is covered and any Arkade-enabled Paykit wallet or provider adapter
> can plug into `paykit-router` without protocol changes.

Arkade (`synonymdev/bitkit-core#183`, `#185`) contributes two distinct route shapes to the router:

1. **Arkade Collaborative Batch Offboard (VTXO -> On-Chain Bitcoin Payee Endpoint):**
   - **Mechanics:** spends wallet Arkade VTXOs into the operator's next commitment batch paying
     exact `amount_sat` to the Payee's `btc-{network}-*` address, with the operator's exit fee
     charged on top (`debit_sat = amount_sat + exit_fee_sat`, matching `arkade_offboard_exact`).
   - **Atomicity:** `operator` (requires the Ark operator's co-signature to include the offboard in
     a batch; VTXOs retain unilateral on-chain exit if the operator stalls).
   - **Completion evidence:** confirmed batch transaction containing the Payee's exact on-chain
     output (ordinary Bitcoin `payment_proof`).
2. **Arkade Intents / VHTLC Swaps (VTXO <-> Lightning BOLT11, or `swap` Protocol over Arkade):**
   - **Mechanics:** quotes an Arkade provider (over Nostr NIP-44 kind 24859 today, or natively over
     the Pubky Dispatch `swap` protocol), funds a VHTLC v2 covenant lockup from VTXOs, and settles
     when the provider pays the Payee's BOLT11 invoice and reveals the preimage (or claims into
     VTXOs on reverse receive).
   - **Atomicity:** `hash` (VHTLC preimage lock with `refund_locktime`) or `point` (adaptor
     transfers).
   - **Attempt horizon and durable backup requirement:** if a send fails without cooperative
     provider refund, VHTLC funds remain locked until `refund_locktime` (~7 days / 612,000 s),
     during which the provider can still claim with the preimage or the wallet can refund. Because
     invoice expiry can be much shorter than `refund_locktime`, Paykit's `attempt` `orphan_after`
     for a VTXO -> BOLT11 VHTLC send MUST cover `refund_locktime` plus a claim and handoff margin
     (Paykit spec 7.2, "Handoff window"). Once the VHTLC is funded, neither a provider failure
     status nor a refund without a preimage proves the Payee's invoice went unpaid, so the Attempt
     stays open (blocking automatic retries) until a Payee receipt or explicit user confirmation
     resolves it (as in Section 4.2 step 6). The wallet MUST also persist the VHTLC swap record
     (quote/RFQ IDs, preimage salt when non-HD, covenant scripts, `refund_locktime`, and linked
     `attempt_id`) in its durable encrypted backup (`swaps` Shared record or Dispatch `AppBackup`)
     *before* funding, because the Arkade indexer alone cannot reconstruct Lightning VHTLC swaps
     from seed.

### 4.5 Deferred / Future Capability Profiles (`conditional/1`, `payjoin/1`, `credit-route/1`)

These sketched profiles from the settled `#229` design review are carried forward here as
**deferred / out of scope for `#448`'s initial implementation slices**, so `paykit-router` and the
`paykit_ext:paykit-cap` boundary stay extensible without blocking `#448`:

- **`conditional/1` (atomic / conditional settlement; candidate owner `pubky/locks`):** a payment
  completes only if a declared condition holds (`preimage`, `adaptor`, `attestation:<attestor key>`,
  or `locks:<criterion type>`) and refunds by timeout otherwise. Atomicity is `hash` or `point` for
  secret-release conditions and `attested` for attestor release. The payer funds in one foreground
  session with nothing further to do; release requires an online payee or attestor within the
  declared maximum hold time.
- **`payjoin/1`:** interactive receiver-assisted Bitcoin transaction batching / input contribution
  for `MostPrivate` on-chain payments (1 round trip before sender broadcast).
- **`credit-route/1`:** Atomicity credit-line routing across always-on neighbours
  (`credit_bounded` atomicity, TTL-bounded holds).

---

## 5. Route Capability Matrix Across Router Modes

| Route / Capability | Source -> Payee Endpoint | Atomicity Class | Typical Finality | Privacy Profile | `Paykit` Completion Evidence | Attempt `orphan_after` Horizon |
|---|---|---|---|---|---|---|
| **Direct Off-Chain** (Lightning / Spark LN / Direct VTXO) | LN / Spark -> `btc-lightning-*` | `direct` | Seconds (1 foreground step) | High (especially single-use Private Payment List endpoint) | BOLT11 preimage / rail settlement ID | Minutes (invoice / payment timeout) |
| **Direct On-Chain** (Bitcoin / Arbitrum USDT0) | BTC / USDT0 -> `btc-*` / `usdt-arbitrum-*` | `direct` | 10-60 min (BTC) / seconds (Arb) | Medium-High (highest with `payjoin/1` or single-use address) | Confirmed txid + output proof | Mempool / confirmation horizon |
| **Contacts Allowance** (`paykit_allowance_execute`) | Allowed payer rail -> Allowee Request endpoint | Underlying rail's class | Background automatic (0 user prompts) | High (same Counterparty, no third party) | Underlying rail's `payment_proof` | Underlying rail's `orphan_after` |
| **Allowance-Routed Provider** (`allowance-route/1`) | Payer Allowance Asset -> Provider -> Payee Asset | `provider_trusted` | Seconds to minutes (user-confirmed Payee execution; Allowance funds `P`) | Medium (provider learns Payee delivery) | `routed-fill-v1` (bound to delivered leg ID) in `payment_proof` | Provider quote + delivery SLA |
| **Contacts Pubky Swap** (`swap` Protocol, Contact provider) | LN <-> `btc-{net}-*` | `hash` | Sub: ~20 min; Rev: ~30 min (+ wake) | Medium-High (trusted Contact, no public RFQ fan-out) | Confirmed claim txid (rev) or BOLT11 preimage (sub) | Rev: HTLC timeout + claim-bumping margin; Sub: timeout + margin |
| **Public Pubky Swap** (`swap` Protocol, Public provider) | LN <-> `btc-{net}-*` | `hash` | Sub: ~20 min; Rev: ~30 min (+ wake) | Medium (RFQ reveals amount/timing to queried providers) | Confirmed claim txid (rev) or BOLT11 preimage (sub) | Rev: HTLC timeout + claim-bumping margin; Sub: timeout + margin |
| **Orchestra Swap** (`cross-asset/1` / Provider leg) | Multi-chain USDT / BTC / LN -> target endpoint | `provider_trusted` | Seconds to minutes (chain-dependent) | Low-Medium (companion gateway + cross-chain footprint) | Verified destination transfer proof / `routed-fill-v1` | Provider fill + source refund SLA |
| **Arkade Offboard** (`arkade_offboard_exact`) | Arkade VTXO -> `btc-{net}-*` | `operator` | Next Ark batch round (seconds to minutes) | Medium (operator co-signs batch) | Confirmed Ark batch txid + Payee output | Batch round timeout + margin |
| **Arkade VHTLC Swap** (Intents / `swap` over Arkade) | Arkade VTXO <-> `btc-lightning-bolt11` | `hash` / `point` | Seconds (send) to minutes | Medium (provider sees invoice) | BOLT11 preimage (send) / claimed VTXO | Send: `refund_locktime` (~7d) + margin (invoice expiry is pre-funding / receive only) |

---

## 6. Implementation Order and Prerequisites

**Spec-first rule (`AGENTS.md`).** Every change to Paykit v0.2 protocol rules, wire formats, or
conformance lands in its own specification PR on `master` before any code depends on it, and
`specs/v0.2/vectors/` regenerates only through such a spec PR. Code-only slices (`paykit-sdk`
additive hooks and `paykit-router` library work) do not modify `specs/v0.2/` or regenerate vectors.

Work proceeds in separated spec and code slices:

1. **Spec Slices (each its own spec PR on `master`, before dependent code/vectors):**
   - **Normative Identifier Facts Table (`#733` -- published):** versioned identifier table in
     [`specs/payment-endpoint-identifier.md`](../payment-endpoint-identifier.md) Section 7 (version
     1 covering Bitcoin on-chain networks `bitcoin`, `testnet`, `signet`, `regtest` and Lightning,
     with USDT entries waiting for v0.2's USDT proof profile), `specs/v0.2/spec.md` Section 1
     rewording, and the `specs/v0.2/conformance.md` outside-conformance note.
   - **Paykit Router Preference Modes (`#449` -- landed):**
     [`specs/router/router-modes.md`](../router/router-modes.md), outside Paykit v0.2 conformance.
   - **Static Payee Feature Declarations (`paykit-features/1` -- pending spec PR):** settle the
     exact App record member under `protocols.paykit` (wire 3.2) and Paykit spec 4 publication rules
     for selling apps holding `paykit_request` or `paykit_request:<label>`, then regenerate
     `specs/v0.2/vectors/documents.json` in a dedicated spec PR before implementing `paykit-lib` /
     `paykit-sdk` support.
   - **Allowance-Routed Cross-Asset Spec (`allowance-route/1` -- pending spec PR):** settle whether
     `allowance-route/1` stays outside Paykit core or proposes dedicated `specs/v0.2/` changes
     (resolving `paykit_ext` non-payment semantics, opaque `metadata`, and any permanent
     `allowance_route_flows` collection policy hash in `specs/v0.2/vectors/identifiers.json`) before
     any `allowance-route/1` code or vectors land.
   - **Sibling `swap` Protocol (`#302` -- external spec):** settled in `coreyphillips/pubky-swap`,
     with Paykit referencing swap state opaquely.
2. **Code Slice A -- `paykit-sdk` Additive Routed-Execution Seams (no spec/vector changes):**
   - `Paykit::accept_allowance`, `Paykit::accept_executable_allowance`, and Section 8.3.1 initial
     ledger creation already ship on `master` (`paykit-sdk/src/allowances.rs`).
   - Landed in `#884`: three additive, non-breaking `paykit-sdk` seams required by routed
     execution (Section 4.2 shows how a swap uses them):
     1. **Per-attempt `orphan_after` override:** allows callers and `paykit-router` to size each
        route's horizon (short Lightning vs. multi-day reverse swap or VHTLC) rather than sharing
        one app-wide `orphan_after_s`.
     2. **Staged commit / funding handoff seam:** writes and verifies the `attempt`, lets a
        provider adapter run its commit stage without releasing the Payee's acceptance on `Pending`
        or a lost answer, and runs fresh `final_payment_check` / `payment_fence` checks immediately
        before funding (Section 3.1).
        The renewed view after the provider's agreement, a resume failing a waiting attempt whose
        wait can no longer end in a handoff, and the `PayOutcome::Resolved` answer for an entry
        that ended before its handoff (Section 4.2, items 2 and 3; Paykit spec 7.2, Waiting before
        the handoff) aren't in `#884`: that SDK change follows.
     3. **Executor pre-execution context & authorization hook:** passes verified request hash,
        `metadata`, counterparty, Allowance context, and execution mode to the host /
        `paykit-router` before an Executor attempt (enabling Gates 4 & 6 and host payment-method
        fee policy without changing core wire formats).
3. **Code Slice B -- `paykit-router` `plan` / `execute` & Identifier Table Lookup (no spec/vector changes):**
   - Build on the landed `paykit-router` crate (`bitcoin`, `token`, `math`, `rank`) to expose:
     - Normative `#733` identifier facts table lookup (version 1) enforcing automatic-routing
       eligibility for missing or newer-version entries.
     - Provider adapter traits and staged `plan` / `execute` orchestration (Stage A/B hard gates,
       mode-aware short-circuit on a direct route, mode-specific RFQ fan-out with `rfq_timeout_s`, and
       single-route confirmed execution over the `paykit-sdk` handoff seam).
   - Wire host provider adapters (Contacts Allowances, Contacts/Public Pubky swaps, Orchestra
     exact-out routes, Spark service legs, and the feature-gated Arkade adapter) in host wallets.
4. **Code Slice C -- Multi-Protocol FFI Enrollment & Extension Bindings:**
   - `paykit-sdk` already ships `join_with_protocols` / `load_with_protocols` /
     `restore_with_protocols` / `attach`, `PaykitConfig::with_extension_kinds`, `send_extension`,
     and the 64/128 bounded unread extension pool (`paykit-sdk/src/extensions.rs`, `paykit.rs`).
   - Widen `paykit-ffi` enrollment from Paykit alone once a second protocol has a Rust
     implementation, and expose `paykit-router` bindings alongside `paykit-ffi` and the browser SDK
     (`#542`).
5. **Code Slice D -- `pubky-swap` & Host Wallet `swap` Integration (`#302`):**
   - Implement the `swap` Pubky Dispatch `Protocol` (`protocols.swap`, `swap.*` messages,
     permanent `swap.swaps` collection, Invite-code first contact, exact-output reverse claim fee
     budgeting) and migrate host wallets onto the wallet's real Pubky Identity, including
     kill/restore tests.
   - **Transition (`pubky-swap#142` Section 12):** swaps already funded on `direct/1` finish there,
     while new swaps move to the Pubky Dispatch `swap` protocol once hosts adopt
     `pubky-dispatch-client` and signers support the `swap` scopes.
