// Runs after `ubrn build android` (the `postbuild:android` npm script) and
// does what ubrn does not: strips every libpaykit.so that ubrn copied into
// android/src/main/jniLibs, as cargo-ndk does when it copies libraries itself
// (ubrn copies them, so the libraries in ../target keep the symbols ubrn
// generates bindings from), and checks that they are 16 KB page-size aligned.
//
// It also exports the ELF checks for android-assemble.mjs.
import { existsSync, readdirSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { packageDir, run } from './lib.mjs';

const PAGE_SIZE_16_KB = 16384;
// Read by android/build.gradle.
const JNI_LIBS = path.join(packageDir, 'android', 'src', 'main', 'jniLibs');

function onPath(name) {
  for (const dir of (process.env.PATH ?? '').split(path.delimiter)) {
    const candidate = path.join(dir, name);
    if (dir && existsSync(candidate)) {
      return candidate;
    }
  }
  return undefined;
}

function inNdk(tool) {
  for (const variable of ['ANDROID_NDK_ROOT', 'ANDROID_NDK_HOME', 'NDK_HOME']) {
    const prebuilt = path.join(
      process.env[variable] ?? '',
      'toolchains',
      'llvm',
      'prebuilt'
    );
    if (!process.env[variable] || !existsSync(prebuilt)) {
      continue;
    }
    for (const host of readdirSync(prebuilt)) {
      const candidate = path.join(prebuilt, host, 'bin', tool);
      if (existsSync(candidate)) {
        return candidate;
      }
    }
  }
  return undefined;
}

export function findReadelf() {
  const readelf =
    onPath('llvm-readelf') ?? onPath('readelf') ?? inNdk('llvm-readelf');
  if (!readelf) {
    throw new Error(
      'llvm-readelf or readelf is required. Put one on PATH or set ANDROID_NDK_HOME.'
    );
  }
  return readelf;
}

// Throws unless every LOAD segment of `lib` is aligned to at least 16 KB
// (required by Android 15+ devices with 16 KB pages).
export function verifyAndroidLibrary(readelf, lib) {
  const alignments = run(readelf, ['-W', '-l', lib], { capture: true })
    .split('\n')
    .map((line) => line.trim().split(/\s+/))
    .filter((fields) => fields[0] === 'LOAD')
    .map((fields) => Number(fields[fields.length - 1]));
  if (
    alignments.length === 0 ||
    alignments.some((alignment) => !(alignment >= PAGE_SIZE_16_KB))
  ) {
    throw new Error(
      `${lib} is not 16 KB page-size aligned (LOAD alignments: ${alignments.join(', ')})`
    );
  }
  console.log(`OK ${lib}: LOAD alignment ${Math.min(...alignments)}`);
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  // ubrn clears jniLibs, then copies in one libpaykit.so per ABI it built.
  const abis = existsSync(JNI_LIBS) ? readdirSync(JNI_LIBS) : [];
  if (abis.length === 0) {
    throw new Error(`No libraries in ${JNI_LIBS}`);
  }
  const strip = inNdk('llvm-strip') ?? onPath('llvm-strip');
  if (!strip) {
    throw new Error('llvm-strip is required. Set ANDROID_NDK_HOME.');
  }
  const readelf = findReadelf();
  for (const abi of abis) {
    const lib = path.join(JNI_LIBS, abi, 'libpaykit.so');
    run(strip, [lib]);
    verifyAndroidLibrary(readelf, lib);
  }
}
