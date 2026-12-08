//! `paykit-lib` stays pure: no I/O, no clock, no global state and no async, and no Paykit crate
//! signs or derives under a Dispatch label (Paykit spec 1, Paykit wire 1.5, Dispatch spec 1).
//!
//! The source checks scan code only: comments, doc comments and `#[cfg(test)]` items are removed
//! first, so prose that names a forbidden construct does not count.

use std::fs;
use std::path::{Path, PathBuf};

/// Crates that would bring a runtime, network, database or filesystem into `paykit-lib`, or
/// another Paykit crate, which `paykit-lib` never depends on.
const FORBIDDEN_LIB_DEPENDENCIES: &[&str] = &[
    "tokio",
    "async-std",
    "smol",
    "futures",
    "futures-executor",
    "async-trait",
    "reqwest",
    "hyper",
    "ureq",
    "sqlx",
    "rusqlite",
    "tempfile",
    "pubky",
    "pubky-dispatch-client",
    "pubky-dispatch-harness",
    "paykit-sdk",
    "paykit-ffi",
    "paykit-solver",
];

/// Constructs that read a clock, do I/O, run async code or hold global state. Each is matched
/// as a whole word or path in code, outside string literals.
const FORBIDDEN_LIB_CODE: &[&str] = &[
    "async",
    ".await",
    "SystemTime",
    "Instant",
    "UNIX_EPOCH",
    "std::fs",
    "std::net",
    "std::env",
    "std::process",
    "std::thread",
    "static mut",
    "lazy_static",
    "once_cell",
    "OnceCell",
    "OnceLock",
    "LazyLock",
    "LazyCell",
    "thread_local",
];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("paykit-lib sits in the workspace root")
        .to_path_buf()
}

/// The dependency names of a manifest's `[dependencies]` and `[target.*.dependencies]`.
fn normal_dependency_names(manifest: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut in_deps = false;
    for line in manifest.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if let Some(header) = line.strip_prefix('[') {
            let header = header.trim_end_matches(']');
            in_deps = header == "dependencies"
                || (header.starts_with("target.") && header.ends_with(".dependencies"));
            if let Some(name) = header.strip_prefix("dependencies.") {
                names.push(name.to_string());
            }
        } else if in_deps {
            if let Some((name, _)) = line.split_once('=') {
                // A dotted key such as `serde.workspace` names the dependency before the dot.
                names.push(name.split('.').next().unwrap_or("").trim().to_string());
            }
        }
    }
    names
}

/// Rust source with comments removed, and a mask marking the characters inside string and
/// character literals.
fn strip_comments(src: &str) -> (Vec<char>, Vec<bool>) {
    let s: Vec<char> = src.chars().collect();
    let (mut code, mut literal) = (Vec::new(), Vec::new());
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut i = 0;
    while i < s.len() {
        let next = s.get(i + 1).copied();
        if s[i] == '/' && next == Some('/') {
            while i < s.len() && s[i] != '\n' {
                i += 1;
            }
        } else if s[i] == '/' && next == Some('*') {
            let mut depth = 0;
            while i < s.len() {
                if s[i] == '/' && s.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if s[i] == '*' && s.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
        } else if s[i] == 'r'
            && (i == 0 || !ident(s[i - 1]) || (s[i - 1] == 'b' && (i < 2 || !ident(s[i - 2]))))
            && matches!(next, Some('"') | Some('#'))
        {
            // A raw string: `r"..."` or `r#"..."#`, also after `b`.
            let mut j = i + 1;
            while s.get(j) == Some(&'#') {
                j += 1;
            }
            if s.get(j) != Some(&'"') {
                code.push(s[i]);
                literal.push(false);
                i += 1;
                continue;
            }
            let hashes = j - i - 1;
            let mut end = j + 1;
            while end < s.len()
                && !(s[end] == '"'
                    && s[end + 1..]
                        .iter()
                        .take(hashes)
                        .filter(|c| **c == '#')
                        .count()
                        == hashes)
            {
                end += 1;
            }
            let end = (end + 1 + hashes).min(s.len());
            for c in &s[i..end] {
                code.push(*c);
                literal.push(true);
            }
            i = end;
        } else if s[i] == '"'
            || (s[i] == '\'' && (next == Some('\\') || s.get(i + 2) == Some(&'\'')))
        {
            // A string or character literal; anything else after `'` is a lifetime.
            let quote = s[i];
            let mut j = i + 1;
            while j < s.len() && s[j] != quote {
                j += if s[j] == '\\' { 2 } else { 1 };
            }
            let end = (j + 1).min(s.len());
            for c in &s[i..end] {
                code.push(*c);
                literal.push(true);
            }
            i = end;
        } else {
            code.push(s[i]);
            literal.push(false);
            i += 1;
        }
    }
    (code, literal)
}

/// Comment-free code without its `#[cfg(test)]` items, and its literal mask.
fn production_code(src: &str) -> (String, Vec<bool>) {
    let (code, literal) = strip_comments(src);
    let attr: Vec<char> = "#[cfg(test)]".chars().collect();
    let (mut out, mut mask) = (String::new(), Vec::new());
    let mut i = 0;
    while i < code.len() {
        if !literal[i] && code[i..].starts_with(&attr) {
            // Skip the attribute, any further attributes, then the item up to its `;` or the
            // `}` that closes its body.
            let mut j = i + attr.len();
            let mut depth = 0usize;
            while j < code.len() {
                let c = code[j];
                j += 1;
                if literal[j - 1] {
                    continue;
                }
                match c {
                    '{' | '[' => depth += 1,
                    '}' | ']' => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 && c == '}' {
                            break;
                        }
                    }
                    ';' if depth == 0 => break,
                    _ => {}
                }
            }
            i = j;
        } else {
            out.push(code[i]);
            mask.push(literal[i]);
            i += 1;
        }
    }
    (out, mask)
}

/// Whether `needle` occurs in code (outside literals) as a whole word or path.
fn code_contains(code: &str, mask: &[bool], needle: &str) -> bool {
    let chars: Vec<char> = code.chars().collect();
    let pattern: Vec<char> = needle.chars().collect();
    let word = |c: Option<&char>| c.is_some_and(|c| c.is_alphanumeric() || *c == '_');
    (0..chars.len()).any(|i| {
        chars[i..].starts_with(&pattern)
            && !mask[i..i + pattern.len()].iter().any(|m| *m)
            && !(word(pattern.first()) && i > 0 && word(chars.get(i - 1)))
            && !(word(pattern.last()) && word(chars.get(i + pattern.len())))
    })
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read source directory") {
        let path = entry.expect("source entry").path();
        // Unit test modules kept in their own files are test code.
        if path
            .file_name()
            .is_some_and(|n| n == "tests" || n == "tests.rs")
        {
            continue;
        }
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

fn workspace_members() -> Vec<String> {
    let root = fs::read_to_string(workspace_root().join("Cargo.toml")).expect("root manifest");
    let line = root
        .lines()
        .find(|l| l.trim_start().starts_with("members"))
        .expect("workspace members");
    line.split('"')
        .skip(1)
        .step_by(2)
        .map(str::to_string)
        .collect()
}

#[test]
fn test_purity_lib_manifest_has_no_runtime_io_or_paykit_dependency() {
    let manifest = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
        .expect("paykit-lib manifest");
    let names = normal_dependency_names(&manifest);
    assert!(names.iter().any(|n| n == "pubky-dispatch-core"));
    for forbidden in FORBIDDEN_LIB_DEPENDENCIES {
        assert!(
            !names.iter().any(|n| n == forbidden),
            "paykit-lib [dependencies] names {forbidden}: the library is pure (Paykit spec 1)"
        );
    }
}

#[test]
fn test_purity_lib_source_has_no_async_clock_io_or_global_state() {
    let mut files = Vec::new();
    rust_files(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    assert!(files.len() > 5, "expected paykit-lib sources");
    for path in files {
        let (code, mask) = production_code(&fs::read_to_string(&path).expect("read source"));
        for needle in FORBIDDEN_LIB_CODE {
            assert!(
                !code_contains(&code, &mask, needle),
                "{} uses {needle:?}: paykit-lib does no I/O, reads no clock and holds no global \
                 state",
                path.display()
            );
        }
    }
}

#[test]
fn test_purity_no_paykit_source_uses_a_dispatch_label() {
    let root = workspace_root();
    let mut files = Vec::new();
    for member in workspace_members() {
        rust_files(&root.join(member).join("src"), &mut files);
    }
    assert!(!files.is_empty(), "expected Paykit sources");
    for path in files {
        let (code, _) = production_code(&fs::read_to_string(&path).expect("read source"));
        assert!(
            !code.contains("pubky-dispatch/v1/"),
            "{} uses a pubky-dispatch/v1/ label or path: Paykit signs and derives under \
             paykit/v1/ (Paykit wire 1.5) and takes Dispatch paths from the Dispatch crates",
            path.display()
        );
    }
}

#[test]
fn test_purity_scanner_ignores_comments_literals_and_test_items() {
    let src = "/// async fn\n// std::fs\n/* SystemTime /* nested */ */\nfn a() -> &'static str \
               { \"std::env\" }\nconst Q: char = '\"';\n#[cfg(test)]\nmod tests { fn b() { \
               async {}; } }\nfn c() {}\n";
    let (code, mask) = production_code(src);
    for needle in FORBIDDEN_LIB_CODE {
        assert!(!code_contains(&code, &mask, needle), "{needle} in {code}");
    }
    assert!(code.contains("fn c()") && code.contains("\"std::env\""));
}

#[test]
fn test_purity_scanner_finds_code_constructs() {
    let src = "use std::time::SystemTime;\nstatic mut X: u8 = 0;\nasync fn f() { g().await }\n\
               fn h() -> &'static str { r#\"x\"# }\nuse std::fs;\n";
    let (code, mask) = production_code(src);
    for needle in ["SystemTime", "static mut", "async", ".await", "std::fs"] {
        assert!(code_contains(&code, &mask, needle), "{needle} missed");
    }
    assert!(!code_contains(&code, &mask, "Instant"));
}

#[test]
fn test_purity_manifest_reader_takes_only_normal_dependencies() {
    let manifest = "[dependencies]\nserde.workspace = true\ntokio = \"1\" # runtime\n\
                    [dev-dependencies]\ntempfile = \"3\"\n";
    assert_eq!(normal_dependency_names(manifest), vec!["serde", "tokio"]);
}
