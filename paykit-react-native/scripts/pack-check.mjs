// Check what `npm pack` would publish: the prebuilt iOS XCFramework and
// Android libraries, the C++ and TypeScript sources and the compiled lib/.
// Every generated binding must have been prepared by prepare-bindings.mjs,
// and no binding or native library may come from a test-wallet or a
// local-dispatch build (`build:*:test-wallet`, `build:*:local-dispatch`).
// Run `npm run build:native` first. Prints the file list and the sizes.
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  XCFRAMEWORK,
  packJson,
  packageDir,
  repoRoot,
  ubrnConfig,
} from './lib.mjs';
import { MARKER } from './prepare-bindings.mjs';

const REQUIRED = [
  'package.json',
  'ReactNativePaykit.podspec',
  `${XCFRAMEWORK}/Info.plist`,
  `${XCFRAMEWORK}/ios-arm64/libpaykit.a`,
  `${XCFRAMEWORK}/ios-arm64-simulator/libpaykit.a`,
  ...ubrnConfig().android.targets.map(
    (abi) => `android/src/main/jniLibs/${abi}/libpaykit.so`
  ),
  'android/build.gradle',
  'android/CMakeLists.txt',
  'cpp/synonymdev-react-native-paykit.cpp',
  'cpp/generated/paykit.cpp',
  'cpp/generated/paykit.hpp',
  'ios/ReactNativePaykit.mm',
  'src/index.tsx',
  'src/generated/paykit.ts',
  'lib/module/index.js',
  'lib/typescript/src/index.d.ts',
];
// Build output, tests and repository-only tooling.
const FORBIDDEN = [
  'android/build/',
  'android/.cxx/',
  'android-check/',
  'example/',
  'node_modules/',
  'scripts/',
  'src/__tests__/',
];

// The test-wallet feature exports the items of this file: the test checkout
// and the host-test helpers (paykit-ffi/src/lib.rs).
const TEST_WALLET_SOURCE = path.join(
  repoRoot,
  'paykit-ffi',
  'tests',
  'hosts',
  'checkout.rs'
);

/**
 * A pattern for the UniFFI scaffolding names of every item that
 * `checkout.rs` exports: `uniffi_paykit_fn_func_<function>` for a function,
 * and `uniffi_paykit_fn_<kind>_<object>` for an object's constructors,
 * methods, clone and free. The TypeScript and the C++ bindings call them
 * by these names, the TypeScript with a `ubrn_` prefix.
 */
function testWalletExports(source) {
  const functions = [
    ...source.matchAll(
      /^#\[uniffi::export\b[^\]]*\]\npub (?:async )?fn (\w+)/gm
    ),
  ].map((match) => `func_${match[1]}`);
  const objects = [
    ...source.matchAll(/^#\[derive\(uniffi::Object\)\]\npub struct (\w+)/gm),
  ].map((match) => `[a-z]+_${match[1].toLowerCase()}`);
  if (functions.length === 0 || objects.length === 0) {
    throw new Error(
      'found no exported function or object in the test-wallet source'
    );
  }
  return new RegExp(
    String.raw`uniffi_paykit_fn_(?:${[...functions, ...objects].join('|')})`
  );
}

/**
 * The UniFFI scaffolding names of the one item the local-dispatch feature
 * exports, `WalletHost::new_local_development`
 * (paykit-ffi/src/local_dispatch.rs).
 */
const LOCAL_DISPATCH_EXPORT =
  /uniffi_paykit_(?:fn|checksum)_constructor_wallethost_new_local_development/;

/**
 * A pattern for every export that only a development build has, given the
 * source of `checkout.rs`.
 */
export function developmentExports(testWalletSource) {
  return new RegExp(
    `${testWalletExports(testWalletSource).source}|${LOCAL_DISPATCH_EXPORT.source}`
  );
}

/**
 * Whether a native library names a development-only export. Such a name is
 * stored as plain text in the symbol string table of each packed format:
 * the ELF `.dynstr` of `libpaykit.so`, which stripping keeps, and the Mach-O
 * string tables in the XCFramework's `libpaykit.a`. Scanning the bytes reads
 * both formats on every runner, with no `nm` that has to know them, and
 * finds every name `nm` would list.
 */
export function namesDevelopmentExport(bytes, developmentExport) {
  return developmentExport.test(bytes.toString('latin1'));
}

function checkPack() {
  const pack = packJson(['--dry-run']);
  const files = pack.files.map((file) => file.path).sort();

  for (const file of files) {
    console.log(file);
  }
  const megabytes = (bytes) => `${(bytes / 1024 / 1024).toFixed(1)} MB`;
  console.log(
    `${pack.filename}: ${files.length} files, tarball ${megabytes(pack.size)}, unpacked ${megabytes(pack.unpackedSize)}`
  );

  const missing = REQUIRED.filter((file) => !files.includes(file));
  const forbidden = files.filter((file) =>
    FORBIDDEN.some((prefix) => file.startsWith(prefix))
  );
  const generated = files
    .filter((file) => /^(?:src|cpp)\/generated\/.*\.(?:ts|cpp|hpp)$/.test(file))
    .map((file) => ({
      file,
      source: readFileSync(path.join(packageDir, file), 'utf8'),
    }));
  const unprepared = generated
    .filter(({ source }) => !source.startsWith(`${MARKER}\n`))
    .map(({ file }) => file);
  const developmentExport = developmentExports(
    readFileSync(TEST_WALLET_SOURCE, 'utf8')
  );
  const development = [
    ...generated
      .filter(({ source }) => developmentExport.test(source))
      .map(({ file }) => file),
    ...files
      .filter((file) => /\.(?:a|so)$/.test(file))
      .filter((file) =>
        namesDevelopmentExport(
          readFileSync(path.join(packageDir, file)),
          developmentExport
        )
      ),
  ];
  const problems = [
    ...missing.map((file) => `missing: ${file}`),
    ...forbidden.map((file) => `must not be packed: ${file}`),
    ...unprepared.map(
      (file) => `not prepared by prepare-bindings.mjs: ${file}`
    ),
    ...development.map(
      (file) =>
        `from a test-wallet or local-dispatch build, run \`npm run build:native\`: ${file}`
    ),
  ];
  if (problems.length > 0) {
    problems.forEach((problem) => console.error(problem));
    process.exit(1);
  }
}

// Run as a script, not when a test imports its helpers.
if (process.argv[1] === fileURLToPath(import.meta.url)) {
  checkPack();
}
