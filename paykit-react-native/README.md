# @synonymdev/react-native-paykit

React Native Language Bindings for the Paykit wallet.

The package is generated from the same UniFFI metadata as the Kotlin and Swift
bindings in [`paykit-ffi`](../paykit-ffi/), using
[uniffi-bindgen-react-native](https://github.com/jhugman/uniffi-bindgen-react-native)
(ubrn). Every exported object, record, enum, error, async method and
callback interface comes straight from Rust as typed TypeScript and JSI C++.
The only hand-written native code is two Android files that work around ubrn
issues; see [Development](#development).

## Requirements

- React Native's New Architecture (TurboModules and JSI). The legacy bridge is
  not supported.
- Hermes.
- iOS 15.1 or later, React Native's own minimum. The XCFramework is built for
  iOS 15.0, as in `paykit-ffi/build_ios.sh`.
- Android API 28 or later. See [Android: API 28](#android-api-28).
- 64-bit Android only (`arm64-v8a` and `x86_64`). See
  [Android: 64-bit only](#android-64-bit-only).

The package is built and tested against React Native 0.88.1, with JDK 17,
Xcode 16.1 or later, iOS 15.1 and Android API 28. On Android Gradle plugin 9,
the Android library works both with built-in Kotlin and with the
`android.builtInKotlin=false` and `android.newDsl=false` opt-outs that the
React Native 0.88 app template sets.

### Android: API 28

`libpaykit.so` is built for Android API 28, the same level as the Kotlin
package. The library's Gradle build sets its own `minSdkVersion` to 28, or to
the app's root project `minSdkVersion` when that is higher. React Native apps
set 24 by default, and an app with a `minSdkVersion` below 28 fails the
Android manifest merger. Raise it in the app's `android/build.gradle`:

```groovy
buildscript {
  ext {
    minSdkVersion = 28
  }
}
```

### Android: 64-bit only

The package ships `libpaykit.so` for `arm64-v8a` and `x86_64` only. The
uniffi-bindgen-react-native 0.29.3-1 runtime it is generated with passes
Rust buffers with the wrong layout on 32-bit ABIs, so `armeabi-v7a` and `x86`
are not built. The library's Gradle build skips them even when the app's
`reactNativeArchitectures` lists them. An app that still ships 32-bit ABIs
fails to load the module on 32-bit devices, so drop them from
`reactNativeArchitectures` in `android/gradle.properties`:

```properties
reactNativeArchitectures=arm64-v8a,x86_64
```

Do not add the Kotlin package `com.synonym:paykit-android` to the same app.
Both ship `libpaykit.so`, so the build fails with duplicate native libraries.

### Expo

Expo Go cannot load this package because it contains native code. Use a
[development build](https://docs.expo.dev/develop/development-builds/introduction/)
(`npx expo prebuild`, or EAS Build) with the New Architecture enabled.

## Installation

Release candidates are published under the npm `next` tag, and final releases
under `latest`. Until the first final release, install the release candidate:

```sh
npm install @synonymdev/react-native-paykit@next
cd ios && pod install
```

After a final release, `npm install @synonymdev/react-native-paykit` installs
it.

### React Native 0.78 with Xcode 26

React Native 0.78 pins the `fmt` pod at 11.0.2, which does not compile as
C++20 with the Xcode 26 clang. Build it as C++17 in your `Podfile`, after
`react_native_post_install`:

```ruby
post_install do |installer|
  react_native_post_install(installer, config[:reactNativePath])
  installer.pods_project.targets.each do |target|
    next unless target.name == 'fmt'
    target.build_configurations.each do |build_config|
      build_config.build_settings['CLANG_CXX_LANGUAGE_STANDARD'] = 'c++17'
    end
  end
end
```

### iOS simulator: arm64 only

The XCFramework has an `ios-arm64` device slice and an
`ios-arm64-simulator` slice, with no x86_64 simulator slice. Apps run on
Apple silicon simulators only. A simulator build that also builds x86_64
fails with `ld: library 'paykit' not found`. Release builds do, because
`ONLY_ACTIVE_ARCH` is `NO`.

Exclude x86_64 from simulator builds in your `Podfile`, after
`react_native_post_install`:

```ruby
post_install do |installer|
  react_native_post_install(installer, config[:reactNativePath])
  excluded_archs = 'EXCLUDED_ARCHS[sdk=iphonesimulator*]'
  installer.pods_project.build_configurations.each do |build_config|
    build_config.build_settings[excluded_archs] = 'x86_64'
  end
  installer.aggregate_targets.map(&:user_project).uniq.each do |project|
    project.native_targets.each do |target|
      target.build_configurations.each do |build_config|
        build_config.build_settings[excluded_archs] = 'x86_64'
      end
    end
    project.save
  end
end
```

Or pass `ARCHS=arm64` to `xcodebuild`.

## Usage

The TypeScript API mirrors `paykit-ffi`: enroll with `WalletEnrollment`, then
install and reopen the approved wallet through `WalletHost`, which returns a
`NativeWallet`. Async Rust methods return Promises, and a failed call throws
one of the typed error classes, such as `WalletError`. The
[`paykit-ffi` README](../paykit-ffi/README.md) describes the enrollment,
install, receive, payment and restore steps, and the
[host guide](../docs/paykit-host-guide.md) says what the host must do for
each, including what each `WalletError` case and code asks of it.

```ts
import {
  WalletEnrollment,
  WalletError,
  WalletError_Tags,
} from '@synonymdev/react-native-paykit';

const enrollment = new WalletEnrollment(store); // your WalletStore

try {
  // ...
} catch (error) {
  if (WalletError.instanceOf(error) && error.tag === WalletError_Tags.RetryLater) {
    // Try again later.
  }
}
```

### Type names

The TypeScript bindings keep the Rust names. Kotlin names the error types
`WalletException`, `StorageException` and so on; TypeScript keeps the Rust
`Error` suffix, so use `WalletError`, `StorageError`, `HomeserverError` and
`MethodError`. ubrn for UniFFI 0.29 has no rename option.

## Host contract

The app supplies three host interfaces, implemented as TypeScript objects, and
a fourth where its wallet approves other apps:

- `WalletStore`: the protected, device-bound store, with key reads, ordered
  scans, writer acquisition and release, and a conditional commit
  (`commitIf`).
- `WalletHomeserver`: reads, writes and listings on the user's Pubky Homeserver
  through the user's authenticated session, and whether that session is at the
  user's current Homeserver. Its methods are async and return Promises.
- `PaymentMethod`: the payment method. `pay`, `payment`, `allowanceHistory`,
  `verify` and `paidBy` are async and return Promises; `selectEndpoints`, `transfer`
  and `settlementId` are synchronous.
- `GrantApprover`: makes the Homeserver grant of an app the user approved. Its
  one method is async and returns a Promise.

The [`paykit-ffi` README](../paykit-ffi/README.md) and the
[host guide](../docs/paykit-host-guide.md) give each interface's full
contract. The points below are specific to React Native.

### Callbacks and threads

Paykit calls the host interfaces from its own threads. ubrn runs every
callback on the JS thread through its `invokeBlocking`: the Paykit thread
waits until the JS thread is free and the method returns. For a synchronous
method, every `WalletStore` method and `selectEndpoints`, `transfer` and
`settlementId`, that is the whole call. An async method returns its Promise
and Paykit waits for it to settle. So:

- Implement every synchronous method synchronously. Do not return Promises.
- Answer a synchronous call at local speed, with no network and no user
  interface. While it runs, the JS thread does nothing else, and the wallet
  waits for it.
- Never call the wallet from inside a callback, synchronous or async. The
  callback runs on the JS thread, not on the Paykit thread that waits for it,
  so Paykit can't refuse the call with `WalletError.Reentrant` as it does in
  Kotlin and Swift. The call waits behind the call that is waiting for the
  callback, and a callback that awaits it hangs until Paykit stops waiting for
  that callback.

### Security: callback failures

When a callback throws, or its Promise rejects, with anything other than the
method's declared error, Paykit gets only the fixed text
`host callback failed`, never the host's message, and handles the call as an
undeclared failure, as the [`paykit-ffi` README](../paykit-ffi/README.md)
describes for each method.
A declared error, such as `StorageError`, `HomeserverError` or `MethodError`,
is the host's own answer and goes to Paykit as it is, reason included, so
never put wallet data or secrets in its reason. Throwing `null`, `undefined`,
a string or a plain object is handled the same way as throwing an `Error`.
So is a result or declared error that the bindings can't convert, such as
`undefined` where the method returns a record, or a number in a reason.

ubrn 0.29.3-1 would hand Paykit the text of what was thrown, and a thrown
`null` or `undefined`, or a result or declared error that can't be
converted, would break its error handling. The bindings are guarded against
these by `src/hostCallbacks.ts`, which
`scripts/prepare-bindings.mjs` wires into every callback.

### The store

`WalletStore` is synchronous, so the store must be **synchronous,
encrypted, atomic and durable**:

- Use synchronous encrypted storage, such as MMKV with an encryption key, or
  SQLite through a synchronous API. Keep the key in the Keychain or Android
  Keystore. Asynchronous storage, such as AsyncStorage, cannot implement
  this interface.
- `commitIf` checks the exact owner and applies every write in the same
  transaction, atomically and durably, or applies nothing.
- Acquisition excludes every other writer of the same namespace, in this
  process and in others, until release or process exit.
- Throw `StorageError.Unknown` when an acquisition, release or commit may
  have applied; the other errors mean nothing was applied.
- Keep the store out of system backups and logs.

Store values, keys and backup bytes enter the JS heap as `ArrayBuffer`s,
which cannot be zeroized. They stay there until garbage collection and are
visible to JS debuggers. Write them straight into encrypted storage, never
log them and do not keep references to them.

### Security: wallet data in diagnostics

As in Kotlin and Swift, every record, enum with fields and error that the
wallet hands the app is redacted, except `EnrollmentInfo`, `HomeserverError`
and `StorageError`, whose fields are public. That covers wallet calls'
results and errors, and the arguments of host callbacks, with every value
nested in them. Payloads, payment references, proof data and method errors
never show in ordinary diagnostic output (Paykit spec 7.2):

- Each field still reads by name, such as `proof.amount.value` or
  `error.inner.reason`, but none is enumerable. `Object.keys` and a spread
  find no fields, and `console.log`, `util.inspect`, `JSON.stringify` and
  error reporters show no field values.
- A record or enum case describes itself as `<TypeName redacted>`, from
  `String()`, `toJSON` and `util.inspect`.
- An error's `message` is its type and case, such as
  `MethodError.NotSubmitted`, and never holds a field.

So read the fields you need explicitly, to show a payment to the user or to
report a failure. To change a field before passing a value back, build a new
one with its factory, such as `PaymentOptions.create`, from fields read by
name: spreading a redacted value copies nothing. Compare fields, not whole
values, in tests, and serialize the fields you keep yourself.

A field read by name is plain data again, and an `ArrayBuffer` or string
logged on its own is printed in full. Values the app builds itself, with a
factory or a literal, are not redacted. JS debuggers can still read every
field.

## Development

ubrn writes two kinds of files:

- The TypeScript and C++ bindings in `src/generated/` and `cpp/generated/`.
  They are not committed. API changes are reviewed through the Swift
  bindings in `paykit-ffi/bindings/ios/`.
- The TurboModule glue (`src/index.tsx`, `src/NativeReactNativePaykit.ts`,
  `cpp/`, `ios/`, `android/` and the podspec), rendered from
  `ubrn.config.yaml` and `package.json`. It is committed. Do not edit it by
  hand, except for the files listed below.

Regenerate both after any change to `paykit-ffi`:

```sh
cargo build --release -p paykit-ffi   # from the repository root
cd paykit-react-native
npm ci
npm run ubrn:generate                 # TypeScript and C++ from the host library
npm run typecheck && npm run lint && npm test
```

`npm run build:native` regenerates the same files from the native libraries.

`npm run ubrn:generate`, `npm run build:ios` and `npm run build:android` then
prepare the TypeScript and C++ bindings with `scripts/prepare-bindings.mjs`,
the counterpart of `paykit-ffi/prepare-bindings.py`. It fixes four ubrn
0.29.3-1 defects and redacts wallet data:

- ubrn declares a callback method that returns an object, such as
  `PaymentMethod.transfer`, to return `PointerByReference`, a type TypeScript
  doesn't know. The script declares the `UniffiResult<bigint>` the callback
  actually returns, and refuses the bindings if it finds `PointerByReference`
  anywhere else.
- ubrn writes Rust names into the C++ unescaped, and two are C++ keywords: the
  `namespace` parameter of every `WalletStore` method and the `delete` method
  of `WalletHomeserver`. The script renames them to `namespace_` and
  `delete_` in the C++ only, where parameter and member names don't change
  the ABI. Kotlin and Swift keep the Rust names. It refuses the bindings if
  any other C++ keyword is used as a name.
- ubrn's TypeScript adds a trailing underscore to a callback named after a
  TypeScript keyword, so it registers `WalletHomeserver.delete` as `delete_`,
  but the C++ reads the callback by the unescaped name and fails to find it
  when the package loads. The script makes the C++ read `delete_`, and
  refuses the bindings if a TypeScript keyword is a string literal anywhere
  other than such a lookup. A test checks that the C++ reads every callback
  by the key TypeScript registers.
- ubrn's runtime describes what a host callback threw to Rust, and throws
  again on a thrown `null` or `undefined`. The script makes the bindings
  import the callback wrappers from `src/hostCallbacks.ts`, which guards them
  (see [Security: callback failures](#security-callback-failures)), and
  refuses the bindings if a wrapper is unknown, aliased or used through an
  object.
- ubrn lifts records as plain objects and enum cases and errors with
  enumerable fields. The script passes the converter of every record, enum
  with fields and error through `redactLifted` in `src/redaction.ts` (see
  [Security: wallet data in diagnostics](#security-wallet-data-in-diagnostics)).
  It reads the public types from `public_types` in
  `paykit-ffi/prepare-bindings.py`, and refuses the bindings if a record or
  enum has no converter in ubrn's form or an error is given a message.

Every prepared file starts with the line
`// Prepared by paykit-react-native/scripts/prepare-bindings.mjs`, and
`npm run pack:check` refuses generated bindings without it.

Run `node scripts/prepare-bindings.mjs` yourself after calling ubrn directly.

Two files are hand-edited after ubrn rendered them and are listed under
`noOverwrite` in `ubrn.config.yaml`:

- `android/build.gradle`: 16 KB page alignment, the 64-bit-only ABI filter,
  AGP 9 support and the packaging excludes;
- `android/cpp-adapter.cpp`, which carries the ubrn 0.30.0-1
  `CallInvokerHolder` lookup so the module installs on React Native 0.80 and
  later.

ubrn leaves them alone, so review them by hand when you upgrade ubrn. With
ubrn 0.30.0-1 or later, take the regenerated `cpp-adapter.cpp`, drop it from
`noOverwrite`, and add the 32-bit Android ABIs back.

`./build.sh all` in `paykit-ffi` builds Swift and Kotlin only.

## Build from source

The npm package ships prebuilt native libraries. To build them from a
checkout of this repository:

### Prerequisites

- Node.js from `.nvmrc` and npm.
- Rust stable from [rustup](https://rustup.rs).
- iOS (macOS only): Xcode with its command line tools, and CocoaPods for
  `npm run ios:check`. Add the Rust targets:

  ```sh
  rustup target add aarch64-apple-ios aarch64-apple-ios-sim
  ```

- Android: JDK 17, the Android SDK with platform 35, NDK r28c
  (`28.2.13676358`) and cargo-ndk 3.5.4. Add the Rust targets:

  ```sh
  rustup target add aarch64-linux-android x86_64-linux-android
  cargo install cargo-ndk --version 3.5.4 --locked
  export ANDROID_HOME=<Android SDK>
  export ANDROID_NDK_HOME=$ANDROID_HOME/ndk/28.2.13676358
  ```

  To build with another installed NDK, point `ANDROID_NDK_HOME` at it and
  pass `-PReactNativePaykit_ndkVersion=<version>` to Gradle. An app's own
  `ndkVersion` always takes precedence.

### Build

```sh
cd paykit-react-native
npm ci
npm run build:native   # or build:ios / build:android
```

`npm run build:native` runs `ubrn build ios` and `ubrn build android` with
`--and-generate --release`, so it also generates the bindings and glue. The
targets come from `ubrn.config.yaml`. It builds:

- `SynonymdevReactNativePaykitFramework.xcframework` from `aarch64-apple-ios`
  and `aarch64-apple-ios-sim`, with `IPHONEOS_DEPLOYMENT_TARGET` 15.0 as in
  `paykit-ffi/build_ios.sh`;
- `android/src/main/jniLibs/<abi>/libpaykit.so` for `arm64-v8a` and
  `x86_64` at API 28, with the 16 KB page-size and linker flags from the
  workspace `.cargo/config.toml`.

After `ubrn build android`, `scripts/android-elf.mjs` strips the copied
libraries and fails if one is not 16 KB aligned. It needs `ANDROID_NDK_HOME`
for `llvm-strip` and `llvm-readelf`.

To build some Android ABIs only, for example for an emulator, pass ubrn's
`--targets`:

```sh
npm run build:android -- --targets x86_64
```

Builds share the `../target` cache with `paykit-ffi/build.sh`.

Check the native builds without an app:

```sh
npm run ios:check          # podspec, XCFramework slices, C++ glue compile
npm run android:assemble   # assembles the library AAR and checks its .so files
npm run pack:check         # lists what npm would publish, with sizes
```

`npm run android:assemble` uses the standalone Gradle build in
`android-check/` and the Gradle wrapper from React Native's Gradle plugin.

### Build for a Dispatch on your own machine

To develop an app against a Dispatch on your own machine, build the package
with the `paykit-ffi` `local-dispatch` feature. It adds
`WalletHost.newLocalDevelopment`, which sends to that Dispatch over plain
HTTP:

```sh
npm run build:ios:local-dispatch       # and/or build:android:local-dispatch
npm pack
```

Then install the tarball in your app:

```sh
npm install <path to paykit-react-native>/synonymdev-react-native-paykit-<version>.tgz
cd ios && pod install
```

The [`paykit-ffi` README](../paykit-ffi/README.md#run-against-a-dispatch-on-your-own-machine)
gives the Dispatch's settings, what the wallet then refuses, and how a
simulator, an emulator or a device reaches it.

These builds use `ubrn.local-dispatch.config.yaml`, which is
`ubrn.config.yaml` with the feature added, and run the same post steps as the
production builds. Never publish one or ship an app with it:
`npm run pack:check` refuses it. `npm publish` in this directory runs that
check first, but publishing a packed tarball does not. Run
`npm run build:native` before packing for anything else.

## Example

[`example/`](example/) is a bare React Native app that runs a smoke test of
the package on a device or simulator, entirely in process: no network, no
Homeserver and no database. It installs the package from an `npm pack`
tarball of a **test-wallet** build, which adds the `paykit-ffi`
`test-wallet` feature: a test checkout with a scripted Pubky Dispatch
service, and test helpers for the host callbacks.

```sh
npm run build:ios:test-wallet       # or build:android:test-wallet
npm run example:refresh
```

The test-wallet builds use `ubrn.test-wallet.config.yaml`, which is
`ubrn.config.yaml` with the feature added, and run the same post steps as
the production builds. Never publish one: `npm run pack:check` refuses
generated bindings with a test-wallet export. Run `npm run build:native`
before packing again.

The package's `npm run typecheck` checks the example's mocks against the
generated bindings, but not its smoke steps, which need the test-wallet
exports; `npm run typecheck` in `example/` checks those against the
installed package. [`example/README.md`](example/README.md) lists the smoke
steps and the scripts that run them.

## License

MIT
