import { spawnSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { load } from 'js-yaml';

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
  const { android } = load(read(packageDir, 'ubrn.config.yaml')) as {
    android: { apiLevel: number };
  };

  test('test_example_min_sdk_matches_android_api_level', () => {
    // The example app runs the libpaykit.so built for this API level.
    expect(read(packageDir, 'example/android/build.gradle')).toMatch(
      new RegExp(`^\\s+minSdkVersion = ${android.apiLevel}$`, 'm')
    );
  });

  test('test_android_api_level_matches_build_android_script', () => {
    // libpaykit.so is built for this API level, so the package must not
    // fall back to a lower minSdk.
    const buildAndroid = read(repoRoot, 'paykit-ffi/build_android.sh');
    const expected = buildAndroid.match(/--platform (\d+)/)?.[1];
    expect(expected).toBeDefined();
    expect(String(android.apiLevel)).toBe(expected);
    expect(read(packageDir, 'android/gradle.properties')).toContain(
      `ReactNativePaykit_minSdkVersion=${expected}\n`
    );
  });

  test('test_android_min_sdk_never_falls_below_the_package_floor', () => {
    // An app's lower ext.minSdkVersion (24 in a default React Native app)
    // must not lower the library's, so the app's manifest merger refuses it.
    const gradle = read(packageDir, 'android/build.gradle');
    expect(gradle).toMatch(/^\s+minSdkVersion paykitMinSdkVersion\(\)$/m);
    expect(gradle).toContain(
      'def required = project.properties["ReactNativePaykit_minSdkVersion"].toInteger()'
    );
    expect(gradle).toContain(
      'Math.max(required, getExtOrIntegerDefault("minSdkVersion") as Integer)'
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
    const { name, version } = JSON.parse(read(packageDir, 'package.json'));
    const lock = JSON.parse(read(packageDir, 'package-lock.json'));
    // `npm run example:refresh` rewrites a stale entry for the packed package.
    const exampleLock = JSON.parse(
      read(packageDir, 'example/package-lock.json')
    );
    expect(expected).toBeDefined();
    expect(version).toBe(expected);
    expect(lock.version).toBe(expected);
    expect(lock.packages[''].version).toBe(expected);
    expect(exampleLock.packages[`node_modules/${name}`].version).toBe(expected);
  });
});

describe('npm publish workflow', () => {
  type Job = {
    needs?: string | string[];
    permissions?: Record<string, string>;
    steps: { uses?: string; run?: string }[];
  };
  const workflow = load(
    read(repoRoot, '.github/workflows/npm-publish.yml')
  ) as { permissions?: Record<string, string>; jobs: Record<string, Job> };

  test('test_publish_job_with_id_token_runs_no_dependency_code', () => {
    // Any step of a job with `id-token: write` can mint an OIDC token, which
    // signs provenance or publishes under npm trusted publishing. Only the
    // publish job holds it, and it only publishes the packed tarball.
    expect(workflow.permissions?.['id-token']).toBeUndefined();
    const withIdToken = Object.entries(workflow.jobs).filter(
      ([, job]) => job.permissions?.['id-token'] === 'write'
    );
    expect(withIdToken.map(([name]) => name)).toEqual(['publish']);
    for (const [, job] of withIdToken) {
      for (const { uses, run } of job.steps) {
        expect(uses ?? '').not.toMatch(/^actions\/checkout@/);
        expect(run ?? '').not.toMatch(/\bnpm (?:ci|install|i|run|pack)\b/);
      }
    }
  });

  test('test_package_job_checks_contents_before_packing', () => {
    const { package: pack, publish } = workflow.jobs;
    expect(pack!.permissions).toEqual({ contents: 'read' });
    const runs = pack!.steps.flatMap(({ run }) => (run ? [run] : []));
    const check = runs.indexOf('npm run pack:check');
    const packStep = runs.findIndex((run) => /\bnpm pack\b/.test(run));
    expect(check).toBeGreaterThanOrEqual(0);
    expect(packStep).toBeGreaterThan(check);
    expect(publish!.needs).toContain('package');
  });
});

describe('iOS build', () => {
  test('test_ios_deployment_target_matches_build_ios_script', () => {
    const buildIos = read(repoRoot, 'paykit-ffi/build_ios.sh');
    const expected = buildIos.match(/IPHONEOS_DEPLOYMENT_TARGET=([\d.]+)/)?.[1];
    const { scripts } = JSON.parse(read(packageDir, 'package.json'));
    expect(expected).toBeDefined();
    const iosBuilds = Object.values<string>(scripts).filter((script) =>
      script.includes('ubrn build ios')
    );
    expect(iosBuilds).toHaveLength(2);
    for (const script of iosBuilds) {
      expect(script).toContain(`IPHONEOS_DEPLOYMENT_TARGET=${expected} `);
    }
  });

  test('test_ios_simulator_builds_are_arm64_only', () => {
    // The XCFramework has no x86_64 simulator slice, so simulator builds
    // that also build x86_64 fail to link.
    for (const config of ['ubrn.config.yaml', 'ubrn.test-wallet.config.yaml']) {
      expect(read(packageDir, config)).not.toContain('x86_64-apple-ios');
    }
    expect(read(packageDir, 'example/ios/Podfile')).toMatch(
      /'EXCLUDED_ARCHS\[sdk=iphonesimulator\*\]'[\s\S]*= 'x86_64'/
    );
    const workflow = read(repoRoot, '.github/workflows/react-native.yml');
    const simulatorBuilds = workflow
      .split(/\n\s*\n/)
      .filter((block) => /xcodebuild[\s\S]*-sdk iphonesimulator/.test(block));
    expect(simulatorBuilds).not.toHaveLength(0);
    for (const block of simulatorBuilds) {
      expect(block).toContain('ARCHS=arm64');
    }
  });

  test('test_example_ios_deployment_target_covers_the_xcframework', () => {
    const buildIos = read(repoRoot, 'paykit-ffi/build_ios.sh');
    const minimum = Number(
      buildIos.match(/IPHONEOS_DEPLOYMENT_TARGET=([\d.]+)/)?.[1]
    );
    const targets = [
      ...read(
        packageDir,
        'example/ios/PaykitExample.xcodeproj/project.pbxproj'
      ).matchAll(/IPHONEOS_DEPLOYMENT_TARGET = ([\d.]+);/g),
    ].map((match) => Number(match[1]));
    expect(targets.length).toBeGreaterThan(0);
    for (const target of targets) {
      expect(target).toBeGreaterThanOrEqual(minimum);
    }
  });

  test('test_ios_smoke_streams_info_level_logs', () => {
    // React Native logs console.log at the os_log Info level, which
    // `log stream` leaves out by default.
    expect(read(packageDir, 'example/scripts/ios-smoke.sh')).toMatch(
      /log stream --level info /
    );
  });
});

describe('example tarball install', () => {
  test('test_example_lock_has_no_tarball_integrity', () => {
    // With an integrity, npm installs the cached tarball for that hash instead
    // of the freshly packed one, so the example would run stale natives.
    const lock = JSON.parse(read(packageDir, 'example/package-lock.json'));
    const entry = lock.packages['node_modules/@synonymdev/react-native-paykit'];
    expect(entry.resolved).toBe(
      'file:tarballs/synonymdev-react-native-paykit.tgz'
    );
    expect(entry).not.toHaveProperty('integrity');
  });
});

describe('Test wallet build', () => {
  const FEATURE = ['--features', 'test-wallet'];

  test('test_test_wallet_config_differs_only_by_the_feature', () => {
    // The example's smoke must test the same build as the package, plus the
    // test checkout.
    const production = load(read(packageDir, 'ubrn.config.yaml')) as Record<
      string,
      { cargoExtras?: string[] }
    >;
    const testWallet = load(
      read(packageDir, 'ubrn.test-wallet.config.yaml')
    ) as typeof production;
    for (const platform of ['ios', 'android']) {
      expect(testWallet[platform]!.cargoExtras).toEqual([
        ...production[platform]!.cargoExtras!,
        ...FEATURE,
      ]);
      testWallet[platform]!.cargoExtras = production[platform]!.cargoExtras;
    }
    expect(testWallet).toEqual(production);
  });

  test('test_test_wallet_builds_use_the_test_wallet_config', () => {
    const { scripts } = JSON.parse(read(packageDir, 'package.json'));
    for (const platform of ['ios', 'android']) {
      expect(scripts[`build:${platform}:test-wallet`]).toContain(
        `ubrn build ${platform} --config ubrn.test-wallet.config.yaml `
      );
      // The same post steps as the production build.
      expect(scripts[`postbuild:${platform}:test-wallet`]).toBe(
        scripts[`postbuild:${platform}`]
      );
    }
  });

  test('test_only_the_smoke_jobs_build_the_test_wallet', () => {
    // The example app runs the test checkout, which only a test-wallet build
    // exports. The package checks build what npm would publish.
    const { jobs } = load(
      read(repoRoot, '.github/workflows/react-native.yml')
    ) as { jobs: Record<string, { steps: { run?: string }[] }> };
    const builds = (job: string) =>
      jobs[job]!.steps.flatMap(({ run }) =>
        run?.startsWith('npm run build:') ? [run] : []
      );
    expect(builds('smoke')).toEqual([
      'npm run build:android:test-wallet -- --targets x86_64',
    ]);
    expect(builds('smoke-ios')).toEqual([
      'npm run build:ios:test-wallet -- --sim-only',
    ]);
    expect(builds('android')).toEqual(['npm run build:android']);
    expect(builds('ios')).toEqual(['npm run build:ios']);
  });

  test('test_pack_check_finds_every_test_wallet_export', () => {
    // pack-check.mjs refuses generated bindings that call these.
    const script = path.join(packageDir, 'scripts', 'pack-check.mjs');
    const probe = `
      import { readFileSync } from 'node:fs';
      import { testWalletExports } from ${JSON.stringify(script)};
      const pattern = testWalletExports(readFileSync(process.argv[1], 'utf8'));
      const names = JSON.parse(process.argv[2]);
      console.log(JSON.stringify(names.map((name) => pattern.test(name))));
    `;
    const names = [
      'ubrn_uniffi_paykit_fn_func_enrolled_test_checkout',
      'uniffi_paykit_fn_func_test_callback_answers',
      'uniffi_paykit_fn_func_test_method_answers',
      'uniffi_paykit_fn_func_test_outside_text_error',
      'uniffi_paykit_fn_method_checkoutfixture_host',
      'uniffi_paykit_fn_free_checkoutfixture',
      // Production names.
      'uniffi_paykit_fn_method_wallethost_complete_enrollment',
      'uniffi_paykit_fn_constructor_methodtransfer_new',
    ];
    const result = spawnSync(
      process.execPath,
      [
        '--input-type=module',
        '-e',
        probe,
        path.join(repoRoot, 'paykit-ffi/tests/hosts/checkout.rs'),
        JSON.stringify(names),
      ],
      { encoding: 'utf8' }
    );
    expect(result.stderr).toBe('');
    expect(JSON.parse(result.stdout)).toEqual([
      true,
      true,
      true,
      true,
      true,
      true,
      false,
      false,
    ]);
  });

  test('test_pack_check_finds_test_wallet_exports_in_native_libraries', () => {
    // pack-check.mjs also refuses a packed libpaykit.so or libpaykit.a that
    // exports one, as a test-wallet Android build next to a production iOS
    // build leaves them.
    const script = path.join(packageDir, 'scripts', 'pack-check.mjs');
    const probe = `
      import { readFileSync } from 'node:fs';
      import { namesTestWalletExport, testWalletExports } from ${JSON.stringify(script)};
      const pattern = testWalletExports(readFileSync(process.argv[1], 'utf8'));
      const libraries = JSON.parse(process.argv[2]);
      console.log(JSON.stringify(libraries.map((names) =>
        namesTestWalletExport(Buffer.from(names, 'latin1'), pattern)
      )));
    `;
    // Symbol string tables between binary bytes: ELF names have no prefix,
    // Mach-O names a leading underscore.
    const table = (...names: string[]) =>
      `\x7fELF\x02\x01\x00\xff${names.join('\x00')}\x00\x8b`;
    const libraries = [
      table(
        'uniffi_paykit_fn_method_wallethost_complete_enrollment',
        'uniffi_paykit_fn_func_enrolled_test_checkout'
      ),
      table('_uniffi_paykit_fn_method_checkoutfixture_host'),
      table('_uniffi_paykit_fn_free_checkoutfixture'),
      // Production names only.
      table(
        'uniffi_paykit_fn_method_wallethost_complete_enrollment',
        '_uniffi_paykit_fn_constructor_methodtransfer_new'
      ),
    ];
    const result = spawnSync(
      process.execPath,
      [
        '--input-type=module',
        '-e',
        probe,
        path.join(repoRoot, 'paykit-ffi/tests/hosts/checkout.rs'),
        JSON.stringify(libraries),
      ],
      { encoding: 'utf8' }
    );
    expect(result.stderr).toBe('');
    expect(JSON.parse(result.stdout)).toEqual([true, true, true, false]);
  });
});
