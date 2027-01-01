#!/usr/bin/env python3
"""Fails if a mobile build of the bindings would abort on panic.

UniFFI turns a Rust panic into a Kotlin or Swift error only when the library unwinds.
Needs Python 3.11+ for `tomllib`.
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
    "paykit-react-native/ubrn.test-wallet.config.yaml",
    "paykit-react-native/ubrn.local-dispatch.config.yaml",
    "paykit-react-native/package.json",
    ".github/actions/rn-android-setup/action.yml",
]
OTHER_SOURCES += [str(path) for path in Path(".github/workflows").glob("*.y*ml")]
ABORT = re.compile(r"panic[\\\"']*\s*=\s*[\\\"']*(immediate-)?abort|CARGO_PROFILE_\w+_PANIC|panic_immediate_abort")


# What Cargo's built-in profiles inherit from.
BUILT_IN = {"dev": None, "release": None, "test": "dev", "bench": "release"}
def panic_strategy(profiles, name):
    seen = set()
    while name:
        if name in seen:
            return "an `inherits` cycle"
        seen.add(name)
        if name not in profiles and name not in BUILT_IN:
            return "a profile missing from `Cargo.toml`"
        profile = profiles.get(name, {})
        if "panic" in profile:
            return profile["panic"]
        name = profile.get("inherits", BUILT_IN.get(name))
    return "unwind"


def built_profiles(script):
    """The profile of each command in `script` that builds for a mobile target."""
    # A backslash at the end of a comment does not continue the line.
    text = re.sub(r"(?m)^([ \t]*#.*|.*\s#[^\"'\n]*)\\$", r"\1", Path(script).read_text())
    commands = text.replace("\\\n", " ")
    profiles = set()
    for line in commands.splitlines():
        if line.lstrip().startswith("#") or not re.search(r"\bcargo\b(.*\sbuild\b|[^#;&|]*\s(b|rustc)(?![^\s;&|)<>]))", line):
            continue
        if not re.search(r"\s[\"']?--target[\"']?[ =]|\bcargo(\s+\+\S+)?\s+ndk\s", line):
            continue  # a host build, only used to generate bindings
        # Flags are read only up to a `#`, so a comment cannot supply one.
        flags = re.split(r"\s#", line)[0]
        named = re.search(r"--profile(?:=|\s+)(\"[^\"]*\"|'[^']*'|[^\s;&|)]+)", flags)
        release = re.search(r"\s([\"']?)(--release|-r)\1(?![\w-])", flags)
        profiles.add(re.sub(r"^([\"'])(.*)\1$", r"\2", named[1]) if named else "release" if release else None)
    return profiles


profiles = tomllib.loads(Path("Cargo.toml").read_text()).get("profile", {})
errors = []
# Builds outside `MOBILE_BUILD_SCRIPTS` (such as the React Native one) can select any profile.
for name, profile in profiles.items():
    if profile.get("panic", "unwind") != "unwind":
        errors.append(f"Cargo.toml: profile {name} must unwind, not {profile['panic']}")
for script in MOBILE_BUILD_SCRIPTS:
    names = built_profiles(script)
    if not names:
        errors.append(f"{script}: no mobile build found, update this check")
    for name in sorted(names, key=str):
        if name is None:
            errors.append(f"{script}: a mobile build without `--release` or `--profile`, update this check")
            continue
        if not re.fullmatch(r"[\w-]+", name):
            errors.append(f"{script}: cannot resolve `--profile {name}`, update this check")
            continue
        strategy = panic_strategy(profiles, name)
        print(f"{script}: profile {name}: panic = {strategy}")
        if strategy != "unwind":
            errors.append(f"Cargo.toml: profile {name} must unwind, not {strategy}")
for source in MOBILE_BUILD_SCRIPTS + OTHER_SOURCES:
    path = Path(source)
    if path.is_file():
        if ".cargo/config" in source and "include" in tomllib.loads(path.read_text()):
            errors.append(f"{source}: included config files are not checked")
        for number, line in enumerate(path.read_text().splitlines(), 1):
            if not line.lstrip().startswith("#") and ABORT.search(line):
                errors.append(f"{source}:{number}: overrides the panic strategy: {line.strip()}")
sys.exit("\n".join(dict.fromkeys(errors)) or None)
