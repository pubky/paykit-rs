import { readFileSync } from 'node:fs';
import path from 'node:path';
import { format, inspect } from 'node:util';
import paykit, {
  Amount,
  EnrollmentInfo,
  HomeserverError,
  MethodError,
  MethodError_Tags,
  MethodOutcome,
  MethodOutcome_Tags,
  MethodProof,
  PaidFor,
  StorageError,
  UndecidedEndpoint,
} from '../generated/paykit';
import { uniffiTypeNameSymbol } from 'uniffi-bindgen-react-native';
import { redactLifted } from '../redaction';

// Lifts values through the converters of the prepared bindings in
// src/generated/, as a wallet call or a host callback lifts what Rust hands
// it, and checks what ordinary diagnostics show of them.

// The converters' strings go through three functions of the native module.
// Jest has none, so stand in for them with UTF-8, as the Rust ones encode.
const NATIVE_STRINGS = {
  ubrn_uniffi_internal_fn_func_ffi__string_to_byte_length: (s: string) =>
    new TextEncoder().encode(s).byteLength,
  ubrn_uniffi_internal_fn_func_ffi__string_to_arraybuffer: (s: string) =>
    Uint8Array.from(new TextEncoder().encode(s)),
  ubrn_uniffi_internal_fn_func_ffi__arraybuffer_to_string: (b: Uint8Array) =>
    new TextDecoder().decode(b),
};
const runtime = globalThis as { NativePaykit?: unknown };

beforeAll(() => {
  runtime.NativePaykit = NATIVE_STRINGS;
});

afterAll(() => {
  delete runtime.NativePaykit;
});

const SECRET = 'wallet-secret-7f3a';
const bytes = (text: string) => new TextEncoder().encode(text).buffer;
const text = (buffer: ArrayBuffer) => new TextDecoder().decode(buffer);
const {
  FfiConverterTypeUndecidedEndpoint,
  FfiConverterTypeEnrollmentInfo,
  FfiConverterTypeHomeserverError,
  FfiConverterTypeMethodError,
  FfiConverterTypeMethodOutcome,
  FfiConverterTypeMethodProof,
  FfiConverterTypeStorageError,
} = paykit.converters;

type Converter<T> = {
  lower(value: T): Uint8Array;
  lift(bytes: Uint8Array): T;
};

/** `value` as Rust would hand it over, and the bytes it was lowered to. */
function lifted<T>(converter: Converter<T>, value: T) {
  const lowered = converter.lower(value);
  return { value: converter.lift(lowered), lowered };
}

/** What logging, reporting or serialising `value` would show. */
function diagnostics(value: object): string[] {
  return [
    String(value),
    `${value}`,
    JSON.stringify(value) ?? '',
    JSON.stringify({ reported: value }),
    inspect(value),
    inspect(value, { depth: Infinity }),
    format(value),
    format('%o', value),
    JSON.stringify(Object.keys(value)),
    inspect({ ...value }),
  ];
}

function expectRedacted(value: object, description: string) {
  expect(String(value)).toBe(description);
  expect(JSON.stringify(value)).toBe(JSON.stringify(description));
  expect(inspect(value)).toBe(description);
  expect(Object.keys(value)).toEqual([]);
  for (const output of diagnostics(value)) {
    expect(output).not.toContain(SECRET);
  }
}

describe('redaction of lifted wallet values', () => {
  const proof = MethodProof.create({
    payer: bytes(SECRET),
    payee: bytes(SECRET),
    endpoint: SECRET,
    payload: SECRET,
    amount: Amount.create({ asset: 'BTC', value: SECRET }),
    paidFor: PaidFor.Request,
    attemptId: SECRET,
    proofJson: bytes(SECRET),
  });

  test('test_redaction_hides_record_fields', () => {
    const { value } = lifted(FfiConverterTypeMethodProof, proof);
    expectRedacted(value, '<MethodProof redacted>');
    expect(text(value.payer)).toBe(SECRET);
    expect(text(value.payee)).toBe(SECRET);
    expect(value.endpoint).toBe(SECRET);
    expect(value.payload).toBe(SECRET);
    expect(value.paidFor).toBe(PaidFor.Request);
    expect(value.attemptId).toBe(SECRET);
    expect(text(value.proofJson)).toBe(SECRET);
  });

  test('test_redaction_hides_nested_record_fields', () => {
    const { value } = lifted(FfiConverterTypeMethodProof, proof);
    expectRedacted(value.amount, '<Amount redacted>');
    expect(value.amount.asset).toBe('BTC');
    expect(value.amount.value).toBe(SECRET);
  });

  test('test_redaction_lowers_lifted_record_unchanged', () => {
    const { value, lowered } = lifted(FfiConverterTypeMethodProof, proof);
    expect(FfiConverterTypeMethodProof.lower(value)).toEqual(lowered);
  });

  test('test_redaction_hides_enum_fields', () => {
    const outcome = new MethodOutcome.Paid({
      proofJson: bytes(SECRET),
      paidAtMs: 5n,
    });
    const { value, lowered } = lifted(FfiConverterTypeMethodOutcome, outcome);
    expectRedacted(value, '<MethodOutcome redacted>');
    expect(value.tag).toBe(MethodOutcome_Tags.Paid);
    if (!MethodOutcome.Paid.instanceOf(value)) {
      throw new Error('not lifted as MethodOutcome.Paid');
    }
    expectRedacted(value.inner, '<MethodOutcome redacted>');
    expect(text(value.inner.proofJson)).toBe(SECRET);
    expect(value.inner.paidAtMs).toBe(5n);
    expect(Object.isFrozen(value.inner)).toBe(true);
    expect(FfiConverterTypeMethodOutcome.lower(value)).toEqual(lowered);
  });

  test('test_redaction_keeps_error_message_to_type_and_case', () => {
    const error = new MethodError.NotSubmitted({ reason: SECRET });
    const { value, lowered } = lifted(FfiConverterTypeMethodError, error);
    expect(value).toBeInstanceOf(Error);
    expect(value.message).toBe('MethodError.NotSubmitted');
    expect(String(value)).toBe('Error: MethodError.NotSubmitted');
    expect(Object.keys(value)).toEqual([]);
    for (const output of diagnostics(value)) {
      expect(output).not.toContain(SECRET);
    }
    expectRedacted(value.inner, '<MethodError redacted>');
    expect(MethodError.instanceOf(value)).toBe(true);
    expect(value.tag).toBe(MethodError_Tags.NotSubmitted);
    expect(value.inner.reason).toBe(SECRET);
    expect(FfiConverterTypeMethodError.lower(value)).toEqual(lowered);
  });

  test('test_redaction_hides_error_nested_in_record', () => {
    const undecided = UndecidedEndpoint.create({
      id: 3,
      error: new MethodError.Unknown({ reason: SECRET }),
    });
    const { value, lowered } = lifted(
      FfiConverterTypeUndecidedEndpoint,
      undecided
    );
    expectRedacted(value, '<UndecidedEndpoint redacted>');
    expect(value.id).toBe(3);
    expect(value.error.message).toBe('MethodError.Unknown');
    expect(MethodError.Unknown.instanceOf(value.error)).toBe(true);
    expect(value.error.inner.reason).toBe(SECRET);
    for (const output of diagnostics(value.error)) {
      expect(output).not.toContain(SECRET);
    }
    expect(FfiConverterTypeUndecidedEndpoint.lower(value)).toEqual(lowered);
  });

  test('test_redaction_leaves_public_types_readable', () => {
    const info = lifted(
      FfiConverterTypeEnrollmentInfo,
      EnrollmentInfo.create({ appId: bytes('app'), appRecordPath: SECRET })
    ).value;
    expect(Object.keys(info)).toEqual(['appId', 'appRecordPath']);
    expect(inspect(info)).toContain(SECRET);

    const homeserver = lifted(
      FfiConverterTypeHomeserverError,
      new HomeserverError.TooLarge({ limit: 7n })
    ).value;
    expect(Object.keys(homeserver)).toEqual(['tag', 'inner']);
    expect(inspect(homeserver)).toContain('limit: 7n');

    const storage = lifted(
      FfiConverterTypeStorageError,
      new StorageError.TooLarge({ size: 9n, cap: 8n })
    ).value;
    expect(Object.keys(storage)).toEqual(['tag', 'inner']);
    expect(inspect(storage)).toContain('size: 9n, cap: 8n');
  });

  test('test_redaction_keeps_tuple_case_inner_an_array', () => {
    // As ubrn lifts a tuple enum case: its fields in a frozen array.
    const converter = redactLifted('Sample', {
      read: () => ({
        [uniffiTypeNameSymbol]: 'Sample',
        tag: 'Pair',
        inner: Object.freeze([SECRET, 2]),
      }),
    });
    const value = converter.read();
    expectRedacted(value, '<Sample redacted>');
    const inner = value.inner;
    expectRedacted(inner, '<Sample redacted>');
    expect(Array.isArray(inner)).toBe(true);
    expect(inner).toHaveLength(2);
    const [first, second] = inner;
    expect(first).toBe(SECRET);
    expect(second).toBe(2);
    expect(Object.isFrozen(inner)).toBe(true);
  });

  test('test_redaction_refuses_unrecognised_lifted_value', () => {
    for (const read of [
      () => 'text',
      () => null,
      () => new Map(),
      () => new MethodError.Unknown({ reason: SECRET }),
    ]) {
      const converter = redactLifted('Sample', { read });
      expect(() => converter.read()).toThrow(
        "a lifted Sample is in a form it can't redact"
      );
    }
  });
});

describe('redacted types', () => {
  // The public types of paykit-ffi/prepare-bindings.py, where Kotlin spells
  // an error `...Exception`. Every other record and enum with fields is
  // redacted.
  test('test_redaction_exempts_only_the_public_types', () => {
    const exempt = ['EnrollmentInfo', 'HomeserverError', 'StorageError'];
    const generated = readFileSync(
      path.join(__dirname, '..', 'generated', 'paykit.ts'),
      'utf8'
    );
    const flat = new Set(
      [...generated.matchAll(/^export enum (\w+) \{$/gm)].map(([, n]) => n)
    );
    const converters = [
      ...generated.matchAll(
        /^const FfiConverterType(\w+) = \(\(\) => \{\n[\s\S]*?^\}\)\(\);$/gm
      ),
    ];
    const unredacted = converters
      .filter(
        ([converter, name]) =>
          !flat.has(name!) && !converter.includes('redactLifted(')
      )
      .map(([, name]) => name)
      .sort();
    expect(unredacted).toEqual(exempt);
  });
});
