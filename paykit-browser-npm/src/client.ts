import {
  callbackCodes,
  callbacks,
  opensWallet,
  readFromWorker,
  type Answer,
  type Callback,
  type CallbackCode,
  type CallbackName,
  type FromPage,
  type Hello,
  type StartFailure,
} from "./bridge/protocol.js";
import { paykitCalls, walletCalls, type PaykitCalls, type WalletCalls } from "./calls.js";
import { walletError } from "./errors.js";
import type { WalletError } from "./types/errors.js";
import type { MethodDeclaration, PaymentMethod, WalletHost } from "./types/host.js";
import { VERSION } from "./version.js";

/**
 * The worker that runs the wallets, as the page sees it.
 *
 * Every call returns a promise and none throws. Each promise rejects with a plain `WalletError`, which
 * `isPaykitError` tells from other errors. An argument that can't be copied to the worker is an
 * `InvalidInput` that names it, and the call wasn't made. Close each wallet you no longer need: one that
 * nothing refers to stays open in the worker.
 *
 * # When the worker ends
 *
 * The worker ends by an error in it, or by `close` or `terminate`. It never starts again by itself, and
 * no call is made again. After an error:
 *
 * - each call under way rejects with the `kind` `OutcomeUnknown` and the code `worker_ended`, also one
 *   that only reads. **It may have had its effect**, whatever its docs say of other errors;
 * - each later call rejects with the `kind` `Closed` and the code `client_closed`, and wasn't made;
 * - a function of the host that still runs goes on, such as `pay`. Nothing takes its answer any more, so
 *   the payment method must know it when it is asked later.
 *
 * Then connect a new worker. Repeat an enrollment's call with the same `reference`. Otherwise open the
 * wallet again, call `receive` until a report has no `more`, then `resumePayments`. The docs of
 * `payRequest` and of `sendRequest` say what to do about those two.
 *
 * **A browser can also end a worker without telling the page**, such as for want of memory. A promise
 * then stays open. `terminate` is the way out, also for a call that never ends for another reason.
 */
export interface Paykit extends PaykitCalls {
  /**
   * Close each open wallet, wait until no call is under way, and end the worker. Every call after this
   * rejects with the code `client_closed`. From inside a function of the host it rejects with the `kind`
   * `Reentrant`, as any call does there, and closes nothing.
   */
  close(): Promise<void>;
  /**
   * End the worker now, which ends the calls under way as an error in the worker does. Prefer `close`:
   * this one leaves open what became of them.
   */
  terminate(): void;
}

/**
 * Why `connectPaykit` failed: the worker's script didn't load or ended, its files are of another version
 * than the page's, or its WebAssembly module didn't load.
 */
export type ConnectErrorCode = StartFailure | "worker_unavailable";

/** The largest file that the wallet takes of a Homeserver, in bytes. */
const maxFileBytes = 524_288;

const startFailures: Readonly<Record<ConnectErrorCode, string>> = {
  worker_unavailable: "the worker didn't start",
  module_unavailable: "the WebAssembly module didn't load",
  version_mismatch: "the worker is of another version than the page",
};

type HostFunction = (...args: unknown[]) => unknown;
type HostFunctions = Partial<Record<CallbackName, HostFunction>>;

/** What a function of the host came to. */
type HostOutcome =
  | { readonly ok: true; readonly value: unknown }
  | { readonly ok: false; readonly code: CallbackCode | null };

interface Deferred {
  readonly promise: Promise<unknown>;
  readonly resolve: (value: unknown) => void;
  readonly reject: (error: WalletError) => void;
}

/** A call under way. */
interface Pending extends Deferred {
  /** The `id` of the call that opened its wallet, `null` for a function that needs none. */
  readonly wallet: number | null;
  readonly name: CallName;
  /** Stop listening to its signal. */
  readonly unlisten: () => void;
}

type CallName = keyof PaykitCalls | keyof WalletCalls;

/**
 * Connect to `worker`, whose script calls `servePaykit`. Give each worker here only once, right after
 * you made it: from then on it is the package's, which ends it.
 *
 * Resolves once the worker can run calls. Rejects with the `kind` `NotSent` and a `ConnectErrorCode` if
 * it can't. The worker has ended then, and no call was made. The promise stays open while the script
 * neither fails nor calls `servePaykit`.
 */
export function connectPaykit(worker: Worker): Promise<Paykit> {
  const { port1: port, port2 } = new MessageChannel();
  const start = deferred();
  const pending = new Map<number, Pending>();
  /** What the host gave each call that runs, and each open wallet, by the ID of the call. */
  const functions = new Map<number, HostFunctions>();
  /** The open wallets, each by the ID of the call that opened it. */
  const wallets = new Set<number>();
  let lastCall = 0;
  /** Whether a function of the host that the wallet waits for runs now, and hasn't returned. */
  let inCallback = false;
  let closing: Promise<void> | undefined;
  let ended = false;

  const end = (failure: ConnectErrorCode = "worker_unavailable"): void => {
    if (ended) return;
    ended = true;
    worker.terminate();
    port.close();
    // Nothing takes this once the worker was ready.
    start.reject(walletError("NotSent", failure, startFailures[failure]));
    for (const { name, unlisten, reject } of pending.values()) {
      unlisten();
      const text = "the worker ended during the call";
      reject(errorOf(name, walletError("OutcomeUnknown", "worker_ended", text)));
    }
    pending.clear();
    functions.clear();
    wallets.clear();
  };

  const post = (message: FromPage): void => {
    if (!ended) port.postMessage(message);
  };

  /** Post a call, whose `args` are copies already: so this neither fails nor runs the host's code. */
  const send = (
    wallet: number | null,
    name: CallName,
    args: readonly unknown[],
    given: HostFunctions = {},
    signal?: unknown,
  ): Promise<unknown> => {
    lastCall += 1;
    const id = lastCall;
    const abort = () => post({ type: "abort", call: id });
    const listened = signal instanceof AbortSignal ? signal : null;
    const unlisten = () => listened?.removeEventListener("abort", abort);
    const call = { ...deferred(), wallet, name, unlisten };
    pending.set(id, call);
    functions.set(id, given);
    const callbacks = Object.keys(given) as CallbackName[];
    post({ type: "call", id, wallet, name, args, callbacks } as FromPage);
    if (listened?.aborted) abort();
    else listened?.addEventListener("abort", abort);
    return call.promise;
  };

  /** Make the host's call, before this returns, so that calls are made in their order. */
  const call = (
    wallet: number | null,
    name: CallName,
    names: readonly string[],
    args: readonly unknown[],
  ): Promise<unknown> => {
    const given: HostFunctions = {};
    const copies: unknown[] = [];
    let refused: WalletError | undefined;
    for (const [index, field] of names.entries()) {
      try {
        // Posting could fail for it, or run a getter of the host that makes another call first.
        copies.push(structuredClone(withoutFunctions(field, args[index], given)));
      } catch {
        // The error's own text quotes what couldn't be copied.
        const text = "an argument can't be copied to the worker";
        refused = { ...walletError("InvalidInput", null, text), field };
        break;
      }
    }
    if (inCallback) refused = reentrant();
    if (ended || closing) refused = walletError("Closed", "client_closed", "the client is closed");
    if (refused) return rejected(errorOf(name, refused));
    return send(wallet, name, copies, given, name === "followFeed" ? args[1] : undefined);
  };

  const callsOf = (wallet: number | null, table: Readonly<Record<string, readonly string[]>>) =>
    Object.fromEntries(
      Object.entries(table).map(([name, names]) => [
        name,
        (...args: unknown[]) => call(wallet, name as CallName, names, args),
      ]),
    ) as unknown;

  const settle = (answer: Answer): void => {
    const { id } = answer;
    const answered = pending.get(id);
    // An answer to no call, or a second one: nobody can tell what became of the calls.
    if (!answered) return end();
    const { wallet, name, unlisten, resolve, reject } = answered;
    pending.delete(id);
    unlisten();
    const opened = answer.ok && wallet === null && opensWallet(name as keyof PaykitCalls);
    if (opened) wallets.add(id);
    else functions.delete(id);
    if (answer.ok && wallet !== null && name === "close") {
      wallets.delete(wallet);
      functions.delete(wallet);
    }
    if (answer.ok) resolve(opened ? callsOf(id, walletCalls) : answer.value);
    else reject(answer.error);
  };

  /** Run the host's function that `callback` names. It never makes up a `null` or a code. */
  const runHost = async ({ call, name, args }: Callback): Promise<HostOutcome> => {
    const run = functions.get(call)?.[name];
    // Its wallet closed, or the host never gave it.
    if (!run) return { ok: false, code: null };
    try {
      let returned: unknown;
      // The wallet doesn't wait for `onRead`, so that one may call it.
      inCallback = name !== "onRead";
      try {
        returned = run(...args);
      } finally {
        inCallback = false;
      }
      const value = await returned;
      if (name === "get") return file(value);
      return { ok: true, value: name === "onRead" ? value === true : value };
    } catch (error) {
      return { ok: false, code: codeOf(error) };
    }
  };

  const answerCallback = async (callback: Callback): Promise<void> => {
    const { id } = callback;
    const outcome = await runHost(callback);
    try {
      post({ type: "callbackAnswer", id, ...outcome });
    } catch {
      // It can't be copied. The function ran, so this must never read as not submitted.
      post({ type: "callbackAnswer", id, ok: false, code: null });
    }
  };

  const closeAll = async (): Promise<void> => {
    while (wallets.size > 0 || pending.size > 0) {
      for (const wallet of wallets) void send(wallet, "close", []);
      // Once for each. One that is still being opened comes in a later turn.
      wallets.clear();
      await Promise.allSettled(Array.from(pending.values(), ({ promise }) => promise));
    }
    end();
  };

  const paykit: Paykit = {
    ...(callsOf(null, paykitCalls) as PaykitCalls),
    close: () => (inCallback ? rejected(reentrant()) : (closing ??= closeAll())),
    terminate: () => end(),
  };

  const take = (data: unknown): void => {
    const message = readFromWorker(data);
    switch (message?.type) {
      case "ready":
        if (message.version === VERSION) start.resolve(paykit);
        else end("version_mismatch");
        return;
      case "failed":
        return end(message.code);
      case "answer":
        return settle(message);
      case "callback":
        void answerCallback(message);
        return;
      default:
        end();
    }
  };

  worker.addEventListener("error", () => end());
  worker.addEventListener("messageerror", () => end());
  port.addEventListener("messageerror", () => end());
  port.addEventListener("message", ({ data }: MessageEvent<unknown>) => {
    if (!ended) take(data);
  });
  port.start();
  const hello: Hello = { type: "paykit:hello", version: VERSION, port: port2 };
  worker.postMessage(hello, [port2]);
  return start.promise as Promise<Paykit>;
}

function deferred(): Deferred {
  let resolve: Deferred["resolve"] = () => {};
  let reject: Deferred["reject"] = () => {};
  const promise = new Promise<unknown>((resolved, failed) => {
    resolve = resolved;
    reject = failed;
  });
  return { promise, resolve, reject };
}

function rejected(error: WalletError): Promise<never> {
  // eslint-disable-next-line @typescript-eslint/prefer-promise-reject-errors -- As the wallet does.
  return Promise.reject(error);
}

/** `error` as the call `name` gives it: every error of a payment says which apps of the payee failed. */
function errorOf(name: CallName, error: WalletError): WalletError {
  return name === "payRequest" ? Object.assign(error, { publicFailures: [] }) : error;
}

function reentrant(): WalletError {
  return walletError("Reentrant", null, "a wallet call from inside a host callback");
}

/** The argument `name` without what can't cross. The host's functions in it are added to `given`. */
function withoutFunctions(name: string, value: unknown, given: HostFunctions): unknown {
  switch (name) {
    case "host":
      return hostCopy(value, given);
    case "onRead":
      if (typeof value !== "function") return value;
      given.onRead = value as HostFunction;
      return undefined;
    case "signal":
      return value instanceof AbortSignal ? undefined : value;
    default:
      return value;
  }
}

/**
 * The members of `host` that the wallet reads, each read once. A plain copy would leave out those that
 * an object has from its class. What has another form stays as it is: the wallet names what is wrong.
 */
function hostCopy(host: unknown, given: HostFunctions): unknown {
  if (!isObject<WalletHost>(host)) return host;
  const { storeName, wrappingKey, extraPorts, homeserver, paymentMethod } = host;
  return {
    storeName,
    wrappingKey,
    extraPorts,
    homeserver: isObject(homeserver) ? homeserverCopy(homeserver, given) : homeserver,
    paymentMethod: isObject(paymentMethod) ? methodCopy(paymentMethod, given) : paymentMethod,
  };
}

function homeserverCopy(homeserver: object, given: HostFunctions): unknown {
  takeFunctions(homeserver, callbacks.homeserver, given);
  return {};
}

function methodCopy(method: Partial<PaymentMethod>, given: HostFunctions): unknown {
  takeFunctions(method, callbacks.paymentMethod, given);
  const { declaration, endpoints } = method;
  return { declaration: declarationCopy(declaration), endpoints };
}

/** A limit that was left out reads as none, so each that the host declared must be in the copy. */
function declarationCopy(declaration: unknown): unknown {
  if (!isObject<MethodDeclaration>(declaration)) return declaration;
  return {
    idempotent: declaration.idempotent,
    idempotencyRetentionMs: declaration.idempotencyRetentionMs,
    history: declaration.history,
    historyRetentionMs: declaration.historyRetentionMs,
    historySurvivesRestore: declaration.historySurvivesRestore,
    longestCompletionMs: declaration.longestCompletionMs,
    paymentTimeToleranceMs: declaration.paymentTimeToleranceMs,
  } satisfies Record<keyof MethodDeclaration, unknown>;
}

/** Add to `given` the functions of `object` among `names`, each looked up once and called on it. */
function takeFunctions(object: object, names: readonly CallbackName[], given: HostFunctions): void {
  for (const name of names) {
    const value: unknown = Reflect.get(object, name);
    if (typeof value === "function") given[name] = value.bind(object) as HostFunction;
  }
}

/** What `get` answered. Only `null` says that the file is absent. */
function file(value: unknown): HostOutcome {
  if (value === null) return { ok: true, value };
  if (!(value instanceof Uint8Array)) return { ok: false, code: null };
  if (value.byteLength > maxFileBytes) return { ok: false, code: "TooLarge" };
  // To clone a view is to clone its whole buffer, which can hold anything of the host's.
  return { ok: true, value: new Uint8Array(value) };
}

/** The known `code` of what the host threw. Nothing else of it is read. */
function codeOf(error: unknown): CallbackCode | null {
  try {
    const code = isObject<{ code: unknown }>(error) ? error.code : null;
    return callbackCodes.find((known) => known === code) ?? null;
  } catch {
    return null;
  }
}

/** Whether `value` can have members of its own, as a function can too. */
function isObject<Known extends object>(value: unknown): value is Partial<Known> {
  return Object(value) === value;
}
