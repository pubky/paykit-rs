# Route Solver Preference Modes

**Status.** Draft for [pubky/paykit-rs#449](https://github.com/pubky/paykit-rs/issues/449), under
[pubky/paykit-rs#430](https://github.com/pubky/paykit-rs/issues/430). It specifies how
`paykit-solver` ranks routes in its three preference modes, `cheapest`, `fastest` and
`most_private`: what each mode compares, the order of its tie-breakers, and its amount and fee
thresholds. It builds on the solver model in
[`capabilities-and-routing.md`](../v0.2/capabilities-and-routing.md) Section 3 and replaces the
sketch in its Section 3.3. Not frozen.

**Outside Paykit conformance.** This document specifies the `paykit-solver` library, not Paykit.
How a wallet ranks routes is its own choice: a wallet that ranks differently, or uses no solver,
is still a conforming Paykit v0.2 implementation (`specs/v0.2/conformance.md`).

Everything else about a route stays where `capabilities-and-routing.md` puts it: the hard eligibility gates
(Section 3.2), `plan` and `execute` (Section 3.1), the refused-commit rule (Section 3.3), and each
route's mechanics (Section 4). The identifier facts come from the normative identifier table
([pubky/paykit-rs#733](https://github.com/pubky/paykit-rs/issues/733)).

---

## 1. Principles

1. **A mode ranks; it never admits.** Modes order the candidates that passed the Stage A and
   Stage B gates. No mode relaxes a gate, the atomicity floor, a fee cap or the leg cap.
2. **Route-agnostic.** The solver knows no provider by name. Each adapter describes its candidate
   with the facts in Section 2, and the modes compare those facts only. A new provider kind needs an
   adapter, not a new rule here.
3. **Own balance first.** A payment the wallet can make from its own balance, with no third party,
   is preferred in every mode (Section 3).
4. **Deterministic.** The same inputs give the same ranking on every implementation: integer
   arithmetic, named rounding, and a final tie-break on `route_id`.
5. **Single leg.** With `allow_two_leg = false` (Gate 5), every candidate has one leg at most.
   Ranking two-leg routes is left to the change that turns them on.

## 2. Candidate Facts

Each candidate that reaches ranking carries these facts. Adapters supply them; the solver checks
the ones it can (`route_id` uniqueness, amounts against the quote, atomicity against the table in
Gate 3).

| Fact | Meaning |
|---|---|
| `route_id` | Text unique within one `plan` and built only from facts known before quoting, so the same inputs give the same RFQ order: `<adapter>:<source>:<provider>:<offer>:<payee app>:<destination>`. `<source>` is the wallet balance that funds the delivered amount (the `SourceBalanceId`); `<provider>` the provider's stable identifier in that adapter (its Pubky identity and the App ID of the record that published the offer, joined by `/`, where it has them, else the adapter's own name for it), empty for `direct`; `<offer>` the offer or edge ID the provider published, empty when none; `<payee app>` the App ID that published the Payee's endpoint; `<destination>` its Payment Endpoint Identifier and the SHA-256 of its payload in lowercase hex, joined by `/`, so a replacement invoice or address gets its own ID. The digest covers the payload as the adapter spells it canonically, so two spellings of one destination share an ID: a bech32 string, such as a BOLT11 invoice, an LNURL or a segwit address, is lowercased first. Each segment percent-encodes `%` and `:` with uppercase hex (`%3A`). Never a quote ID. The final tie-break, compared bytewise, lowest first. |
| `group` | `direct` or `routed` (Section 3). |
| `spend` | What the wallet must have available for this route, gross: the delivered amount plus every fee and reserve the wallet commits (service, network, and any claim fee budget), with nothing subtracted for what may come back. It is one Payment Amount per asset spent, since a route can pay a fee in another asset (gas on an EVM chain); per asset it is the sum of Gate 8's `debit + max_fee` over the balances in that asset, which Gate 8 still checks one balance at a time. Before quoting it is the indicative value, or absent when the provider publishes none. |
| `eta_s` | Expected seconds from the start of `execute`, once the user confirms, to the Payee's settlement evidence (the completion evidence of `capabilities-and-routing.md` Section 4.2 step 4), counting every step `execute` waits on (Section 2.2). `null` when unknown. |
| `atomicity` | The route's class, `min(leg.atomicity)` in the ordering of Gate 3. |
| `custodial` | `true` when someone other than the payer and Payee can hold the funds mid-route and the payer cannot get them back on its own. The adapter supplies it per leg, apart from atomicity: a leg with a unilateral exit the payer can take alone is not custodial (an Arkade offboard is `operator` but not custodial). A `provider_trusted` or `fiat_attested` leg is always custodial and a `hash` or stronger leg never: the solver sets those itself, whatever the adapter says. |
| `new_party` | `true` when the route involves a third party that is neither one of the payer's Contacts nor a service the wallet already holds a balance with. Always `false` for `direct`. |
| `onchain_txs` | The number of on-chain transactions the route publishes that spend the payer's coins or pay the Payee's endpoint. |
| `reusable_endpoint` | `false` when the Payee gave the endpoint for one payment: a Private Payment List entry with `single_use: true`, a one-time Payment Request's endpoint, or a recurring Request's per-period endpoint (`per_period_endpoints: true`, from the Request for its first period and from Period details after). `true` otherwise, including a recurring Request's `payment_endpoints` without `per_period_endpoints`, which serve every period (Paykit spec 8.2). |
| `valid_until` | When the quote stops holding (Gate 8). |

Every candidate delivers exactly the amount Paykit spec 7.2 step 1 computes for its endpoint
(Gate 7), so candidates differ only in what they cost the payer, how long they take and what they
expose. That amount can differ by endpoint through rounding to the endpoint's smallest unit
(50,000.1 sats is 50,000.1 over a millisatoshi Lightning endpoint and 50,001 on chain); both stay
eligible, and the difference is part of `spend`.

### 2.1 Cost

A candidate's **cost** is its `spend` minus the requested Payment Amount, both in the requested
amount's asset (the **comparison asset**). Modes compare the converted `spend` itself and never
subtract: it is what the payer gives up for the same obligation, so ordering by spend is ordering by
cost. Cost can be negative (a route whose quote beats the reference rate); it is only shown, never
computed for ranking.

- **Arithmetic.** Spends are converted, summed and compared as unsigned integers scaled by 10^18,
  as in `wire-format.md` Section 1.2. Intermediate products use 256-bit integers or an equivalent
  overflow check; an overflow makes that candidate unpriced.
- **Another asset.** Each part of `spend` in another asset converts with the host's **reference
  rates**, a `plan` input beside `conversion_rates`: the host's current rates for each asset it can
  spend, in the form of Paykit wire 4.4 rates (units of that asset per unit of the requested asset).
  Only asset-wide selectors (`btc`, not `btc-lightning`) convert a part, since a part names an asset
  and no rail; a rail-qualified reference rate is ignored. The converted part is `part / rate`,
  rounded **up** to the next 10^-18: a conversion never understates a cost. The Request's or Period
  details' own rates are not used here: converting back with the rate that priced the payment would
  cancel out that rate's markup and hide it. Reference rates only compare candidates; they never
  change what is paid, which stays as Paykit spec 7.2 step 1 and the binding quote set it.
- **Unpriced.** A candidate with no `spend`, or with a part no reference rate converts, is
  unpriced. Wherever a mode compares cost, an unpriced candidate counts as costlier than every
  priced one, and two unpriced candidates count as equal, so the mode's later keys decide.
  `fastest` counts it within the premium only when no candidate of its group is priced
  (Section 4.2).

When every candidate spends only the comparison asset, which is the common case (a `btc` Request
paid from `btc` balances), no rate is needed.

### 2.2 Expected Time

`eta_s` sums the expected time of each step `execute` waits on, in order: the provider commit
round trip, funding, the confirmations the route needs, and the provider's delivery or the claim.
Planning and RFQs before the user confirms don't count. The adapter supplies it from its own rail's
timings (a Bitcoin adapter, for example, from the expected block interval); the solver knows no
rail's times.
Modes compare `eta_s` through these buckets, so small estimate differences do not outweigh cost:

| Bucket | `eta_s` |
|---|---|
| `instant` | at most 30 |
| `minutes` | 31 to 900 |
| `hour` | 901 to 7,200 |
| `slow` | above 7,200, or `null` |

Illustrative values: a Lightning payment or an off-chain transfer is `instant`; a one-confirmation
on-chain payment is `minutes`; a reverse swap waiting on lockup confirmations and a claim is
`hour`.

## 3. Direct First

A candidate is **`direct`** when a balance the wallet holds pays the Payee's endpoint over that
endpoint's own rail, with no provider or service leg in between (for example Lightning to a
`btc-lightning-bolt11` endpoint, or on-chain coins to a `btc-bitcoin-p2wpkh` endpoint). The host
decides which of its balances pay a rail directly. Every other candidate is **`routed`**.

In every mode:

1. All `direct` candidates rank before all `routed` candidates. Each mode orders the candidates
   inside each group with its own keys (Section 4).
2. `plan` applies Stage B to the `direct` candidates before any RFQ. When at least one passes,
   `plan` sends no RFQ to any provider and returns only the `direct` candidates that passed: no
   routed candidate could rank above them, and a direct route has no provider commit to refuse.
   Nothing about the payment reaches a third party. If the time checks of Section 6 then drop every
   direct candidate, discovery opens as if none had passed.
3. A candidate has a **deadline** when the plan has a `payment_deadline_ms`, or when the route pays
   at the rates of Period details (Paykit spec 8.2), whose `expires_at` is `rates_expire_at_ms`; a
   Request's own fixed rates don't expire, and a route that pays the requested asset 1:1 keeps only
   the payment deadline. It must **fit** each that applies: `now_ms + eta_s * 1000 <=
   payment_deadline_ms`, and `now_ms + eta_s * 1000 <= rates_expire_at_ms`, since a payment verified
   after the rates expire isn't credited at them; the payer also uses the rates only while `now_ms <
   rates_expire_at_ms` (Paykit spec 8.2). Sums are computed without overflow (a sum past `u64`
   misses). `now_ms` is the later of the device clock and the highest service time the wallet has
   verified (Paykit spec 7.2), read when the check runs. Stage A drops a candidate whose indicative
   `eta_s` misses its deadline (Gate 4), and every candidate that `now_ms` alone already makes miss;
   Stage B drops one whose `eta_s` is unknown or misses it (Gate 8). Before each RFQ, `plan` checks
   the candidate's Stage A deadline fit again at the current `now_ms`. So a direct route too slow
   for the deadline never stops discovery, and the walk in Section 4.3 never asks a provider that
   already says it is too slow. `execute` checks the fit once more on entry, when the user confirms
   or an Allowance authorizes the route, with its whole `eta_s`, before it writes an attempt or
   commits with a provider: a route that no longer fits is not run, and the host plans again.
4. `plan` takes the `route_id`s of routes whose attempts already failed for this payment
   (`excluded_routes`) and leaves them out before Stage A. After a direct payment fails at
   `execute`, the host plans again without it, and discovery opens.

A routed route can be cheaper than a direct one, for example a service withdrawal against a direct
on-chain payment at a high fee rate. Direct still wins: it trusts no one, tells no one, and keeps
the user's own balance as the default way to pay, which is how wallets route today. A user who
wants otherwise pays by hand.

## 4. Modes

The default mode is `cheapest`. Each mode orders the candidates of a group by its keys, compared in
order; a later key decides only when every earlier key is equal.

### 4.1 `cheapest`

1. Cost, lowest first (Section 2.1).
2. Atomicity, strongest first.
3. ETA bucket, fastest first.
4. Privacy facts, in the order of Section 4.3.
5. `route_id`.

### 4.2 `fastest`

`fastest` pays a bounded premium for speed. Let `cheapest_spend` be the lowest converted spend
among the group's priced candidates, and `premium` be `mode_premium_bps` of the requested amount,
rounded **down** to 10^-18:

```text
premium = floor(requested_amount * mode_premium_bps / 10_000)
within  = spend <= cheapest_spend + premium
```

When no candidate of the group is priced, there is no cost to bound, and every candidate of the
group counts as `within`.

Candidates `within` the premium come first, ordered by:

1. ETA bucket, fastest first.
2. Cost, lowest first.
3. Atomicity, strongest first.
4. `eta_s`, lowest first (`null` last).
5. `route_id`.

The others follow in `cheapest` order. Rounding the premium down keeps the extra spend at or below
the stated bound.

### 4.3 `most_private`

`most_private` minimizes what the route exposes. A candidate's privacy facts are known before it is
quoted, since they describe the route, not its price. They compare in this order, `false` and
fewer first:

1. `custodial`
2. `new_party`
3. `onchain_txs`
4. `reusable_endpoint`

Then atomicity (strongest first), cost (lowest first), ETA bucket (fastest first) and `route_id`.

**Discovery.** Asking a provider for a quote already tells it the amount and timing, whether or not
the route wins. So `most_private` decides whom to ask before it ranks anything:

1. It pre-ranks the routed candidates that passed Stage A by the keys above, on indicative values.
   This list includes locally quoted candidates (Section 4.4).
2. It walks the list in order. A locally quoted candidate needs no RFQ and goes through Stage B
   when the walk reaches it; any other gets one RFQ, and the walk waits for its answer for at most
   `rfq_timeout_s`.
3. The first candidate whose binding quote passes Stage B ends the walk: candidates further down
   that need an RFQ are never asked. No answer within `rfq_timeout_s`, a refused quote, or one that
   fails Stage B moves the walk to the next candidate.
4. Once one kind's cap is reached (Section 4.4: `fanout_budget` RFQs to providers that are not new
   parties, and as many to new parties), the walk skips the remaining candidates of that kind that
   need an RFQ and goes on over the others.
5. If the time checks of Section 6 then drop the candidate that ended the walk, the walk goes on
   from the next candidate.

The walk only decides whom to ask, not who wins. Every locally quoted candidate goes through
Stage B, wherever it sits in the list, since checking it tells no one anything. `plan` then returns
every candidate that passed Stage B (the one that ended the walk and the locally quoted ones) in the
order of the keys above, as Section 6 says; the first of them wins.
`most_private` applies no premium bound: the fee caps of Gates 5 and 8 still hold.

### 4.4 Fan-out

An **RFQ** is any request that sends the payment's amount or destination to someone, whoever
they are: a swap RFQ, but also a service's quote that needs the Payee's address and amount, such as
a withdrawal quote from a service the wallet holds a balance with. A **locally quoted** candidate is
one the wallet prices without sending either, such as a direct payment, or a service whose fee the
wallet computes from a schedule it already has. Locally quoted candidates send no RFQ and go
straight to Stage B.

- `fanout_budget` caps the RFQs one `plan` sends to providers that are not new parties (Contacts'
  providers and services the wallet holds a balance with), and caps separately the RFQs to new
  parties: up to `fanout_budget` of each. So a Contact's provider that publishes no indicative price
  is not crowded out by public providers that do.
- `cheapest` and `fastest` pre-rank the routed candidates that passed Stage A by their own keys on
  indicative values (Section 2.1 places those without indicative pricing) and send RFQs in
  parallel to the first candidates of each kind that need one, within those caps.
- `most_private` sends them one at a time, both kinds in its own order (Section 4.3).
- A provider that gives no answer within `rfq_timeout_s` of its RFQ is treated as having refused. A
  quote that arrives later is discarded for this `plan`; it was never a candidate, so nothing
  commits it.

### 4.5 Allowance Auto-Pay

An Allowance payment by the Executor (`AllowanceAutoPay`) uses the user's Allowance route
preference, `cheapest` by default (`capabilities-and-routing.md` Section 4.1.1 step 3). Which
routes it may use is Gate 6's to decide: in this version, a route with a `provider_trusted` or
`fiat_attested` leg is manual-only there.

## 5. Thresholds and Defaults

| Name | Default | Meaning |
|---|---|---|
| mode | `cheapest` | The user's preference; the host passes it to each `plan`. |
| `fanout_budget` | 3 | The most RFQs per `plan` to providers that are not new parties, and separately to new parties: in parallel in `cheapest` and `fastest`, one at a time in `most_private` (Section 4.4). |
| `rfq_timeout_s` | 10 | How long `plan` waits for one RFQ's answer (Section 4.4). |
| `mode_premium_bps` | 100 | How much more than the cheapest route `fastest` may cost, in basis points of the requested amount. |
| ETA buckets | 30 s, 900 s, 7,200 s | Section 2.2. |

The fee caps, quote freshness (5 s) and the atomicity floor stay as the gates of
`capabilities-and-routing.md` Section 3.2 define them.

## 6. Output

`plan` returns the candidates that passed Stage B, in the mode's order, with their facts. The first
is the route the review screen shows; the rest are the "other still-valid ranked quotes" that a new
`plan` may reuse after a refused commit (`capabilities-and-routing.md` Section 3.3). The review
screen can show each route's cost, ETA and atomicity from its facts.

Once quoting ends and before it ranks, `plan` runs Gate 8's time checks again on every candidate
(`valid_until` at least 5 s ahead, and the deadline fit of Section 3 item 3) and drops the ones
that no longer pass. It then ranks only the rest, so a locally quoted route that went stale while
RFQs were in flight neither comes first nor sets `cheapest_spend` in `fastest`.

## 7. Worked Examples

Amounts are in satoshis and route IDs are shortened, for readability; the solver computes in `btc`
scaled by 10^18. The
requested amount is 50,000 sats in the Bitcoin examples (7.1, 7.2), so `premium` at the default
100 bps is 500 sats.
Times are illustrative.

### 7.1 Own balance wins

The Payee publishes `btc-lightning-bolt11` (an invoice for exactly 50,000 sats) and
`btc-bitcoin-p2wpkh`. The wallet can spend 30,000 sats over Lightning and 1,000,000 on chain.

| `route_id` | Group | Cost | `eta_s` | Atomicity |
|---|---|---|---|---|
| `onchain:p2wpkh` | direct | 1,400 | 600 | `direct` |
| `swap:sub-1` (on-chain to the invoice through a provider) | routed | 1,100 | 1,800 | `hash` |

Lightning cannot pay (30,000 < 50,000). The swap is cheaper, but `onchain:p2wpkh` is direct, so it
wins in every mode and no RFQ is sent.

### 7.2 Three modes, three answers

The Payee publishes only `btc-bitcoin-p2wpkh` (a reusable public endpoint). The wallet holds
200,000 sats on Lightning, part of it with a service that can withdraw on chain, and nothing on
chain. The atomicity floor admits every class. The service quotes its withdrawal only from the
Payee's address and amount, so `r1` needs an RFQ like the others (Section 4.4). `r1` and `r2` are
not new parties and `r3` and `r4` are, so `cheapest` and `fastest` ask all four within their caps.
After quoting:

| `route_id` | What | Cost | `eta_s` (bucket) | Atomicity | `custodial` | `new_party` | `onchain_txs` |
|---|---|---|---|---|---|---|---|
| `r1` | withdrawal by the wallet's service | 900 | 1,200 (`hour`) | `operator` | true | false | 1 |
| `r2` | reverse swap, a Contact's provider | 700 | 2,400 (`hour`) | `hash` | false | false | 1 |
| `r3` | reverse swap, a public provider | 650 | 2,400 (`hour`) | `hash` | false | true | 1 |
| `r4` | conversion by a public trusted provider | 1,000 | 60 (`minutes`) | `provider_trusted` | true | true | 1 |

- **`cheapest`:** `r3`, `r2`, `r1`, `r4`. Winner `r3`.
- **`fastest`:** the cheapest route costs 650, so routes costing up to 1,150 are within the premium:
  all four. `r4` is the only `minutes` route; the `hour` routes follow by cost. Order `r4`, `r3`,
  `r2`, `r1`. Winner `r4`. With `mode_premium_bps = 0`, only `r3` is within, and the order is `r3`,
  then `r2`, `r1`, `r4` in `cheapest` order.
- **`most_private`:** pre-ranked by `custodial`, then `new_party`: `r2`, `r3`, `r1`, `r4`. It asks
  `r2` first; if that quote passes Stage B, the walk ends and `r3`, `r1` and `r4` are never asked.
  None is locally quoted, so `plan` returns `r2` alone. Had `r1` been locally quoted, it would also
  go through Stage B and `plan` would return `r2`, `r1`.

With an atomicity floor of `hash`, `r1` and `r4` are removed at Stage A: `cheapest` picks `r3`,
`fastest` picks `r3` (both remaining routes are `hour`; `r3` costs less), and `most_private` picks
`r2`.

### 7.3 Spend in another asset

A `usdt` Request for 20 on Arbitrum has no direct candidate: the wallet holds USDT on another chain
and `btc`. Two routed candidates remain: a bridge spends 20.04 `usdt` from the other chain, a swap
spends 0.00021 `btc`. The host passes a `btc` reference rate of 0.00001 (`btc` per `usdt`, 100,000
`usdt` a `btc`). The swap's spend converts to 0.00021 / 0.00001 = 21 `usdt`, a cost of 1 against
0.04, so `cheapest` picks the bridge. Without a reference rate for `btc`, the swap is unpriced and
ranks second whatever it spends.
