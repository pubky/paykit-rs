import assert from "node:assert/strict";
import { test } from "node:test";
import type { CallTable } from "../src/calls.js";
import type {
  FeedRead,
  MessageDelivery,
  PaymentEntry,
  RequestId,
  WalletCalls,
  WholeNumber,
} from "../src/index.js";
import { same } from "./typing.js";

// src/calls.gen.ts has the tables, as the crate exports the calls. It compiles only if the interfaces
// have the same ones.

interface Calls {
  none(): Promise<void>;
  one(id: string): Promise<void>;
  two(id: string, reason?: string | null): Promise<void>;
}

test("a table names every call and every argument", () => {
  assert({ none: [], one: ["id"], two: ["id", "reason"] } satisfies CallTable<Calls>);
  // @ts-expect-error A call is missing.
  assert({ none: [], one: ["id"] } satisfies CallTable<Calls>);
  // @ts-expect-error There is no such call.
  assert({ none: [], one: ["id"], two: ["id", "reason"], three: [] } satisfies CallTable<Calls>);
  // @ts-expect-error An argument is missing.
  assert({ none: [], one: [], two: ["id", "reason"] } satisfies CallTable<Calls>);
  // @ts-expect-error An argument that may be left out is missing.
  assert({ none: [], one: ["id"], two: ["id"] } satisfies CallTable<Calls>);
  // @ts-expect-error There is no such argument.
  assert({ none: ["id"], one: ["id"], two: ["id", "reason"] } satisfies CallTable<Calls>);
});

test("a call that could be made wrongly doesn't compile", () => {
  // Never called: the compiler alone looks at it.
  const calls = async (wallet: WalletCalls, id: RequestId): Promise<void> => {
    await wallet.rejectRequest(id);
    await wallet.followFeed((read: FeedRead) => read.error === null);
    // @ts-expect-error A payment names what the user approved.
    await wallet.payRequest(id);
    // @ts-expect-error A request is named by its payee too.
    await wallet.request(id.requestHash);
    // @ts-expect-error A read counts as taken only after an answer.
    await wallet.followFeed(() => undefined);
  };
  assert.equal(typeof calls, "function");
});

test("an answer that can be null says so", () => {
  // Written by hand, as in paykit-browser-js/src/exports: the crate doesn't write the answers.
  type Answer<Call extends keyof WalletCalls> = Awaited<ReturnType<WalletCalls[Call]>>;
  same<Answer<"messageDelivery">, MessageDelivery | null>(true);
  same<Answer<"messageDeliveryAfterTry">, MessageDelivery | null>(true);
  same<Answer<"payment">, PaymentEntry | null>(true);
  same<Answer<"verifyPayment">, WholeNumber | null>(true);
  same<Answer<"confirmPayment">, string | null>(true);
  // No other call answers `null`.
  type Nullable = {
    [Call in keyof WalletCalls]: null extends Answer<Call> ? Call : never;
  }[keyof WalletCalls];
  same<
    Nullable,
    "messageDelivery" | "messageDeliveryAfterTry" | "payment" | "verifyPayment" | "confirmPayment"
  >(true);
});
