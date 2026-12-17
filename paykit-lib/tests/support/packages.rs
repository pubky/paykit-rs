//! The workspace's packages as Cargo reads them, shared by the structural tests.

// Each test file reads only some of the fields.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::{collections::BTreeMap, env};

use serde::Deserialize;

/// One workspace member.
#[derive(Deserialize)]
pub struct Package {
    /// The package name.
    pub name: String,
    /// Its dependencies of every kind, with what they inherit from the workspace.
    pub dependencies: Vec<Dependency>,
    /// Its features, each with what it turns on.
    pub features: BTreeMap<String, Vec<String>>,
    /// What it builds.
    pub targets: Vec<Target>,
}

/// One dependency of a package.
#[derive(Deserialize)]
pub struct Dependency {
    /// The name of the package it names.
    pub name: String,
    /// The name the manifest gives it, where that differs.
    pub rename: Option<String>,
    /// `None` for a normal dependency, else `dev` or `build`.
    pub kind: Option<String>,
    /// The `cfg` or triple it is limited to.
    pub target: Option<String>,
    /// Whether a feature turns it on.
    pub optional: bool,
    /// The features it turns on.
    pub features: Vec<String>,
}

/// One build target of a package.
#[derive(Deserialize)]
pub struct Target {
    /// `lib`, `bin`, `test` and so on.
    pub kind: Vec<String>,
    /// Its root source file.
    pub src_path: PathBuf,
}

/// Every workspace member, from `cargo metadata`, which needs no network here.
pub fn packages() -> Vec<Package> {
    #[derive(Deserialize)]
    struct Metadata {
        packages: Vec<Package>,
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let output = Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .args([
            "metadata",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
        ])
        .arg("--manifest-path")
        .arg(manifest)
        .output()
        .expect("run cargo metadata");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice::<Metadata>(&output.stdout)
        .expect("read cargo metadata")
        .packages
}
