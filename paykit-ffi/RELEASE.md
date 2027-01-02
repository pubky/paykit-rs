# Release the wallet bindings

The Swift package, the Android AAR and the React Native npm package use the
version in the root Cargo.toml. Build the Swift package and the AAR from a clean
checkout on macOS; the npm package is built by its publish workflow. Fetch the
tags and check GitHub Releases, GitHub Packages and npm for the next unused
version. The npm package for browsers in `paykit-browser-npm` has the same
version, and isn't published.

A release, its tag and a package publication are the maintainers' decision.
Nothing here runs by itself: the build scripts change only your checkout. Two
workflows publish, Gradle Package and npm Package. Both run when a release is
published, including a prerelease, and never for a draft or a tag push. A manual
run of Gradle Package publishes; a manual run of npm Package is a dry run.

## Before the first release

- Decide who may publish releases, and protect `v*` tags so only they can push them.
- Enable GitHub Packages for the repository, and let its Actions workflows write
  packages. The Gradle Package workflow then uses the automatic `GITHUB_TOKEN`;
  no other secret is needed.
- Confirm the package name `com.synonym:paykit-android` and the Swift package's
  release URL in `paykit-ffi/swift/Package.release.swift`.
- Let the npm Package workflow publish `@synonymdev/react-native-paykit`. It
  uses npm trusted publishing and no npm token. npm can only add a trusted
  publisher to a package that already exists, so a maintainer with publish
  rights on the `@synonymdev` scope publishes the first version by hand:
  1. Download the `react-native-package` artifact of the npm Package run for the
     latest release, and unzip the download to get the package's `.tgz`. Don't
     unpack the `.tgz`: npm publishes it as it is. The run builds and checks it
     before the publish job starts, so it is there even if only that job failed.
  2. Log in with `npm login`, then run
     `npm publish <file>.tgz --ignore-scripts --access public --tag next`. A version
     published by hand has no provenance. npm also gives the first version of a
     package the `latest` tag, so until the first final release `latest` names
     this candidate and users should install `@next`.
  3. A repository administrator creates the `npm` environment in the repository
     settings and limits its deployments to `v*` tags, with required reviewers if
     wanted. npm doesn't check the branch or tag, so without that limit anyone who
     can push a branch can publish. GitHub creates the environment without rules
     if a run used it first, so check that the `v*` rule is there before adding
     the trusted publisher.
  4. In the package's settings on npmjs.com, add the trusted publisher: GitHub
     Actions, organization `pubky`, repository `paykit-rs`, workflow filename
     `npm-publish.yml`, environment `npm`. Allow direct `npm publish`; by default
     npm allows only staged publishing.
  5. Publish the next release within 2 days: npm expires a new trusted publisher
     unless a publish through it succeeds in that time. If it expired, delete it
     and add it again. The release needs a new version, because npm refuses a
     version that is already published.
  6. Once that release is on npm, set the package's publishing access to require
     two-factor authentication and disallow tokens.
- The `Package.swift` at the repository root is written by a release build, with
  that release's tag and archive checksum, and the release commit carries it with
  the generated Swift sources. It names the last release that was built. Swift
  Package Manager can resolve it only once that tag's GitHub release is published
  with the archive attached (see [Publish](#publish)). If that version was never
  released, prepare it as [Build both packages](#build-both-packages) describes.

## Prerequisites

- Install Rust 1.91.1 or newer, Python 3.11 or newer, Git, zip and unzip.
- Select Xcode with the iOS device and simulator SDKs and Swift 5.9 or newer.
- Install a JDK, Gradle, the Android SDK for API 36 and the NDK, and set `JAVA_HOME`,
  `ANDROID_HOME` and `ANDROID_NDK_HOME` to those installations. The packages are
  tested with JDK 17, Gradle 9.9.0, NDK r28c and cargo-ndk 4.1.2; the scripts
  check that each tool is present, not its version.
- Configure Git commit and tag signing with your registered signing key.
- Allow the repository's Actions workflow to publish packages at
  `https://maven.pkg.github.com/pubky/paykit-rs`. The publish job uses the
  automatic `GITHUB_TOKEN` with `packages: write` and the workflow actor.
  GitHub Packages accepts the AAR without a Maven signing key. Building the
  static XCFramework requires no Apple signing certificate.

Install the Rust targets and the Android build tool before building.

```sh
rustup target add aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios
rustup target add aarch64-linux-android armv7-linux-androideabi x86_64-linux-android
cargo install cargo-ndk --version 4.1.2 --locked
```

## Build both packages

From the repository root, run `paykit-ffi/build.sh all` to check the current
version. For a release, choose one command from the following table.

| Command | New workspace version |
| --- | --- |
| `paykit-ffi/build.sh -r --rc all` | First candidate for the current base version, or the next candidate |
| `paykit-ffi/build.sh -r all` | Final version of an alpha or candidate, or the next patch of a final version |
| `paykit-ffi/build.sh -r --patch all` | Next patch |
| `paykit-ffi/build.sh -r --minor all` | Next minor with patch zero |

Add `--rc` to a patch or minor bump to start that version at `-rc1`. The build
refuses a version that doesn't come after the current one, such as a candidate
of a version already final.
The workspace crates inherit the workspace version. The build updates the exact
workspace dependency, lockfile, Android version, the React Native package's
version in `paykit-react-native/package.json`, `package-lock.json` and
`example/package-lock.json`, and the browser package's version in
`paykit-browser-npm/package.json`, `package-lock.json` and `src/version.ts`
together, and stops if any of them isn't the current version. After both builds
succeed, a release build writes `Package.swift` at the repository root from
`paykit-ffi/swift/Package.release.swift`, with the release tag and the archive's
checksum, and copies the prepared Paykit.swift and WalletRedaction.swift into
`paykit-ffi/bindings/ios/`, where that package reads them. If either build fails,
the versions are restored and neither is written. A build without `-r` changes no
version and writes nothing outside the build folders.

If the manifests already name a version that was built but never released, don't
use `-r`: it always moves to a later version. Build with `paykit-ffi/build.sh all`,
then copy the prepared Paykit.swift and WalletRedaction.swift from
`paykit-ffi/dist/ios/Sources/Paykit/` into `paykit-ffi/bindings/ios/`. In the root
`Package.swift`, check that the tag is `v` followed by the workspace version, and
set the checksum to the output of
`swift package compute-checksum paykit-ffi/dist/ios/Paykit.xcframework.zip`.
Keep that exact archive for the release.

The iOS build writes the release archive at
`paykit-ffi/dist/ios/Paykit.xcframework.zip` and the prepared Swift sources under
`paykit-ffi/dist/ios/Sources/Paykit/`. Keep this exact archive for upload.
The committed Paykit.swift and WalletRedaction.swift in `paykit-ffi/bindings/ios/`
belong to the archive the root `Package.swift` names. While `Package.swift` names
the workspace version and its tag doesn't exist yet, the packages workflow fails
unless both are byte-for-byte identical to the sources it generates. Once the
version is tagged they stay as released, and the workflow compiles its consumer
against fresh sources and a fresh archive instead.
The AAR is `paykit-ffi/bindings/android/lib/build/outputs/aar/lib-release.aar`,
with stripped native libraries; matching unstripped DWARF debug symbols are
written to `paykit-ffi/dist/android/native-debug-symbols.zip`.
For local debugging, run `paykit-ffi/build_ios.sh` or `paykit-ffi/build_android.sh`.

Both scripts refuse a library or generated source built with the `local-dispatch`
feature, which is for local development only and is never published.

The consumer ProGuard rules in `bindings/android/lib/consumer-rules.pro` are not
exercised by any check here: the packages workflow compiles its consumer without
minification. An app that minifies should run its own build against the AAR.

## Versions kept in step by hand

| Version | Where |
| --- | --- |
| Gradle 9.9.0 | `.github/workflows/packages.yml`, `.github/workflows/gradle-publish.yml`, `.github/workflows/ci.yml`, `build_android.sh` |
| Android Gradle plugin 9.3.0 | `bindings/android/lib/build.gradle.kts`, `.github/workflows/packages.yml`, `tests/android/build.gradle.kts` |
| JNA 5.17.0, kotlinx-coroutines 1.10.2 | `bindings/android/lib/build.gradle.kts`, `tests/android/build.gradle.kts`, `tests/hosts/build.gradle.kts`, `README.md` |
| compileSdk 36, minSdk 28 | `bindings/android/lib/build.gradle.kts`, `.github/workflows/packages.yml`, `build_android.sh` (`--platform 28`, `android-36`), `README.md` |
| NDK r28c | `.github/workflows/packages.yml`, `.github/workflows/gradle-publish.yml`, `.github/workflows/ci.yml` |
| cargo-ndk 4.1.2 | `.github/workflows/packages.yml`, `.github/workflows/gradle-publish.yml`, `.github/workflows/ci.yml`, `build_android.sh` |
| JDK 17 | `.github/workflows/packages.yml`, `.github/workflows/gradle-publish.yml`, `.github/workflows/ci.yml` |
| iOS 15 | `build_ios.sh` (`IPHONEOS_DEPLOYMENT_TARGET`), `swift/Package.release.swift`, `swift/Package.swift`, `tests/Package.swift`, `.github/workflows/packages.yml`, `README.md` |
| Swift tools 5.9 | `swift/Package.release.swift`, `swift/Package.swift`, `.github/workflows/packages.yml` |
| React Native minSdk 28 | `paykit-react-native/ubrn.config.yaml`, `ubrn.test-wallet.config.yaml` and `ubrn.local-dispatch.config.yaml` (`apiLevel`), `paykit-react-native/android/gradle.properties`, `paykit-react-native/example/android/build.gradle` |
| React Native iOS 15 | `paykit-react-native/package.json` (`build:ios:xcframework`, `build:ios:test-wallet`, `build:ios:local-dispatch`) |
| React Native NDK r28c | `paykit-react-native/android/gradle.properties`, `paykit-react-native/example/android/build.gradle`, `.github/actions/rn-android-setup/action.yml` |
| cargo-ndk 3.5.4, for ubrn | `.github/actions/rn-android-setup/action.yml`, `paykit-react-native/README.md` |

## Commit and tag

1. Inspect the version changes and both generated Swift files. Update the
   version's entry in CHANGELOG.md with its changes and the release date. Run
   the workspace format, Clippy, test and documentation checks.
2. Stage Cargo.toml, Cargo.lock, CHANGELOG.md, Package.swift, the Android
   gradle.properties, the React Native package.json and package-lock.json,
   paykit-react-native/example/package-lock.json, the package.json,
   package-lock.json and src/version.ts of paykit-browser-npm, and both
   generated Swift files. Create a signed commit with `git commit -S`.
3. Verify the signatures of all commits in the PR range before pushing the
   release branch. Check GitHub verifies every commit and wait for package CI.
4. On the approved release commit, create a fresh signed tag using
   `git tag -s "v$VERSION" -m "Release v$VERSION"`, with `VERSION` set to the
   workspace version. Verify and push that tag.

## Publish

1. Run `swift package compute-checksum paykit-ffi/dist/ios/Paykit.xcframework.zip`
   and compare it with the checksum in the tagged Package.swift.
2. Create a GitHub release for that tag as a draft, and attach the exact
   `Paykit.xcframework.zip` whose checksum you checked against `Package.swift`.
   Mark an alpha or candidate as a prerelease, then publish the release.
   Publishing starts both package workflows.
3. Each workflow takes the commit the tag named when the release was published,
   the release event's commit, checks out the tag, and fails before building
   unless the checkout is that commit. A tag moved after publication builds
   nothing. The release's `target_commitish` isn't read: for a release made for
   an existing tag, GitHub sets it to the default branch. The npm Package
   workflow then checks out that one commit in every later job.
   What the workflows check is that they build the commit the tag named. That the
   commit is the approved one rests on the signed tag and on who may push `v*`
   tags and publish releases (see [Before the first release](#before-the-first-release)).
4. The **Gradle Package** workflow builds the AAR and matching native debug
   symbols archive and publishes `com.synonym:paykit-android:$VERSION` (including
   the `native-debug-symbols` zip classifier) to GitHub Packages. If publication
   has not occurred, run it by hand with the version or tag and the full 40-hex
   SHA of the release commit; it builds only if the tag points at that commit. A
   manual run trusts the person who starts it to name the approved commit:
   only the tag check stands between that input and a publication.
5. The **npm Package** workflow checks that the tag, the workspace version and
   `paykit-react-native/package.json` agree, builds the XCFramework and the
   Android libraries and bindings with the production `ubrn.config.yaml`, runs
   `npm run pack:check` and publishes `@synonymdev/react-native-paykit` with
   npm trusted publishing and provenance. An alpha or candidate goes to the
   `next` dist-tag; `latest` moves only with a final release. A manual run
   with the version or tag builds the same way but only runs
   `npm publish --dry-run`. Start it from the release tag: its publish job also
   runs in the `npm` environment, which refuses a run from a branch. The run uses
   the workflow file in that tag, so a change to the publish job can't be dry-run
   before it is in a release tag. If a release run fails, re-run its failed jobs.
   An `ENEEDAUTH` failure in the publish job means npm did not accept the run as
   the package's trusted publisher: it is missing, expired or doesn't match (see
   [Before the first release](#before-the-first-release)).

Never reuse a published tag or replace its artifacts. A correction needs
a new version, a new signed tag and the matching archive and checksum.
