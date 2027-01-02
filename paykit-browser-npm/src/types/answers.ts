/**
 * What the wallet gives a page. Each type is the plain value that a promise resolves or rejects with,
 * or a part of it, and can be copied by `postMessage`.
 *
 * - Every member is always there, and is `null` where there is nothing to say.
 * - A value that comes in several cases names its case in `kind`. A case this version doesn't know is
 *   `Other`, where a type has it.
 * - A Pubky ID is its z-base-32 text. Any other ID, hash, key or byte string is base64url without
 *   padding, and an amount is decimal text.
 */
export type * from "./enrollment.js";
export type * from "./errors.js";
export type * from "./events.js";
export type * from "./feed.js";
export type * from "./notices.js";
export type * from "./payee.js";
export type * from "./payments.js";
export type * from "./peers.js";
export type * from "./requests.js";
export type * from "./values.js";
