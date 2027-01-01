#!/bin/bash
set -eu
set -o pipefail
[[ $# == 0 ]] || { echo "Usage: $0" >&2; exit 2; }
source "$(dirname "$0")/build.sh"
: "${ANDROID_HOME:?Set ANDROID_HOME to the Android SDK installation}"
export ANDROID_NDK_HOME="${ANDROID_NDK_HOME:-${ANDROID_NDK_ROOT:-}}"
: "${ANDROID_NDK_HOME:?Set ANDROID_NDK_HOME to the Android NDK installation}"
: "${JAVA_HOME:?Set JAVA_HOME to the JDK 17 installation}"
require_file "$ANDROID_HOME/platforms/android-36/android.jar"
require_file "$ANDROID_NDK_HOME/source.properties"
[[ -x $JAVA_HOME/bin/java ]] || fail "Missing java under JAVA_HOME"
command -v cargo-ndk >/dev/null || fail "Install cargo-ndk 4.1.2"
command -v gradle >/dev/null || fail "Install Gradle 9.9.0"
command -v zip >/dev/null || fail "Install zip"
command -v unzip >/dev/null || fail "Install unzip"

llvm_bin=""
for candidate in "$ANDROID_NDK_HOME"/toolchains/llvm/prebuilt/*/bin; do
    if [[ -x $candidate/llvm-readelf && -x $candidate/llvm-strip ]]; then
        llvm_bin=$candidate
        break
    fi
done
[[ -n $llvm_bin ]] || fail "Missing llvm-readelf or llvm-strip under ANDROID_NDK_HOME"
readelf_bin="$llvm_bin/llvm-readelf"
strip_bin="$llvm_bin/llvm-strip"

elf_build_id() {
    "$readelf_bin" -n "$1" | awk '/Build ID:/ && !found { print $3; found = 1 }'
}

has_debug_info() {
    "$readelf_bin" -S "$1" | grep -E '\.debug_info' >/dev/null
}

has_debug_sections() {
    "$readelf_bin" -S "$1" | grep -E '\.debug_' >/dev/null
}

android="$ffi/bindings/android"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
generate_bindings "$work"
kotlin=com/synonym/paykit/paykit.kt
require_file "$work/kotlin/$kotlin"
# Only bindings prepare-bindings.py prepared are packaged: it guards the generated callback
# wrappers and protects value descriptions.
[[ $(head -n 1 "$work/kotlin/$kotlin") == "// Prepared by paykit-ffi/prepare-bindings.py" ]] ||
    fail "The generated Kotlin was not prepared by prepare-bindings.py"
refuse_local_dispatch "$work/kotlin/$kotlin"
abis=(arm64-v8a armeabi-v7a x86_64)
# Only the cdylib is built: Cargo runs no LTO for a library that is also a lib (rlib), and the
# size profile relies on LTO. Full DWARF metadata is kept here for native-debug-symbols.zip,
# then stripped from the libraries packaged in the AAR.
CARGO_PROFILE_RELEASE_SMALLER_DEBUG=2 CARGO_PROFILE_RELEASE_SMALLER_STRIP=false \
    cargo ndk -t arm64-v8a -t armeabi-v7a -t x86_64 --platform 28 -o "$work/jniLibs" \
    rustc --locked --profile release-smaller -p paykit-ffi --lib --crate-type cdylib
for abi in "${abis[@]}"; do
    lib="$work/jniLibs/$abi/libpaykit.so"
    require_file "$lib"
    has_debug_info "$lib" || fail "Missing .debug_info DWARF metadata in $lib"
    [[ -n $(elf_build_id "$lib") ]] || fail "Missing ELF Build ID in $lib"
done

symbols="$ffi/dist/android/native-debug-symbols.zip"
mkdir -p "$(dirname "$symbols")"
rm -f "$symbols"
(
    cd "$work/jniLibs"
    zip -qr "$symbols" "${abis[@]}"
)
zip -T "$symbols" >/dev/null
require_file "$symbols"

main="$android/lib/src/main"
rm -rf "$main/generated/kotlin" "$main/jniLibs"
mkdir -p "$main/generated/kotlin/$(dirname "$kotlin")"
cp "$work/kotlin/$kotlin" "$main/generated/kotlin/$kotlin"
for abi in "${abis[@]}"; do
    mkdir -p "$main/jniLibs/$abi"
    stripped="$main/jniLibs/$abi/libpaykit.so"
    cp "$work/jniLibs/$abi/libpaykit.so" "$stripped"
    "$strip_bin" --strip-unneeded "$stripped"
    if has_debug_sections "$stripped"; then
        fail "Stripped Android library still contains .debug_* sections: $abi/libpaykit.so"
    fi
    expected_id=$(elf_build_id "$work/jniLibs/$abi/libpaykit.so")
    stripped_id=$(elf_build_id "$stripped")
    [[ $stripped_id == "$expected_id" ]] ||
        fail "Build ID changed when stripping $abi/libpaykit.so: $expected_id -> $stripped_id"
done

gradle -p "$android" --no-daemon :lib:assembleRelease :lib:compileDebugUnitTestKotlin
aar="$android/lib/build/outputs/aar/lib-release.aar"
require_file "$aar"
mkdir -p "$work/aar"
for abi in "${abis[@]}"; do
    unzip -tq "$aar" "jni/$abi/libpaykit.so"
    unzip -q "$aar" "jni/$abi/libpaykit.so" -d "$work/aar"
    packaged="$work/aar/jni/$abi/libpaykit.so"
    refuse_local_dispatch "$packaged"
    if has_debug_sections "$packaged"; then
        fail "AAR library still contains .debug_* sections: jni/$abi/libpaykit.so"
    fi
    expected_id=$(elf_build_id "$work/jniLibs/$abi/libpaykit.so")
    packaged_id=$(elf_build_id "$packaged")
    [[ $packaged_id == "$expected_id" ]] ||
        fail "AAR Build ID differs from debug symbols for $abi/libpaykit.so: $expected_id != $packaged_id"
done
unzip -p "$aar" classes.jar > "$work/classes.jar"
unzip -tq "$work/classes.jar" com/synonym/paykit/WalletHost.class
echo "Built $aar"
echo "Built $symbols"
