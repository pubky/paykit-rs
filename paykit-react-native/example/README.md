# Paykit React Native example

A bare React Native 0.88.1 app (New Architecture, TypeScript) that runs a
smoke test of `@synonymdev/react-native-paykit` on a device or simulator. It
is the package's test harness and a reference for integrators.

This app's `@babel/*` and `@react-native-community/cli*` packages follow
the React Native release. When you upgrade React Native, move them in the
same change.

The Android app needs Android SDK platform 37 and build-tools 37.0.0, and
runs on Android API 28 or later, like the package. The iOS app runs on
iOS 15.1 or later.

The app installs the package from an `npm pack` tarball, not a symlink, so it
tests what npm users get: the published files, the prebuilt native
libraries, the podspec and Gradle autolinking.

## Everything runs in the app

The app is built against a **test-wallet** build of the package: the same
library with the `paykit-ffi` `test-wallet` feature, which adds a test
checkout (`enrolledTestCheckout`) and a few test helpers. The test checkout
runs a scripted Pubky Dispatch service, an approving signer and a shop
inside the native library. The smoke needs no network, no Homeserver, no
Docker and no database.

Everything else is fake or test-only too:

- **Store.** `src/mocks/walletStore.ts` keeps the wallet's store in memory.
  A real app's store must be synchronous, encrypted, atomic and durable; see
  "The store" in the package README.
- **Payment method.** `src/mocks/checkoutMethod.ts` pays only the test
  checkout's request, in memory, with a fake proof. No funds move.
- **Throwing host.** `src/mocks/throwingHost.ts` fails every callback with
  something other than its declared error.

Never publish a test-wallet build. `npm run pack:check` refuses one.

## Build and install

From `paykit-react-native/`:

```sh
npm ci
npm run build:ios:test-wallet       # or build:android:test-wallet
npm run example:refresh   # npm pack, then install the tarball into example/
cd example/ios && pod install
```

Run `npm run example:refresh` again after every native rebuild or package
change. The tarball (`example/tarballs/`) is gitignored. The refresh keeps
the tarball's hash out of `example/package-lock.json`: with a hash, npm
installs its cached copy of an older tarball. It then checks that the
installed package matches the tarball and fails if it does not.

For an emulator or a device only, build just its ABI, then build the app
with the same one:

```sh
npm run build:android:test-wallet -- --targets arm64-v8a
cd example/android
./gradlew assembleRelease -PreactNativeArchitectures=arm64-v8a
```

The Android app uses NDK r28c (`28.2.13676358`), like the library. To build
with another installed NDK, pass `-PndkVersion=<version>` to Gradle.

`npm run typecheck` in `example/` checks the app against the installed
package. The package's own `npm run typecheck` checks the mocks and
`src/conversions.ts`, but not the smoke steps in `src/smoke.ts`, which need
the test-wallet exports.

Start the app with `npm run example:ios` or `npm run example:android`, and
tap **Run smoke test**.

## Launch options

| Option | Values |
| --- | --- |
| `paykitAutorun` | `true` runs every step at launch, without taps |

iOS takes it as a launch argument:

```sh
xcrun simctl launch booted com.synonym.paykit.rnexample -paykitAutorun true
```

Android takes it as a string intent extra:

```sh
adb shell am start -n com.synonym.paykit.rnexample/.MainActivity \
  --es paykitAutorun true
```

The autorun starts once per app process.

## Smoke steps

Each step logs `SMOKE_STEP <name> pass|fail|skip <reason>`, and the run ends
with `SMOKE_RESULT pass|fail`. A run passes when no step fails. The log never
contains secrets, payloads, proofs or store bytes.

| Step | What it proves |
| --- | --- |
| `checkout` | The steps of the Kotlin on-device test: the wallet enrolls through the test checkout, installs, receives, pays the shop's request through the JavaScript store and payment method, reads its receipt and shuts down. |
| `approve_app` | A wallet that holds its identity's key enrolls itself, reviews another app from its sign-in link and approves it. The grant isn't sent at first, and the next start finishes the approval through the JavaScript `GrantApprover`: the steps of the Kotlin and Swift host tests. |
| `callbacks` | Every store, Homeserver, payment method and grant callback that throws an `Error`, `null`, a string or `undefined`, or rejects with one, reads to Paykit as unknown, never as success, and a failed `pay` as possibly sent: the answers the Kotlin host test asserts. |
| `method_answers` | Paykit reads the synchronous method callbacks' answers, including the `MethodTransfer` object that `transfer` returns, and reads no answer from a callback that throws, whether its declared error or anything else. |
| `outside_text` | Text that came from outside the wallet, here from the Dispatch, never appears in a `WalletError`'s message, description, code, context or refusal reason. |
| `redaction` | A record the wallet returns describes itself as redacted to `String()`, JSON and `util.inspect`, and has no enumerable field, yet every field reads by name. |
| `conversions` | Errors keep their fields, the store's declared error and refused writer come back as `WalletError.Storage`, optional values, bytes and times past 32 bits cross both ways, a Rust object handed back is read, a shut-down wallet answers `Closed`, and a recovery notice arrives as typed events (`src/conversions.ts`). |

## Smoke scripts

`scripts/android-smoke.sh <apk> [timeout seconds]` installs a Release APK on
the running emulator or device, launches it with autorun and waits for
`SMOKE_RESULT pass` in logcat. Set `ANDROID_SERIAL` when more than one
device is attached.

`scripts/ios-smoke.sh <PaykitExample.app> [timeout seconds]` boots a
simulator, installs the app, launches it with autorun and waits for
`SMOKE_RESULT pass` in the simulator log. It uses the simulator that
`SIMULATOR_UDID` names, or else the first available iPhone simulator of the
newest iOS runtime, and shuts it down on exit.

Release builds bundle the JavaScript, so neither needs a Metro server. Build
the iOS app for the simulator with:

```sh
cd example/ios
xcodebuild -workspace PaykitExample.xcworkspace -scheme PaykitExample \
  -configuration Release -sdk iphonesimulator \
  -destination 'generic/platform=iOS Simulator' ARCHS=arm64 \
  CODE_SIGNING_ALLOWED=NO build
```
