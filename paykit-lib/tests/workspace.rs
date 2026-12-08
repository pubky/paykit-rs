//! Dependencies point one way, and test-only features and the Dispatch harness stay out of
//! every production build.
//!
//! The manifests are read as plain text: each dependency and feature fits on one line.

use std::fs;
use std::path::{Path, PathBuf};

/// The test-only features, by the crate that declares them. No crate's normal dependencies, no
/// workspace dependency and no other feature turns one on.
const TEST_ONLY_FEATURES: &[(&str, &str)] = &[
    ("paykit-lib", "test-vectors"),
    ("paykit-sdk", "test-support"),
    ("paykit-ffi", "test-wallet"),
    ("pubky-dispatch-core", "test-vectors"),
    ("pubky-dispatch-client", "test-support"),
];

/// The Dispatch's test service crate, which only tests and test-only features pull in.
const HARNESS: &str = "pubky-dispatch-harness";

/// The Paykit crates of the workspace.
const PAYKIT_CRATES: &[&str] = &["paykit-lib", "paykit-sdk", "paykit-ffi", "paykit-solver"];

/// One manifest, as `(section, key, value)` lines.
struct Manifest(Vec<(String, String, String)>);

impl Manifest {
    fn read(path: &Path) -> Self {
        let text = fs::read_to_string(path).expect("read manifest");
        let mut section = String::new();
        let mut lines = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('#') || line.is_empty() {
                continue;
            }
            if let Some(header) = line.strip_prefix('[') {
                section = header.trim_end_matches(']').to_string();
            } else if let Some((key, value)) = line.split_once('=') {
                // A dotted key such as `paykit-lib.workspace` names the dependency before the dot.
                let key = key.split('.').next().unwrap_or("").trim();
                lines.push((section.clone(), key.to_string(), value.to_string()));
            }
        }
        Manifest(lines)
    }

    /// `(name, spec)` of each entry in a dependency section matching `wanted`.
    fn dependencies(&self, wanted: impl Fn(&str) -> bool) -> Vec<(&str, &str)> {
        self.0
            .iter()
            .filter(|(section, _, _)| wanted(section))
            .map(|(_, key, value)| (key.as_str(), value.as_str()))
            .collect()
    }

    /// Entries of `[dependencies]` and `[target.*.dependencies]`.
    fn normal(&self) -> Vec<(&str, &str)> {
        self.dependencies(|s| {
            s == "dependencies" || (s.starts_with("target.") && s.ends_with(".dependencies"))
        })
    }

    /// Entries of every dependency section, dev and build ones included.
    fn all(&self) -> Vec<(&str, &str)> {
        self.dependencies(|s| s.ends_with("dependencies") && s != "workspace.dependencies")
    }

    /// `(name, enabled)` of each entry of `[features]`.
    fn features(&self) -> Vec<(&str, &str)> {
        self.dependencies(|s| s == "features")
    }
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("paykit-lib sits in the workspace root")
        .to_path_buf()
}

fn member(name: &str) -> Manifest {
    Manifest::read(&root().join(name).join("Cargo.toml"))
}

/// The quoted strings of a TOML value, such as the members of a `features` array.
fn quoted(value: &str) -> Vec<&str> {
    value.split('"').skip(1).step_by(2).collect()
}

/// The quoted features a dependency spec turns on.
fn enabled_features(spec: &str) -> Vec<&str> {
    spec.split_once("features")
        .map(|(_, rest)| quoted(rest.split(']').next().unwrap_or("")))
        .unwrap_or_default()
}

fn is_test_only(krate: &str, feature: &str) -> bool {
    TEST_ONLY_FEATURES.contains(&(krate, feature))
}

#[test]
fn test_workspace_dependencies_point_one_way() {
    let lib = member("paykit-lib");
    for (name, _) in lib.all() {
        assert!(
            name == "paykit-lib" || !PAYKIT_CRATES.contains(&name),
            "paykit-lib depends on {name}: it depends on no other Paykit crate"
        );
    }
    let sdk = member("paykit-sdk");
    let sdk_normal: Vec<&str> = sdk.normal().into_iter().map(|(n, _)| n).collect();
    assert!(
        sdk_normal.contains(&"paykit-lib"),
        "paykit-sdk builds on paykit-lib"
    );
    for (name, _) in sdk.all() {
        assert_ne!(name, "paykit-ffi", "paykit-sdk never depends on paykit-ffi");
    }
}

#[test]
fn test_workspace_test_features_are_declared_where_listed() {
    for (krate, feature) in TEST_ONLY_FEATURES {
        if PAYKIT_CRATES.contains(krate) {
            assert!(
                member(krate)
                    .features()
                    .iter()
                    .any(|(name, _)| name == feature),
                "{krate} no longer declares {feature}; update TEST_ONLY_FEATURES"
            );
        }
    }
}

#[test]
fn test_workspace_production_builds_enable_no_test_feature_or_harness() {
    let root_manifest = Manifest::read(&root().join("Cargo.toml"));
    // Members that say `workspace = true` take these features too.
    for (name, spec) in root_manifest.dependencies(|s| s == "workspace.dependencies") {
        for feature in enabled_features(spec) {
            assert!(
                !is_test_only(name, feature),
                "[workspace.dependencies] turns on test-only {name}/{feature}"
            );
        }
    }
    for krate in PAYKIT_CRATES {
        let manifest = member(krate);
        for (name, spec) in manifest.normal() {
            for feature in enabled_features(spec) {
                assert!(
                    !is_test_only(name, feature),
                    "{krate} [dependencies] turns on test-only {name}/{feature}"
                );
            }
            if name == HARNESS {
                assert!(
                    spec.contains("optional = true"),
                    "{krate} [dependencies] pulls in {HARNESS} in every build"
                );
            }
        }
        for (feature, value) in manifest.features() {
            if is_test_only(krate, feature) {
                continue;
            }
            for enabled in quoted(value) {
                let (dep, dep_feature) = enabled.split_once('/').unwrap_or((krate, enabled));
                let dep = dep.trim_end_matches('?');
                assert!(
                    !is_test_only(dep, dep_feature),
                    "{krate} feature {feature} turns on test-only {enabled}"
                );
                assert_ne!(
                    enabled.strip_prefix("dep:"),
                    Some(HARNESS),
                    "{krate} feature {feature} pulls in {HARNESS}"
                );
            }
        }
    }
}

#[test]
fn test_workspace_feature_parsing_reads_specs() {
    assert_eq!(
        enabled_features(r#"{ workspace = true, features = ["test-support", "x"] }"#),
        vec!["test-support", "x"]
    );
    assert!(enabled_features(r#"{ workspace = true, optional = true }"#).is_empty());
    assert!(is_test_only("paykit-lib", "test-vectors"));
    assert!(!is_test_only("paykit-lib", "signer"));
}
