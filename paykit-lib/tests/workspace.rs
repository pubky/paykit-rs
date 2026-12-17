//! Dependencies point one way, and test-only features and the Dispatch harness stay out of
//! every production build.

use std::fs;

#[path = "support/manifest.rs"]
mod manifest;

use manifest::{enabled_features, is_true, members, quoted, root, Kind, Manifest};

/// The test-only features, by the crate that declares them. No crate's normal dependencies, no
/// workspace dependency and no other feature turns one on.
const TEST_ONLY_FEATURES: &[(&str, &str)] = &[
    ("paykit-lib", "test-vectors"),
    ("paykit-sdk", "test-support"),
    ("paykit-ffi", "test-wallet"),
    ("paykit-browser", "test-support"),
    ("pubky-dispatch", "test-util"),
    ("pubky-dispatch-core", "test-vectors"),
    ("pubky-dispatch-client", "test-support"),
    ("tokio", "test-util"),
];

/// The Dispatch's test service crate, which only tests and test-only features pull in.
const HARNESS: &str = "pubky-dispatch-harness";

/// The Paykit crates this file states rules for; every member is inspected.
const KNOWN_CRATES: &[&str] = &[
    "paykit-lib",
    "paykit-sdk",
    "paykit-ffi",
    "paykit-solver",
    "paykit-browser",
    BROWSER_RIG,
];

/// The browser rig's test bundle, the one member that is itself a test: it turns on test-only
/// features, so no other member depends on it.
const BROWSER_RIG: &str = "paykit-browser/rig/harness";

/// The package name of [`BROWSER_RIG`].
const BROWSER_RIG_PACKAGE: &str = "paykit-browser-harness";

fn workspace_members() -> Vec<String> {
    let members = members(&fs::read_to_string(root().join("Cargo.toml")).expect("root manifest"));
    for known in KNOWN_CRATES {
        assert!(members.iter().any(|m| m == known), "{known} is a member");
    }
    members
}

fn member(name: &str) -> Manifest {
    Manifest::read(&root().join(name).join("Cargo.toml"))
}

/// Every dependency name of a manifest, dev and build ones included.
fn all_dependencies(manifest: &Manifest) -> Vec<&str> {
    [Kind::Normal, Kind::Dev]
        .into_iter()
        .flat_map(|kind| manifest.of(kind))
        .map(|(name, _)| name)
        .collect()
}

fn is_test_only(krate: &str, feature: &str) -> bool {
    TEST_ONLY_FEATURES.contains(&(krate, feature))
}

/// The problems in one manifest's normal dependencies and features.
fn production_problems(krate: &str, manifest: &Manifest) -> Vec<String> {
    let mut problems = Vec::new();
    for (name, spec) in manifest.of(Kind::Normal) {
        for feature in enabled_features(spec) {
            if is_test_only(name, feature) {
                problems.push(format!(
                    "[dependencies] turns on test-only {name}/{feature}"
                ));
            }
        }
        if name == HARNESS && !is_true(spec, "optional") {
            problems.push(format!("[dependencies] pulls in {HARNESS} in every build"));
        }
    }
    for (feature, value) in manifest.of(Kind::Features) {
        if is_test_only(krate, feature) {
            continue;
        }
        for enabled in quoted(value) {
            let target = enabled.strip_prefix("dep:").unwrap_or(enabled);
            let (dep, dep_feature) = target.split_once('/').unwrap_or((krate, target));
            let dep = dep.trim_end_matches('?');
            // `"name"` and `"dep:name"` both turn on an optional dependency.
            if dep == HARNESS || dep_feature == HARNESS {
                problems.push(format!("feature {feature} pulls in {HARNESS}"));
            } else if is_test_only(dep, dep_feature) {
                problems.push(format!("feature {feature} turns on test-only {enabled}"));
            }
        }
    }
    problems
}

#[test]
fn test_workspace_dependencies_point_one_way() {
    let paykit = workspace_members();
    let lib = member("paykit-lib");
    for name in all_dependencies(&lib) {
        assert!(
            name == "paykit-lib" || !paykit.iter().any(|m| m == name),
            "paykit-lib depends on {name}: it depends on no other Paykit crate"
        );
    }
    let sdk = member("paykit-sdk");
    let sdk_normal: Vec<&str> = sdk.of(Kind::Normal).into_iter().map(|(n, _)| n).collect();
    assert!(
        sdk_normal.contains(&"paykit-lib"),
        "paykit-sdk builds on paykit-lib"
    );
    for name in all_dependencies(&sdk) {
        for bindings in ["paykit-ffi", "paykit-browser"] {
            assert_ne!(name, bindings, "paykit-sdk never depends on {bindings}");
        }
        // Routing is a layer above the protocol (specs/v0.2/capabilities-and-routing.md).
        assert_ne!(
            name, "paykit-solver",
            "paykit-sdk never depends on paykit-solver"
        );
    }
}

/// Where a crate's declared `test-` features and the list disagree.
fn inventory_problems(krate: &str, manifest: &Manifest) -> Vec<String> {
    let declared: Vec<&str> = manifest
        .of(Kind::Features)
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    let mut problems: Vec<String> = declared
        .iter()
        .filter(|f| f.starts_with("test-") && !is_test_only(krate, f))
        .map(|f| format!("{f} is not in TEST_ONLY_FEATURES"))
        .collect();
    for (owner, feature) in TEST_ONLY_FEATURES {
        if *owner == krate && !declared.contains(feature) {
            problems.push(format!("{feature} is no longer declared"));
        }
    }
    problems
}

#[test]
fn test_workspace_test_features_match_the_list() {
    for krate in workspace_members() {
        let problems = inventory_problems(&krate, &member(&krate));
        assert!(problems.is_empty(), "{krate}: {problems:?}");
    }
    let manifest = Manifest::parse(
        "[features]
test-extra = []
",
    );
    assert_eq!(
        inventory_problems("paykit-lib", &manifest),
        vec![
            "test-extra is not in TEST_ONLY_FEATURES",
            "test-vectors is no longer declared"
        ]
    );
}

#[test]
fn test_workspace_production_builds_enable_no_test_feature_or_harness() {
    let root_manifest = Manifest::read(&root().join("Cargo.toml"));
    // Members that say `workspace = true` take these features too.
    for (name, spec) in root_manifest.of(Kind::Workspace) {
        for feature in enabled_features(spec) {
            assert!(
                !is_test_only(name, feature),
                "[workspace.dependencies] turns on test-only {name}/{feature}"
            );
        }
    }
    for krate in workspace_members() {
        if krate == BROWSER_RIG {
            continue;
        }
        let manifest = member(&krate);
        assert!(
            !all_dependencies(&manifest).contains(&BROWSER_RIG_PACKAGE),
            "{krate} depends on the browser rig's test bundle"
        );
        let problems = production_problems(&krate, &manifest);
        assert!(problems.is_empty(), "{krate}: {problems:?}");
    }
}

#[test]
fn test_workspace_manifest_reader_finds_every_shape() {
    let manifest = Manifest::parse(
        "[dependencies]\nrt = { package = 'tokio', features = [\n  \"rt\",\n  'test-util',\n] }\n\
         paykit-lib.workspace = true # comment\n\
         [dependencies.pubky-dispatch-harness]\nworkspace = true\n\
         [build-dependencies]\nchrono = \"0.4\"\n\
         [target.'cfg(unix)'.dependencies]\npubky-dispatch-client = { features = [\"test-support\"] }\n\
         [target.'cfg(unix)'.dependencies.renamed]\npackage = \"pubky-dispatch-core\"\n\
         [dev-dependencies]\ntempfile = \"3\"\n\
         [features]\nextra = [\"pubky-dispatch-harness\"]\ntools = [\"dep:pubky-dispatch-harness\"]\n\
         [[bin]]\nname = \"x\"\n",
    );
    let normal: Vec<&str> = manifest
        .of(Kind::Normal)
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert_eq!(
        normal,
        vec![
            "tokio",
            "paykit-lib",
            HARNESS,
            "chrono",
            "pubky-dispatch-client",
            "pubky-dispatch-core"
        ]
    );
    let problems = production_problems("x", &manifest);
    for expected in [
        "[dependencies] turns on test-only tokio/test-util",
        "[dependencies] turns on test-only pubky-dispatch-client/test-support",
        "[dependencies] pulls in pubky-dispatch-harness in every build",
        "feature extra pulls in pubky-dispatch-harness",
        "feature tools pulls in pubky-dispatch-harness",
    ] {
        assert!(
            problems.iter().any(|p| p == expected),
            "{expected}: {problems:?}"
        );
    }

    let optional = Manifest::parse("[dependencies]\npubky-dispatch-harness={optional=true}\n");
    assert!(production_problems("x", &optional).is_empty());
    let root = Manifest::parse("[workspace.dependencies.serde]\nversion = \"1\"\n");
    assert_eq!(root.of(Kind::Workspace)[0].0, "serde");
    assert_eq!(
        members("[workspace]\nmembers = [\n  \"a\", # first\n  'b',\n]\n"),
        vec!["a", "b"]
    );
}
