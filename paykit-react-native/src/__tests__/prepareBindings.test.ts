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

describe('prepare-bindings callbackObjectReturn', () => {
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
      'callbackObjectReturn: paykit-ffi.ts: PointerByReference outside a callback method return type'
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
rsObject.delete_ = makeCallbackFunction(rt, jsObject.getProperty(rt, "delete_"));
vtable->delete_ = nullptr;
`;

describe('prepare-bindings cppKeywordNames', () => {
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
      'cppKeywordNames: paykit.cpp: C++ keyword `this` used as a name at line 22'
    );
    expect(prepared).toBe(source);
  });

  test('test_prepare_bindings_refuses_namespace_outside_declarator', () => {
    const source = `${CPP_HEADER}callback(rt, namespace);\n`;
    const { status, stderr, prepared } = prepare(source, 'paykit.cpp');
    expect(status).toBe(1);
    expect(stderr).toContain(
      'cppKeywordNames: paykit.cpp: C++ keyword `namespace` used as a name at line 6'
    );
    expect(prepared).toBe(source);
  });
});

// As ubrn 0.29.3-1 reads the vtable of WalletHomeserver, whose `delete`
// TypeScript registers as `delete_`, with the other literals around it.
const CPP_PROPERTY_KEYS = `if (!jsValue.isObject()) {
  throw jsi::JSError(rt, "Expected an object for the vtable");
}
rsObject.get = makeCallbackFunction(
      rt, callInvoker, jsObject.getProperty(rt, "get")
    );
rsObject.delete_ = makeCallbackFunction(
      rt, callInvoker, jsObject.getProperty(rt, "delete")
    );
`;
const CPP_PROPERTY_KEYS_PREPARED = CPP_PROPERTY_KEYS.replace(
  '"delete"',
  '"delete_"'
);

describe('prepare-bindings cppPropertyKeys', () => {
  test('test_prepare_bindings_escapes_typescript_keyword_property_keys', () => {
    const { status, prepared } = prepare(
      CPP_HEADER + CPP_PROPERTY_KEYS,
      'paykit.cpp'
    );
    expect(status).toBe(0);
    expect(prepared).toBe(MARKER + CPP_HEADER + CPP_PROPERTY_KEYS_PREPARED);
  });

  test('test_prepare_bindings_cpp_property_keys_is_idempotent', () => {
    const source = MARKER + CPP_HEADER + CPP_PROPERTY_KEYS_PREPARED;
    const { status, prepared } = prepare(source, 'paykit.cpp');
    expect(status).toBe(0);
    expect(prepared).toBe(source);
  });

  test('test_prepare_bindings_keeps_typescript_keywords_in_comments', () => {
    const source = `${CPP_HEADER}// Looks up "delete" as "delete_".\n${CPP_PROPERTY_KEYS_PREPARED}`;
    const { status, prepared } = prepare(source, 'paykit.cpp');
    expect(status).toBe(0);
    expect(prepared).toBe(MARKER + source);
  });

  test('test_prepare_bindings_keeps_typescript_keywords_in_broken_literals', () => {
    // As clang-format breaks a function's exported name that ends in a keyword.
    const source = `${CPP_HEADER}props["ubrn_uniffi_paykit_fn_method_nativewallet_message_delivery_after_"
      "try"] = jsi::Function::createFromHostFunction(rt);
${CPP_PROPERTY_KEYS_PREPARED}`;
    const { status, prepared } = prepare(source, 'paykit.cpp');
    expect(status).toBe(0);
    expect(prepared).toBe(MARKER + source);
  });

  test('test_prepare_bindings_refuses_a_broken_typescript_keyword_key', () => {
    const source = `${CPP_HEADER}auto value = jsObject.getProperty(rt, "del"\n    "ete");\n`;
    const { status, stderr, prepared } = prepare(source, 'paykit.cpp');
    expect(status).toBe(1);
    expect(stderr).toContain(
      'cppPropertyKeys: paykit.cpp: TypeScript keyword "delete" outside a property lookup at line 6'
    );
    expect(prepared).toBe(source);
  });

  test('test_prepare_bindings_refuses_unrecognised_typescript_keyword_key', () => {
    const source = `${CPP_HEADER}auto value = jsObject.getProperty(rt,"delete");\n`;
    const { status, stderr, prepared } = prepare(source, 'paykit.cpp');
    expect(status).toBe(1);
    expect(stderr).toContain(
      'cppPropertyKeys: paykit.cpp: TypeScript keyword "delete" outside a property lookup at line 6'
    );
    expect(prepared).toBe(source);
  });
});

// As ubrn 0.29.3-1 imports and calls the wrappers around
// PaymentMethod.selectEndpoints and PaymentMethod.pay.
const RUNTIME_IMPORT = `import {
  FfiConverterInt32,
  uniffiTraitInterfaceCallAsyncWithError,
  uniffiTraitInterfaceCallWithError,
} from 'uniffi-bindgen-react-native';
`;
const PREPARED_IMPORTS = `import {
  FfiConverterInt32,
} from 'uniffi-bindgen-react-native';
import { uniffiTraitInterfaceCallAsyncWithError, uniffiTraitInterfaceCallWithError } from '../hostCallbacks';
`;
const CALLS = `      uniffiTraitInterfaceCallWithError(
        /*makeCall:*/ uniffiMakeCall,
        /*handleSuccess:*/ uniffiHandleSuccess,
        /*handleError:*/ uniffiHandleError,
        /*isErrorType:*/ MethodError.instanceOf,
        /*lowerError:*/ FfiConverterTypeMethodError.lower.bind(
          FfiConverterTypeMethodError
        ),
        /*lowerString:*/ FfiConverterString.lower
      );
      const uniffiForeignFuture = uniffiTraitInterfaceCallAsyncWithError(
        /*makeCall:*/ uniffiMakeCall,
        /*handleSuccess:*/ uniffiHandleSuccess,
        /*handleError:*/ uniffiHandleError,
        /*isErrorType:*/ MethodError.instanceOf,
        /*lowerError:*/ FfiConverterTypeMethodError.lower.bind(
          FfiConverterTypeMethodError
        ),
        /*lowerString:*/ FfiConverterString.lower
      );
`;

describe('prepare-bindings hostCallbackGuards', () => {
  test('test_prepare_bindings_guards_host_callbacks', () => {
    const { status, prepared } = prepare(RUNTIME_IMPORT + CALLS, 'paykit.ts');
    expect(status).toBe(0);
    expect(prepared).toBe(MARKER + PREPARED_IMPORTS + CALLS);
  });

  test('test_prepare_bindings_host_callback_guards_is_idempotent', () => {
    const source = MARKER + PREPARED_IMPORTS + CALLS;
    const { status, prepared } = prepare(source, 'paykit.ts');
    expect(status).toBe(0);
    expect(prepared).toBe(source);
  });

  test('test_prepare_bindings_refuses_unknown_callback_wrapper', () => {
    const source = `${RUNTIME_IMPORT}${CALLS}uniffiTraitInterfaceCallBlocking(uniffiMakeCall);\n`;
    const { status, stderr, prepared } = prepare(source, 'paykit.ts');
    expect(status).toBe(1);
    expect(stderr).toContain(
      'hostCallbackGuards: paykit.ts: unknown callback wrapper uniffiTraitInterfaceCallBlocking'
    );
    expect(prepared).toBe(source);
  });

  test('test_prepare_bindings_refuses_aliased_callback_wrapper', () => {
    const source =
      RUNTIME_IMPORT.replace(
        '  uniffiTraitInterfaceCallWithError,',
        '  uniffiTraitInterfaceCallWithError as callWithError,'
      ) + CALLS;
    const { status, stderr, prepared } = prepare(source, 'paykit.ts');
    expect(status).toBe(1);
    expect(stderr).toContain(
      'hostCallbackGuards: paykit.ts: a callback wrapper imported in an unrecognised form'
    );
    expect(prepared).toBe(source);
  });

  test('test_prepare_bindings_refuses_qualified_callback_wrapper', () => {
    const source = `${RUNTIME_IMPORT}${CALLS}runtime.uniffiTraitInterfaceCallWithError(uniffiMakeCall);\n`;
    const { status, stderr } = prepare(source, 'paykit.ts');
    expect(status).toBe(1);
    expect(stderr).toContain(
      'hostCallbackGuards: paykit.ts: a callback wrapper used through an object'
    );
  });

  test('test_prepare_bindings_refuses_namespace_import', () => {
    const source = `import * as runtime from 'uniffi-bindgen-react-native';\n${RUNTIME_IMPORT}${CALLS}`;
    const { status, stderr } = prepare(source, 'paykit.ts');
    expect(status).toBe(1);
    expect(stderr).toContain(
      'hostCallbackGuards: paykit.ts: a module imported other than by name'
    );
  });

  test('test_prepare_bindings_refuses_other_host_callbacks_import', () => {
    const source = `${PREPARED_IMPORTS.replace(
      ', uniffiTraitInterfaceCallWithError',
      ''
    )}${CALLS}`;
    const { status, stderr } = prepare(source, 'paykit.ts');
    expect(status).toBe(1);
    expect(stderr).toContain(
      'hostCallbackGuards: paykit.ts: unexpected import'
    );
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

describe('prepare-bindings redactWalletValues', () => {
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
      'redactWalletValues: paykit.ts: the converter for MethodProof is not in a recognised form'
    );
    expect(prepared).toBe(source);
  });

  test('test_prepare_bindings_refuses_converter_for_unknown_type', () => {
    const source = VALUES + converter('Mystery');
    const { status, stderr } = prepare(source, 'paykit.ts');
    expect(status).toBe(1);
    expect(stderr).toContain(
      'redactWalletValues: paykit.ts: a converter for Mystery, not a record or an enum'
    );
  });

  test('test_prepare_bindings_refuses_record_without_converter', () => {
    const source = VALUES + record('RequestDraft');
    const { status, stderr } = prepare(source, 'paykit.ts');
    expect(status).toBe(1);
    expect(stderr).toContain(
      'redactWalletValues: paykit.ts: no converter to redact for RequestDraft'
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
      'redactWalletValues: paykit.ts: an error is given a message at line'
    );
  });

  test('test_prepare_bindings_refuses_thrown_object', () => {
    const source = `${VALUES}class Thrown extends UniffiThrownObject<Wallet> {}\n`;
    const { status, stderr } = prepare(source, 'paykit.ts');
    expect(status).toBe(1);
    expect(stderr).toContain(
      'redactWalletValues: paykit.ts: an object is thrown as an error'
    );
  });
});
