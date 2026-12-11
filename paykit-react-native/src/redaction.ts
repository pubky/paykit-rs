// Redaction of wallet data in the values the generated bindings lift from
// Rust: the counterpart of the Kotlin `toString` and Swift descriptions that
// paykit-ffi/prepare-bindings.py redacts. Generated bindings keep endpoint
// payloads, payment references, proof data and nested method errors out of
// ordinary diagnostic output (Paykit spec 7.2).
//
// scripts/prepare-bindings.mjs passes the converter of every record, enum
// with fields and error in src/generated/ through `redactLifted`, except the
// public types that paykit-ffi/prepare-bindings.py names. Every value such a
// converter lifts, at any depth, keeps each field readable by name, as
// `proof.amount` or `error.inner.reason`, but no field is enumerable, so
// `Object.keys`, a spread, `JSON.stringify`, `console.log` and
// `util.inspect` show none. A record or an enum case describes itself as
// `<TypeName redacted>`. An error keeps ubrn's message, `TypeName.Case`,
// which prepare-bindings.mjs makes sure holds no field.
import {
  type RustBuffer,
  uniffiTypeNameSymbol,
} from 'uniffi-bindgen-react-native';

// The key `util.inspect`, and so Jest's console, asks a value to describe
// itself by.
const INSPECT = Symbol.for('nodejs.util.inspect.custom');

/** `value` with its own fields hidden from enumeration. */
function conceal<T extends object>(value: T, description: string): T {
  for (const key of Object.keys(value)) {
    Object.defineProperty(value, key, { enumerable: false });
  }
  // An error describes itself by its message, and `util.inspect` shows its
  // stack.
  if (!(value instanceof Error)) {
    const describe = () => description;
    for (const key of ['toString', 'toJSON', INSPECT]) {
      Object.defineProperty(value, key, { value: describe });
    }
  }
  return value;
}

/**
 * A lifted `typeName` redacted in place: a record, which ubrn lifts as a
 * plain object, or an enum case or error, an instance that names its type,
 * as ubrn's `instanceOf` reads it, with its fields in a frozen `inner`, which
 * is replaced by a redacted copy. Anything else is refused, so a value in a
 * new ubrn's form is never passed on unredacted.
 */
function redact<T>(typeName: string, value: T): T {
  if (typeof value !== 'object' || value === null) {
    throw new TypeError(`a lifted ${typeName} is in a form it can't redact`);
  }
  const description = `<${typeName} redacted>`;
  if ((value as Record<symbol, unknown>)[uniffiTypeNameSymbol] === typeName) {
    if ('inner' in value) {
      // A tuple case's `inner` is an array: copy it as one, so it keeps its
      // length and stays iterable.
      const inner: object = Array.isArray(value.inner)
        ? [...(value.inner as unknown[])]
        : { ...(value.inner as object) };
      Object.defineProperty(value, 'inner', {
        value: Object.freeze(conceal(inner, description)),
      });
    }
  } else if (Object.getPrototypeOf(value) !== Object.prototype) {
    throw new TypeError(`a lifted ${typeName} is in a form it can't redact`);
  }
  return conceal(value, description);
}

/**
 * `converter` with every value it reads redacted. Its `lift` reads through
 * the same method, and so does every converter of a value that holds one.
 */
export function redactLifted<C extends { read(from: RustBuffer): unknown }>(
  typeName: string,
  converter: C
): C {
  const read = converter.read.bind(converter);
  Object.defineProperty(converter, 'read', {
    value: (from: RustBuffer) => redact(typeName, read(from)),
  });
  return converter;
}
