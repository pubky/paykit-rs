//! Repository-wide checks: relative Markdown links resolve, and code and configuration files
//! are ASCII. Both read the files git tracks, so local output and build folders never count.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Broken links, as `(file, target)`, that are fixed on the spec branch, not here.
const LINK_EXCEPTIONS: &[(&str, &str)] = &[
    // Library files that do not exist on this branch; spec files change on master.
    (
        "specs/payment-endpoint-identifier.md",
        "../paykit-lib/src/payment_endpoint.rs",
    ),
    (
        "specs/payment-endpoint-identifier.md",
        "../paykit-lib/README.md",
    ),
];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("paykit-lib sits in the workspace root")
        .to_path_buf()
}

/// The tracked files of the repository, outside the vendored crate.
fn tracked_files() -> Vec<String> {
    let output = Command::new("git")
        .args(["ls-files", "-z"])
        .current_dir(root())
        .output()
        .expect("run git ls-files");
    assert!(output.status.success(), "git ls-files failed");
    String::from_utf8(output.stdout)
        .expect("tracked paths are UTF-8")
        .split('\0')
        .filter(|p| !p.is_empty() && !p.starts_with("vendor/") && root().join(p).is_file())
        .map(str::to_string)
        .collect()
}

/// The relative link targets of one Markdown document, outside code fences and code spans.
fn relative_links(text: &str) -> Vec<(usize, String)> {
    let mut links = Vec::new();
    let mut in_fence = false;
    for (number, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        // Drop code spans: every other backtick-separated piece is code.
        let prose: String = line.split('`').step_by(2).collect::<Vec<_>>().join(" ");
        for (_, rest) in prose
            .match_indices("](")
            .map(|(i, _)| prose.split_at(i + 2))
        {
            // An angle-bracket destination `<path>` may hold spaces and ends at `>`.
            let target = match rest.strip_prefix('<') {
                Some(inner) => inner.split('>').next().unwrap_or(""),
                None => rest.split([')', ' ']).next().unwrap_or(""),
            };
            let skip = target.is_empty()
                || target.starts_with('#')
                || target.starts_with("http://")
                || target.starts_with("https://")
                || target.starts_with("mailto:")
                || target.contains(['{', '}', '<', '>', '$', '*']);
            if !skip {
                links.push((number + 1, target.to_string()));
            }
        }
    }
    links
}

#[test]
fn test_repository_relative_markdown_links_resolve() {
    let root = root();
    let mut broken = Vec::new();
    let documents: Vec<String> = tracked_files()
        .into_iter()
        .filter(|p| p.ends_with(".md"))
        .collect();
    assert!(documents.iter().any(|p| p == "README.md"));
    for path in documents {
        let text = fs::read_to_string(root.join(&path)).expect("read Markdown");
        let dir = Path::new(&path).parent().unwrap_or(Path::new(""));
        for (line, target) in relative_links(&text) {
            let file = target.split('#').next().unwrap_or("");
            let resolved = match file.strip_prefix('/') {
                Some(from_root) => root.join(from_root),
                None => root.join(dir).join(file),
            };
            if !resolved.exists() && !LINK_EXCEPTIONS.contains(&(path.as_str(), target.as_str())) {
                broken.push(format!("{path}:{line}: {target}"));
            }
        }
    }
    assert!(
        broken.is_empty(),
        "broken relative links:\n{}",
        broken.join("\n")
    );
}

#[test]
fn test_repository_link_reader_skips_code_and_external_links() {
    let text = "[a](docs/x.md#part) and `[b](code.md)` [c](https://e.com) [d](#top)\n\
                ```\n[e](fenced.md)\n```\n[f](../g.md \"title\") [h](<my file.md>)\n";
    let links: Vec<String> = relative_links(text).into_iter().map(|(_, t)| t).collect();
    assert_eq!(links, vec!["docs/x.md#part", "../g.md", "my file.md"]);
}

#[test]
fn test_repository_code_and_config_files_are_ascii() {
    let root = root();
    let checked: Vec<String> = tracked_files()
        .into_iter()
        .filter(|p| {
            [
                ".rs", ".toml", ".yml", ".yaml", ".sh", ".py", ".swift", ".kt", ".kts",
            ]
            .iter()
            .any(|e| p.ends_with(e))
                || p == "AGENTS.md"
                || p == "README.md"
        })
        .collect();
    assert!(checked.iter().any(|p| p == "Cargo.toml"));
    let mut failures = Vec::new();
    for path in checked {
        let bytes = fs::read(root.join(&path)).expect("read file");
        for (number, line) in bytes.split(|b| *b == b'\n').enumerate() {
            if !line.is_ascii() {
                failures.push(format!("{path}:{}", number + 1));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "non-ASCII lines:\n{}",
        failures.join("\n")
    );
}
