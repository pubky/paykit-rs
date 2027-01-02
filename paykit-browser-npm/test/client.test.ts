import assert from "node:assert/strict";
import { test, type TestContext } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { readFromPage, readHello, type FromPage, type FromWorker } from "../src/bridge/protocol.js";
import { serve, type Engine } from "../src/bridge/serve.js";
import { paykitCalls, walletCalls } from "../src/calls.js";
import { walletError } from "../src/errors.js";
import {
  connectPaykit,
  isPaykitError,
  VERSION,
  type FeedRead,
  type MethodPayment,
  type Paykit,
  type PaymentMethod,
  type PaymentOptions,
  type RequestDraft,
  type RequestId,
  type WalletCalls,
  type WalletHomeserver,
  type WalletHost,
} from "../src/index.js";
import { deferred, rules, standIn, type Scripted } from "./engine.js";
import { WorkerGlobal } from "./worker-global.js";

// The client runs against the worker's side with a stand-in for the module, over a real MessageChannel.
// Where a test needs a worker that misbehaves, it plays the worker by hand.

/** A stand-in for the page's `Worker`, which runs `serve` in this thread. */
class ServingWorker extends EventTarget {
  readonly scope = new WorkerGlobal();
  terminated = 0;

  constructor(load: () => Promise<Engine>) {
    super();
    serve(this.scope, load, rules);
  }

  postMessage(data: unknown, transfer: Transferable[]): void {
    this.scope.receive(structuredClone(data, { transfer }));
  }

  terminate(): void {
    this.terminated += 1;
  }
}

/** A `Worker` whose side of the connection the test plays. */
class PlayedWorker extends EventTarget {
  /** What the page sent over the port. */
  readonly got: FromPage[] = [];
  port: MessagePort | undefined;
  terminated = 0;

  postMessage(data: unknown, transfer: Transferable[]): void {
    const hello = readHello(structuredClone(data, { transfer }));
    assert(hello, "a malformed hello");
    assert.equal(hello.version, VERSION);
    this.port = hello.port;
    hello.port.onmessage = ({ data }: MessageEvent<unknown>) => {
      const message = readFromPage(data);
      assert(message, "a malformed message of the page");
      this.got.push(message);
    };
  }

  terminate(): void {
    this.terminated += 1;
  }

  send(message: FromWorker): void {
    this.post(message);
  }

  post(message: unknown): void {
    this.port?.postMessage(message);
  }
}

function connect(worker: EventTarget): Promise<Paykit> {
  return connectPaykit(worker as Worker);
}

/** Until what was posted has arrived. */
const arrived = () => delay(20);

const get = () => null;
const method = {
  declaration: {
    idempotent: true,
    history: true,
    historySurvivesRestore: false,
    longestCompletionMs: 1,
    paymentTimeToleranceMs: 0,
  },
  endpoints: [],
  pay: () => ({ status: "Pending" }),
  payment: () => null,
  verify: () => null,
} as const satisfies PaymentMethod;
const host: WalletHost = {
  storeName: "store",
  wrappingKey: "origin",
  homeserver: { get },
  paymentMethod: method,
};

const id = { payee: "p", requestHash: "h" } as unknown as RequestId;
const options = {} as PaymentOptions;
const draft = {} as RequestDraft;

const closed = walletError("Closed", "client_closed", "the client is closed");
const reentrant = walletError("Reentrant", null, "a wallet call from inside a host callback");
const workerEnded = walletError(
  "OutcomeUnknown",
  "worker_ended",
  "the worker ended during the call",
);

/** A client of a worker with a stand-in module. */
async function connected(t: TestContext, scripts: Scripted = {}) {
  const worker = new ServingWorker(() => Promise.resolve(standIn(scripts)));
  const paykit = await connect(worker);
  t.after(() => paykit.terminate());
  return { worker, paykit };
}

/** As `connected`, with an open wallet. */
async function withWallet(t: TestContext, scripts: Scripted = {}, given = host) {
  const { worker, paykit } = await connected(t, scripts);
  return { worker, paykit, wallet: await paykit.openWallet(given, "app") };
}

/** A client of a worker that the test plays, with the open wallet 1. */
async function played(t: TestContext, given = host) {
  const worker = new PlayedWorker();
  const connecting = connect(worker);
  worker.send({ type: "ready", version: VERSION });
  const paykit = await connecting;
  t.after(() => paykit.terminate());
  const opening = paykit.openWallet(given, "app");
  worker.send({ type: "answer", id: 1, ok: true, value: undefined });
  const wallet = await opening;
  await arrived();
  worker.got.length = 0;
  return { worker, paykit, wallet };
}

type Hosted = WalletHost & { homeserver: WalletHomeserver; paymentMethod: PaymentMethod };

/** The host object that the module gets for `given`, as the worker makes it. */
async function hostGiven(t: TestContext, given: unknown) {
  let got: Hosted | undefined;
  const openWallet = (host: Hosted) => {
    got = host;
    return { flush: () => undefined };
  };
  const { paykit } = await connected(t, { openWallet });
  const wallet = await paykit.openWallet(given as WalletHost, "app");
  return { wallet, host: got as Hosted };
}

/** What `call` rejects with, checked to be a plain error of the package. */
async function refusal(call: Promise<unknown>): Promise<unknown> {
  const error = await call.then(
    () => assert.fail("it resolved"),
    (error: unknown) => error,
  );
  assert(isPaykitError(error));
  return error;
}

/** Whether `call` is still open once everything has arrived. */
async function isOpen(call: Promise<unknown>): Promise<boolean> {
  const settled = () => false;
  return Promise.race([call.then(settled, settled), arrived().then(() => true)]);
}

// The calls.

test("every call crosses by its name, with its arguments and its answer", async (t) => {
  const made: unknown[] = [];
  const scripts = Object.fromEntries(
    Object.keys({ ...paykitCalls, ...walletCalls })
      .filter((name) => !["openWallet", "completeEnrollment", "followFeed"].includes(name))
      .map((name) => [
        name,
        (...args: unknown[]) => {
          made.push([name, ...args]);
          return `${name} answered`;
        },
      ]),
  );
  const { paykit, wallet } = await withWallet(t, scripts);
  const calls = wallet as unknown as Record<string, (...args: unknown[]) => Promise<unknown>>;
  assert.deepEqual(Object.keys(wallet).sort(), Object.keys(walletCalls).sort());
  for (const [name, names] of Object.entries(walletCalls)) {
    if (name === "followFeed" || name === "close") continue;
    const args = names.map((argument) => ({ argument }));
    assert.equal(await calls[name]?.(...args), `${name} answered`);
    assert.deepEqual(made.pop(), [name, ...args]);
  }
  assert.equal(await paykit.beginEnrollment(host, "ref", { pay: true }), "beginEnrollment answered");
  const [[name, , ...args]] = made as [unknown[]];
  assert.deepEqual([name, ...args], ["beginEnrollment", "ref", { pay: true }]);
  const other = await paykit.completeEnrollment(host, "ref");
  assert.equal(await other.receive(), "receive answered");
});

test("an argument that was left out is `undefined`, and one too many is dropped", async (t) => {
  const { worker, wallet } = await played(t);
  void wallet.rejectRequest(id).catch(() => {});
  void (wallet.receive as (extra: unknown) => Promise<unknown>)("extra").catch(() => {});
  await arrived();
  const sent = worker.got.map((message) => message.type === "call" && message.args);
  assert.deepEqual(sent, [[id, undefined], []]);
});

test("an error of the wallet comes as it is, for its call alone", async (t) => {
  const error = { ...walletError("NotSent", "no_funds", "text"), publicFailures: [] };
  // eslint-disable-next-line @typescript-eslint/prefer-promise-reject-errors -- As the module does.
  const { wallet } = await withWallet(t, { payRequest: () => Promise.reject(error) });
  const [paid, received] = [wallet.payRequest(id, options), wallet.receive()];
  assert.deepEqual(await refusal(paid), error);
  await received;
});

// Rule 1: the order of the calls, and arguments that can't be copied.

test("calls are posted in the order they were made", async (t) => {
  const made: string[] = [];
  const script = (name: string) => () => void made.push(name);
  const names = ["receive", "flush", "notices"] as const;
  const scripts = Object.fromEntries(names.map((name) => [name, script(name)]));
  const { wallet } = await withWallet(t, scripts);
  await Promise.all([wallet.flush(), wallet.receive(), wallet.notices(), wallet.flush()]);
  assert.deepEqual(made, ["flush", "receive", "notices", "flush"]);
});

test("an argument that can't be copied is refused by its name, and nothing is posted", async (t) => {
  const { worker, paykit, wallet } = await played(t);
  const uncopied = (() => "secret") as never;
  const throwing = {
    get secret(): never {
      throw new Error("secret");
    },
  } as never;
  const cases: [Promise<unknown>, string][] = [
    [wallet.keepPeer(uncopied), "peer"],
    [wallet.sendRequest("p", { uncopied } as never), "draft"],
    [wallet.sendRequest("p", throwing), "draft"],
    [wallet.followFeed({ uncopied } as never), "onRead"],
    [wallet.followFeed(() => true, uncopied), "signal"],
    [paykit.openWallet(host, uncopied), "appId"],
    [paykit.openWallet({ ...host, extraPorts: uncopied }, "app"), "host"],
  ];
  const expected = walletError("InvalidInput", null, "an argument can't be copied to the worker");
  for (const [call, field] of cases) assert.deepEqual(await refusal(call), { ...expected, field });
  const paid = { ...expected, field: "options", publicFailures: [] };
  assert.deepEqual(await refusal(wallet.payRequest(id, { uncopied } as never)), paid);
  await arrived();
  assert.deepEqual(worker.got, []);
  // The client still works.
  void wallet.flush().catch(() => {});
  await arrived();
  assert.equal(worker.got.length, 1);
});

test("a call that an argument's getter makes goes first, and ends nothing", async (t) => {
  const made: string[] = [];
  const { wallet } = await withWallet(t, {
    flush: () => void made.push("flush"),
    sendRequest: () => void made.push("sendRequest"),
  });
  let flushed: Promise<void> | undefined;
  const given = {
    get amount() {
      flushed ??= wallet.flush();
      return 1;
    },
  } as never;
  await wallet.sendRequest("p", given);
  await flushed;
  assert.deepEqual(made, ["flush", "sendRequest"]);
});

// Rule 2: the host's functions.

test("the host's functions are looked up once, and called on its objects", async (t) => {
  const lookups: string[] = [];
  class Method {
    readonly #seen = "own";
    get declaration() {
      return method.declaration;
    }
    get endpoints() {
      return method.endpoints;
    }
    get payment() {
      lookups.push("payment");
      return (attemptId: string) => ({ status: "Paid", proofJson: attemptId });
    }
    pay({ attemptId }: MethodPayment) {
      return Promise.resolve({ status: "Paid", proofJson: `${this.#seen} ${attemptId}` });
    }
    verify() {
      return 5;
    }
    paidBy(_: unknown, sender: string) {
      return sender === "p";
    }
  }
  const { host: got } = await hostGiven(t, { ...host, paymentMethod: new Method() });
  const { paymentMethod } = got;
  assert.deepEqual(paymentMethod.declaration.longestCompletionMs, 1);
  assert.deepEqual(paymentMethod.endpoints, []);
  const paid = (proofJson: string) => ({ status: "Paid", proofJson });
  assert.deepEqual(await paymentMethod.pay({ attemptId: "a" } as MethodPayment), paid("own a"));
  assert.deepEqual(await paymentMethod.payment("a"), paid("a"));
  assert.deepEqual(await paymentMethod.payment("b"), paid("b"));
  assert.equal(await paymentMethod.verify({} as never), 5);
  assert.equal(await paymentMethod.paidBy?.({} as never, "p"), true);
  assert.deepEqual(lookups, ["payment"]);
});

test("the limits that an object of a class declares all reach the wallet", async (t) => {
  class Declaration {
    readonly idempotent = true;
    readonly history = true;
    readonly historySurvivesRestore = false;
    readonly longestCompletionMs = 1;
    readonly paymentTimeToleranceMs = 0;
    get idempotencyRetentionMs() {
      return 7;
    }
    get historyRetentionMs() {
      return 8;
    }
  }
  const paymentMethod = { ...method, declaration: new Declaration() };
  const { host: got } = await hostGiven(t, { ...host, paymentMethod });
  const limits = { idempotencyRetentionMs: 7, historyRetentionMs: 8 };
  assert.deepEqual(got.paymentMethod.declaration, { ...method.declaration, ...limits });
});

test("what the host left out or gave in another form is the module's to refuse", async (t) => {
  for (const given of [undefined, null, "text"]) {
    assert.equal((await hostGiven(t, given)).host, given);
    const parts = { ...host, homeserver: given, paymentMethod: given };
    const { host: got } = await hostGiven(t, parts);
    assert.deepEqual([got.homeserver, got.paymentMethod], [given, given]);
  }
  const paymentMethod = { ...method, pay: undefined, verify: "text" };
  const { host: got } = await hostGiven(t, { ...host, homeserver: {}, paymentMethod });
  assert.deepEqual(Object.keys(got.homeserver), []);
  const members = ["declaration", "endpoints", "payment", "selectEndpoints", "settlementId", "transfer"];
  assert.deepEqual(Object.keys(got.paymentMethod).sort(), members);
});

test("`null` and `undefined` of the host stay apart", async (t) => {
  for (const value of [null, undefined]) {
    const paymentMethod = { ...method, payment: () => value, verify: () => Promise.resolve(value) };
    const { host: got } = await hostGiven(t, { ...host, paymentMethod });
    assert.equal(await got.paymentMethod.payment("a"), value);
    assert.equal(await got.paymentMethod.verify({} as never), value);
  }
});

/** What the module gets when the host's `pay` is `pay`. */
async function paying(t: TestContext, pay: () => unknown): Promise<unknown> {
  const { host: got } = await hostGiven(t, { ...host, paymentMethod: { ...method, pay } });
  return got.paymentMethod.pay({} as MethodPayment);
}

/** The code of the failure that the module gets when the host's `pay` is `pay`. */
async function failedPay(t: TestContext, pay: () => unknown): Promise<unknown> {
  const error = await paying(t, pay).then(
    () => assert.fail("it resolved"),
    (error: unknown) => error,
  );
  assert(error instanceof Error);
  assert.equal(error.message, "the host's callback failed");
  return (error as Error & { code: unknown }).code;
}

test("of an error the host throws, only a known code crosses", async (t) => {
  const failure = (code: unknown) => Object.assign(new Error("secret"), { code });
  for (const code of ["NotSubmitted", "Timeout", "TooLarge", "Refused"]) {
    assert.equal(await failedPay(t, () => Promise.reject(failure(code))), code);
  }
  const notSubmitted = () => {
    throw failure("NotSubmitted");
  };
  assert.equal(await failedPay(t, notSubmitted), "NotSubmitted");
  const unreadable = {
    get code(): never {
      throw failure("NotSubmitted");
    },
  };
  const others = [failure("secret"), failure("InvalidSelection"), failure(["NotSubmitted"])];
  for (const thrown of [...others, "NotSubmitted", undefined, null, unreadable]) {
    // eslint-disable-next-line @typescript-eslint/prefer-promise-reject-errors -- A host can.
    assert.equal(await failedPay(t, () => Promise.reject(thrown)), null);
  }
});

test("an answer that can't be copied is a failure without a code", async (t) => {
  const uncopied = { status: "Paid", proofJson: () => "secret" };
  assert.equal(await failedPay(t, () => uncopied), null);
  // The payment was made, whatever a getter of its answer throws.
  const throwing = {
    get status(): never {
      throw Object.assign(new Error("secret"), { code: "NotSubmitted" });
    },
  };
  assert.equal(await failedPay(t, () => throwing), null);
  assert.deepEqual(await paying(t, () => ({ status: "Failed" })), { status: "Failed" });
});

/** What the module gets when the host's `get` answers `value`. */
async function reading(t: TestContext, value: unknown): Promise<unknown> {
  const { host: got } = await hostGiven(t, { ...host, homeserver: { get: () => value } });
  return got.homeserver.get("p", "/pub/file", 10);
}

test("a file crosses as a copy of the view alone", async (t) => {
  const buffer = new Uint8Array(1_000_000).fill(7);
  const view = buffer.subarray(10, 12);
  const got = await reading(t, Promise.resolve(view));
  assert(got instanceof Uint8Array);
  assert.deepEqual([...got], [7, 7]);
  assert.equal(got.buffer.byteLength, 2);
  // The host still has its own.
  assert.equal(view.byteLength, 2);
  assert.equal(await reading(t, null), null);
  const largest = await reading(t, buffer.subarray(0, 524_288));
  assert.equal((largest as Uint8Array).byteLength, 524_288);
});

test("what is no file is a failed read, and never an absent file", async (t) => {
  await assert.rejects(reading(t, new Uint8Array(524_289)), { code: "TooLarge" });
  const others = [undefined, "text", [1], new ArrayBuffer(1), new DataView(new ArrayBuffer(1))];
  for (const value of others) await assert.rejects(reading(t, value), { code: null });
});

test("a function that is gone fails without a code", async (t) => {
  let asked = 0;
  const payment = () => {
    asked += 1;
    return null;
  };
  const { worker, wallet } = await played(t, { ...host, paymentMethod: { ...method, payment } });
  const ask = (id: number, call: number) =>
    worker.send({ type: "callback", id, call, name: "payment", args: ["a"] });
  ask(1, 1);
  const closing = wallet.close();
  worker.send({ type: "answer", id: 2, ok: true, value: undefined });
  await closing;
  ask(2, 1);
  ask(3, 9);
  await arrived();
  assert.deepEqual(worker.got.filter(({ type }) => type === "callbackAnswer"), [
    { type: "callbackAnswer", id: 1, ok: true, value: null },
    { type: "callbackAnswer", id: 2, ok: false, code: null },
    { type: "callbackAnswer", id: 3, ok: false, code: null },
  ]);
  assert.equal(asked, 1);
  assert.equal(worker.terminated, 0);
});

// Rule 3: calls from inside a function of the host.

test("a call before a function of the host returned is refused, and not posted", async (t) => {
  const refused: Promise<unknown>[] = [];
  let calls: () => Promise<unknown>[] = () => [];
  const inside = (): null => {
    const made = calls();
    // Looked at only later, which Node would take for unhandled.
    for (const call of made) call.catch(() => {});
    refused.push(...made);
    return null;
  };
  const pay = () => {
    inside();
    throw new Error("the host's own");
  };
  const paymentMethod = { ...method, pay, payment: inside, verify: inside, paidBy: inside as never };
  const given = { ...host, homeserver: { get: inside }, paymentMethod };
  const { worker, paykit, wallet } = await played(t, given);
  calls = () => [
    wallet.receive(),
    wallet.close(),
    wallet.keepPeer((() => "uncopied") as never),
    paykit.openWallet(host, "app"),
    paykit.close(),
  ];
  const names = ["get", "pay", "payment", "verify", "paidBy"] as const;
  for (const [index, name] of names.entries()) {
    worker.send({ type: "callback", id: index + 1, call: 1, name, args: [] });
  }
  await arrived();
  assert.equal(refused.length, names.length * 5);
  for (const call of refused) assert.deepEqual(await refusal(call), reentrant);
  calls = () => [wallet.payRequest(id, options)];
  worker.send({ type: "callback", id: 6, call: 1, name: "payment", args: [] });
  await arrived();
  assert.deepEqual(await refusal(refused.at(-1) as Promise<unknown>), {
    ...reentrant,
    publicFailures: [],
  });
  assert(worker.got.every(({ type }) => type === "callbackAnswer"));
  assert.equal(worker.terminated, 0);
});

test("once a function of the host returned, its later calls are ordinary ones", async (t) => {
  const opened = deferred<WalletCalls>();
  const pay = async () => {
    await (await opened.promise).flush();
    return { status: "Pending" } as const;
  };
  const paymentMethod = { ...method, pay };
  const { wallet, host: got } = await hostGiven(t, { ...host, paymentMethod });
  opened.resolve(wallet);
  const answer = await got.paymentMethod.pay({} as MethodPayment);
  assert.deepEqual(answer, { status: "Pending" });
});

// Rule 4: the feed.

const read: FeedRead = { report: null, error: walletError("RetryLater", null, "text") };

/** Gives one read, and answers what `onRead` made of it. */
const oneRead = async (onRead: (read: unknown) => Promise<unknown>) => onRead(read);

test("only `true` or a promise of it takes a read", async (t) => {
  const { wallet } = await withWallet(t, { followFeed: oneRead });
  const follow = (answer: unknown) => {
    const got: FeedRead[] = [];
    const ended = wallet.followFeed((given) => {
      got.push(given);
      return answer as boolean;
    });
    return ended.then((taken) => [taken, got] as unknown[]);
  };
  for (const answer of [true, Promise.resolve(true)]) {
    assert.deepEqual(await follow(answer), [true, [read]]);
  }
  const others = [false, undefined, 1, "true", Promise.resolve(1), () => "uncopied"];
  for (const answer of others) assert.deepEqual(await follow(answer), [false, [read]]);
});

test("an error of `onRead` is a failure without its text", async (t) => {
  const { wallet } = await withWallet(t, {
    followFeed: (onRead: () => Promise<unknown>) => onRead().catch((error: unknown) => String(error)),
  });
  const followed = wallet.followFeed(() => Promise.reject(new Error("secret")));
  assert.equal(await followed, "Error: the host's callback failed");
});

test("`onRead` may call the wallet before it returns", async (t) => {
  const { wallet } = await withWallet(t, { followFeed: oneRead, unacknowledgedEvents: () => ["one"] });
  const onRead = () => wallet.unacknowledgedEvents().then((events) => events.length === 1);
  assert.equal(await wallet.followFeed(onRead), true);
});

/** Follows the feed until the signal, and gives a read under way then, as the module does. */
const untilAborted = async (onRead: (read: unknown) => Promise<unknown>, signal: AbortSignal) => {
  if (!signal.aborted) await new Promise((resolve) => (signal.onabort = resolve));
  void onRead(read);
  return "Stopped";
};

test("the signal stops the loop, and a read under way still comes", async (t) => {
  const { worker, wallet } = await withWallet(t, { followFeed: untilAborted });
  const abort = new AbortController();
  const removed = t.mock.method(abort.signal, "removeEventListener");
  const got: FeedRead[] = [];
  const onRead = (given: FeedRead) => {
    got.push(given);
    return true;
  };
  const following = wallet.followFeed(onRead, abort.signal);
  assert(await isOpen(following));
  assert.deepEqual([got, removed.mock.callCount()], [[], 0]);
  abort.abort();
  assert.equal(await following, "Stopped");
  assert.deepEqual(got, [read]);
  assert.equal(removed.mock.callCount(), 1);
  // One that was aborted before the call stops it too.
  assert.equal(await wallet.followFeed(onRead, abort.signal), "Stopped");
  assert.equal(worker.terminated, 0);
});

test("a signal that is aborted after the loop ended posts nothing", async (t) => {
  const { worker, wallet } = await played(t);
  const ends = [
    () => worker.send({ type: "answer", id: 2, ok: true, value: "NotTaken" }),
    () => worker.send({ type: "answer", id: 3, ok: false, error: walletError("Closed", null, "") }),
  ];
  for (const end of ends) {
    const abort = new AbortController();
    const following = wallet.followFeed(() => true, abort.signal);
    end();
    await following.catch(() => {});
    abort.abort();
  }
  await arrived();
  assert.deepEqual(worker.got.map(({ type }) => type), ["call", "call"]);
});

test("a signal stops only its own loop, and `null` is none", async (t) => {
  const { worker, wallet } = await played(t);
  const abort = new AbortController();
  void wallet.followFeed(() => true, null).catch(() => {});
  void wallet.followFeed(() => true, abort.signal).catch(() => {});
  abort.abort();
  await arrived();
  assert.deepEqual(worker.got.slice(2), [{ type: "abort", call: 3 }]);
});

// Rule 5: a worker that ended.

/** The ways in which a worker ends by itself, as far as the page is told. */
const ends: Record<string, (worker: PlayedWorker) => void> = {
  "the worker's error": (worker) => worker.dispatchEvent(new Event("error")),
  "the worker's messageerror": (worker) => worker.dispatchEvent(new Event("messageerror")),
  "an `ended`": (worker) => worker.send({ type: "ended" }),
  "a malformed message": (worker) => worker.post({ type: "answer", id: 2 }),
  "an answer to no call": (worker) => worker.send({ type: "answer", id: 9, ok: true, value: null }),
};

for (const [name, endBy] of Object.entries(ends)) {
  test(`${name} ends the client, and no call reads as not made`, async (t) => {
    const { worker, paykit, wallet } = await played(t);
    const abort = new AbortController();
    const removed = t.mock.method(abort.signal, "removeEventListener");
    const under = [
      wallet.sendRequest("p", draft),
      wallet.receive(),
      wallet.followFeed(() => true, abort.signal),
      paykit.beginEnrollment(host, "ref", {}),
      paykit.openWallet(host, "app"),
    ];
    const paying = wallet.payRequest(id, options);
    await arrived();
    const posted = worker.got.length;
    assert.equal(posted, 6);
    endBy(worker);
    for (const call of under) assert.deepEqual(await refusal(call), workerEnded);
    assert.deepEqual(await refusal(paying), { ...workerEnded, publicFailures: [] });
    assert.equal(removed.mock.callCount(), 1);
    abort.abort();
    for (const call of [wallet.receive(), wallet.close(), paykit.openWallet(host, "app")]) {
      assert.deepEqual(await refusal(call), closed);
    }
    const later = { ...closed, publicFailures: [] };
    assert.deepEqual(await refusal(wallet.payRequest(id, options)), later);
    endBy(worker);
    await arrived();
    assert.equal(worker.got.length, posted);
    assert.equal(worker.terminated, 1);
  });
}

test("a message of the port that can't be read ends the client", async (t) => {
  const ports: MessagePort[] = [];
  const Channel = MessageChannel;
  t.mock.method(globalThis, "MessageChannel", function () {
    const channel = new Channel();
    ports.push(channel.port1);
    return channel;
  });
  const { worker, wallet } = await played(t);
  const receiving = wallet.receive();
  ports[0]?.dispatchEvent(new Event("messageerror"));
  assert.deepEqual(await refusal(receiving), workerEnded);
  assert.equal(worker.terminated, 1);
});

test("the host's own messages of the worker change nothing", async (t) => {
  const { worker, wallet } = await played(t);
  const receiving = wallet.receive();
  worker.dispatchEvent(new MessageEvent("message", { data: { type: "ended" } }));
  assert(await isOpen(receiving));
  assert.equal(worker.terminated, 0);
});

test("a payment and a request under way at a trap may have been made, and aren't repeated", async (t) => {
  for (const name of ["payRequest", "sendRequest"] as const) {
    let made = 0;
    const trap = () => {
      made += 1;
      return Promise.reject(new WebAssembly.RuntimeError("secret"));
    };
    const { worker, wallet } = await withWallet(t, { [name]: trap });
    const pays = name === "payRequest";
    const call = pays ? wallet.payRequest(id, options) : wallet.sendRequest("p", draft);
    const expected = pays ? { ...workerEnded, publicFailures: [] } : workerEnded;
    assert.deepEqual(await refusal(call), expected);
    await arrived();
    assert.deepEqual([made, worker.terminated], [1, 1]);
  }
});

test("a worker that ends while the host pays leaves the payment to go on, and open", async (t) => {
  const money = deferred<void>();
  let paid = 0;
  let asked = 0;
  const pay = async () => {
    asked += 1;
    await money.promise;
    paid += 1;
    return { status: "Paid", proofJson: "{}" } as const;
  };
  const answers: unknown[] = [];
  const { worker, wallet } = await withWallet(
    t,
    {
      openWallet: ({ paymentMethod }: Hosted) => ({
        payRequest: () =>
          Promise.resolve(paymentMethod.pay({} as MethodPayment)).then(
            (answer) => answers.push(answer),
            (error: unknown) => answers.push(error),
          ),
      }),
    },
    { ...host, paymentMethod: { ...method, pay } },
  );
  const paying = wallet.payRequest(id, options);
  assert(await isOpen(paying));
  assert.equal(asked, 1);
  worker.scope.dispatchEvent(new Event("error"));
  assert.deepEqual(await refusal(paying), { ...workerEnded, publicFailures: [] });
  money.resolve();
  await arrived();
  // The payment was made, and the module never got an answer that says otherwise.
  assert.deepEqual([asked, paid, answers], [1, 1, []]);
});

// Rule 6: a worker that doesn't start.

test("a client is ready only once its worker is", async () => {
  const loading = deferred<Engine>();
  const worker = new ServingWorker(() => loading.promise);
  const connecting = connect(worker);
  assert(await isOpen(connecting));
  loading.resolve(standIn());
  const paykit = await connecting;
  assert.equal(worker.terminated, 0);
  paykit.terminate();
});

test("a worker that can't start is told by a code of its own", async () => {
  const failed = (code: string, text: string) => walletError("NotSent", code, text);
  const unavailable = failed("worker_unavailable", "the worker didn't start");
  const mismatch = failed("version_mismatch", "the worker is of another version than the page");
  const noModule = failed("module_unavailable", "the WebAssembly module didn't load");
  const starts: [(worker: PlayedWorker) => void, object][] = [
    ...Object.values(ends).map((end) => [end, unavailable] as [typeof end, object]),
    [(worker) => worker.send({ type: "failed", code: "module_unavailable" }), noModule],
    [(worker) => worker.send({ type: "failed", code: "version_mismatch" }), mismatch],
    [(worker) => worker.send({ type: "ready", version: "0.0.0" }), mismatch],
  ];
  for (const [start, expected] of starts) {
    const worker = new PlayedWorker();
    const connecting = connect(worker);
    start(worker);
    assert.deepEqual(await refusal(connecting), expected);
    assert.equal(worker.terminated, 1);
    assert.deepEqual(worker.got, []);
  }
  const worker = new ServingWorker(() => Promise.reject(new Error("secret")));
  assert.deepEqual(await refusal(connect(worker)), noModule);
});

// Rule 7: the end that the page asks for.

test("close closes each open wallet, waits for every call, and then ends the worker", async (t) => {
  const order: string[] = [];
  const closings = [deferred<undefined>(), deferred<undefined>(), deferred<undefined>()];
  const third = deferred<undefined>();
  let opened = 0;
  const openWallet = async () => {
    const index = opened;
    opened += 1;
    if (index === 2) await third.promise;
    return {
      close: () => {
        order.push(`close ${index}`);
        return closings[index]?.promise;
      },
      // As the module: the call under way goes on, and ends before the close does.
      resumePayments: () => closings[index]?.promise.then(() => "resumed"),
    };
  };
  const { worker, paykit } = await connected(t, { openWallet });
  const [first, second] = [await paykit.openWallet(host, "a"), await paykit.openWallet(host, "b")];
  const resuming = first.resumePayments();
  const opening = paykit.openWallet(host, "c");
  const closing = paykit.close();
  assert.equal(paykit.close(), closing);
  // Nothing new is made meanwhile.
  assert.deepEqual(await refusal(second.receive()), closed);
  assert.deepEqual(await refusal(paykit.openWallet(host, "d")), closed);
  closings[0]?.resolve(undefined);
  closings[1]?.resolve(undefined);
  assert.equal(await resuming, "resumed");
  assert(await isOpen(closing));
  assert.deepEqual(order, ["close 0", "close 1"]);
  // A wallet that was still being opened closes too.
  third.resolve(undefined);
  await opening;
  assert(await isOpen(closing));
  assert.deepEqual([order.at(-1), worker.terminated], ["close 2", 0]);
  closings[2]?.resolve(undefined);
  await closing;
  assert.deepEqual([opened, order.length, worker.terminated], [3, 3, 1]);
  assert.deepEqual(await refusal(second.receive()), closed);
});

test("a wallet that the page closed isn't closed again, and the others go on", async (t) => {
  const { worker, paykit, wallet } = await played(t);
  const answer = (id: number) => worker.send({ type: "answer", id, ok: true, value: undefined });
  const opening = paykit.openWallet(host, "other");
  answer(2);
  const other = await opening;
  const closingOne = wallet.close();
  answer(3);
  await closingOne;
  const received = other.receive();
  answer(4);
  await received;
  assert.equal(worker.terminated, 0);
  const closing = paykit.close();
  await arrived();
  const closes = worker.got.flatMap((message) =>
    message.type === "call" && message.name === "close" ? [message.wallet] : [],
  );
  assert.deepEqual(closes, [1, 2]);
  answer(5);
  await closing;
  assert.equal(worker.terminated, 1);
});

test("a wallet whose close fails doesn't keep the worker", async (t) => {
  const { worker, paykit, wallet } = await played(t);
  const closing = paykit.close();
  worker.send({ type: "answer", id: 2, ok: false, error: reentrant });
  await closing;
  assert.equal(worker.terminated, 1);
  assert.deepEqual(await refusal(wallet.receive()), closed);
});

test("close resolves for a worker that ends meanwhile, or ended before", async (t) => {
  const { worker, paykit } = await played(t);
  const closing = paykit.close();
  assert(await isOpen(closing));
  worker.send({ type: "ended" });
  await closing;
  const other = await played(t);
  other.paykit.terminate();
  await other.paykit.close();
  assert.deepEqual([worker.terminated, other.worker.terminated], [1, 1]);
});

test("terminate ends at once a call that never settles", async (t) => {
  const { worker, paykit, wallet } = await withWallet(t, { receive: () => new Promise(() => {}) });
  const [receiving, closing] = [wallet.receive(), paykit.close()];
  assert(await isOpen(receiving));
  assert(await isOpen(closing));
  paykit.terminate();
  assert.equal(worker.terminated, 1);
  assert.deepEqual(await refusal(receiving), workerEnded);
  await closing;
  paykit.terminate();
  assert.equal(worker.terminated, 1);
  assert.deepEqual(await refusal(wallet.receive()), closed);
});
