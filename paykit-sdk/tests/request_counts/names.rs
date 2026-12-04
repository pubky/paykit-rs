//! The test names CI selects this target by. CI runs this target in a step of its own, and
//! then the workspace's tests with `--skip test_request_counts_`, a filter on part of the
//! name. So every test of this target starts with `test_request_counts_`, and no test
//! elsewhere in the workspace has that in its name: such a test would be skipped there and
//! never run in CI, and a test here without it would run twice. This checks both.

use std::path::{Path, PathBuf};

/// The start of every test name in this target.
const PREFIX: &str = "test_request_counts_";

/// The folders the check doesn't read: build output, vendored code and hidden folders such
/// as `.git`.
const SKIPPED: [&str; 3] = ["target", "vendor", "node_modules"];

/// The workspace root, one folder above this crate.
fn workspace() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().unwrap_or(manifest).to_path_buf()
}

/// Every `.rs` file under `folder`, but in the folders [`SKIPPED`] lists or hidden ones.
fn sources(folder: &Path, found: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || SKIPPED.contains(&name.as_str()) {
            continue;
        }
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            sources(&path, found)?;
        } else if kind.is_file() && name.ends_with(".rs") {
            found.push(path);
        }
    }
    Ok(())
}

/// The names of the functions marked `#[test]` or `#[tokio::test]` in `source`.
fn tests_in(source: &str) -> Vec<&str> {
    let mut names = Vec::new();
    let mut marked = false;
    for line in source.lines().map(str::trim_start) {
        if line.starts_with("#[test]") || line.starts_with("#[tokio::test") {
            marked = true;
        } else if marked {
            if let Some((_, rest)) = line.split_once("fn ") {
                let end = rest.find(['(', '<']).unwrap_or(rest.len());
                names.push(rest[..end].trim());
                marked = false;
            }
        }
    }
    names
}

/// Whether `source` defines a function whose name starts with [`PREFIX`].
fn defines_prefixed(source: &str) -> bool {
    source.contains(&format!("fn {PREFIX}"))
}

#[test]
fn test_request_counts_names_select_this_target_only() -> std::io::Result<()> {
    let root = workspace();
    let target_file = root.join("paykit-sdk/tests/request_counts.rs");
    let target_folder = root.join("paykit-sdk/tests/request_counts");
    let mut found = Vec::new();
    sources(&root, &mut found)?;
    let mut wrong = Vec::new();
    let mut checked = 0;
    for path in found {
        let source = std::fs::read_to_string(&path)?;
        let shown = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .display()
            .to_string();
        if path == target_file || path.starts_with(&target_folder) {
            for name in tests_in(&source) {
                checked += 1;
                if !name.starts_with(PREFIX) {
                    wrong.push(format!(
                        "{shown}: the test {name} doesn't start with {PREFIX}"
                    ));
                }
            }
        } else if defines_prefixed(&source) {
            wrong.push(format!(
                "{shown}: a function named {PREFIX}... outside the request_counts target, \
                 which CI's workspace step skips"
            ));
        }
    }
    assert!(checked > 0, "no test found in the request_counts target");
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}

#[test]
fn test_request_counts_names_read_the_tests_of_a_source() {
    // Each line of the source starts a literal of its own, so this file's own check doesn't
    // read these lines as tests.
    let source = concat!(
        "    #[test]\n",
        "    fn test_request_counts_a() {}\n",
        "    #[tokio::test]\n",
        "    #[ignore]\n",
        "    async fn other<T>() -> TestResult {}\n",
        "    fn helper() {}\n",
    );
    assert_eq!(tests_in(source), ["test_request_counts_a", "other"]);
    assert!(defines_prefixed(source));
    assert!(!defines_prefixed("fn helper() {}\n"));
}
