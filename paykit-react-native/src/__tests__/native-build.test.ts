import { spawnSync } from 'node:child_process';
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import os from 'node:os';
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
    environment?: string;
    permissions?: Record<string, string>;
    steps: { uses?: string; with?: Record<string, unknown>; run?: string }[];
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

  test('test_publish_job_uses_trusted_publishing_only', () => {
    // With a registry-url, setup-node writes a token placeholder that npm sends
    // when no trusted publisher matches, which hides the missing login.
    const publish = workflow.jobs.publish!;
    expect(JSON.stringify(publish)).not.toMatch(
      /\bsecrets\b|NODE_AUTH_TOKEN|NPM_TOKEN|NPM_CONFIG_/
    );
    const setupNode = publish.steps.find(({ uses }) =>
      uses?.startsWith('actions/setup-node@')
    );
    expect(setupNode).toBeDefined();
    expect(setupNode!.with).not.toHaveProperty('registry-url');
    // npm's trusted publisher names this environment, whose deployment rule
    // limits publishing to release tags.
    expect(publish.environment).toBe('npm');
  });

  test('test_node_version_ships_npm_with_trusted_publishing', () => {
    // Trusted publishing needs npm 11.5.1, first shipped with Node 24.5.0. The
    // publish job takes its Node version from .nvmrc through the package job.
    const version = read(packageDir, '.nvmrc').trim();
    expect(version).toMatch(/^\d+\.\d+\.\d+$/);
    const [major, minor] = version.split('.').map(Number);
    expect(major! > 24 || (major === 24 && minor! >= 5)).toBe(true);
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

  test('test_manual_publish_checks_contents_first', () => {
    // npm runs prepublishOnly when it publishes this directory, but not for
    // `npm pack` or for a packed tarball, which the workflow publishes.
    const { scripts } = JSON.parse(read(packageDir, 'package.json'));
    expect(scripts.prepublishOnly).toBe('npm run pack:check');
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
    expect(iosBuilds).toHaveLength(3);
    for (const script of iosBuilds) {
      expect(script).toContain(`IPHONEOS_DEPLOYMENT_TARGET=${expected} `);
    }
  });

  test('test_ios_simulator_builds_are_arm64_only', () => {
    // The XCFramework has no x86_64 simulator slice, so simulator builds
    // that also build x86_64 fail to link.
    for (const config of [
      'ubrn.config.yaml',
      'ubrn.test-wallet.config.yaml',
      'ubrn.local-dispatch.config.yaml',
    ]) {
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

describe.each(['test-wallet', 'local-dispatch'])('%s build', (feature) => {
  test('test_development_config_differs_only_by_the_feature', () => {
    // What is tested against a development build must hold for the package:
    // the same build, plus what the feature adds.
    const production = load(read(packageDir, 'ubrn.config.yaml')) as Record<
      string,
      { cargoExtras?: string[] }
    >;
    const development = load(
      read(packageDir, `ubrn.${feature}.config.yaml`)
    ) as typeof production;
    for (const platform of ['ios', 'android']) {
      expect(development[platform]!.cargoExtras).toEqual([
        ...production[platform]!.cargoExtras!,
        '--features',
        feature,
      ]);
      development[platform]!.cargoExtras = production[platform]!.cargoExtras;
    }
    expect(development).toEqual(production);
  });

  test('test_development_builds_use_the_config_of_the_feature', () => {
    const { scripts } = JSON.parse(read(packageDir, 'package.json'));
    for (const platform of ['ios', 'android']) {
      expect(scripts[`build:${platform}:${feature}`]).toContain(
        `ubrn build ${platform} --config ubrn.${feature}.config.yaml `
      );
      // The same post steps as the production build.
      expect(scripts[`postbuild:${platform}:${feature}`]).toBe(
        scripts[`postbuild:${platform}`]
      );
    }
  });
});

describe('Test wallet build', () => {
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

  test('test_pack_check_finds_every_development_export', () => {
    // pack-check.mjs refuses generated bindings that call these.
    const script = path.join(packageDir, 'scripts', 'pack-check.mjs');
    const probe = `
      import { readFileSync } from 'node:fs';
      import { developmentExports } from ${JSON.stringify(script)};
      const pattern = developmentExports(readFileSync(process.argv[1], 'utf8'));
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
      'ubrn_uniffi_paykit_fn_constructor_wallethost_new_local_development',
      '_uniffi_paykit_fn_constructor_wallethost_new_local_development',
      'uniffi_paykit_checksum_constructor_wallethost_new_local_development',
      // Production names.
      'uniffi_paykit_fn_method_wallethost_complete_enrollment',
      'uniffi_paykit_fn_constructor_methodtransfer_new',
      'uniffi_paykit_fn_constructor_wallethost_new',
      'uniffi_paykit_checksum_constructor_wallethost_new',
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
      ...Array(9).fill(true),
      ...Array(4).fill(false),
    ]);
  });

  test('test_pack_check_finds_development_exports_in_native_libraries', () => {
    // pack-check.mjs also refuses a packed libpaykit.so or libpaykit.a that
    // exports one, as a test-wallet Android build next to a production iOS
    // build leaves them.
    const script = path.join(packageDir, 'scripts', 'pack-check.mjs');
    const probe = `
      import { readFileSync } from 'node:fs';
      import { developmentExports, namesDevelopmentExport } from ${JSON.stringify(script)};
      const pattern = developmentExports(readFileSync(process.argv[1], 'utf8'));
      const libraries = JSON.parse(process.argv[2]);
      console.log(JSON.stringify(libraries.map((names) =>
        namesDevelopmentExport(Buffer.from(names, 'latin1'), pattern)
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
      table('_uniffi_paykit_fn_constructor_wallethost_new_local_development'),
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
    expect(JSON.parse(result.stdout)).toEqual([true, true, true, true, false]);
  });
});

describe('Local dispatch build', () => {
  test('test_local_dispatch_constructor_keeps_the_name_the_checks_look_for', () => {
    // pack-check.mjs and paykit-ffi/build.sh look for the exported name, so
    // after a rename they would pass every build.
    const source = read(repoRoot, 'paykit-ffi/src/local_dispatch.rs');
    expect(source).toMatch(/^impl WalletHost \{$/m);
    expect(source).toMatch(/^ +pub fn new_local_development\($/m);
  });

  test('test_no_workflow_or_build_script_turns_on_local_dispatch', () => {
    // As a cargo feature, in the config that names it or as an npm script.
    const workflows = path.join(repoRoot, '.github/workflows');
    const files = [
      ...readdirSync(workflows).map((file) => path.join(workflows, file)),
      ...['build.sh', 'build_ios.sh', 'build_android.sh'].map((file) =>
        path.join(repoRoot, 'paykit-ffi', file)
      ),
    ];
    const naming = files.filter((file) =>
      /^(?!\s*#).*\blocal-dispatch\b/m.test(read(file))
    );
    expect(naming).toEqual([]);
  });
});

describe('Release workflows', () => {
  type Step = { name?: string; env?: Record<string, string>; run?: string };
  type Workflow = { jobs: Record<string, { steps: Step[] }> };

  function step(file: string, job: string, name: string): Step {
    const workflow = load(
      read(repoRoot, '.github/workflows', file)
    ) as Workflow;
    const found = workflow.jobs[job]!.steps.find((s) => s.name === name);
    expect(found?.run).toBeDefined();
    return found!;
  }

  // Runs a step's script as GitHub runs a bash step, in `cwd`, with only
  // `env` and a scratch GITHUB_OUTPUT. Git reads no user or system config.
  function run(script: string, cwd: string, env: Record<string, string>) {
    const output = path.join(cwd, '.github-output');
    writeFileSync(output, '');
    const result = spawnSync(
      'bash',
      ['--noprofile', '--norc', '-eo', 'pipefail', '-c', script],
      {
        cwd,
        encoding: 'utf8',
        env: {
          PATH: process.env.PATH,
          HOME: cwd,
          GIT_CONFIG_GLOBAL: '/dev/null',
          GIT_CONFIG_NOSYSTEM: '1',
          GITHUB_OUTPUT: output,
          ...env,
        },
      }
    );
    return { ...result, output: readFileSync(output, 'utf8') };
  }

  function git(cwd: string, ...args: string[]): string {
    const result = spawnSync('git', args, {
      cwd,
      encoding: 'utf8',
      env: {
        PATH: process.env.PATH,
        HOME: cwd,
        GIT_CONFIG_GLOBAL: '/dev/null',
        GIT_CONFIG_NOSYSTEM: '1',
        GIT_AUTHOR_NAME: 'Test',
        GIT_AUTHOR_EMAIL: 'test@example.invalid',
        GIT_COMMITTER_NAME: 'Test',
        GIT_COMMITTER_EMAIL: 'test@example.invalid',
      },
    });
    expect(result.status).toBe(0);
    return result.stdout.trim();
  }

  let dirs: string[] = [];
  function scratch(): string {
    const dir = mkdtempSync(path.join(os.tmpdir(), 'paykit-release-'));
    dirs.push(dir);
    return dir;
  }
  afterEach(() => {
    for (const dir of dirs) {
      rmSync(dir, { recursive: true, force: true });
    }
    dirs = [];
  });

  // A repository whose tag v0.2.0-rc1 points at its second commit.
  function tagged(): { dir: string; first: string; second: string } {
    const dir = scratch();
    git(dir, 'init', '-q');
    git(dir, 'commit', '-q', '--allow-empty', '-m', 'first');
    const first = git(dir, 'rev-parse', 'HEAD');
    git(dir, 'commit', '-q', '--allow-empty', '-m', 'second');
    const second = git(dir, 'rev-parse', 'HEAD');
    git(dir, 'tag', 'v0.2.0-rc1');
    return { dir, first, second };
  }

  test('test_release_workflows_take_the_release_event_commit', () => {
    // A release made for an existing tag carries the default branch in
    // target_commitish, so both workflows take the event's commit instead.
    for (const file of ['gradle-publish.yml', 'npm-publish.yml']) {
      expect(read(repoRoot, '.github/workflows', file)).not.toContain(
        'github.event.release.target_commitish'
      );
    }
    const gradle = step(
      'gradle-publish.yml',
      'publish',
      'Select the release tag and its commit'
    );
    expect(gradle.env?.EVENT_COMMIT).toBe('${{ github.sha }}');
    expect(gradle.env?.MANUAL_COMMIT).toBe('${{ inputs.commit }}');
    const npm = step(
      'npm-publish.yml',
      'version',
      'Check the tag points at the expected commit'
    );
    expect(npm.env?.EXPECTED_COMMIT).toBe('${{ github.sha }}');
  });

  test('test_gradle_publish_selects_the_commit_of_its_event', () => {
    const { run: script } = step(
      'gradle-publish.yml',
      'publish',
      'Select the release tag and its commit'
    );
    const dir = scratch();
    const sha = 'a'.repeat(40);
    const select = (env: Record<string, string>) =>
      run(script!, dir, {
        REQUESTED: 'v0.2.0-rc1',
        MANUAL_COMMIT: '',
        EVENT_COMMIT: '',
        ...env,
      });

    const release = select({ GITHUB_EVENT_NAME: 'release', EVENT_COMMIT: sha });
    expect(release.status).toBe(0);
    expect(release.output).toContain(`commit=${sha}\n`);
    expect(release.output).toContain('tag=v0.2.0-rc1\n');
    // A manual run takes the SHA its starter gives, never the event's.
    const manual = select({
      GITHUB_EVENT_NAME: 'workflow_dispatch',
      REQUESTED: '0.2.0-rc1',
      MANUAL_COMMIT: sha,
      EVENT_COMMIT: 'b'.repeat(40),
    });
    expect(manual.status).toBe(0);
    expect(manual.output).toContain(`commit=${sha}\n`);
    for (const commit of [
      'master',
      'v0.2.0-rc1',
      'a'.repeat(39),
      'A'.repeat(40),
    ]) {
      const refused = select({
        GITHUB_EVENT_NAME: 'workflow_dispatch',
        MANUAL_COMMIT: commit,
      });
      expect(refused.status).not.toBe(0);
      expect(refused.stderr).toContain('Expected the full 40-hex commit SHA');
    }
    expect(
      select({ GITHUB_EVENT_NAME: 'push', EVENT_COMMIT: sha }).status
    ).not.toBe(0);
  });

  test('test_release_workflows_build_only_the_commit_the_tag_named', () => {
    const scripts = [
      step(
        'gradle-publish.yml',
        'publish',
        'Check the tag points at the expected commit'
      ).run!,
      step(
        'npm-publish.yml',
        'version',
        'Check the tag points at the expected commit'
      ).run!,
    ];
    const { dir, first, second } = tagged();
    git(dir, 'checkout', '-q', 'refs/tags/v0.2.0-rc1');
    for (const script of scripts) {
      expect(run(script, dir, { EXPECTED_COMMIT: second }).status).toBe(0);
      // The tag moved after the release named `first`.
      const moved = run(script, dir, { EXPECTED_COMMIT: first });
      expect(moved.status).not.toBe(0);
      expect(moved.stderr).toContain(`The tag points at ${second}`);
    }
  });

  test('test_packages_compare_swift_sources_only_of_an_unreleased_version', () => {
    const { run: script } = step(
      'packages.yml',
      'swift-package',
      'Check the committed Swift sources of an unreleased version'
    );
    const origin = tagged().dir;
    // A checkout of the workspace at `version` whose Package.swift names
    // `named`, with committed Swift sources equal to the generated ones or not.
    const checkout = (version: string, named: string, same: boolean) => {
      const dir = scratch();
      git(dir, 'init', '-q');
      git(dir, 'remote', 'add', 'origin', origin);
      writeFileSync(
        path.join(dir, 'Cargo.toml'),
        `[workspace.package]\nversion = "${version}"\n`
      );
      writeFileSync(
        path.join(dir, 'Package.swift'),
        `let tag = "${named}"\nlet checksum = "${'0'.repeat(64)}"\n`
      );
      const committed = path.join(dir, 'paykit-ffi/bindings/ios');
      const generated = path.join(dir, 'paykit-ffi/dist/ios/Sources/Paykit');
      mkdirSync(committed, { recursive: true });
      mkdirSync(generated, { recursive: true });
      for (const name of ['Paykit.swift', 'WalletRedaction.swift']) {
        writeFileSync(path.join(committed, name), `// ${name}\n`);
        writeFileSync(
          path.join(generated, name),
          same ? `// ${name}\n` : `// ${name}, newer\n`
        );
      }
      return run(script!, dir, {});
    };

    // Released: the committed sources stay as released.
    expect(checkout('0.2.0-rc1', 'v0.2.0-rc1', false).status).toBe(0);
    // Built but not yet tagged: they must be the generated ones.
    const stale = checkout('0.2.0-rc2', 'v0.2.0-rc2', false);
    expect(stale.status).not.toBe(0);
    expect(stale.stderr).toContain(
      'Paykit.swift differs from the source generated for unreleased v0.2.0-rc2'
    );
    expect(checkout('0.2.0-rc2', 'v0.2.0-rc2', true).status).toBe(0);
    // Package.swift names an earlier release than the workspace version.
    expect(checkout('0.2.0-rc2', 'v0.2.0-rc1', false).status).toBe(0);
  });

  test('test_packages_swift_check_fails_when_it_cannot_read_the_tags', () => {
    const { run: script } = step(
      'packages.yml',
      'swift-package',
      'Check the committed Swift sources of an unreleased version'
    );
    const dir = scratch();
    git(dir, 'init', '-q');
    git(dir, 'remote', 'add', 'origin', path.join(dir, 'missing'));
    writeFileSync(
      path.join(dir, 'Cargo.toml'),
      '[workspace.package]\nversion = "0.2.0-rc2"\n'
    );
    writeFileSync(path.join(dir, 'Package.swift'), 'let tag = "v0.2.0-rc2"\n');
    const result = run(script!, dir, {});
    expect(result.status).not.toBe(0);
    expect(result.stderr).toContain('Could not read whether v0.2.0-rc2 exists');
  });
});
