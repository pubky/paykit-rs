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
trap 'rm -f "$log"' EXIT

# Runtimes are sorted by version number: iOS-18-10 is newer than iOS-18-5.
udid=${SIMULATOR_UDID:-$(xcrun simctl list devices available --json |
  python3 -I -c 'import json,sys
devices = json.load(sys.stdin)["devices"]
ios = [runtime for runtime in devices if ".SimRuntime.iOS-" in runtime]
version = lambda runtime: [int(n) for n in runtime.rsplit(".iOS-", 1)[1].split("-")]
print(next(d["udid"] for runtime in sorted(ios, key=version, reverse=True)
           for d in devices[runtime] if d["name"].startswith("iPhone")))')}
# `simctl boot` fails on a simulator that is already booted.
state=$(xcrun simctl list devices --json |
  python3 -I -c 'import json,sys
print(next(d["state"] for ds in json.load(sys.stdin)["devices"].values()
           for d in ds if d["udid"] == sys.argv[1]))' "$udid")
if [ "$state" != Booted ]; then
  xcrun simctl boot "$udid"
fi
xcrun simctl bootstatus "$udid"
xcrun simctl install "$udid" "$app_path"

# React Native logs console.log through os_log at the Info level, which
# `log stream` leaves out by default.
xcrun simctl spawn "$udid" log stream --level info --style compact \
  --predicate 'eventMessage CONTAINS "SMOKE_"' >"$log" 2>&1 &
stream=$!
trap 'kill "$stream" 2>/dev/null || true; xcrun simctl shutdown "$udid" || true; rm -f "$log"' EXIT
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
