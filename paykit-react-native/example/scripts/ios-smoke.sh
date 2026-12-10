#!/usr/bin/env bash
# Boot a simulator, install the example app, launch it with autorun, and
# wait for the smoke result in the simulator log.
#
#   ios-smoke.sh <PaykitExample.app> [timeout seconds]
#
# The app runs every step in process, so it needs no network. The script
# uses the simulator SIMULATOR_UDID names, or else the first available iPhone
# simulator of the newest iOS runtime, and shuts it down on exit.
set -euo pipefail

app_path=$1
timeout_s=${2:-600}
app=com.synonym.paykit.rnexample
log=$(mktemp)

udid=${SIMULATOR_UDID:-$(xcrun simctl list devices available --json |
  python3 -I -c 'import json,sys
devices = json.load(sys.stdin)["devices"]
print(next(d["udid"] for runtime, ds in sorted(devices.items(), reverse=True)
           if "iOS" in runtime for d in ds if d["name"].startswith("iPhone")))')}
xcrun simctl boot "$udid"
xcrun simctl bootstatus "$udid"
xcrun simctl install "$udid" "$app_path"

# React Native logs console.log through os_log at the Info level, which
# `log stream` leaves out by default.
xcrun simctl spawn "$udid" log stream --level info --style compact \
  --predicate 'eventMessage CONTAINS "SMOKE_"' >"$log" 2>&1 &
stream=$!
trap 'kill "$stream" 2>/dev/null || true; xcrun simctl shutdown "$udid" || true' EXIT
sleep 2
xcrun simctl launch "$udid" "$app" -paykitAutorun true

smoke_lines() {
  grep -o 'SMOKE_.*' "$log" || true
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
