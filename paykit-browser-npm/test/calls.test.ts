import assert from "node:assert/strict";
import { test } from "node:test";
import { paykitCalls, walletCalls, type CallTable } from "../src/calls.js";
import type { FeedRead, PaykitCalls, RequestId, WalletCalls } from "../src/index.js";
import { same } from "./typing.js";

// tests/exports.rs of paykit-browser-js compares the tables with what the crate exports.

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

test("the tables have the calls of the interfaces", () => {
  assert(same<keyof PaykitCalls, keyof typeof paykitCalls>(true));
  assert(same<keyof WalletCalls, keyof typeof walletCalls>(true));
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
