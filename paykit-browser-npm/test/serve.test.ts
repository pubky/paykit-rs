import assert from "node:assert/strict";
import { test, type TestContext } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import {
  readFromWorker,
  type Callback,
  type FromPage,
  type FromWorker,
} from "../src/bridge/protocol.js";
import { serve, type Engine } from "../src/bridge/serve.js";
import { walletError } from "../src/errors.js";
import type { PaymentMethod, PaymentRules, WalletHomeserver } from "../src/index.js";
import { VERSION } from "../src/version.js";
import { standIn, type Scripted } from "./engine.js";
import { WorkerGlobal } from "./worker-global.js";

// The page's side is played by hand, over a real MessageChannel, so each message is really cloned.

const rules: PaymentRules = {
  selectEndpoints: () => ({ payable: [], undecided: [] }),
  transfer: () => null,
  settlementId: () => null,
};

/** A promise that the test resolves. */
function deferred<T>(): { promise: Promise<T>; resolve: (value: T) => void } {
  let resolve: (value: T) => void = () => {};
  const promise = new Promise<T>((resolved) => (resolve = resolved));
  return { promise, resolve };
}

/** The page's end of the connection. */
class Page {
  readonly #port: MessagePort;
  readonly #messages: FromWorker[] = [];
  #arrived = () => {};

  constructor(port: MessagePort) {
    this.#port = port;
    port.onmessage = ({ data }: MessageEvent<unknown>) => {
      const message = readFromWorker(data);
      assert(message, "a malformed message of the worker");
      this.#messages.push(message);
      this.#arrived();
    };
  }

  /** The next message of the worker. */
  async next(): Promise<FromWorker> {
    while (this.#messages.length === 0) {
      await new Promise<void>((resolve) => (this.#arrived = resolve));
    }
    return this.#messages.shift() as FromWorker;
  }

  async nextCallback(): Promise<Callback> {
    const message = await this.next();
    assert(message.type === "callback");
    return message;
  }

  /** What came until nothing more did. */
  async rest(): Promise<FromWorker[]> {
    await delay(20);
    return this.#messages.splice(0);
  }

  post(message: unknown): void {
    this.#port.postMessage(message);
  }

  send(message: FromPage): void {
    this.post(message);
  }
}

/** A worker that `load` loads, and the page that said hello to it. */
function greeted(
  t: TestContext,
  load: () => Promise<Engine>,
  { version = VERSION, hostRules = rules } = {},
) {
  const scope = new WorkerGlobal();
  const { port1, port2 } = new MessageChannel();
  t.after(() => port1.close());
  serve(scope, load, hostRules);
  const page = new Page(port1);
  scope.receive({ type: "paykit:hello", version, port: port2 });
  return { scope, page, port: port2 };
}

/** As `greeted`, once the worker is ready. */
async function ready(t: TestContext, scripts: Scripted = {}, hostRules = rules) {
  const given = greeted(t, () => Promise.resolve(standIn(scripts)), { hostRules });
  assert.deepEqual(await given.page.next(), { type: "ready", version: VERSION });
  return given;
}

const host = {
  storeName: "store",
  wrappingKey: "origin",
  homeserver: {},
  paymentMethod: { declaration: { history: true }, endpoints: [] },
  extraPorts: [8443],
};
const everyCallback = ["get", "pay", "payment", "verify", "paidBy"] as const;
const open = {
  type: "call",
  id: 1,
  wallet: null,
  name: "openWallet",
  args: [host, "app"],
  callbacks: everyCallback,
} as const satisfies FromPage;
const opened = { type: "answer", id: 1, ok: true, value: undefined };
const follow = {
  type: "call",
  id: 2,
  wallet: 1,
  name: "followFeed",
  args: [undefined, undefined],
  callbacks: ["onRead"],
} as const satisfies FromPage;
const closed = walletError("Closed", null, "the wallet is closed");

function walletCall(id: number, name: "receive" | "flush" | "close", wallet = 1): FromPage {
  return { type: "call", id, wallet, name, args: [], callbacks: [] };
}

/** As `ready`, with the wallet 1 open. */
async function withWallet(t: TestContext, scripts: Scripted = {}, hostRules = rules) {
  const given = await ready(t, scripts, hostRules);
  given.page.send(open);
  assert.deepEqual(await given.page.next(), opened);
  return given;
}

/** The host object that the module gets for `message`. */
async function hostGiven(t: TestContext, message: FromPage = open, hostRules = rules) {
  let got: unknown;
  const openWallet = (given: unknown) => {
    got = given;
    return {};
  };
  const { page } = await ready(t, { openWallet }, hostRules);
  page.send(message);
  assert.deepEqual(await page.next(), opened);
  return { page, host: got as { homeserver: WalletHomeserver; paymentMethod: PaymentMethod & PaymentRules } };
}

/** Check that the worker ended, and runs and says nothing more. */
async function assertEnded({ page, scope }: { page: Page; scope: WorkerGlobal }) {
  assert.deepEqual(await page.next(), { type: "ended" });
  assert.equal(scope.closed, 1);
  page.send(walletCall(1000, "flush"));
  assert.deepEqual(await page.rest(), []);
  assert.equal(scope.closed, 1);
}

test("a worker that is ready says its version", async (t) => {
  const { page, scope } = await ready(t);
  assert.deepEqual(await page.rest(), []);
  assert.equal(scope.closed, 0);
});

test("the worker listens at once, and waits for its module", async (t) => {
  const loading = deferred<Engine>();
  const { page } = greeted(t, () => loading.promise);
  assert.deepEqual(await page.rest(), []);
  loading.resolve(standIn());
  assert.equal((await page.next()).type, "ready");
});

test("a page of another version gets no wallet", async (t) => {
  const { page, scope } = greeted(t, () => Promise.resolve(standIn()), { version: "0.0.0" });
  assert.deepEqual(await page.next(), { type: "failed", code: "version_mismatch" });
  assert.equal(scope.closed, 1);
});

test("a module that doesn't load is told without its error", async (t) => {
  const { page, scope } = greeted(t, () => Promise.reject(new Error("secret")));
  assert.deepEqual(await page.next(), { type: "failed", code: "module_unavailable" });
  assert.equal(scope.closed, 1);
});

test("the host's own messages to its worker, and a second hello, change nothing", async (t) => {
  const scope = new WorkerGlobal();
  serve(scope, () => Promise.resolve(standIn()), rules);
  for (const own of ["mine", null, { type: "call" }]) scope.receive(own);
  const [first, second] = [new MessageChannel(), new MessageChannel()];
  t.after(() => [first, second].forEach(({ port1 }) => port1.close()));
  scope.receive({ type: "paykit:hello", version: VERSION, port: first.port2 });
  scope.receive({ type: "paykit:hello", version: VERSION, port: second.port2 });
  assert.equal((await new Page(first.port1).next()).type, "ready");
  assert.deepEqual(await new Page(second.port1).rest(), []);
  assert.equal(scope.closed, 0);
});

test("a call is the export of its name, with its arguments", async (t) => {
  const made: unknown[] = [];
  const { page } = await withWallet(t, {
    beginEnrollment: (...args: unknown[]) => {
      made.push(args);
      return Promise.resolve({ appId: "app" });
    },
    rejectRequest: (...args: unknown[]) => {
      made.push(args);
      return Promise.resolve(null);
    },
  });
  const store = { storeName: "store", wrappingKey: "origin" };
  const begin = [store, "ref", { pay: true }];
  page.send({ type: "call", id: 2, wallet: null, name: "beginEnrollment", args: begin, callbacks: [] });
  assert.deepEqual(await page.next(), { type: "answer", id: 2, ok: true, value: { appId: "app" } });
  const reject = [{ payee: "p" }, undefined];
  page.send({ type: "call", id: 3, wallet: 1, name: "rejectRequest", args: reject, callbacks: [] });
  assert.deepEqual(await page.next(), { type: "answer", id: 3, ok: true, value: null });
  const noHost = { homeserver: undefined, paymentMethod: undefined };
  assert.deepEqual(made, [[{ ...store, ...noHost }, "ref", { pay: true }], reject]);
});

test("calls are made in their order, without a wait for an answer", async (t) => {
  const made: string[] = [];
  const answers = deferred<undefined>();
  const { page } = await withWallet(t, {
    receive: () => {
      made.push("receive");
      return answers.promise;
    },
    flush: () => {
      made.push("flush");
    },
  });
  page.send(walletCall(2, "receive"));
  page.send(walletCall(3, "flush"));
  assert.deepEqual(await page.next(), { type: "answer", id: 3, ok: true, value: undefined });
  assert.deepEqual(made, ["receive", "flush"]);
  answers.resolve(undefined);
  assert.deepEqual(await page.next(), { type: "answer", id: 2, ok: true, value: undefined });
});

test("an error of the wallet is the answer to its call alone", async (t) => {
  const error = { ...walletError("NotSent", "no_funds", "text"), publicFailures: [] };
  // eslint-disable-next-line @typescript-eslint/prefer-promise-reject-errors -- As the module does.
  const { page, scope } = await withWallet(t, { receive: () => Promise.reject(error) });
  page.send(walletCall(2, "receive"));
  assert.deepEqual(await page.next(), { type: "answer", id: 2, ok: false, error });
  page.send(walletCall(3, "flush"));
  assert.deepEqual(await page.next(), { type: "answer", id: 3, ok: true, value: undefined });
  assert.equal(scope.closed, 0);
});

test("any other error ends the worker, and nothing of it is told", async (t) => {
  const written = (["log", "info", "warn", "error", "debug"] as const).map(
    (name) => t.mock.method(console, name, () => {}).mock,
  );
  const thrown: (() => unknown)[] = [
    () => Promise.reject(new WebAssembly.RuntimeError("secret")),
    () => Promise.reject(new Error("secret")),
    () => {
      throw new WebAssembly.RuntimeError("secret");
    },
  ];
  for (const receive of thrown) {
    const given = await withWallet(t, { receive, flush: () => assert.fail("made after the end") });
    given.page.send(walletCall(2, "receive"));
    await assertEnded(given);
  }
  assert(written.every((mock) => mock.callCount() === 0));
});

test("what answers after the end isn't sent", async (t) => {
  const late = deferred<string>();
  const given = await withWallet(t, { receive: () => late.promise });
  given.page.send(walletCall(2, "receive"));
  await given.page.rest();
  given.scope.dispatchEvent(new Event("error"));
  late.resolve("late");
  await assertEnded(given);
});

test("an answer that can't be copied ends the worker", async (t) => {
  const given = await withWallet(t, { receive: () => () => "secret" });
  given.page.send(walletCall(2, "receive"));
  await assertEnded(given);
});

test("an uncaught error ends the worker once", async (t) => {
  const given = await withWallet(t);
  given.scope.dispatchEvent(new Event("error"));
  given.scope.dispatchEvent(new Event("error"));
  await assertEnded(given);
});

test("of the unhandled rejections, only a trap ends the worker", async (t) => {
  const given = await withWallet(t);
  given.scope.reject(new Error("the host's own"));
  given.scope.reject(undefined);
  assert.deepEqual(await given.page.rest(), []);
  assert.equal(given.scope.closed, 0);
  given.scope.reject(new WebAssembly.RuntimeError("unreachable"));
  await assertEnded(given);
});

test("a malformed message ends the worker", async (t) => {
  for (const message of [null, {}, { ...walletCall(2, "receive"), name: "free" }]) {
    const given = await withWallet(t);
    given.page.post(message);
    await assertEnded(given);
  }
});

test("a message that can't be read ends the worker", async (t) => {
  const given = await withWallet(t);
  given.port.dispatchEvent(new Event("messageerror"));
  await assertEnded(given);
});

test("no call is made twice", async (t) => {
  let made = 0;
  const given = await withWallet(t, { receive: () => (made += 1) });
  given.page.send(walletCall(2, "receive"));
  assert.equal((await given.page.next()).type, "answer");
  given.page.send(walletCall(2, "receive"));
  await assertEnded(given);
  assert.equal(made, 1);
});

test("each wallet answers its own calls", async (t) => {
  let count = 0;
  const openWallet = () => {
    count += 1;
    const name = `wallet ${count}`;
    return { ...standIn(), receive: () => name };
  };
  const { page } = await withWallet(t, { openWallet, completeEnrollment: openWallet });
  page.send({ ...open, id: 2, name: "completeEnrollment" });
  assert.deepEqual(await page.next(), { ...opened, id: 2 });
  for (const [id, wallet] of [[3, 2], [4, 1]] as const) {
    page.send(walletCall(id, "receive", wallet));
    assert.deepEqual(await page.next(), { type: "answer", id, ok: true, value: `wallet ${wallet}` });
  }
});

test("a wallet is held until its close resolved, and is closed after", async (t) => {
  const closing = deferred<undefined>();
  let received = 0;
  const { page, scope } = await withWallet(t, {
    close: () => closing.promise,
    receive: () => (received += 1),
  });
  page.send(walletCall(2, "close"));
  page.send(walletCall(3, "receive"));
  assert.deepEqual(await page.next(), { type: "answer", id: 3, ok: true, value: 1 });
  closing.resolve(undefined);
  assert.deepEqual(await page.next(), { type: "answer", id: 2, ok: true, value: undefined });
  page.send(walletCall(4, "receive"));
  assert.deepEqual(await page.next(), { type: "answer", id: 4, ok: false, error: closed });
  page.send(walletCall(5, "close"));
  assert.deepEqual(await page.next(), { type: "answer", id: 5, ok: true, value: undefined });
  assert.equal(received, 1);
  assert.equal(scope.closed, 0);
});

test("a wallet whose close failed is still held", async (t) => {
  const error = walletError("Reentrant", null, "text");
  const { page } = await withWallet(t, {
    // eslint-disable-next-line @typescript-eslint/prefer-promise-reject-errors -- As the module does.
    close: () => Promise.reject(error),
    receive: () => "held",
  });
  page.send(walletCall(2, "close"));
  assert.deepEqual(await page.next(), { type: "answer", id: 2, ok: false, error });
  page.send(walletCall(3, "receive"));
  assert.deepEqual(await page.next(), { type: "answer", id: 3, ok: true, value: "held" });
});

test("the module gets the host as given, with the worker's rules", async (t) => {
  class OwnRules implements PaymentRules {
    readonly id = "AQ";
    selectEndpoints() {
      return { payable: [], undecided: [] };
    }
    transfer() {
      return null;
    }
    settlementId(identifier: string, proofJson: string) {
      return `${this.id} ${identifier} ${proofJson}`;
    }
  }
  const { host: got } = await hostGiven(t, open, new OwnRules());
  const { homeserver, paymentMethod, ...others } = got;
  const { declaration, endpoints } = paymentMethod;
  const { storeName, wrappingKey, extraPorts } = host;
  assert.deepEqual(others, { storeName, wrappingKey, extraPorts });
  assert.deepEqual({ declaration, endpoints }, host.paymentMethod);
  assert.equal(typeof homeserver.get, "function");
  // At once, and called on the host's object.
  assert.equal(paymentMethod.settlementId("btc", "{}"), "AQ btc {}");
  assert.deepEqual(paymentMethod.selectEndpoints([], null), { payable: [], undecided: [] });
  assert.equal(paymentMethod.transfer("btc", "a", { asset: "btc", value: "1" }), null);
});

test("a function that the host left out is missing for the module too", async (t) => {
  const callbacks = ["pay", "payment", "verify"] as const;
  const without = { ...open, callbacks };
  const oneRule = { transfer: () => null } as unknown as PaymentRules;
  const { host: got } = await hostGiven(t, without, oneRule);
  assert.deepEqual(Object.keys(got.homeserver), []);
  const members = ["declaration", "endpoints", "pay", "payment", "transfer", "verify"];
  assert.deepEqual(Object.keys(got.paymentMethod).sort(), members);
});

test("a host of another form is the module's to refuse", async (t) => {
  for (const given of [undefined, null, "secret"]) {
    const message = { ...open, args: [given, "app"] };
    assert.equal((await hostGiven(t, message)).host, given);
    const parts = { ...open, args: [{ homeserver: given, paymentMethod: given }, "app"] };
    const { host: got } = await hostGiven(t, parts);
    assert.deepEqual(got, { homeserver: given, paymentMethod: given });
  }
});

test("a callback asks the page, and gets what the host's function gave", async (t) => {
  const { page, host: got } = await hostGiven(t);
  const { homeserver, paymentMethod } = got;
  const proof = {} as Parameters<PaymentMethod["verify"]>[0];
  const payment = { attemptId: "a" } as Parameters<PaymentMethod["pay"]>[0];
  const asks = [
    ["get", ["p", "/pub/file", 10], () => homeserver.get("p", "/pub/file", 10), new Uint8Array([1])],
    ["pay", [payment], () => paymentMethod.pay(payment), { status: "Pending" }],
    ["payment", ["a"], () => paymentMethod.payment("a"), null],
    ["payment", ["a"], () => paymentMethod.payment("a"), undefined],
    ["verify", [proof], () => paymentMethod.verify(proof), 5],
    ["paidBy", [proof, "p"], () => paymentMethod.paidBy?.(proof, "p"), false],
  ] as const;
  for (const [index, [name, args, ask, value]] of asks.entries()) {
    const id = index + 1;
    const answer = ask();
    assert.deepEqual(await page.next(), { type: "callback", id, call: 1, name, args });
    page.send({ type: "callbackAnswer", id, ok: true, value });
    assert.deepEqual(await answer, value);
  }
});

test("a callback that failed has the code the page gave, or none", async (t) => {
  const { page, host: got } = await hostGiven(t);
  for (const code of ["NotSubmitted", null] as const) {
    const payment = got.paymentMethod.payment("a");
    const { id } = await page.nextCallback();
    page.send({ type: "callbackAnswer", id, ok: false, code });
    await assert.rejects(Promise.resolve(payment), { code, message: "the host's callback failed" });
  }
});

test("callbacks are answered in any order, each once", async (t) => {
  let got: { paymentMethod: PaymentMethod } | undefined;
  const openWallet = (given: { paymentMethod: PaymentMethod }) => {
    got = given;
    return {};
  };
  const ask = (attemptId: string) => Promise.resolve(got?.paymentMethod.payment(attemptId));
  const given = await withWallet(t, { openWallet });
  const [first, second] = [ask("a"), ask("b")];
  const [{ id: one }, { id: two }] = [await given.page.nextCallback(), await given.page.nextCallback()];
  given.page.send({ type: "callbackAnswer", id: two, ok: true, value: null });
  assert.equal(await second, null);
  given.page.send({ type: "callbackAnswer", id: one, ok: true, value: { status: "Failed" } });
  assert.deepEqual(await first, { status: "Failed" });
  given.page.send({ type: "callbackAnswer", id: one, ok: true, value: null });
  await assertEnded(given);
});

test("an answer to no callback ends the worker", async (t) => {
  const given = await withWallet(t);
  given.page.send({ type: "callbackAnswer", id: 1, ok: false, code: null });
  await assertEnded(given);
});

test("a callback without an answer when the worker ends never gets one", async (t) => {
  let pay: Promise<unknown> | undefined;
  const given = await withWallet(t, {
    openWallet: ({ paymentMethod }: { paymentMethod: PaymentMethod }) => ({
      receive: () => (pay = Promise.resolve(paymentMethod.pay({} as never))),
    }),
  });
  given.page.send(walletCall(2, "receive"));
  const { id } = await given.page.nextCallback();
  given.page.post("malformed");
  given.page.send({ type: "callbackAnswer", id, ok: false, code: "NotSubmitted" });
  await assertEnded(given);
  const nothing = delay(20, "nothing");
  assert.equal(await Promise.race([pay, nothing]), "nothing");
});

test("a feed loop gives its reads to the page, until the page stops it", async (t) => {
  const taken: unknown[] = [];
  const { page } = await withWallet(t, {
    followFeed: async (onRead: (read: unknown) => Promise<unknown>, signal: AbortSignal) => {
      taken.push(await onRead({ report: null, error: null }));
      if (!signal.aborted) await new Promise((resolve) => (signal.onabort = resolve));
      return "Stopped";
    },
  });
  page.send(follow);
  const { id, ...read } = await page.nextCallback();
  const args = [{ report: null, error: null }];
  assert.deepEqual(read, { type: "callback", call: 2, name: "onRead", args });
  page.send({ type: "callbackAnswer", id, ok: true, value: true });
  assert.deepEqual(await page.rest(), []);
  assert.deepEqual(taken, [true]);
  page.send({ type: "abort", call: 2 });
  assert.deepEqual(await page.next(), { type: "answer", id: 2, ok: true, value: "Stopped" });
});

test("an abort stops only its own loop, and is late for one that ended", async (t) => {
  const signals: AbortSignal[] = [];
  const { page, scope } = await withWallet(t, {
    followFeed: (_: unknown, signal: AbortSignal) => {
      signals.push(signal);
      return signals.length === 1 ? new Promise(() => {}) : "AlreadyFollowed";
    },
  });
  page.send(follow);
  page.send({ ...follow, id: 3 });
  const ended = { type: "answer", id: 3, ok: true, value: "AlreadyFollowed" };
  assert.deepEqual(await page.next(), ended);
  page.send({ type: "abort", call: 3 });
  assert.deepEqual(await page.rest(), []);
  assert.deepEqual(signals.map(({ aborted }) => aborted), [false, false]);
  page.send({ type: "abort", call: 2 });
  await page.rest();
  assert.deepEqual(signals.map(({ aborted }) => aborted), [true, false]);
  assert.equal(scope.closed, 0);
});

test("an `onRead` or a signal that is none is the module's to refuse", async (t) => {
  const got: unknown[][] = [];
  const { page } = await withWallet(t, {
    followFeed: (...args: unknown[]) => {
      got.push(args);
    },
  });
  page.send({ ...follow, args: ["no function", "no signal"], callbacks: [] });
  assert.equal((await page.next()).type, "answer");
  assert.deepEqual(got, [["no function", "no signal"]]);
});
