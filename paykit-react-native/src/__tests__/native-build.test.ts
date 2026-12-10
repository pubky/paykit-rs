import { readFileSync } from 'node:fs';
import path from 'node:path';

// Static checks on the hand-edited native glue and build settings that no
// build checks: they only show up on a device.

const packageDir = path.join(__dirname, '..', '..');
const repoRoot = path.join(packageDir, '..');

function read(...segments: string[]): string {
  return readFileSync(path.join(...segments), 'utf8');
}

describe('Android TurboModule install', () => {
  test('test_cpp_adapter_does_not_read_removed_hybrid_data_field', () => {
    // React Native 0.80 removed CallInvokerHolderImpl.mHybridData, so the
    // ubrn 0.29.3-1 adapter aborts at launch. ubrn.config.yaml keeps the
    // fixed adapter out of regeneration.
    const adapter = read(packageDir, 'android/cpp-adapter.cpp');
    expect(adapter).not.toContain('mHybridData');
    expect(adapter).toContain('holderRef->cthis()');
    expect(read(packageDir, 'ubrn.config.yaml')).toMatch(
      /noOverwrite:[\s\S]*- android\/cpp-adapter\.cpp/
    );
  });

  test('test_android_abis_are_64_bit_while_rust_buffer_uses_size_t', () => {
    // The ubrn 0.29.3-1 runtime declares RustBuffer with size_t fields, but
    // UniFFI's are uint64_t, so the layouts differ on 32-bit ABIs.
    const rustBuffer = read(
      packageDir,
      'node_modules/uniffi-bindgen-react-native/cpp/includes/RustBuffer.h'
    );
    if (!/size_t capacity;/.test(rustBuffer)) {
      return;
    }
    const config = read(packageDir, 'ubrn.config.yaml');
    const androidTargets = config
      .slice(config.indexOf('\nandroid:'))
      .match(/targets:\n((?:\s+(?:#.*|- \S+)\n)+)/)?.[1]
      ?.match(/- \S+/g);
    expect(androidTargets).toEqual(['- arm64-v8a', '- x86_64']);
    expect(read(packageDir, 'android/build.gradle')).toContain(
      'def supported = ["x86_64", "arm64-v8a"]'
    );
  });
});

describe('Android build', () => {
  test('test_android_api_level_matches_build_android_script', () => {
    // libpaykit.so is built for this API level, so the package must not
    // fall back to a lower minSdk.
    const buildAndroid = read(repoRoot, 'paykit-ffi/build_android.sh');
    const expected = buildAndroid.match(/--platform (\d+)/)?.[1];
    expect(expected).toBeDefined();
    expect(read(packageDir, 'ubrn.config.yaml')).toMatch(
      new RegExp(`^  apiLevel: ${expected}$`, 'm')
    );
    expect(read(packageDir, 'android/gradle.properties')).toContain(
      `ReactNativePaykit_minSdkVersion=${expected}\n`
    );
  });
});

describe('Package version', () => {
  test('test_package_version_matches_workspace_version', () => {
    // Every Paykit crate takes its version from the workspace, and the npm
    // package ships the same release.
    const cargo = read(repoRoot, 'Cargo.toml');
    const workspacePackage = cargo.slice(cargo.indexOf('[workspace.package]'));
    const expected = workspacePackage.match(/^version = "([^"]+)"$/m)?.[1];
    const { version } = JSON.parse(read(packageDir, 'package.json'));
    const lock = JSON.parse(read(packageDir, 'package-lock.json'));
    expect(expected).toBeDefined();
    expect(version).toBe(expected);
    expect(lock.version).toBe(expected);
    expect(lock.packages[''].version).toBe(expected);
  });
});

describe('iOS build', () => {
  test('test_ios_deployment_target_matches_build_ios_script', () => {
    const buildIos = read(repoRoot, 'paykit-ffi/build_ios.sh');
    const expected = buildIos.match(/IPHONEOS_DEPLOYMENT_TARGET=([\d.]+)/)?.[1];
    const { scripts } = JSON.parse(read(packageDir, 'package.json'));
    expect(expected).toBeDefined();
    expect(scripts['build:ios:xcframework']).toContain(
      `IPHONEOS_DEPLOYMENT_TARGET=${expected} `
    );
  });
});
