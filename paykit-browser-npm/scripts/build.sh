#!/usr/bin/env bash
# Build what the package packs, into dist/, which it empties first: the WebAssembly module and its
# JavaScript in dist/wasm, and the compiled sources.
#
#   scripts/build.sh
#
# Needs `npm ci --ignore-scripts` in this package, the Rust target wasm32-unknown-unknown, jq, and
# wasm-bindgen on PATH (or in WASM_BINDGEN) at exactly the wasm-bindgen version of Cargo.lock.

set -euo pipefail

die() {
  echo "error: $*" >&2
  exit 1
}

[[ $# -eq 0 ]] || die "usage: $0"
package=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
root=$(cd "$package/.." && pwd)
dist="$package/dist"

# First, so that no failed build leaves an earlier one to be packed.
rm -rf "$dist"

command -v jq >/dev/null 2>&1 || die "jq is not on PATH"
bindgen=${WASM_BINDGEN:-wasm-bindgen}
"$root/paykit-browser/rig/wasm-bindgen-version.sh" --check "$bindgen" >/dev/null

echo "== building paykit-browser-js for wasm32-unknown-unknown, profile browser-release"
messages=$(cargo build --locked --manifest-path "$root/Cargo.toml" -p paykit-browser-js --lib \
  --target wasm32-unknown-unknown --profile browser-release \
  --message-format json-render-diagnostics) || die "could not build paykit-browser-js"
wasm=$(jq -r 'select(.reason == "compiler-artifact" and .target.name == "paykit_browser_js")
  | .filenames[] | select(endswith(".wasm"))' <<<"$messages" | tail -n 1)
[[ -n "$wasm" && -f "$wasm" ]] || die "cargo reported no paykit_browser_js .wasm file"

"$bindgen" --target web --no-typescript --out-name paykit --out-dir "$dist/wasm" "$wasm" ||
  die "wasm-bindgen failed"
"$package/node_modules/.bin/tsc" -p "$package/tsconfig.build.json" || die "tsc failed"

for file in wasm/paykit.js wasm/paykit_bg.wasm {index,worker,homeserver}.{js,d.ts}; do
  [[ -f "$dist/$file" ]] || die "the build wrote no dist/$file"
done
echo "== built $dist"
