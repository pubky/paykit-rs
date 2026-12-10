#!/usr/bin/env bash
# Install the example APK on the running emulator, launch it with autorun,
# and wait for the smoke result in logcat.
#
#   android-smoke.sh <apk> [timeout seconds]
#
# The app runs every step in process, so it needs no network. Set
# ANDROID_SERIAL when more than one device is attached.
set -euo pipefail

apk=$1
timeout_s=${2:-600}
app=com.synonym.paykit.rnexample

adb install -r "$apk"
adb logcat -c
adb shell am start -n "$app/.MainActivity" --es paykitAutorun true

smoke_lines() {
  adb logcat -d -s ReactNativeJS:V | grep -o 'SMOKE_.*' || true
}

deadline=$((SECONDS + timeout_s))
until smoke_lines | grep -q '^SMOKE_RESULT'; do
  if ((SECONDS > deadline)); then
    smoke_lines
    echo "No SMOKE_RESULT within ${timeout_s} s" >&2
    exit 1
  fi
  sleep 5
done
smoke_lines
smoke_lines | grep -q '^SMOKE_RESULT pass'
