# Route Solver Preference Modes (v0.2)

**Status.** Draft for [pubky/paykit-rs#449](https://github.com/pubky/paykit-rs/issues/449), under
[pubky/paykit-rs#430](https://github.com/pubky/paykit-rs/issues/430). It specifies how
`paykit-solver` ranks routes in its three preference modes, `cheapest`, `fastest` and
`most_private`: what each mode compares, the order of its tie-breakers, and its amount and fee
thresholds. It builds on the solver model in
[`capabilities-and-routing.md`](capabilities-and-routing.md) Section 3 and replaces the sketch in
its Section 3.3. Not frozen.

Everything else about a route stays where that document puts it: the hard eligibility gates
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
| `route_id` | Text unique within one `plan`, set by the adapter (for example `<adapter>:<quote id>`). The final tie-break, compared bytewise, lowest first. |
| `group` | `direct` or `routed` (Section 3). |
| `spend` | What the wallet's balances lose for this route: the delivered amount plus every fee the wallet pays (service, network, and any claim fee budget), net of what comes back when the payment completes. It is Gate 8's `debit + max_fee`. It is one Payment Amount per asset spent, since a route can pay a fee in another asset (gas on an EVM chain); before quoting it is the indicative value, or absent when the provider publishes none. |
| `eta_s` | Expected seconds from the start of funding to the Payee's settlement evidence (the completion evidence of `capabilities-and-routing.md` Section 4.2 step 4). `null` when unknown. |
| `atomicity` | The route's class, `min(leg.atomicity)` in the ordering of Gate 3. |
| `custodial` | `true` when any leg's atomicity is weaker than `hash` (`escrow` and below): someone other than the payer and Payee can hold the funds mid-route. |
| `new_party` | `true` when the route involves a third party that is neither one of the payer's Contacts nor a service the wallet already holds a balance with. Always `false` for `direct`. |
| `onchain_txs` | The number of on-chain transactions the route publishes that spend the payer's coins or pay the Payee's endpoint. |
| `reusable_endpoint` | `false` when the Payee gave the endpoint for one payment: a Private Payment List entry with `single_use: true`, or an endpoint given for one payment or one period (a Payment Request's, or Period details' under `per_period_endpoints: true`); `true` otherwise. |
| `valid_until` | When the quote stops holding (Gate 8). |

Every candidate delivers exactly the requested Payment Amount at the Payee's endpoint (Gate 7), so
candidates differ only in what they cost the payer, how long they take and what they expose.

### 2.1 Cost

A candidate's **cost** is its `spend` minus the requested Payment Amount, both in the requested
amount's asset (the **comparison asset**). Every candidate delivers the same requested amount, so
modes compare the converted `spend` itself and never subtract: ordering by spend is ordering by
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
  `fastest` never counts it within the premium (Section 4.2).

When every candidate spends only the comparison asset, which is the common case (a `btc` Request
paid from `btc` balances), no rate is needed.

### 2.2 Expected Time

`eta_s` sums the expected time of each step: provider round trips, funding windows and
confirmations. A Bitcoin confirmation counts as 600 s. Modes compare `eta_s` through these buckets,
so small estimate differences do not outweigh cost:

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
   Nothing about the payment reaches a third party.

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
   This list includes candidates already quoted locally, such as a withdrawal from a service the
   wallet holds a balance with.
2. It walks the list in order. A candidate quoted locally needs no RFQ; any other gets one RFQ, and
   the walk waits for its answer before going on.
3. The first candidate whose binding quote passes Stage B wins and the walk stops: candidates
   further down are never asked. An unanswered RFQ, a refused quote or one that fails Stage B moves
   the walk to the next candidate.
4. Once `fanout_budget` RFQs are sent, the walk skips the remaining candidates that need an RFQ and
   goes on over the locally quoted ones only.

The walk only decides whom to ask. `plan` then returns every candidate that passed Stage B (the
walk's last one and any locally quoted ones) in the order of the keys above, as Section 6 says;
locally quoted ones cost no RFQ, so a new `plan` after a refused commit can use them.
`most_private` applies no premium bound: the fee caps of Gates 5 and 8 still hold.

### 4.4 Fan-out

`fanout_budget` is the most RFQs one `plan` sends to providers, in every mode. Direct candidates and
quotes from services the wallet already holds a balance with send no RFQ and do not count against
it.

- `cheapest` and `fastest` pre-rank the routed candidates that passed Stage A by their own keys on
  indicative values (Section 2.1 places those without indicative pricing) and send RFQs, in
  parallel, to the first `fanout_budget` of them that need one. Locally quoted candidates go
  straight to Stage B.
- `most_private` sends them one at a time (Section 4.3).

### 4.5 Allowance Auto-Pay

An Allowance payment by the Executor (`AllowanceAutoPay`) uses the user's Allowance route
preference, `cheapest` by default (`capabilities-and-routing.md` Section 4.1.1 step 3). Which
routes it may use is Gate 6's to decide: a route with a `provider_trusted` or `fiat_attested` leg
stays manual-only there until that leg can promise the exact delivered amount and produce a
`routed-fill-v1` proof bound to the delivered leg.

## 5. Thresholds and Defaults

| Name | Default | Meaning |
|---|---|---|
| mode | `cheapest` | The user's preference; the host passes it to each `plan`. |
| `fanout_budget` | 3 | The most RFQs per `plan`: in parallel in `cheapest` and `fastest`, one at a time in `most_private` (Section 4.4). |
| `mode_premium_bps` | 100 | How much more than the cheapest route `fastest` may cost, in basis points of the requested amount. |
| ETA buckets | 30 s, 900 s, 7,200 s | Section 2.2. |
| Bitcoin confirmation | 600 s | Section 2.2. |

The fee caps, quote freshness (5 s) and the atomicity floor stay as the gates of
`capabilities-and-routing.md` Section 3.2 define them.

## 6. Output

`plan` returns the candidates that passed Stage B, in the mode's order, with their facts. The first
is the route the review screen shows; the rest are the "other still-valid ranked quotes" that a new
`plan` may reuse after a refused commit (`capabilities-and-routing.md` Section 3.3). The review
screen can show each route's cost, ETA and atomicity from its facts.

## 7. Worked Examples

Amounts are in satoshis for readability; the solver computes in `btc` scaled by 10^18. The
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
chain. The atomicity floor admits every class. After quoting:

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
  `r2` first; if that quote passes Stage B, `r2` wins and `r3` and `r4` are never asked.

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
