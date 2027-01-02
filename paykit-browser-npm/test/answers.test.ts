import assert from "node:assert/strict";
import { test } from "node:test";
import type * as paykit from "../src/index.js";
import type { Amount, OneTimeRequest, WalletEvent, WalletReceiveReport } from "../src/index.js";
import * as samples from "./answers.gen.js";
import { same, type Unseen, type UnseenInLists } from "./typing.js";

// answers.gen.ts compiles only if each sample has the type of its list, with every member and no other.
// The tests here hold the types to the samples. Most of them fail where they are compiled.

type SampleTypes = samples.SampleTypes;

/** What stands in the samples for a text of any content: a text, an attempt ID, a record, a number. */
type OpenText =
  | "text"
  | "AQEBAQEBAQEBAQEBAQEBAQ"
  | "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI"
  | "9007199254740992";

function onlyNumber(value: number): number {
  return value;
}

test("the types allow nothing that the wallet never gives", () => {
  // An error names the list, and what its type allows.
  type Unseens = UnseenInLists<SampleTypes, typeof samples, OpenText>;
  assert({} as Unseens satisfies Record<keyof SampleTypes, never>);
});

test("every list of samples is checked", () => {
  assert(same<keyof SampleTypes, keyof typeof samples>(true));
});

test("what no sample has is found", () => {
  type Seen = { kind: "A"; n: 1 | "2"; of: readonly ["x"] | readonly [] } | { kind: "B"; n: null };
  type A = { kind: "A"; n: number | string; of: readonly string[] };
  type B = { kind: "B"; n: null };
  type LeftOut = Seen | { kind: "B" };
  const checks = [
    same<Unseen<A | B, Seen>, never>(true),
    // A case, and a member's `null`, number, name, entry or absence.
    same<Unseen<A | B | { kind: "C" }, Seen>, { unseen: { kind: "C" } }>(true),
    same<Unseen<A | { kind: "B"; n: null | number }, Seen>, { unseen: number }>(true),
    same<Unseen<Omit<A, "n"> & { n: number | string | null }, Seen>, { unseen: null }>(true),
    same<Unseen<Omit<A, "kind"> & { kind: "A" | "D" }, Seen>, { unseen: "D" }>(true),
    same<Unseen<Omit<A, "of"> & { of: readonly (string | number)[] }, Seen>, { unseen: number }>(true),
    same<Unseen<{ kind: "B"; n?: null }, Seen>, { unseen: undefined }>(true),
    same<Unseen<{ kind: "B"; n?: null }, LeftOut>, never>(true),
    same<Unseen<{ kind: "B"; n?: null; of?: 1 }, LeftOut>, { unseen: 1 }>(true),
  ];
  assert(checks.every((check) => check));
});

test("a name whose type is any text is found", () => {
  interface Typed {
    kind: string;
    of: readonly string[];
    code: string | null;
  }
  type Seen = { kind: "A"; of: readonly ["B", "text"]; code: "text" } | { kind: "A"; of: []; code: null };
  const checks = [
    same<Unseen<Typed, Seen, "text">, { name: "A" } | { name: "B" }>(true),
    same<Unseen<Typed, Seen>, never>(true),
    same<Unseen<string, "A" | "text", "text">, { name: "A" }>(true),
  ];
  assert(checks.every((check) => check));
});

test("a sample of another form doesn't compile", () => {
  const amount = { asset: "btc", value: "0.001" };
  assert(amount satisfies Amount);
  // @ts-expect-error The type has no such member.
  assert({ asset: "btc", value: "0.001", unit: "sat" } as const satisfies Amount);
  // @ts-expect-error A member is missing.
  assert({ asset: "btc" } as const satisfies Amount);
  // @ts-expect-error An amount is text.
  assert({ asset: "btc", value: 0.001 } as const satisfies Amount);
  // @ts-expect-error An event has only the members of its kind.
  assert({ id: null, family: "Inbox", kind: "Held", seq: 1 } as const satisfies WalletEvent);
  // @ts-expect-error An event has all the members of its kind.
  assert({ id: null, family: "Delivery", kind: "DeliveryUnknown" } as const satisfies WalletEvent);
  // @ts-expect-error A kind is in one family only.
  assert({ id: null, family: "Key", kind: "Held" } as const satisfies WalletEvent);
});

test("a whole number isn't taken for a number, nor a member for one that is never null", () => {
  const report: WalletReceiveReport = samples.walletReceiveReports[0];
  // @ts-expect-error Above 2^53 - 1 it is text.
  onlyNumber(report.sequence);
  assert.equal(BigInt(report.sequence), 5n);
  assert.equal(onlyNumber(report.heldMessages.released), 2);
  const request: OneTimeRequest = samples.oneTimeRequests[0];
  // @ts-expect-error It may be `null`.
  assert.equal(request.label.length, 4);
});

test("an event is told by its kind, and one the page doesn't know keeps its id", () => {
  const events: readonly WalletEvent[] = samples.walletEvents;
  const toStore = (event: WalletEvent): string | null => {
    switch (event.kind) {
      case "MessageReceived":
        return event.msgId;
      case "StoreFailing":
        return event.failure.error.code;
      default:
        return event.id;
    }
  };
  const ids = events.filter((event) => event.id !== null);
  assert(ids.length > 0);
  for (const event of ids) assert.equal(toStore(event), "text");
});

test("only an outcome that was not paid is offered again", () => {
  const outcomes: readonly paykit.PaymentOutcome[] = samples.paymentOutcomes;
  const unpaid = outcomes.filter((outcome) => outcome.paid === "No");
  assert(same<(typeof unpaid)[number]["kind"], "Failed">(true));
  assert.deepEqual(
    unpaid.map((outcome) => outcome.kind),
    ["Failed"],
  );
});
