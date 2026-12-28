#!/bin/sh
# Assemble a local Swift package from the same revision's generated sources and native archives.
# A package that only runs on a simulator needs no device library: give `-` in its place.
set -eu
if [ "$#" -ne 4 ]; then
    echo "Usage: $0 GENERATED_BINDINGS IOS_ARM64_LIBRARY SIMULATOR_LIBRARY PACKAGE_DIRECTORY" >&2
    exit 2
fi
generated=$1/swift
device=$2
simulator=$3
package=$4
for input in "$generated/Paykit.swift" \
    "$generated/WalletRedaction.swift" "$generated/PaykitFFI.h" \
    "$generated/PaykitFFI.modulemap" "$device" "$simulator"; do
    [ "$input" != - ] || continue
    test -s "$input" || { echo "Missing package input $input" >&2; exit 1; }
done
# Only bindings that went through prepare-bindings.py are packaged: it patches the generated
# callback wrappers and protects value descriptions.
marker="// Prepared by paykit-ffi/prepare-bindings.py"
for prepared in "$generated/Paykit.swift" "$generated/WalletRedaction.swift"; do
    if [ "$(head -n 1 "$prepared")" != "$marker" ]; then
        echo "$prepared was not prepared by prepare-bindings.py" >&2
        exit 1
    fi
done
mkdir -p "$package"
headers=$(mktemp -d)
trap 'rm -rf "$headers"' EXIT
# The headers go in a folder named after the module: Xcode copies every static XCFramework's
# headers into one shared include directory, so a module.modulemap at the top would collide
# with another library's, such as bitkit-core's.
mkdir "$headers/PaykitFFI"
cp "$generated/PaykitFFI.h" "$headers/PaykitFFI/"
cp "$generated/PaykitFFI.modulemap" "$headers/PaykitFFI/module.modulemap"
set -- -library "$simulator" -headers "$headers"
if [ "$device" != - ]; then
    set -- -library "$device" -headers "$headers" "$@"
fi
xcodebuild -create-xcframework "$@" -output "$package/PaykitFFI.xcframework"
mkdir -p "$package/Sources/Paykit"
cp "$generated/Paykit.swift" "$generated/WalletRedaction.swift" \
    "$package/Sources/Paykit/"
cp "$(dirname "$0")/swift/Package.swift" "$package/Package.swift"
