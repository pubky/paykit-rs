#!/usr/bin/env python3
"""Fails if a mobile build of the bindings would abort on panic.

UniFFI turns a Rust panic into a Kotlin or Swift error only when the library unwinds.
"""

import re
import sys
import tomllib
from pathlib import Path

MOBILE_BUILD_SCRIPTS = [
    "paykit-ffi/build_android.sh",
    "paykit-ffi/build_ios.sh",
]
# Other places a panic strategy can be set: the wrapper script, Cargo config, `RUSTFLAGS` and `CARGO_PROFILE_*`.
OTHER_SOURCES = ["paykit-ffi/build.sh", ".cargo/config.toml", ".cargo/config"]
# Cargo runs from `paykit-ffi/`, and the React Native package builds the same library for mobile.
OTHER_SOURCES += [
    "paykit-ffi/.cargo/config.toml",
    "paykit-ffi/.cargo/config",
    "paykit-react-native/ubrn.config.yaml",
    "paykit-react-native/package.json",
    ".github/actions/rn-android-setup/action.yml",
]
OTHER_SOURCES += [str(path) for path in Path(".github/workflows").glob("*.y*ml")]
ABORT = re.compile(r"panic\s*=\s*[\"']?(immediate-)?abort|CARGO_PROFILE_\w+_PANIC|panic_immediate_abort")


def panic_strategy(profiles, name):
    while name:
        profile = profiles.get(name, {})
        if "panic" in profile:
            return profile["panic"]
        name = profile.get("inherits")
    return "unwind"


def built_profiles(script):
    """The profile of each command in `script` that builds for a mobile target."""
    commands = Path(script).read_text().replace("\\\n", " ")
    profiles = set()
    for line in commands.splitlines():
        if line.lstrip().startswith("#") or not re.search(r"\bcargo\b.*\sbuild\b", line):
            continue
        if not re.search(r"\s--target[ =]|\bcargo(\s+\+\S+)?\s+ndk\s", line):
            continue  # a host build, only used to generate bindings
        named = re.search(r"--profile[ =][\"']?([\w-]+)", line)
        release = re.search(r"\s(--release|-r)\b", line)
        profiles.add(named[1] if named else "release" if release else "dev")
    return profiles


profiles = tomllib.loads(Path("Cargo.toml").read_text()).get("profile", {})
errors = []
for script in MOBILE_BUILD_SCRIPTS:
    names = built_profiles(script)
    if not names:
        errors.append(f"{script}: no mobile build found, update this check")
    for name in sorted(names):
        strategy = panic_strategy(profiles, name)
        print(f"{script}: profile {name}: panic = {strategy}")
        if strategy != "unwind":
            errors.append(f"Cargo.toml: profile {name} must unwind, not {strategy}")
for source in MOBILE_BUILD_SCRIPTS + OTHER_SOURCES:
    path = Path(source)
    if path.is_file():
        for number, line in enumerate(path.read_text().splitlines(), 1):
            if not line.lstrip().startswith("#") and ABORT.search(line):
                errors.append(f"{source}:{number}: overrides the panic strategy: {line.strip()}")
sys.exit("\n".join(errors) or None)
