# Paykit v0.2

Status: draft, not frozen.

Paykit v0.2 is a proposed redesign of how Paykit moves messages and how an identity's apps coordinate. Paykit v0.2 is a protocol on the Pubky Dispatch, an inbox and coordination service for Pubky identities, specified on its own in the [pubky-dispatch](https://github.com/pubky/pubky-dispatch) repository ([spec](https://github.com/pubky/pubky-dispatch/blob/395f2cd9d9fa62addb8c56f6039c95c64e8bd009/spec/spec.md), [wire format](https://github.com/pubky/pubky-dispatch/blob/395f2cd9d9fa62addb8c56f6039c95c64e8bd009/spec/wire-format.md)). This revision builds on the Dispatch at commit `395f2cd9d9fa62addb8c56f6039c95c64e8bd009`, which is the normative baseline for Dispatch citations. One citation is ahead of it: what a full limit does to a batch (Dispatch spec Section 6.4, Full limits) is specified at commit `7da60048bd593d2b5d3c2087d1183b709c46b29c`, which the next change of the baseline takes in. Its adoption does not establish complete implementation or vector coverage. Each identity uses a Pubky Dispatch. Senders write sealed, signed messages to its inbox. The identity's own apps coordinate through it, with claims and shared records. This replaces v0.1's shared, locked file and its Noise handshakes over Homeserver files.

Section 4 of the spec keeps app display names host-local, outside the outer app-record body, as the Dispatch does. That leaves Paykit's certificate scopes and signed seller labels authoritative. The signed app-record examples and their expected Paykit results are described in the [vector guide](vectors/README.md#app-record-format-coverage).

This folder specifies what Paykit adds on the Dispatch: its scopes and the Dispatch permissions each needs, its message kinds, its collections and their policies, the payment flows, Allowances, recurring requests, labelled selling scopes and the retention of payment evidence. v0.2 replaces v0.1 with no migration (spec Section 16).

The design may still change before it is frozen. The spec's Section 17 lists the open questions and the decisions left to the team; those of the Dispatch are in the Pubky Dispatch spec.

## Files

| File | What it is for |
| --- | --- |
| [`spec.md`](spec.md) | The specification. It decides behaviour: Paykit's scopes and authorization, app records, message kinds, shared records, paying, payment flows and features, re-sends, threat model, guarantees and performance targets. Start here. |
| [`wire-format.md`](wire-format.md) | The wire format. It decides bytes: Paykit's encodings, derivations, signature, certificate and record checks, messages and shared record values, so that a second team can build a compatible implementation. |
| [`capabilities-and-routing.md`](capabilities-and-routing.md) | Non-normative draft architecture (outside v0.2 conformance) for Paykit Capabilities, sibling Pubky Dispatch `swap` integration, and shared routing (`paykit-router`) across Contacts Allowances, Pubky swaps, Orchestra swaps, and Arkade swaps ([#448](https://github.com/pubky/paykit-rs/issues/448)). |
| [`vectors/`](vectors/) | Test vectors for the wire format, as JSON files. Its `README.md` lists the files and how they were made. They are self-contained: Paykit's own fixed keys, certificates and records, built with the Dispatch's algorithms. |
| [`conformance.md`](conformance.md) | Observable wallet and service outcomes, including ordering, retry, restore and refusal. |
| [`implementation.md`](implementation.md) | Library, vector and wallet evidence for the published implementation and its remaining limits. |

## Current protocol

The [v0.1 specifications](../) remain available for the current protocol. The documents in this directory describe v0.2.
