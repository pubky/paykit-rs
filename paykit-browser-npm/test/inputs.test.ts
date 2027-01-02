import assert from "node:assert/strict";
import { test } from "node:test";
import type * as paykit from "../src/index.js";
import type {
  KnownPaymentOutcome,
  PaymentMethod,
  PaymentOptions,
  PaymentRules,
  PrivateListEndpoint,
  RequestDraft,
  WalletHost,
  WalletHomeserver,
  WalletScopes,
} from "../src/index.js";
import * as samples from "./inputs.gen.js";
import { same, type Same } from "./typing.js";

// inputs.gen.ts has objects that the wallet took, and compiles only if the types take them too. The
// tests here hold the types to what the wallet refuses. Most of them fail where they are compiled.

type InputMembers = samples.InputMembers;

/** What the type `Input` says of each member, as `InputMembers` has it. */
type MembersOf<Input> = {
  -readonly [Member in keyof Input]-?: {
    leftOut: Partial<Pick<Input, Member>> extends Pick<Input, Member> ? true : false;
    null: null extends Input[Member] ? true : false;
  };
};

type RightMembers = {
  [List in keyof InputMembers]: Same<MembersOf<samples.SampleTypes[List]>, InputMembers[List]>;
};

/** Compiles only if the members of every type are right. An error names the list whose type isn't. */
function right(members: Record<keyof InputMembers, true>): string[] {
  return Object.keys(members);
}

/** The members of each case of a union. */
type MembersOfCases<Union> = Union extends unknown ? keyof Union : never;

const draft = samples.requestDrafts[1];

test("each type has the members the wallet knows, left out or null where it takes that", () => {
  assert.deepEqual(right({} as RightMembers), []);
});

test("a member that is missing, made up, wrongly left out or wrongly null is found", () => {
  type Given = { readonly id: string; readonly at?: number; readonly note?: string | null };
  interface Taken {
    id: { leftOut: false; null: false };
    at: { leftOut: true; null: false };
    note: { leftOut: true; null: true };
  }
  const checks = [
    same<MembersOf<Given>, Taken>(true),
    !same<MembersOf<Omit<Given, "note">>, Taken>(false),
    !same<MembersOf<Given & { to: string }>, Taken>(false),
    !same<MembersOf<Omit<Given, "id"> & { id?: string }>, Taken>(false),
    !same<MembersOf<Omit<Given, "at"> & { at?: number | null }>, Taken>(false),
    !same<MembersOf<Omit<Given, "note"> & { note: string | null }>, Taken>(false),
  ];
  assert(checks.every((check) => check));
});

test("a union has the cases that the wallet takes", () => {
  type Destination = (typeof samples.requestDestinations)[number];
  type Outcome = (typeof samples.paymentOutcomes)[number];
  const checks = [
    same<paykit.RequestDestination["kind"], Destination["kind"]>(true),
    same<MembersOfCases<paykit.RequestDestination>, MembersOfCases<Destination>>(true),
    same<KnownPaymentOutcome["kind"], Outcome["kind"]>(true),
    // A page gets one more, which doesn't say what to acknowledge.
    same<Exclude<paykit.PaymentOutcome["kind"], Outcome["kind"]>, "Other">(true),
  ];
  assert(checks.every((check) => check));
});

test("an object that the wallet refuses doesn't compile", () => {
  assert({ ...draft, proposalExpiresAtMs: 5, paymentDeadlineMs: 6 } satisfies RequestDraft);
  // @ts-expect-error The scope is misspelled.
  assert({ pays: true } satisfies WalletScopes);
  // @ts-expect-error A recurring request can't be sent.
  assert({ ...draft, recurrence: null } satisfies RequestDraft);
  // @ts-expect-error A time is a number.
  assert({ ...draft, proposalExpiresAtMs: "1767225600000" } satisfies RequestDraft);
  // @ts-expect-error A date is no number.
  assert({ ...draft, paymentDeadlineMs: new Date(0) } satisfies RequestDraft);
  // @ts-expect-error A time that may be missing isn't left out.
  assert({ ...draft, paymentDeadlineMs: undefined } satisfies RequestDraft);
  // @ts-expect-error An amount is text.
  assert({ ...draft, amount: { asset: "btc", value: 0.001 } } satisfies RequestDraft);
  // @ts-expect-error Only a recurring request has rates for each period.
  assert({ ...draft, conversion: { kind: "PerPeriod" } } satisfies RequestDraft);
  // @ts-expect-error The metadata is the text of an object.
  assert({ ...draft, metadataJson: { order: 1 } } satisfies RequestDraft);
  // @ts-expect-error Whether an endpoint is of single use is always said.
  assert({ identifier: "a", payload: "b" } satisfies PrivateListEndpoint);
  // @ts-expect-error Nothing is paid without the destination that the user approved.
  assert({ confirmed: [] } satisfies PaymentOptions);
});

test("an outcome is acknowledged only if the page knows its kind", () => {
  const acknowledge = (outcome: KnownPaymentOutcome): string => outcome.attemptId;
  const acknowledged = (outcome: paykit.PaymentOutcome): string | null => {
    // @ts-expect-error It may be `Other`.
    acknowledge(outcome);
    return outcome.kind === "Other" ? null : acknowledge(outcome);
  };
  const [paid] = samples.paymentOutcomes;
  assert.equal(acknowledged(paid), paid.attemptId);
  assert.equal(acknowledged({ kind: "Other", attemptId: "a", paid: "Maybe" }), null);
});

const rules: PaymentRules = {
  selectEndpoints: (candidates) => ({ payable: candidates.map(({ id }) => id), undecided: [] }),
  transfer: (_identifier, _payload, amount) => amount,
  settlementId: () => null,
};

test("a payment rule answers at once", () => {
  const chosen = { payable: [], undecided: [] };
  // @ts-expect-error The wallet doesn't wait for a promise here.
  assert({ ...rules, selectEndpoints: () => Promise.resolve(chosen) } satisfies PaymentRules);
  // @ts-expect-error Nor here.
  assert({ ...rules, transfer: () => Promise.resolve(null) } satisfies PaymentRules);
  // @ts-expect-error Nor here.
  assert({ ...rules, settlementId: () => Promise.resolve(null) } satisfies PaymentRules);
  const candidate = { id: 7, identifier: "a", payload: "b", source: "Public", paidFor: "Request" };
  assert.deepEqual(rules.selectEndpoints([candidate as paykit.EndpointCandidate], null), {
    payable: [7],
    undecided: [],
  });
});

const method: PaymentMethod = {
  declaration: {
    idempotent: true,
    history: true,
    historySurvivesRestore: false,
    longestCompletionMs: 86_400_000,
    paymentTimeToleranceMs: 1_000,
  },
  endpoints: [{ identifier: "a", fractionDigits: 8, statesPayer: false }],
  pay: () => Promise.resolve({ status: "Paid", proofJson: "{}", paidAtMs: 5 }),
  payment: () => ({ status: "Pending" }),
  verify: () => null,
};

test("a payment method says all that the wallet relies on", () => {
  const declaration = { ...method.declaration, history: undefined };
  // @ts-expect-error Whether it has a history is always said.
  assert({ ...method, declaration } satisfies PaymentMethod);
  // @ts-expect-error A payment that is made has a proof.
  assert({ ...method, pay: () => ({ status: "Paid" }) } satisfies PaymentMethod);
  // @ts-expect-error No answer isn't an answer.
  assert({ ...method, payment: () => undefined } satisfies PaymentMethod);
  // @ts-expect-error A time is a number.
  assert({ ...method, verify: () => "1767225600000" } satisfies PaymentMethod);
  assert({ ...method, paidBy: () => Promise.resolve(true) } satisfies PaymentMethod);
});

test("a host names its store, its key and where it reads", () => {
  const homeserver: WalletHomeserver = { get: () => Promise.resolve(new Uint8Array()) };
  const host = { storeName: "wallet", wrappingKey: "origin", homeserver, paymentMethod: method } as const;
  assert(host satisfies WalletHost);
  assert({ ...host, extraPorts: [8443] } satisfies WalletHost);
  // @ts-expect-error The key has no default.
  assert({ ...host, wrappingKey: undefined } satisfies WalletHost);
  // @ts-expect-error It is the browser's key or one of the host, and no text that makes one.
  assert({ ...host, wrappingKey: "secret" } satisfies WalletHost);
  // @ts-expect-error A file that can't be read isn't one that is absent.
  assert({ get: () => undefined } satisfies WalletHomeserver);
});
