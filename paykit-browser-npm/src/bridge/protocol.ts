import { paykitCalls, walletCalls, type PaykitCalls, type WalletCalls } from "../calls.js";
import { isPaykitError, isPlainObject } from "../errors.js";
import type { WalletError } from "../types/errors.js";
import type { HomeserverErrorCode, MethodErrorCode } from "../types/host.js";

/*
 * What the page and its worker tell each other. The page sends one `Hello` to the worker, with a port.
 * Everything else goes over that port, so it never mixes with the host's own messages to its worker.
 *
 * Each side reads what it gets with a reader below. One gives `null` for a message of another form. On
 * the port that ends the connection, as nobody can tell then what became of the calls.
 */

/** The host's functions that stay on the page, by where the host gives them. */
export const callbacks = {
  homeserver: ["get"],
  paymentMethod: ["pay", "payment", "verify", "paidBy"],
  followFeed: ["onRead"],
} as const;

/** The name of a function that stays on the page. */
export type CallbackName = (typeof callbacks)[keyof typeof callbacks][number];

/**
 * The codes of a failed callback that cross. Any other error crosses without one. `InvalidSelection`
 * isn't here: it is for `selectEndpoints`, which runs in the worker, and of `pay` it could read as not
 * paid.
 */
export const callbackCodes = [
  "Refused",
  "Timeout",
  "TooLarge",
  "NotSubmitted",
] as const satisfies readonly (HomeserverErrorCode | MethodErrorCode)[];

/** A code of a failed callback that crosses. */
export type CallbackCode = (typeof callbackCodes)[number];

/** The functions that answer with a wallet. */
type OpeningCall = {
  [Name in keyof PaykitCalls]: Awaited<ReturnType<PaykitCalls[Name]>> extends WalletCalls
    ? Name
    : never;
}[keyof PaykitCalls];

const openingCalls: Readonly<Record<OpeningCall, true>> = {
  completeEnrollment: true,
  openWallet: true,
};

/** Whether the function `name` answers with a wallet, which stays in the worker. */
export function opensWallet(name: keyof PaykitCalls): boolean {
  return Object.hasOwn(openingCalls, name);
}

/**
 * The page's first message, and the only one to the worker itself. Like `Failed`, it keeps its form in
 * every version, so that two versions that meet can say so.
 */
export interface Hello {
  readonly type: "paykit:hello";
  readonly version: string;
  /** The worker's end of the connection. */
  readonly port: MessagePort;
}

/** The worker runs the calls from now on. */
export interface Ready {
  readonly type: "ready";
  readonly version: string;
}

/** Why a worker can't start: its files are of another version, or its WebAssembly module didn't load. */
export type StartFailure = "version_mismatch" | "module_unavailable";

/** The worker can't start, and ended. */
export interface Failed {
  readonly type: "failed";
  readonly code: StartFailure;
}

interface AnyCall {
  readonly type: "call";
  /** Counted from 1, and higher than that of every call before it. */
  readonly id: number;
  /**
   * An entry for each argument in the table of calls. What can't cross is left out: the functions of a
   * `host`, `onRead`, and a `signal`, which an `Abort` stands for.
   */
  readonly args: readonly unknown[];
  /** The functions left out of `args` that the host gave. */
  readonly callbacks: readonly CallbackName[];
}

/** A call of a function that needs no wallet. */
export interface PaykitCall extends AnyCall {
  readonly wallet: null;
  readonly name: keyof PaykitCalls;
}

/** A call of an open wallet. */
export interface WalletCall extends AnyCall {
  /** The `id` of the call that opened the wallet. */
  readonly wallet: number;
  readonly name: keyof WalletCalls;
}

/** The page makes a call. */
export type Call = PaykitCall | WalletCall;

/** The `signal` of the `followFeed` with the ID `call` was aborted. That call may have ended already. */
export interface Abort {
  readonly type: "abort";
  readonly call: number;
}

/** What a call came to. Of one that opened a wallet, `value` is `undefined`. */
export type Outcome =
  | { readonly ok: true; readonly value: unknown }
  | { readonly ok: false; readonly error: WalletError };

/** The answer to the call `id`, which has only one. */
export type Answer = { readonly type: "answer"; readonly id: number } & Outcome;

/** The wallet calls the host's function `name`. */
export interface Callback {
  readonly type: "callback";
  readonly id: number;
  /** The `id` of the call that the function was given to. */
  readonly call: number;
  readonly name: CallbackName;
  readonly args: readonly unknown[];
}

/**
 * The answer to the callback `id`, which has only one: what the host's function gave, where `null` and
 * `undefined` differ, or that it failed.
 */
export type CallbackAnswer = { readonly type: "callbackAnswer"; readonly id: number } & (
  | { readonly ok: true; readonly value: unknown }
  | { readonly ok: false; readonly code: CallbackCode | null }
);

/** The worker ended. What became of the calls without an answer isn't known. */
export interface Ended {
  readonly type: "ended";
}

/** What the page sends over the port. */
export type FromPage = Call | Abort | CallbackAnswer;

/** What the worker sends over the port. */
export type FromWorker = Ready | Failed | Answer | Callback | Ended;

/** The hello in what came to the worker itself, `null` for a message of the host's own. */
export function readHello(data: unknown): Hello | null {
  if (!isPlainObject(data) || data.type !== "paykit:hello") return null;
  const { type, version, port } = data;
  return typeof version === "string" && port instanceof MessagePort ? { type, version, port } : null;
}

/** What the page sent over the port, `null` for anything malformed. */
export function readFromPage(data: unknown): FromPage | null {
  if (!isPlainObject(data)) return null;
  const { type } = data;
  switch (type) {
    case "call":
      return readCall(data);
    case "abort":
      return isId(data.call) ? { type, call: data.call } : null;
    case "callbackAnswer": {
      const { id, ok, value, code } = data;
      if (!isId(id)) return null;
      // A missing value is no `undefined` of the host.
      if (ok === true && Object.hasOwn(data, "value")) return { type, id, ok, value };
      if (ok === false && (code === null || isOneOf(callbackCodes, code))) {
        return { type, id, ok, code };
      }
      return null;
    }
    default:
      return null;
  }
}

/** What the worker sent over the port, `null` for anything malformed. */
export function readFromWorker(data: unknown): FromWorker | null {
  if (!isPlainObject(data)) return null;
  const { type } = data;
  switch (type) {
    case "ready":
      return typeof data.version === "string" ? { type, version: data.version } : null;
    case "failed": {
      const { code } = data;
      return code === "version_mismatch" || code === "module_unavailable" ? { type, code } : null;
    }
    case "answer": {
      const { id, ok, value, error } = data;
      if (!isId(id)) return null;
      if (ok === true && Object.hasOwn(data, "value")) return { type, id, ok, value };
      if (ok === false && isPaykitError(error)) return { type, id, ok, error };
      return null;
    }
    case "callback": {
      const { id, call, name, args } = data;
      const valid = isId(id) && isId(call) && isCallbackName(name) && isList(args);
      return valid ? { type, id, call, name, args } : null;
    }
    case "ended":
      return { type };
    default:
      return null;
  }
}

function readCall({ id, wallet, name, args, callbacks }: Record<string, unknown>): Call | null {
  if (!isId(id) || !isList(args) || !isList(callbacks) || !callbacks.every(isCallbackName)) {
    return null;
  }
  const call = { type: "call", id, args, callbacks } as const;
  if (wallet === null && isNameIn(paykitCalls, name)) {
    return args.length === paykitCalls[name].length ? { ...call, wallet, name } : null;
  }
  if (isId(wallet) && isNameIn(walletCalls, name)) {
    return args.length === walletCalls[name].length ? { ...call, wallet, name } : null;
  }
  return null;
}

function isId(value: unknown): value is number {
  return Number.isSafeInteger(value);
}

function isList(value: unknown): value is readonly unknown[] {
  return Array.isArray(value);
}

/** Only the table's own names: every object also has a `constructor`. */
function isNameIn<Table extends object>(table: Table, name: unknown): name is keyof Table {
  return typeof name === "string" && Object.hasOwn(table, name);
}

function isOneOf<Name>(names: readonly Name[], name: unknown): name is Name {
  return (names as readonly unknown[]).includes(name);
}

function isCallbackName(name: unknown): name is CallbackName {
  return Object.values(callbacks).some((names) => isOneOf<CallbackName>(names, name));
}
