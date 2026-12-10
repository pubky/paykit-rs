// Guards for the host callbacks in the generated bindings. Every call of
// ubrn's `uniffiTraitInterfaceCall*` wrappers in src/generated/ is rewritten
// by scripts/prepare-bindings.mjs to pass its `makeCall` through
// `guardHostCall` or `guardHostCallAsync`, and `lowerCallbackFailure` as its
// `lowerString`.
//
// ubrn 0.29.3-1's wrappers describe what a callback threw with `e.toString()`
// or `error.message` and hand that text to Rust. A thrown or rejected `null`
// or `undefined` makes that description throw again: the synchronous wrapper
// then throws out of its `catch` into the C++, which logs it and throws it on
// the JS thread, and the asynchronous wrapper never answers, so Rust waits
// until its limit. As paykit-ffi/prepare-bindings.py does for Kotlin and
// Swift, only a fixed text crosses to Paykit for a failure the method doesn't
// declare (paykit-ffi/README.md). A declared error is the host's own answer
// and goes as it is.
import {
  type UniffiByteArray,
  uniffiTypeNameSymbol,
} from 'uniffi-bindgen-react-native';

/** What Rust is handed in place of the text of what a host callback threw. */
export const CALLBACK_FAILURE = 'host callback failed';

/**
 * Whether `thrown` is one of the generated error classes, such as
 * `MethodError.NotSubmitted`. The wrappers recognise a declared error by its
 * type-name property, not by its prototype chain, and so does this. Reading
 * the property never throws out of here.
 */
function isDeclaredError(thrown: unknown): boolean {
  try {
    return (
      typeof thrown === 'object' &&
      thrown !== null &&
      (thrown as Record<symbol, unknown>)[uniffiTypeNameSymbol] !== undefined
    );
  } catch {
    return false;
  }
}

/** A declared error as it is; anything else as the fixed failure. */
function hostFailure(thrown: unknown): unknown {
  return isDeclaredError(thrown) ? thrown : new Error(CALLBACK_FAILURE);
}

/** `makeCall` of a synchronous callback, throwing only what the wrapper can handle. */
export function guardHostCall<T>(makeCall: () => T): () => T {
  return () => {
    try {
      return makeCall();
    } catch (thrown) {
      throw hostFailure(thrown);
    }
  };
}

/** `makeCall` of an async callback, rejecting only with what the wrapper can handle. */
export function guardHostCallAsync<T>(
  makeCall: (signal: AbortSignal) => Promise<T>
): (signal: AbortSignal) => Promise<T> {
  return async (signal) => {
    try {
      return await makeCall(signal);
    } catch (thrown) {
      throw hostFailure(thrown);
    }
  };
}

/**
 * The wrappers' `lowerString`: lowers `CALLBACK_FAILURE` with `lower`,
 * whatever description it is given.
 */
export function lowerCallbackFailure(
  lower: (text: string) => UniffiByteArray
): (description: string) => UniffiByteArray {
  return () => lower(CALLBACK_FAILURE);
}
