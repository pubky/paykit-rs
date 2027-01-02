import type { WalletError, WalletErrorKind } from "./types/errors.js";

/** Whether `value` is an object with members and nothing else, as JSON and a structured clone make it. */
export function isPlainObject(value: unknown): value is Record<string, unknown> {
  return (
    typeof value === "object" && value !== null && Object.getPrototypeOf(value) === Object.prototype
  );
}

/** Whether `value` is the plain object that a call of this package rejects with. */
export function isPaykitError(value: unknown): value is WalletError {
  return (
    isPlainObject(value) &&
    typeof value.kind === "string" &&
    (value.code === null || typeof value.code === "string") &&
    typeof value.context === "string"
  );
}

/** An error of this package itself, in the form of the wallet's. `context` is always a fixed text. */
export function walletError(
  kind: WalletErrorKind,
  code: string | null,
  context: string,
): WalletError {
  return {
    kind,
    code,
    context,
    field: null,
    serviceCode: null,
    retryAfterMs: null,
    quotaLimit: null,
    settlementBucket: null,
    settlementWarning: null,
    keptBatch: null,
    refusal: null,
  };
}
