import type { PaykitCalls, WalletCalls } from "../calls.js";
import { isPaykitError, isPlainObject, walletError } from "../errors.js";
import type { PaymentRules } from "../types/host.js";
import { VERSION } from "../version.js";
import {
  callbacks,
  opensWallet,
  readFromPage,
  readHello,
  type Call,
  type CallbackName,
  type FromWorker,
  type Hello,
  type Outcome,
  type PaykitCall,
  type WalletCall,
} from "./protocol.js";

/** What the worker uses of its global, which the DOM's types don't have. */
export interface WorkerScope {
  addEventListener(type: "message", listener: (event: MessageEvent<unknown>) => void): void;
  addEventListener(type: "error", listener: () => void): void;
  addEventListener(
    type: "unhandledrejection",
    listener: (event: { readonly reason: unknown }) => void,
  ): void;
  close(): void;
}

type Exported<Calls> = {
  readonly [Name in keyof Calls]: (...args: unknown[]) => Promise<unknown>;
};

/** The functions that the WebAssembly module exports. */
export type Engine = Exported<PaykitCalls>;

/** A wallet of the module. */
export type EngineWallet = Exported<WalletCalls>;

/** The host's functions that the module calls without a wait, as far as the host gave them. */
type Rules = Partial<Record<keyof PaymentRules, (...args: never[]) => unknown>>;

/**
 * Wait for the page's hello, and then run its calls on the module that `load` gives. It listens before
 * it returns: a worker gets the messages that wait for it once its script has run, and the hello comes
 * only once.
 */
export function serve(
  scope: WorkerScope,
  load: () => Promise<Engine>,
  hostRules: PaymentRules,
): void {
  const rules = boundRules(hostRules);
  const greeted = new Promise<Hello>((resolve) => {
    scope.addEventListener("message", ({ data }) => {
      const hello = readHello(data);
      if (hello) resolve(hello);
    });
  });
  const loaded = load().catch(() => null);
  void greeted.then(async ({ version, port }) => {
    const engine = version === VERSION ? await loaded : null;
    if (engine) {
      connect(scope, port, engine, rules);
      return;
    }
    const code = version === VERSION ? "module_unavailable" : "version_mismatch";
    port.postMessage({ type: "failed", code } satisfies FromWorker);
    scope.close();
  });
}

/** Run the calls that come over `port`. */
function connect(scope: WorkerScope, port: MessagePort, engine: Engine, rules: Rules): void {
  /** Each open wallet, by the ID of the call that opened it. One that nothing holds closes. */
  const wallets = new Map<number, EngineWallet>();
  /** What stops each `followFeed` that runs, by the ID of its call. */
  const loops = new Map<number, AbortController>();
  /** The callbacks without an answer. One may answer long after the wallet stopped waiting. */
  const asked = new Map<number, { resolve: (value: unknown) => void; reject: (error: Error) => void }>();
  let lastCall = 0;
  let lastAsked = 0;
  let ended = false;

  /**
   * End the worker. After a trap the module's state can't be trusted, though it would still answer. So
   * nothing is sent after this, and every open call stays without an answer: it may have had effect.
   */
  const end = (): void => {
    if (ended) return;
    ended = true;
    port.postMessage({ type: "ended" } satisfies FromWorker);
    scope.close();
  };

  const post = (message: FromWorker): void => {
    if (ended) return;
    try {
      port.postMessage(message);
    } catch {
      // The page would wait for it forever. The error's text quotes what couldn't be copied.
      end();
    }
  };

  /** The functions among `names` that the page has, for the module to call. */
  const proxies = (call: Call, names: readonly CallbackName[]) => {
    const given = names.filter((name) => call.callbacks.includes(name));
    const ask = (name: CallbackName, args: unknown[]): Promise<unknown> =>
      new Promise((resolve, reject) => {
        lastAsked += 1;
        asked.set(lastAsked, { resolve, reject });
        post({ type: "callback", id: lastAsked, call: call.id, name, args });
      });
    return Object.fromEntries(
      given.map((name) => [name, (...args: unknown[]) => ask(name, args)]),
    );
  };

  /**
   * The `host` of a call, with its functions again. What the host left out stays out, and what is no
   * object stays as it is: the module names what is wrong.
   */
  const hostOf = (call: PaykitCall): unknown => {
    const [host] = call.args;
    if (!isPlainObject(host)) return host;
    const { homeserver, paymentMethod } = host;
    return {
      ...host,
      homeserver: isPlainObject(homeserver)
        ? { ...homeserver, ...proxies(call, callbacks.homeserver) }
        : homeserver,
      paymentMethod: isPlainObject(paymentMethod)
        ? { ...paymentMethod, ...rules, ...proxies(call, callbacks.paymentMethod) }
        : paymentMethod,
    };
  };

  const callPaykit = async (call: PaykitCall): Promise<Outcome> => {
    const value = await engine[call.name](hostOf(call), ...call.args.slice(1));
    if (!opensWallet(call.name)) return { ok: true, value };
    wallets.set(call.id, value as EngineWallet);
    return { ok: true, value: undefined };
  };

  const followFeed = async (wallet: EngineWallet, call: WalletCall): Promise<Outcome> => {
    const loop = new AbortController();
    loops.set(call.id, loop);
    try {
      const { onRead = call.args[0] } = proxies(call, callbacks.followFeed);
      // The page sends a signal only if it is none, and the module then refuses it.
      const signal = call.args[1] ?? loop.signal;
      return { ok: true, value: await wallet.followFeed(onRead, signal) };
    } finally {
      loops.delete(call.id);
    }
  };

  const callWallet = async (call: WalletCall): Promise<Outcome> => {
    const wallet = wallets.get(call.wallet);
    if (!wallet) {
      // The page made the call before it knew that the wallet had closed. The module answers the same.
      return call.name === "close"
        ? { ok: true, value: undefined }
        : { ok: false, error: walletError("Closed", null, "the wallet is closed") };
    }
    if (call.name === "followFeed") return followFeed(wallet, call);
    const value = await wallet[call.name](...call.args);
    if (call.name === "close") wallets.delete(call.wallet);
    return { ok: true, value };
  };

  /** Make `call` before this returns, so that calls are made in their order, and answer it later. */
  const answer = async (call: Call): Promise<void> => {
    const { id } = call;
    try {
      const outcome = await (call.wallet === null ? callPaykit(call) : callWallet(call));
      post({ type: "answer", id, ...outcome });
    } catch (error) {
      // The module rejects with nothing but its plain error. Anything else is a trap.
      if (isPaykitError(error)) post({ type: "answer", id, ok: false, error });
      else end();
    }
  };

  const take = (data: unknown): void => {
    const message = readFromPage(data);
    switch (message?.type) {
      case "call":
        // No call is made twice, whatever the page sends.
        if (message.id <= lastCall) return end();
        lastCall = message.id;
        void answer(message);
        return;
      case "abort":
        // The loop may have ended while this was on its way.
        loops.get(message.call)?.abort();
        return;
      case "callbackAnswer": {
        const callback = asked.get(message.id);
        if (!callback) return end();
        asked.delete(message.id);
        if (message.ok) callback.resolve(message.value);
        else callback.reject(failedCallback(message.code));
        return;
      }
      default:
        end();
    }
  };

  // A trap in a task of the module rejects no call, and shows only here.
  scope.addEventListener("error", end);
  scope.addEventListener("unhandledrejection", ({ reason }) => {
    if (reason instanceof WebAssembly.RuntimeError) end();
  });
  port.addEventListener("messageerror", end);
  port.addEventListener("message", ({ data }: MessageEvent<unknown>) => {
    if (!ended) take(data);
  });
  post({ type: "ready", version: VERSION });
  port.start();
}

/** The error that the module gets for a callback that failed. It reads only the `code`. */
function failedCallback(code: string | null): Error {
  return Object.assign(new Error("the host's callback failed"), { code });
}

/** The functions of `rules`, called on it. One that is missing stays out: the module names it. */
function boundRules(rules: PaymentRules): Rules {
  const names = ["selectEndpoints", "transfer", "settlementId"] as const;
  const given = names.filter((name) => typeof rules[name] === "function");
  return Object.fromEntries(given.map((name) => [name, rules[name].bind(rules)]));
}
