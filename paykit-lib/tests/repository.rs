//! Repository-wide checks: relative Markdown links resolve, and code and configuration files
//! are ASCII. Both know only the files git tracks, so local output and build folders never count.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

/// Links known to be broken, as `(file, target)`: the v0.1 specification names a README that
/// `paykit-lib` no longer has.
const LINK_EXCEPTIONS: &[(&str, &str)] = &[(
    "specs/payment-endpoint-identifier.md",
    "../paykit-lib/README.md",
)];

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

/// `line` with its code spans left out. A span opens with a run of backticks and closes at the
/// next run of exactly as many.
fn without_code_spans(line: &str) -> String {
    let mut prose = String::new();
    let mut rest = line;
    while let Some(start) = rest.find('`') {
        prose.push_str(&rest[..start]);
        let run = rest[start..].len() - rest[start..].trim_start_matches('`').len();
        let ticks = &rest[start..start + run];
        let after = &rest[start + ticks.len()..];
        let close = after.match_indices(ticks).find(|(i, _)| {
            !after[..*i].ends_with('`') && !after[i + ticks.len()..].starts_with('`')
        });
        match close {
            Some((i, _)) => {
                prose.push(' ');
                rest = &after[i + ticks.len()..];
            }
            None => {
                prose.push_str(ticks);
                rest = after;
            }
        }
    }
    prose + rest
}

/// The relative link targets of one Markdown document, outside code fences and code spans.
fn relative_links(text: &str) -> Vec<(usize, String)> {
    let mut links = Vec::new();
    let mut in_fence = false;
    // The prose, line for line, so a link may continue on the next line.
    let mut prose = String::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
        } else if !in_fence {
            prose.push_str(&without_code_spans(line));
        }
        prose.push('\n');
    }
    for (i, _) in prose.match_indices("](") {
        // The destination may follow spaces and one line break.
        let rest = prose[i + 2..].trim_start_matches([' ', '\t']);
        let rest = rest.strip_prefix('\n').unwrap_or(rest);
        let rest = rest.trim_start_matches([' ', '\t']);
        let number = prose[..i].matches('\n').count();
        // An angle-bracket destination `<path>` may hold spaces and ends at `>`.
        let target = match rest.strip_prefix('<') {
            Some(inner) => inner.split('>').next().unwrap_or(""),
            None => rest.split([')', ' ', '\t', '\n']).next().unwrap_or(""),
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
    links
}

/// The path a link in `document` leads to from the repository root, or `None` outside it.
fn resolve(document: &str, target: &str) -> Option<String> {
    let file = target.split('#').next().unwrap_or("");
    let from = match file.strip_prefix('/') {
        Some(_) => Path::new(""),
        None => Path::new(document).parent().unwrap_or(Path::new("")),
    };
    let mut parts: Vec<&str> = Vec::new();
    let path = from.join(file.trim_start_matches('/'));
    for part in path.components() {
        match part {
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::Normal(name) => parts.push(name.to_str()?),
            _ => {}
        }
    }
    Some(parts.join("/"))
}

#[test]
fn test_repository_relative_markdown_links_resolve() {
    let root = root();
    let tracked = tracked_files();
    // Every tracked file, and every directory that holds one.
    let known: BTreeSet<&str> = tracked
        .iter()
        .flat_map(|p| Path::new(p).ancestors().filter_map(Path::to_str))
        .collect();
    let mut broken = Vec::new();
    assert!(known.contains("README.md"));
    for path in tracked.iter().filter(|p| p.ends_with(".md")) {
        let text = fs::read_to_string(root.join(path)).expect("read Markdown");
        for (line, target) in relative_links(&text) {
            let resolves = resolve(path, &target).is_some_and(|p| known.contains(p.as_str()));
            if !resolves && !LINK_EXCEPTIONS.contains(&(path.as_str(), target.as_str())) {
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
fn test_repository_link_reader_finds_spaced_links_and_skips_double_backtick_code() {
    let text = "[a]( spaced.md ) [b](\n  next-line.md) ``[c](code.md)`` ``a ` b`` [d](after.md)\n\
                ``unclosed [e](open.md)\n";
    assert_eq!(
        relative_links(text),
        [
            (1, "spaced.md".to_string()),
            (1, "next-line.md".to_string()),
            (2, "after.md".to_string()),
            (3, "open.md".to_string()),
        ]
    );
}

#[test]
fn test_repository_links_resolve_from_their_document() {
    for (target, expected) in [
        ("wire-format.md#part", Some("specs/v0.2/wire-format.md")),
        ("../swap/spec.md", Some("specs/swap/spec.md")),
        ("/README.md", Some("README.md")),
        ("../..", Some("")),
        ("../../../outside.md", None),
    ] {
        assert_eq!(
            resolve("specs/v0.2/spec.md", target).as_deref(),
            expected,
            "{target}"
        );
    }
}

/// Whether the ASCII check reads the file at `path`: source, build and configuration files, and
/// the two top-level guides.
fn is_code_or_config(path: &str) -> bool {
    const EXTENSIONS: &[&str] = &[
        "rs",
        "toml",
        "yml",
        "yaml",
        "sh",
        "py",
        "swift",
        "kt",
        "kts",
        "js",
        "mjs",
        "ts",
        "tsx",
        "json",
        "gradle",
        "c",
        "cc",
        "cpp",
        "h",
        "hpp",
        "m",
        "mm",
        "properties",
        "pro",
        "xml",
        "podspec",
        "pbxproj",
        "xcscheme",
        "xcworkspacedata",
        "plist",
        "xcprivacy",
        "storyboard",
    ];
    let name = path.rsplit('/').next().unwrap_or(path);
    let extension = name.rsplit_once('.').map(|(_, e)| e);
    extension.is_some_and(|e| EXTENSIONS.contains(&e))
        || name.ends_with(".toml.in")
        || ["CMakeLists.txt", "Podfile"].contains(&name)
        || path == "AGENTS.md"
        || path == "README.md"
}

#[test]
fn test_repository_ascii_check_selects_code_and_config_files() {
    for path in [
        "Cargo.toml",
        "paykit-react-native/cpp/cpp-adapter.cpp",
        "paykit-react-native/ios/ReactNativePaykit.mm",
        "paykit-react-native/ios/ReactNativePaykit.h",
        "a/gradle.properties",
        "a/consumer-rules.pro",
        "paykit-react-native/android/CMakeLists.txt",
        "paykit-browser/rig/dispatch.toml.in",
        "a/AndroidManifest.xml",
        "paykit-react-native/example/ios/Podfile",
        "paykit-react-native/ReactNativePaykit.podspec",
        "a/App.xcodeproj/project.pbxproj",
        "a/Info.plist",
        "README.md",
    ] {
        assert!(is_code_or_config(path), "{path} is not checked");
    }
    for path in [
        "specs/v0.2/spec.md",
        "a/notes.txt",
        "a/icon.png",
        "a/Podfile.lock",
        "a/gradle-wrapper.jar",
        "docs/README.md",
    ] {
        assert!(!is_code_or_config(path), "{path} is checked");
    }
}

#[test]
fn test_repository_code_and_config_files_are_ascii() {
    let root = root();
    let checked: Vec<String> = tracked_files()
        .into_iter()
        .filter(|p| is_code_or_config(p))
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
