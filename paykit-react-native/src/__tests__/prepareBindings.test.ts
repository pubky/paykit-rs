import { spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';

// Runs scripts/prepare-bindings.mjs on fixture bindings in a temporary
// directory, as `npm run ubrn:generate` runs it on src/generated.

const script = path.join(
  __dirname,
  '..',
  '..',
  'scripts',
  'prepare-bindings.mjs'
);

const MARKER =
  '// Prepared by paykit-react-native/scripts/prepare-bindings.mjs\n';
const IMPORTS = `import {
  type UniffiRustCallStatus,
  type UniffiResult,
} from 'uniffi-bindgen-react-native';
`;
// As ubrn 0.29.3-1 declares PaymentMethod.transfer.
const OBJECT_RETURN = `type UniffiCallbackInterfacePaymentMethodMethod1 = (
  uniffiHandle: bigint,
  endpoint: Uint8Array,
  payload: Uint8Array,
  amount: Uint8Array
) => PointerByReference;
`;
const PREPARED = `type UniffiCallbackInterfacePaymentMethodMethod1 = (
  uniffiHandle: bigint,
  endpoint: Uint8Array,
  payload: Uint8Array,
  amount: Uint8Array
) => UniffiResult<bigint>;
`;

let dir: string;

beforeEach(() => {
  dir = mkdtempSync(path.join(os.tmpdir(), 'paykit-prepare-bindings-'));
});

afterEach(() => {
  rmSync(dir, { recursive: true, force: true });
});

function prepare(source: string, name = 'paykit-ffi.ts') {
  const file = path.join(dir, name);
  writeFileSync(file, source);
  const result = spawnSync(process.execPath, [script, dir], {
    encoding: 'utf8',
  });
  return {
    status: result.status,
    stderr: result.stderr,
    prepared: readFileSync(file, 'utf8'),
  };
}

describe('prepare-bindings callback-object-return', () => {
  test('test_prepare_bindings_rewrites_callback_object_return', () => {
    const { status, prepared } = prepare(IMPORTS + OBJECT_RETURN);
    expect(status).toBe(0);
    expect(prepared).toBe(MARKER + IMPORTS + PREPARED);
  });

  test('test_prepare_bindings_is_idempotent', () => {
    const { status, prepared } = prepare(MARKER + IMPORTS + PREPARED);
    expect(status).toBe(0);
    expect(prepared).toBe(MARKER + IMPORTS + PREPARED);
  });

  test('test_prepare_bindings_refuses_unrecognised_pointer_by_reference', () => {
    const source = `${IMPORTS}${OBJECT_RETURN}type Other = PointerByReference;\n`;
    const { status, stderr, prepared } = prepare(source);
    expect(status).toBe(1);
    expect(stderr).toContain(
      'callback-object-return: paykit-ffi.ts: PointerByReference outside a callback method return type'
    );
    expect(prepared).toBe(source);
  });

  test('test_prepare_bindings_refuses_without_uniffi_result_import', () => {
    const { status, stderr } = prepare(OBJECT_RETURN);
    expect(status).toBe(1);
    expect(stderr).toContain('UniffiResult is not imported');
  });
});

// As ubrn 0.29.3-1 writes WalletStore.get and WalletHomeserver.delete, with
// the namespace declarations and literals around them.
const CPP_HEADER = `namespace jsi = facebook::jsi;
namespace uniffi::paykit {
using namespace facebook;
} // namespace uniffi::paykit
// The callback reads the namespace, then calls delete.
`;
const CPP_KEYWORD_NAMES = `typedef void
(*UniffiCallbackInterfaceWalletStoreMethod0)(
uint64_t uniffi_handle,
RustBuffer namespace,
RustBuffer key,
RustBuffer * uniffi_out_return, RustCallStatus* rust_call_status
);
RustBuffer uniffi_paykit_fn_method_walletstore_scan(
    void * ptr,
    RustBuffer namespace
);
typedef struct UniffiVTableCallbackInterfaceWalletHomeserver {
    UniffiCallbackInterfaceWalletHomeserverMethod2 delete;
} UniffiVTableCallbackInterfaceWalletHomeserver;
rsObject.delete = makeCallbackFunction(rt, jsObject.getProperty(rt, "delete"));
vtable->delete = nullptr;
`;
const CPP_PREPARED = `typedef void
(*UniffiCallbackInterfaceWalletStoreMethod0)(
uint64_t uniffi_handle,
RustBuffer namespace_,
RustBuffer key,
RustBuffer * uniffi_out_return, RustCallStatus* rust_call_status
);
RustBuffer uniffi_paykit_fn_method_walletstore_scan(
    void * ptr,
    RustBuffer namespace_
);
typedef struct UniffiVTableCallbackInterfaceWalletHomeserver {
    UniffiCallbackInterfaceWalletHomeserverMethod2 delete_;
} UniffiVTableCallbackInterfaceWalletHomeserver;
rsObject.delete_ = makeCallbackFunction(rt, jsObject.getProperty(rt, "delete"));
vtable->delete_ = nullptr;
`;

describe('prepare-bindings cpp-keyword-names', () => {
  test('test_prepare_bindings_renames_cpp_keyword_names', () => {
    const { status, prepared } = prepare(
      CPP_HEADER + CPP_KEYWORD_NAMES,
      'paykit.cpp'
    );
    expect(status).toBe(0);
    expect(prepared).toBe(MARKER + CPP_HEADER + CPP_PREPARED);
  });

  test('test_prepare_bindings_cpp_keyword_names_is_idempotent', () => {
    const { status, prepared } = prepare(
      MARKER + CPP_HEADER + CPP_PREPARED,
      'paykit.cpp'
    );
    expect(status).toBe(0);
    expect(prepared).toBe(MARKER + CPP_HEADER + CPP_PREPARED);
  });

  test('test_prepare_bindings_keeps_namespace_declarations', () => {
    const source = `${CPP_HEADER}namespace uniffi::paykit::cb {
static void cleanup() = delete;
static void* self() { return this; }
} // namespace uniffi::paykit::cb
`;
    const { status, prepared } = prepare(source, 'paykit.hpp');
    expect(status).toBe(0);
    expect(prepared).toBe(MARKER + source);
  });

  test('test_prepare_bindings_refuses_unrecognised_cpp_keyword_name', () => {
    const source = `${CPP_HEADER}${CPP_KEYWORD_NAMES}RustBuffer this,\n`;
    const { status, stderr, prepared } = prepare(source, 'paykit.cpp');
    expect(status).toBe(1);
    expect(stderr).toContain(
      'cpp-keyword-names: paykit.cpp: C++ keyword `this` used as a name at line 22'
    );
    expect(prepared).toBe(source);
  });

  test('test_prepare_bindings_refuses_namespace_outside_declarator', () => {
    const source = `${CPP_HEADER}callback(rt, namespace);\n`;
    const { status, stderr, prepared } = prepare(source, 'paykit.cpp');
    expect(status).toBe(1);
    expect(stderr).toContain(
      'cpp-keyword-names: paykit.cpp: C++ keyword `namespace` used as a name at line 6'
    );
    expect(prepared).toBe(source);
  });
});

// As ubrn 0.29.3-1 calls the wrappers around PaymentMethod.selectEndpoints
// and PaymentMethod.pay.
const RUNTIME_IMPORT = `import {
  FfiConverterInt32,
  uniffiTraitInterfaceCallAsyncWithError,
  uniffiTraitInterfaceCallWithError,
} from 'uniffi-bindgen-react-native';
`;
const HOST_IMPORT = `import { guardHostCall, guardHostCallAsync, lowerCallbackFailure } from '../hostCallbacks';
`;
const wrapperCalls = (
  makeCall: (guard: string) => string,
  lowerString: string
) => `      uniffiTraitInterfaceCallWithError(
        /*makeCall:*/ ${makeCall('guardHostCall')},
        /*handleSuccess:*/ uniffiHandleSuccess,
        /*handleError:*/ uniffiHandleError,
        /*isErrorType:*/ MethodError.instanceOf,
        /*lowerError:*/ FfiConverterTypeMethodError.lower.bind(
          FfiConverterTypeMethodError
        ),
        /*lowerString:*/ ${lowerString}
      );
      const uniffiForeignFuture = uniffiTraitInterfaceCallAsyncWithError(
        /*makeCall:*/ ${makeCall('guardHostCallAsync')},
        /*handleSuccess:*/ uniffiHandleSuccess,
        /*handleError:*/ uniffiHandleError,
        /*isErrorType:*/ MethodError.instanceOf,
        /*lowerError:*/ FfiConverterTypeMethodError.lower.bind(
          FfiConverterTypeMethodError
        ),
        /*lowerString:*/ ${lowerString}
      );
      FfiConverterString.lower(value);
`;
const CALLS = wrapperCalls(() => 'uniffiMakeCall', 'FfiConverterString.lower');
const GUARDED_CALLS = wrapperCalls(
  (guard) => `${guard}(uniffiMakeCall)`,
  'lowerCallbackFailure(FfiConverterString.lower)'
);

describe('prepare-bindings host-callback-guards', () => {
  test('test_prepare_bindings_guards_host_callbacks', () => {
    const { status, prepared } = prepare(RUNTIME_IMPORT + CALLS, 'paykit.ts');
    expect(status).toBe(0);
    expect(prepared).toBe(
      MARKER + RUNTIME_IMPORT + HOST_IMPORT + GUARDED_CALLS
    );
  });

  test('test_prepare_bindings_host_callback_guards_is_idempotent', () => {
    const source = MARKER + RUNTIME_IMPORT + HOST_IMPORT + GUARDED_CALLS;
    const { status, prepared } = prepare(source, 'paykit.ts');
    expect(status).toBe(0);
    expect(prepared).toBe(source);
  });

  test('test_prepare_bindings_refuses_unknown_callback_wrapper', () => {
    const source = `${RUNTIME_IMPORT}${CALLS}uniffiTraitInterfaceCallBlocking(uniffiMakeCall);\n`;
    const { status, stderr, prepared } = prepare(source, 'paykit.ts');
    expect(status).toBe(1);
    expect(stderr).toContain(
      'host-callback-guards: paykit.ts: unknown callback wrapper uniffiTraitInterfaceCallBlocking'
    );
    expect(prepared).toBe(source);
  });

  test('test_prepare_bindings_refuses_unrecognised_callback_wrapper_call', () => {
    const source =
      RUNTIME_IMPORT +
      CALLS.replace(
        '/*lowerString:*/ FfiConverterString.lower\n',
        '/*lowerString:*/ (text) => FfiConverterString.lower(text)\n'
      );
    const { status, stderr, prepared } = prepare(source, 'paykit.ts');
    expect(status).toBe(1);
    expect(stderr).toContain(
      'host-callback-guards: paykit.ts: a uniffiTraitInterfaceCallWithError call at line 6 is not in a recognised form'
    );
    expect(prepared).toBe(source);
  });

  test('test_prepare_bindings_refuses_callback_wrapper_with_other_arguments', () => {
    const source =
      RUNTIME_IMPORT +
      CALLS.replace('        /*isErrorType:*/ MethodError.instanceOf,\n', '');
    const { status, stderr } = prepare(source, 'paykit.ts');
    expect(status).toBe(1);
    expect(stderr).toContain('is not in a recognised form');
  });

  test('test_prepare_bindings_refuses_guarded_argument_outside_wrapper_call', () => {
    const source = `${RUNTIME_IMPORT}${CALLS}// /*makeCall:*/ guardHostCall(uniffiMakeCall)\n`;
    const { status, stderr, prepared } = prepare(source, 'paykit.ts');
    expect(status).toBe(1);
    expect(stderr).toContain(
      'host-callback-guards: paykit.ts: 3 guarded makeCall and 2 guarded lowerString arguments for 2 callback wrapper calls'
    );
    expect(prepared).toBe(source);
  });

  test('test_prepare_bindings_refuses_unguarded_string_lowering', () => {
    const source = `${RUNTIME_IMPORT}${CALLS}const lowerString = FfiConverterString.lower;\n`;
    const { status, stderr, prepared } = prepare(source, 'paykit.ts');
    expect(status).toBe(1);
    expect(stderr).toContain(
      'host-callback-guards: paykit.ts: FfiConverterString.lower passed on unguarded'
    );
    expect(prepared).toBe(source);
  });
});

// As ubrn 0.29.3-1 declares a record, a public record, an enum without
// fields and an enum with fields, each with its converter.
const VALUE_IMPORTS = `import {
  AbstractFfiConverterByteArray,
  UniffiEnum,
  uniffiCreateRecord,
} from 'uniffi-bindgen-react-native';
`;
const REDACTION_IMPORT = "import { redactLifted } from '../redaction';\n";
const record = (name: string) => `export type ${name} = {
  payload: string;
};
export const ${name} = (() => {
  const create = (() => {
    return uniffiCreateRecord<${name}, ReturnType<typeof defaults>>(
      defaults
    );
  })();
})();
`;
const converter = (
  name: string,
  redacted = false
) => `const FfiConverterType${name} = (() => {
  type TypeName = ${name};
  class FFIConverter extends AbstractFfiConverterByteArray<TypeName> {
    read(from: RustBuffer): TypeName {
      return { payload: FfiConverterString.read(from) };
    }
  }
  return ${redacted ? `redactLifted('${name}', new FFIConverter())` : 'new FFIConverter()'};
})();
`;
const values = (redacted: boolean) =>
  record('MethodProof') +
  converter('MethodProof', redacted) +
  record('EnrollmentInfo') +
  converter('EnrollmentInfo') +
  `export enum PushPlatform {
  Apns,
}
` +
  converter('PushPlatform') +
  `export enum MethodOutcome_Tags {
  Paid = 'Paid',
}
export const MethodOutcome = (() => {
  class Paid_ extends UniffiEnum {
    constructor() {
      super('MethodOutcome', 'Paid');
    }
  }
})();
` +
  converter('MethodOutcome', redacted);
const VALUES = VALUE_IMPORTS + values(false);
const REDACTED_VALUES = VALUE_IMPORTS + REDACTION_IMPORT + values(true);

describe('prepare-bindings redact-wallet-values', () => {
  test('test_prepare_bindings_redacts_records_and_enums_with_fields', () => {
    const { status, prepared } = prepare(VALUES, 'paykit.ts');
    expect(status).toBe(0);
    expect(prepared).toBe(MARKER + REDACTED_VALUES);
  });

  test('test_prepare_bindings_redact_wallet_values_is_idempotent', () => {
    const { status, prepared } = prepare(MARKER + REDACTED_VALUES, 'paykit.ts');
    expect(status).toBe(0);
    expect(prepared).toBe(MARKER + REDACTED_VALUES);
  });

  test('test_prepare_bindings_refuses_unrecognised_converter', () => {
    const source = VALUES.replace(
      '  return new FFIConverter();\n})();\n',
      '  return new FFIConverter() as Converter;\n})();\n'
    );
    const { status, stderr, prepared } = prepare(source, 'paykit.ts');
    expect(status).toBe(1);
    expect(stderr).toContain(
      'redact-wallet-values: paykit.ts: the converter for MethodProof is not in a recognised form'
    );
    expect(prepared).toBe(source);
  });

  test('test_prepare_bindings_refuses_converter_for_unknown_type', () => {
    const source = VALUES + converter('Mystery');
    const { status, stderr } = prepare(source, 'paykit.ts');
    expect(status).toBe(1);
    expect(stderr).toContain(
      'redact-wallet-values: paykit.ts: a converter for Mystery, not a record or an enum'
    );
  });

  test('test_prepare_bindings_refuses_record_without_converter', () => {
    const source = VALUES + record('RequestDraft');
    const { status, stderr } = prepare(source, 'paykit.ts');
    expect(status).toBe(1);
    expect(stderr).toContain(
      'redact-wallet-values: paykit.ts: no converter to redact for RequestDraft'
    );
  });

  test('test_prepare_bindings_refuses_error_with_message', () => {
    const source = VALUES.replace(
      "super('MethodOutcome', 'Paid');",
      "super('MethodOutcome', 'Paid', reason);"
    );
    const { status, stderr } = prepare(source, 'paykit.ts');
    expect(status).toBe(1);
    expect(stderr).toContain(
      'redact-wallet-values: paykit.ts: an error is given a message at line'
    );
  });

  test('test_prepare_bindings_refuses_thrown_object', () => {
    const source = `${VALUES}class Thrown extends UniffiThrownObject<Wallet> {}\n`;
    const { status, stderr } = prepare(source, 'paykit.ts');
    expect(status).toBe(1);
    expect(stderr).toContain(
      'redact-wallet-values: paykit.ts: an object is thrown as an error'
    );
  });
});
