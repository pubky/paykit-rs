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
    expect(prepared).toBe(IMPORTS + PREPARED);
  });

  test('test_prepare_bindings_is_idempotent', () => {
    const { status, prepared } = prepare(IMPORTS + PREPARED);
    expect(status).toBe(0);
    expect(prepared).toBe(IMPORTS + PREPARED);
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
    expect(prepared).toBe(CPP_HEADER + CPP_PREPARED);
  });

  test('test_prepare_bindings_cpp_keyword_names_is_idempotent', () => {
    const { status, prepared } = prepare(
      CPP_HEADER + CPP_PREPARED,
      'paykit.cpp'
    );
    expect(status).toBe(0);
    expect(prepared).toBe(CPP_HEADER + CPP_PREPARED);
  });

  test('test_prepare_bindings_keeps_namespace_declarations', () => {
    const source = `${CPP_HEADER}namespace uniffi::paykit::cb {
static void cleanup() = delete;
static void* self() { return this; }
} // namespace uniffi::paykit::cb
`;
    const { status, prepared } = prepare(source, 'paykit.hpp');
    expect(status).toBe(0);
    expect(prepared).toBe(source);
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
