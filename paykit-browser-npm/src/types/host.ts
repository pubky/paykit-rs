import type { Amount } from "./values.js";

/*
 * What the host gives a wallet: its store, its reads of Homeservers and its payment method.
 *
 * Of an error that a callback throws, only the `code` is read, and nothing else of it is passed on or
 * shown. `undefined` is never read as `null`. A callback must not wait for a call of the wallet before
 * it answers, as the wallet waits for the callback. Only `pay` and the `onRead` of `followFeed` may.
 */

/** The store that an enrollment and its wallet are kept in. */
export interface StoreHost {
  /**
   * The store's name: 1 to 64 ASCII letters, digits, `-` or `_`. The browser keeps it readable, so it
   * must never contain the identity, the App ID or anything derived from them.
   */
  readonly storeName: string;
  /**
   * `"origin"` for a key that the browser keeps for the origin, or your own key. The store opens only
   * with the choice it was made with.
   */
  readonly wrappingKey: "origin" | CryptoKey;
}

/** What an open wallet runs on. */
export interface WalletHost extends StoreHost {
  /** The reads of Homeservers. */
  readonly homeserver: WalletHomeserver;
  /** The payment method, without its `PaymentRules`. */
  readonly paymentMethod: PaymentMethod;
  /** The ports other than 443 that a Dispatch may use. */
  readonly extraPorts?: readonly number[] | null;
}

/**
 * The `code` of an error of `get`: `Refused` for an HTTP 403 and only that, `Timeout`, or `TooLarge`.
 * Any other error says that the Homeserver can't be read now.
 */
export type HomeserverErrorCode = "Refused" | "Timeout" | "TooLarge";

/**
 * The reader of public Homeserver files. `pubkyHomeserver` of the package's `homeserver` entry makes one
 * on `@synonymdev/pubky`.
 */
export interface WalletHomeserver {
  /**
   * Read the file `path` of `identity`, a Pubky ID. Answer its bytes, or `null` only for a file that is
   * confirmed absent: anything else you can't read is an error, with a `HomeserverErrorCode` if one
   * fits.
   *
   * End the request after `limitMs`, and throw `Timeout` then. The wallet waits no longer. A file has
   * at most 524,288 bytes, and the Homeserver's owner decides what it sends: stop a download past
   * that, and throw `TooLarge`.
   */
  get(
    identity: string,
    path: string,
    limitMs: number,
  ): Uint8Array | null | Promise<Uint8Array | null>;
}

/**
 * What a payment method declares. Times are in milliseconds.
 *
 * The wallet decides by it whether a payment can be made again, so never declare more than the method
 * does.
 */
export interface MethodDeclaration {
  /** Whether a repeat under the same attempt ID returns the payment made, and never makes another. */
  readonly idempotent: boolean;
  /** How long the method remembers an attempt ID. Left out or `null` for good. */
  readonly idempotencyRetentionMs?: number | null;
  /**
   * Whether `payment` can look up what became of a payment. Without that, the wallet previews and pays
   * nothing, and rejects with the `kind` `PaymentMethodWithoutLookup`.
   */
  readonly history: boolean;
  /** How long the history keeps a payment. Left out or `null` for good. */
  readonly historyRetentionMs?: number | null;
  /**
   * Whether the history lives with the account and not only on this device, so that a restored device
   * sees every payment made after its backup.
   */
  readonly historySurvivesRestore: boolean;
  /**
   * The longest a payment takes to complete or fail: a day for an ordinary Lightning payment. Never less
   * than that: it keeps the user's other apps from paying the same while the payment may still run.
   */
  readonly longestCompletionMs: number;
  /**
   * How far the time that `verify` answers may lie before the request was made, for a payment made
   * after it. Cover the precision of that time, at least 1,000 for whole seconds, and the skew of the
   * clock it comes from. For the timestamp of a Bitcoin block, two hours is a careful choice.
   */
  readonly paymentTimeToleranceMs: number;
}

/** A Payment Endpoint Identifier that the method pays, and what the method can do there. */
export interface EndpointSupport {
  /** The Payment Endpoint Identifier. Name each once. */
  readonly identifier: string;
  /**
   * How many fraction digits an amount may have there, at most 18: 8 for satoshis, 11 for
   * millisatoshis. Left out or `null`, no request is paid there, and no payment of one is credited. The
   * payer's and the payee's methods must name the same for an identifier: otherwise a payment that was
   * made may not be credited.
   */
  readonly fractionDigits?: number | null;
  /**
   * Whether the method can tell who paid there, which `paidBy` then answers. Where it can't, the
   * wallet credits no payment without a request. Say `true` only if the payment itself shows it, such as
   * by a signature that ties it to the payer's identity: never for Bitcoin.
   */
  readonly statesPayer: boolean;
}

/**
 * What a payment is for: a one-time request, a Billing Period of a recurring one, or no request.
 */
export type PaidFor = "Request" | "BillingPeriod" | "Unrequested";

/** A payment to make. Keep it out of logs. */
export interface MethodPayment {
  /** The payer's Pubky ID, which is the user's own. */
  readonly payer: string;
  /** The payee's Pubky ID. */
  readonly payee: string;
  /** The Payment Endpoint Identifier to pay. */
  readonly identifier: string;
  /** The Payment Endpoint Payload, such as an address. Keep it out of logs. */
  readonly payload: string;
  /** The amount to pay. */
  readonly amount: Amount;
  /** The idempotency key. Store it before you submit, and look the payment up by it. */
  readonly attemptId: string;
  /** The request's Payment Reference, to copy into the payment where that is possible. */
  readonly paymentReference: string | null;
  /** Whether the user started this attempt, also on a later call for it. */
  readonly userStarted: boolean;
  /** The key of the Allowance it is made under. It grants nothing. */
  readonly allowanceRecordKey: string | null;
}

/** What a payment came to, as the method reports it. */
export type MethodOutcome =
  /** It is made. */
  | {
      readonly status: "Paid";
      /**
       * The method's proof, as the text of a JSON object. It is decoded before it is signed, so a number
       * can lose its spelling, and a large one its value. Write any number that must survive exactly as
       * a string, such as `{"fee":"1.50"}`.
       *
       * Keep it well under 16 KiB and 100 levels of nesting. The payee may never get a larger one.
       */
      readonly proofJson: string;
      /** When it was paid, in Unix milliseconds. Left out or `null` if the method can't say. */
      readonly paidAtMs?: number | null;
    }
  /** No money moved, and none will. */
  | { readonly status: "Failed" }
  /** Nothing yet: it is under way, or the method can't tell. */
  | { readonly status: "Pending" };

/** A proof of a payment, for the payee's method to check. Keep it out of logs. */
export interface MethodProof {
  /**
   * The Pubky ID of who sent the proof. Check the proof against this and `payee`, never against an
   * identity that the proof itself states.
   */
  readonly payer: string;
  /** The payee's Pubky ID, which is the user's own. */
  readonly payee: string;
  /** The Payment Endpoint Identifier that was paid. */
  readonly identifier: string;
  /**
   * The payload the payment must have been made to. `null` if the wallet knows none: then your own
   * record of what this app offered decides.
   *
   * - Where the proof itself doesn't show who paid, as for Bitcoin, it isn't enough that the payment
   *   went to one of the user's own endpoints: anyone can name an address that someone else paid. Your
   *   record must show that this app gave `payer` that address, that invoice, or the LNURL that the
   *   invoice was issued for, in a Private Payment List. A public one never counts
   *   ([on-chain](https://github.com/pubky/paykit-rs/blob/master/specs/bitcoin-payment-proofs.md#the-payees-checks-on-chain),
   *   [Lightning](https://github.com/pubky/paykit-rs/blob/master/specs/bitcoin-payment-proofs.md#the-payees-checks-over-lightning)).
   * - Where the proof shows it, as the signature of a USDT proof does, the payment must have gone to an
   *   address that this app offered for `identifier`, a public or an earlier one included
   *   ([document](https://github.com/pubky/paykit-rs/blob/master/specs/usdt-payment-proofs.md#the-payees-checks)).
   *
   * Answer `null` for any other payment, and throw if you can't read your record now.
   */
  readonly payload: string | null;
  /**
   * The amount expected. The method may accept a payment of more, except for a payment without a request:
   * there it is what the payer says they paid, so check that the payment is of exactly that.
   */
  readonly amount: Amount;
  /** What the payment is for. */
  readonly paidFor: PaidFor;
  /** The attempt that the proof reports. */
  readonly attemptId: string;
  /** The payer's proof, as the text of a JSON object. Anything may be in it. Keep it out of logs. */
  readonly proofJson: string;
}

/**
 * The `code` of an error of a payment method. Every other error says that the outcome isn't known.
 *
 * - `NotSubmitted`: nothing was submitted, and nothing will be. Throw it only if you know that: the
 *   payment can then be made again;
 * - `InvalidSelection`, of `selectEndpoints` only: the candidates can't be chosen from.
 */
export type MethodErrorCode = "NotSubmitted" | "InvalidSelection";

/**
 * The host's payment method: what it declares, and the functions that may take their time. Those that
 * answer at once are `PaymentRules`.
 *
 * The wallet waits 30 seconds for `pay` and 10 for the others, and never cancels one. Limit your
 * requests, and never only the wait for them.
 */
export interface PaymentMethod {
  /** What the method guarantees. Read once, when the wallet is opened. */
  readonly declaration: MethodDeclaration;
  /** The endpoints it pays. Read once, when the wallet is opened. */
  readonly endpoints: readonly EndpointSupport[];
  /**
   * Make `payment`, under its `attemptId` as the idempotency key. It may go on after the wallet stopped
   * waiting, and its answer is recorded when it comes. The wallet may call it again with the same ID, also
   * after the page was loaded again: never make a second payment then.
   *
   * Limit the fee yourself, most of all where `userStarted` is `false`. The wallet checks none.
   *
   * Throw `NotSubmitted` only if nothing was and nothing will be submitted. Every other error, and an
   * answer of another form, leaves the payment open, as it may be made.
   */
  pay(payment: MethodPayment): MethodOutcome | Promise<MethodOutcome>;
  /**
   * What became of the payment `attemptId`. It starts none.
   *
   * **Answer `null` only if `pay` was never called with this ID, also before the page was last loaded:
   * the wallet then makes the payment again.** Answer `Pending` for one that isn't settled. If you can't
   * tell, throw.
   */
  payment(attemptId: string): MethodOutcome | null | Promise<MethodOutcome | null>;
  /**
   * Check `proof` against the payment itself, and that the payment went where `MethodProof.payload`
   * says. Answer when it was made, in Unix milliseconds, or `null` if it can't be verified. That time
   * decides whether it is credited, so never make one up.
   */
  verify(proof: MethodProof): number | null | Promise<number | null>;
  /**
   * Whether `sender`, a Pubky ID, made the payment that `proof` shows. Needed if an endpoint has
   * `statesPayer`, and only called for one. After `false` the proof can be dropped for good, so throw
   * if you can't tell now.
   */
  paidBy?(proof: MethodProof, sender: string): boolean | Promise<boolean>;
}

/**
 * Where an endpoint comes from: the request, the details of its Billing Period, a Private Payment List
 * of the payee, or the payee's public endpoints.
 */
export type EndpointSource = "Request" | "PeriodDetails" | "PrivatePaymentList" | "Public";

/** An endpoint that a payment may take. */
export interface EndpointCandidate {
  /** Its ID in this call. */
  readonly id: number;
  /** The Payment Endpoint Identifier. */
  readonly identifier: string;
  /** The Payment Endpoint Payload, which only the method can read. Keep it out of logs. */
  readonly payload: string;
  /** Where it comes from. */
  readonly source: EndpointSource;
  /** What the payment is for. */
  readonly paidFor: PaidFor;
}

/** The candidates a method chose, by their `id`. One it doesn't pay is in neither list. */
export interface SelectedEndpoints {
  /** Those it pays, the best first, each once. */
  readonly payable: readonly number[];
  /**
   * Those it can't judge now but may pay in a moment, each once and none of them in `payable`. Never
   * put one here that the method doesn't pay: the payee is then not asked for another.
   */
  readonly undecided: readonly number[];
}

/**
 * The part of a payment method that answers at once, with no request and never with a promise. It runs
 * in the worker of the wallet, which waits for nothing meanwhile.
 */
export interface PaymentRules {
  /**
   * Choose the endpoints to pay. `requestedAmount` is what the payee asked for, in its own asset, or
   * `null` if there is none. It isn't what an endpoint gets, so don't leave one out because its asset is
   * another one: `transfer` is asked about the amount of each.
   *
   * Leave out one that can't be paid any more, such as an invoice that expired or that another payment
   * already paid, and one whose payment the payee can't credit. For Bitcoin that is a `Public` one for a
   * `Request` or a `BillingPeriod`.
   *
   * It has no effect, as it may be called again for the same payment. An error pays none of them.
   */
  selectEndpoints(
    candidates: readonly EndpointCandidate[],
    requestedAmount: Amount | null,
  ): SelectedEndpoints;
  /**
   * What the method would send if it paid `amount` to `payload`, without its fee, or `null` if it can't
   * say: a payload that fixes an amount sends that one.
   */
  transfer(identifier: string, payload: string, amount: Amount): Amount | null;
  /**
   * The settlement that a proof names, as the base64url of 1 to 1,024 bytes, or `null` for a proof that
   * names none. If your ID is longer, give its hash. `proofJson` is the payer's text. Throw if you can't
   * say now.
   *
   * It keeps one payment from being credited twice. So **every app of the payee, in every version, must
   * give the same ID for every proof of one settlement**, from these two arguments alone. For Bitcoin and
   * USDT, give exactly the bytes that their documents define:
   *
   * - on-chain Bitcoin: the byte `01` and then the output script, never the transaction ID
   *   ([document](https://github.com/pubky/paykit-rs/blob/master/specs/bitcoin-payment-proofs.md#the-settlement-id));
   * - Lightning: the 32 bytes of the payment hash
   *   ([document](https://github.com/pubky/paykit-rs/blob/master/specs/bitcoin-payment-proofs.md#the-proof-and-the-settlement-id));
   * - USDT: the ASCII text `42161:<transaction_hash>:<receipt_log_index>`, both as in the proof
   *   ([document](https://github.com/pubky/paykit-rs/blob/master/specs/usdt-payment-proofs.md#the-settlement-id)).
   *
   * The host guide has the whole rule, under
   * [Crediting a payment exactly once](https://github.com/pubky/paykit-rs/blob/master/docs/paykit-host-guide.md#crediting-a-payment-exactly-once).
   */
  settlementId(identifier: string, proofJson: string): string | null;
}
