//! Dependencies point one way, and test-only and development-only features and the Dispatch
//! harness stay out of every production build.

#[path = "support/packages.rs"]
mod support;

use support::{packages, Package};

/// The features for tests and for local development only, by the crate that declares them. No
/// normal or build dependency and no other feature turns one on.
const TEST_ONLY_FEATURES: &[(&str, &str)] = &[
    ("paykit-lib", "test-vectors"),
    ("paykit-sdk", "test-support"),
    ("paykit-ffi", "test-wallet"),
    ("paykit-ffi", "local-dispatch"),
    ("paykit-browser", "test-support"),
    ("paykit-browser", "local-dispatch"),
    ("pubky-dispatch", "test-util"),
    ("pubky-dispatch-core", "test-vectors"),
    ("pubky-dispatch-client", "test-support"),
    ("tokio", "test-util"),
];

/// The Dispatch's test service crate, which only tests and test-only features pull in.
const DISPATCH_HARNESS: &str = "pubky-dispatch-harness";

/// The browser rig's test bundle, the one member that is itself a test. It turns on test-only
/// features for [`BROWSER_TARGET`] only, so they never reach a native workspace build, and no
/// other member depends on it.
const BROWSER_RIG: &str = "paykit-browser-harness";

/// The binding crate for JavaScript in a browser.
const PAGE_BINDING: &str = "paykit-browser-js";

/// The target the browser rig builds for.
const BROWSER_TARGET: &str = r#"cfg(all(target_arch = "wasm32", target_os = "unknown"))"#;

fn is_test_only(krate: &str, feature: &str) -> bool {
    TEST_ONLY_FEATURES.contains(&(krate, feature))
}

/// What brings test code into the production builds of one package.
fn production_problems(package: &Package) -> Vec<String> {
    let mut problems = Vec::new();
    for dependency in &package.dependencies {
        if dependency.kind.as_deref() == Some("dev") {
            continue;
        }
        let name = &dependency.name;
        let in_rig =
            package.name == BROWSER_RIG && dependency.target.as_deref() == Some(BROWSER_TARGET);
        for feature in &dependency.features {
            if is_test_only(name, feature) && !in_rig {
                problems.push(format!("a dependency turns on {name}/{feature}"));
            }
        }
        if name == DISPATCH_HARNESS && !dependency.optional {
            problems.push(format!("every build depends on {name}"));
        }
    }
    for (feature, turned_on) in &package.features {
        if is_test_only(&package.name, feature) {
            continue;
        }
        for item in turned_on {
            // `feature`, `dep:name`, `name/feature` or `name?/feature`, where the name is the
            // one the manifest gives the dependency.
            let (key, dependency_feature) = match item.split_once('/') {
                Some((key, feature)) => (key.trim_end_matches('?'), Some(feature)),
                None => (item.strip_prefix("dep:").unwrap_or(item), None),
            };
            let krate = package
                .dependencies
                .iter()
                .find(|d| d.rename.as_deref().unwrap_or(&d.name) == key)
                .map_or(key, |d| d.name.as_str());
            let test_only = match dependency_feature {
                Some(feature) => is_test_only(krate, feature),
                None => is_test_only(&package.name, item),
            };
            if test_only || krate == DISPATCH_HARNESS {
                problems.push(format!("feature {feature} turns on {item}"));
            }
        }
    }
    problems
}

/// Where a package's declared `test-` features and the list disagree.
fn inventory_problems(package: &Package) -> Vec<String> {
    let unlisted = package
        .features
        .keys()
        .filter(|f| f.starts_with("test-") && !is_test_only(&package.name, f))
        .map(|f| format!("{f} is not in TEST_ONLY_FEATURES"));
    let gone = TEST_ONLY_FEATURES
        .iter()
        .filter(|(krate, f)| *krate == package.name && !package.features.contains_key(*f))
        .map(|(_, f)| format!("{f} is no longer declared"));
    unlisted.chain(gone).collect()
}

#[test]
fn test_workspace_dependencies_point_one_way() {
    let packages = packages();
    let members: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();
    for (krate, allowed) in [
        ("paykit-lib", &[][..]),
        // Bindings and routing are layers above the SDK
        // (`specs/v0.2/capabilities-and-routing.md`).
        ("paykit-sdk", &["paykit-lib"][..]),
    ] {
        let package = packages
            .iter()
            .find(|p| p.name == krate)
            .unwrap_or_else(|| panic!("{krate} is a member"));
        for dependency in &package.dependencies {
            let name = dependency.name.as_str();
            assert!(
                name == krate || allowed.contains(&name) || !members.contains(&name),
                "{krate} depends on {name}"
            );
        }
    }
    assert!(members.contains(&BROWSER_RIG));
    for package in &packages {
        assert!(
            package.dependencies.iter().all(|d| d.name != BROWSER_RIG),
            "{} depends on the browser rig's test bundle",
            package.name
        );
    }
}

/// What a page's binding crate must not build with: the signer, which holds identity keys, and
/// the bindings of the other languages, which its tests alone use.
fn page_binding_problems(package: &Package) -> Vec<String> {
    let mut problems = Vec::new();
    for dependency in &package.dependencies {
        if dependency.kind.as_deref() == Some("dev") {
            continue;
        }
        let name = dependency.name.as_str();
        if ["paykit-ffi", "pubky-dispatch-signer"].contains(&name) {
            problems.push(format!("it depends on {name}"));
        }
        if name == "paykit-lib" && dependency.features.iter().any(|f| f == "signer") {
            problems.push("it turns on paykit-lib/signer".to_owned());
        }
    }
    problems
}

#[test]
fn test_workspace_page_binding_builds_without_signer_or_other_bindings() {
    let packages = packages();
    let package = packages.iter().find(|p| p.name == PAGE_BINDING);
    let package = package.expect("the page's binding crate is a member");
    assert_eq!(page_binding_problems(package), Vec::<String>::new());

    let dependency = |name: &str, kind: Option<&str>, features: &[&str]| {
        serde_json::json!({ "name": name, "rename": null, "kind": kind, "target": null,
            "optional": false, "features": features })
    };
    let found = self::package(
        PAGE_BINDING,
        serde_json::json!([
            dependency("paykit-lib", None, &["signer"]),
            dependency("pubky-dispatch-signer", None, &[]),
            dependency("paykit-ffi", None, &[]),
            dependency("paykit-ffi", Some("dev"), &[]),
        ]),
        serde_json::json!({}),
    );
    assert_eq!(
        page_binding_problems(&found),
        [
            "it turns on paykit-lib/signer",
            "it depends on pubky-dispatch-signer",
            "it depends on paykit-ffi",
        ]
    );
}

#[test]
fn test_workspace_test_features_match_the_list() {
    for package in packages() {
        let problems = inventory_problems(&package);
        assert!(problems.is_empty(), "{}: {problems:?}", package.name);
    }
}

#[test]
fn test_workspace_production_builds_enable_no_test_feature_or_harness() {
    for package in packages() {
        let problems = production_problems(&package);
        assert!(problems.is_empty(), "{}: {problems:?}", package.name);
    }
}

/// A package from its name, dependencies and features, as `cargo metadata` writes them.
fn package(name: &str, dependencies: serde_json::Value, features: serde_json::Value) -> Package {
    serde_json::from_value(serde_json::json!({
        "name": name, "dependencies": dependencies, "features": features, "targets": [],
    }))
    .expect("a package")
}

#[test]
fn test_workspace_checks_find_test_code_in_production() {
    let found = package(
        "paykit-ffi",
        serde_json::json!([
            { "name": "paykit-sdk", "rename": "sdk", "kind": null, "target": null,
              "optional": false, "features": [] },
            { "name": "tokio", "rename": null, "kind": "build", "target": "cfg(windows)",
              "optional": false, "features": ["rt", "test-util"] },
            { "name": DISPATCH_HARNESS, "rename": null, "kind": null, "target": null,
              "optional": false, "features": [] },
        ]),
        serde_json::json!({
            "default": ["sdk/test-support"],
            "weak": ["sdk?/test-support"],
            "development": ["local-dispatch"],
            "own": ["test-wallet"],
            "tools": ["dep:pubky-dispatch-harness"],
            "test-extra": [],
        }),
    );
    assert_eq!(
        production_problems(&found),
        [
            "a dependency turns on tokio/test-util",
            "every build depends on pubky-dispatch-harness",
            "feature default turns on sdk/test-support",
            "feature development turns on local-dispatch",
            "feature own turns on test-wallet",
            "feature tools turns on dep:pubky-dispatch-harness",
            "feature weak turns on sdk?/test-support",
        ]
    );
    assert_eq!(
        inventory_problems(&found),
        [
            "test-extra is not in TEST_ONLY_FEATURES",
            "test-wallet is no longer declared",
            "local-dispatch is no longer declared",
        ]
    );
}

#[test]
fn test_workspace_checks_accept_test_code_in_tests() {
    let in_tests = package(
        "paykit-ffi",
        serde_json::json!([
            { "name": "paykit-sdk", "rename": null, "kind": "dev", "target": null,
              "optional": false, "features": ["test-support"] },
            { "name": DISPATCH_HARNESS, "rename": null, "kind": null, "target": null,
              "optional": true, "features": [] },
        ]),
        serde_json::json!({ "test-wallet": ["dep:pubky-dispatch-harness"] }),
    );
    assert!(production_problems(&in_tests).is_empty());

    let rig = |target: Option<&str>| {
        let dependencies = serde_json::json!([
            { "name": "paykit-sdk", "rename": null, "kind": null, "target": target,
              "optional": false, "features": ["test-support"] },
        ]);
        production_problems(&package(BROWSER_RIG, dependencies, serde_json::json!({})))
    };
    assert!(rig(Some(BROWSER_TARGET)).is_empty());
    assert_eq!(rig(None), ["a dependency turns on paykit-sdk/test-support"]);
}
