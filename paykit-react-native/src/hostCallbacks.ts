// Guarded drop-ins for ubrn's `uniffiTraitInterfaceCall*` host callback
// wrappers. scripts/prepare-bindings.mjs makes the generated bindings in
// src/generated/ import these four names from here instead of from ubrn's
// runtime, so every host callback goes through them.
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
//
// A value or declared error that doesn't lower, such as an async method
// resolving with `undefined` where it returns a record, throws from code the
// wrappers run outside their own error handling. The asynchronous wrapper then
// never answers, and the synchronous one throws into the C++. The guards below
// answer such a call with the fixed failure too.
import {
  CALL_UNEXPECTED_ERROR,
  type UniffiByteArray,
  type UniffiForeignFuture,
  uniffiTraitInterfaceCall as runtimeCall,
  uniffiTraitInterfaceCallAsync as runtimeCallAsync,
  uniffiTraitInterfaceCallAsyncWithError as runtimeCallAsyncWithError,
  uniffiTraitInterfaceCallWithError as runtimeCallWithError,
  uniffiTypeNameSymbol,
} from 'uniffi-bindgen-react-native';

/** What Rust is handed in place of the text of what a host callback threw. */
export const CALLBACK_FAILURE = 'host callback failed';

type HandleError = (
  callStatus: /*i8*/ number,
  errorBuffer: UniffiByteArray
) => void;
type LowerString = (text: string) => UniffiByteArray;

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
function guardHostCall<T>(makeCall: () => T): () => T {
  return () => {
    try {
      return makeCall();
    } catch (thrown) {
      throw hostFailure(thrown);
    }
  };
}

/** `makeCall` of an async callback, rejecting only with what the wrapper can handle. */
function guardHostCallAsync<T>(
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
function lowerCallbackFailure(lower: LowerString): LowerString {
  return () => lower(CALLBACK_FAILURE);
}

/**
 * An async callback's `lowerError`, throwing only the fixed failure when the
 * host's declared error doesn't lower, such as one with a number where a
 * string belongs.
 *
 * ubrn's async wrapper calls `handleError(CALL_ERROR, lowerError(error))`, so
 * a throw here comes before that answer. It catches the throw and answers
 * `handleError(CALL_UNEXPECTED_ERROR, lowerString(...))` once instead. The
 * fixed `Error` keeps the text it builds from the throw from throwing again.
 */
function guardLowerErrorAsync<E>(
  lowerError: (error: E) => UniffiByteArray
): (error: E) => UniffiByteArray {
  return (error) => {
    try {
      return lowerError(error);
    } catch {
      throw new Error(CALLBACK_FAILURE);
    }
  };
}

/**
 * An async callback's `handleSuccess`, answering with the fixed failure when
 * the host's value doesn't lower.
 *
 * ubrn calls it as `.then(handleSuccess, onRejected)`, so nothing catches a
 * throw from it and Rust would never be answered. Answering from here can't
 * answer Rust twice: every generated async `handleSuccess` is the one statement
 * `uniffiFutureCallback.call(..., { returnValue: lower(value), ... })`, and
 * the C++ behind `call` converts both arguments before it calls Rust's
 * completion and does nothing after it. So a throw out of it means Rust has
 * not been answered yet. `onRejected` of the same `.then` never runs for it,
 * and ubrn's `settled` is already set in the `.finally` before it, so a later
 * free of the future doesn't abort it. A test checks that shape of the
 * generated bindings.
 */
function guardHandleSuccessAsync<T>(
  handleSuccess: (value: T) => void,
  handleError: HandleError,
  lowerString: LowerString
): (value: T) => void {
  return (value) => {
    try {
      handleSuccess(value);
    } catch {
      handleError(CALL_UNEXPECTED_ERROR, lowerString(CALLBACK_FAILURE));
    }
  };
}

export function uniffiTraitInterfaceCall<T>(
  makeCall: () => T,
  handleSuccess: (value: T) => void,
  handleError: HandleError,
  lowerString: LowerString
): void {
  try {
    runtimeCall(
      guardHostCall(makeCall),
      handleSuccess,
      handleError,
      lowerCallbackFailure(lowerString)
    );
  } catch {
    // ubrn's catch builds its text with `e.toString()` before it answers, so
    // a `handleSuccess` that throws `null` or `undefined` throws out of it
    // unanswered. As in `uniffiTraitInterfaceCallWithError` below, this
    // can't be a second answer.
    handleError(CALL_UNEXPECTED_ERROR, lowerString(CALLBACK_FAILURE));
  }
}

export function uniffiTraitInterfaceCallWithError<T, E extends Error>(
  makeCall: () => T,
  handleSuccess: (value: T) => void,
  handleError: HandleError,
  isErrorType: (error: unknown) => error is E,
  lowerError: (error: E) => UniffiByteArray,
  lowerString: LowerString
): void {
  try {
    runtimeCallWithError(
      guardHostCall(makeCall),
      handleSuccess,
      handleError,
      isErrorType,
      lowerError,
      lowerCallbackFailure(lowerString)
    );
  } catch {
    // ubrn's catch runs `handleError(CALL_ERROR, lowerError(error))`, so a
    // declared error that doesn't lower throws out of it before it answers.
    // A value that doesn't lower throws from `handleSuccess` inside ubrn's
    // `try`, and is answered there through the guarded `lowerString`. Even
    // an answer written before a throw couldn't make this a second one: a
    // synchronous callback answers Rust only by returning, and
    // `handleError` just writes the result the generated code returns.
    handleError(CALL_UNEXPECTED_ERROR, lowerString(CALLBACK_FAILURE));
  }
}

export function uniffiTraitInterfaceCallAsync<T>(
  makeCall: (signal: AbortSignal) => Promise<T>,
  handleSuccess: (value: T) => void,
  handleError: HandleError,
  lowerString: LowerString
): UniffiForeignFuture {
  return runtimeCallAsync(
    guardHostCallAsync(makeCall),
    guardHandleSuccessAsync(handleSuccess, handleError, lowerString),
    handleError,
    lowerCallbackFailure(lowerString)
  );
}

export function uniffiTraitInterfaceCallAsyncWithError<T, E>(
  makeCall: (signal: AbortSignal) => Promise<T>,
  handleSuccess: (value: T) => void,
  handleError: HandleError,
  isErrorType: (error: unknown) => boolean,
  lowerError: (error: E) => UniffiByteArray,
  lowerString: LowerString
): UniffiForeignFuture {
  return runtimeCallAsyncWithError(
    guardHostCallAsync(makeCall),
    guardHandleSuccessAsync(handleSuccess, handleError, lowerString),
    handleError,
    isErrorType,
    guardLowerErrorAsync(lowerError),
    lowerCallbackFailure(lowerString)
  );
}
