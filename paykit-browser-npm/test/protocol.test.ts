import assert from "node:assert/strict";
import { test } from "node:test";
import {
  callbackCodes,
  callbacks,
  opensWallet,
  readFromPage,
  readFromWorker,
  readHello,
  type CallbackCode,
} from "../src/bridge/protocol.js";
import { paykitCalls, walletCalls } from "../src/calls.js";
import { isPaykitError, walletError } from "../src/errors.js";
import type {
  HomeserverErrorCode,
  MethodErrorCode,
  PaymentMethod,
  WalletHomeserver,
} from "../src/index.js";
import { paymentErrors, walletErrors } from "./answers.gen.js";
import { same } from "./typing.js";

const call = {
  type: "call",
  id: 2,
  wallet: 1,
  name: "payRequest",
  args: [{ payee: "p" }, {}],
  callbacks: [],
};
const answer = { type: "callbackAnswer", id: 1, ok: true, value: null };

/** `message` with the prototype of another class. */
function asInstance(message: object): object {
  return Object.assign(Object.create({}) as object, message);
}

test("the page's messages are read as they were sent", () => {
  const messages = [
    call,
    { ...call, wallet: null, name: "openWallet", callbacks: ["get", "pay"] },
    { type: "abort", call: 2 },
    answer,
    { ...answer, value: undefined },
    { type: "callbackAnswer", id: 1, ok: false, code: null },
    { type: "callbackAnswer", id: 1, ok: false, code: "NotSubmitted" },
  ];
  for (const message of messages) {
    assert.deepEqual(readFromPage(structuredClone(message)), message);
  }
});

test("a malformed message of the page is refused", () => {
  const { value, ...withoutValue } = answer;
  assert.equal(value, null);
  const malformed = [
    undefined,
    null,
    "call",
    [],
    {},
    asInstance(call),
    { ...call, type: "calls" },
    { type: "ready", version: "1" },
    { ...call, id: "2" },
    { ...call, id: 1.5 },
    { ...call, id: 2 ** 53 },
    { ...call, wallet: undefined },
    { ...call, wallet: "1" },
    { ...call, args: { length: 2 } },
    { ...call, args: [{}] },
    { ...call, args: [{}, {}, {}] },
    { ...call, callbacks: null },
    { ...call, callbacks: ["transfer"] },
    { ...call, callbacks: ["constructor"] },
    { type: "abort" },
    { ...answer, id: null },
    { ...answer, ok: 1 },
    withoutValue,
    { type: "callbackAnswer", id: 1, ok: false },
    { type: "callbackAnswer", id: 1, ok: false, code: "secret" },
    { type: "callbackAnswer", id: 1, ok: false, code: "InvalidSelection" },
  ];
  for (const message of malformed) assert.equal(readFromPage(message), null, JSON.stringify(message));
});

test("only a name of the right table is a call", () => {
  const read = (wallet: number | null, name: string, args: unknown[]) =>
    readFromPage({ ...call, wallet, name, args });
  for (const [name, names] of Object.entries(paykitCalls)) {
    assert(read(null, name, [...names]), name);
    assert.equal(read(null, name, [...names, 1]), null, name);
    assert.equal(read(1, name, [...names]), null, name);
  }
  for (const [name, names] of Object.entries(walletCalls)) {
    assert(read(1, name, [...names]), name);
    assert.equal(read(1, name, [...names, 1]), null, name);
    assert.equal(read(null, name, [...names]), null, name);
  }
  for (const name of ["constructor", "toString", "hasOwnProperty", "__proto__", "free", "default"]) {
    for (const args of [[], [1]]) {
      assert.equal(read(1, name, args), null, name);
      assert.equal(read(null, name, args), null, name);
    }
  }
});

test("the worker's messages are read as they were sent", () => {
  const messages = [
    { type: "ready", version: "1" },
    { type: "failed", code: "version_mismatch" },
    { type: "failed", code: "module_unavailable" },
    { type: "answer", id: 1, ok: true, value: undefined },
    { type: "answer", id: 1, ok: true, value: null },
    { type: "answer", id: 1, ok: false, error: walletErrors[0] },
    { type: "answer", id: 1, ok: false, error: paymentErrors[0] },
    { type: "callback", id: 1, call: 2, name: "pay", args: [{}] },
    { type: "ended" },
  ];
  for (const message of messages) {
    assert.deepEqual(readFromWorker(structuredClone(message)), message);
  }
});

test("a malformed message of the worker is refused", () => {
  const callback = { type: "callback", id: 1, call: 2, name: "pay", args: [] };
  const malformed = [
    undefined,
    null,
    "ended",
    asInstance({ type: "ended" }),
    { type: "end" },
    call,
    { type: "ready" },
    { type: "failed", code: "secret" },
    { type: "answer", id: 1, ok: true },
    { type: "answer", id: "1", ok: true, value: 1 },
    { type: "answer", id: 1, value: 1 },
    { type: "answer", id: 1, ok: false },
    { type: "answer", id: 1, ok: false, error: new Error("secret") },
    { ...callback, id: null },
    { ...callback, call: null },
    { ...callback, name: "transfer" },
    { ...callback, name: "toString" },
    { ...callback, args: {} },
  ];
  for (const message of malformed) assert.equal(readFromWorker(message), null);
});

test("a hello is told from the host's own messages", (t) => {
  const { port1, port2 } = new MessageChannel();
  t.after(() => port1.close());
  const hello = { type: "paykit:hello", version: "1", port: port2 };
  assert.deepEqual(readHello(hello), hello);
  const others = ["paykit:hello", { type: "hello", version: "1", port: port2 }, null, undefined];
  const malformed = [{ ...hello, version: 1 }, { ...hello, port: {} }, { ...hello, port: undefined }];
  for (const message of [...others, ...malformed]) assert.equal(readHello(message), null);
});

test("the names in the protocol are those of the host's types", () => {
  type Crossing<Part extends keyof typeof callbacks> = (typeof callbacks)[Part][number];
  same<Crossing<"homeserver">, keyof WalletHomeserver>(true);
  same<Crossing<"paymentMethod">, Exclude<keyof PaymentMethod, "declaration" | "endpoints">>(true);
  same<CallbackCode, Exclude<HomeserverErrorCode | MethodErrorCode, "InvalidSelection">>(true);
  assert.equal(new Set(callbackCodes).size, callbackCodes.length);
});

test("the calls that give a wallet are known", () => {
  const names = Object.keys(paykitCalls) as (keyof typeof paykitCalls)[];
  assert.deepEqual(names.filter(opensWallet), ["completeEnrollment", "openWallet"]);
});

test("an error of the package has the form of the wallet's", () => {
  const error = walletError("Closed", "a_code", "a text");
  assert.deepEqual(Object.keys(error), Object.keys(walletErrors[0]));
  const { kind, code, context, ...others } = error;
  assert.deepEqual([kind, code, context], ["Closed", "a_code", "a text"]);
  assert(Object.values(others).every((value) => value === null));
  for (const known of [error, ...walletErrors, ...paymentErrors]) assert(isPaykitError(known));
});

test("any other error isn't taken for one of the wallet", () => {
  const others = [
    undefined,
    null,
    "secret",
    new Error("secret"),
    new WebAssembly.RuntimeError("unreachable"),
    Object.assign(new Error("secret"), walletErrors[0]),
    {},
    { ...walletErrors[0], kind: undefined },
    { ...walletErrors[0], code: 25 },
    { ...walletErrors[0], context: null },
  ];
  for (const other of others) assert(!isPaykitError(other));
});
