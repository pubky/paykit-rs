/*
 * What the worker uses of the JavaScript that wasm-bindgen writes for paykit-browser-js, so that the
 * package compiles without it. It isn't packed, so no declaration of the package may name it.
 */

/** Load the module, from beside that JavaScript if `module_or_path` is `undefined`. */
export default function init(from: {
  readonly module_or_path: string | URL | undefined;
}): Promise<unknown>;

export function acceptApproval(
  host: unknown,
  reference: unknown,
  identity: unknown,
  claim: unknown,
): Promise<unknown>;
export function beginEnrollment(host: unknown, reference: unknown, scopes: unknown): Promise<unknown>;
export function completeEnrollment(host: unknown, reference: unknown): Promise<unknown>;
export function openWallet(host: unknown, appId: unknown): Promise<unknown>;
export function prepareEnrollment(
  host: unknown,
  reference: unknown,
  authRequest: unknown,
  scopes: unknown,
): Promise<unknown>;
