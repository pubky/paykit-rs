//! `paykit-lib` stays pure: no I/O, no clock, no global state and no async, and no Paykit crate
//! signs or derives under a Dispatch label (Paykit spec 1, Paykit wire 1.5, Dispatch spec 1).
//!
//! The source checks scan code only: comments, doc comments and `#[cfg(test)]` items are removed
//! first, so prose that names a forbidden construct does not count.

use std::fs;
use std::path::{Path, PathBuf};

// This target reads only the dependency lists and members; the rest serves `workspace.rs`.
#[allow(dead_code)]
#[path = "support/manifest.rs"]
mod manifest;

use manifest::{members, root, Kind, Manifest};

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
    "diesel",
    "postgres",
    "tokio-postgres",
    "tempfile",
    "chrono",
    "time",
    "pubky",
    "pubky-dispatch-client",
    "pubky-dispatch-harness",
    "paykit-sdk",
    "paykit-ffi",
    "paykit-solver",
    "paykit-browser",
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
    "println!",
    "eprintln!",
    "print!",
    "eprint!",
    "dbg!",
];

/// The std modules that do I/O or reach the process environment.
const FORBIDDEN_STD_MODULES: &[&str] = &["fs", "net", "env", "process", "thread"];

/// Interior-mutable types that make a `static` global state.
const FORBIDDEN_STATIC_TYPES: &[&str] = &["Atomic", "Mutex", "RwLock", "RefCell"];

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
            // A comment between two tokens still separates them.
            code.push(' ');
            literal.push(false);
        } else if s[i] == 'r'
            && (i == 0
                || !ident(s[i - 1])
                || (matches!(s[i - 1], 'b' | 'c') && (i < 2 || !ident(s[i - 2]))))
            && matches!(next, Some('"') | Some('#'))
        {
            // A raw string: `r"..."` or `r#"..."#`, also after `b` or `c`.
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

/// Every `.rs` file under `dir`.
fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read source directory") {
        let path = entry.expect("source entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The modules `file` declares under `#[cfg(test)]` as `mod name;`.
fn test_module_names(src: &str) -> Vec<String> {
    let code: String = strip_comments(src).0.into_iter().collect();
    let mut names = Vec::new();
    for (at, attr) in code.match_indices("#[cfg(test)]") {
        let mut rest = code[at + attr.len()..].trim_start();
        while rest.starts_with("#[") {
            rest = rest[rest.find(']').map_or(rest.len(), |e| e + 1)..].trim_start();
        }
        if let Some(after) = rest.strip_prefix("pub") {
            rest = after.trim_start();
            if rest.starts_with('(') {
                rest = rest[rest.find(')').map_or(rest.len(), |e| e + 1)..].trim_start();
            }
        }
        let Some(after) = rest.strip_prefix("mod ") else {
            continue;
        };
        let after = after.trim_start();
        let name: String = after
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if after[name.len()..].trim_start().starts_with(';') {
            names.push(name);
        }
    }
    names
}

/// The non-test sources of one crate: every file under `src` except the files and directories
/// of modules declared under `#[cfg(test)]`.
fn production_files(src_dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    rust_files(src_dir, &mut files);
    let mut test_paths = Vec::new();
    for file in &files {
        let parent = file.parent().expect("a source directory");
        let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let module_dir = if matches!(stem, "lib" | "main" | "mod") {
            parent.to_path_buf()
        } else {
            parent.join(stem)
        };
        for name in test_module_names(&fs::read_to_string(file).expect("read source")) {
            test_paths.push(module_dir.join(format!("{name}.rs")));
            test_paths.push(module_dir.join(name));
        }
    }
    files.retain(|f| !test_paths.iter().any(|t| f.starts_with(t)));
    files
}

/// The std modules a grouped import such as `use std::{fs, io}` names.
fn grouped_std_modules(code: &str) -> Vec<String> {
    let mut modules = Vec::new();
    for (at, group) in code.match_indices("std::{") {
        let mut depth = 1;
        let mut item = String::new();
        for c in code[at + group.len()..].chars() {
            match c {
                '{' => depth += 1,
                '}' | ',' if depth == 1 => {
                    let first = item.trim().split([':', ' ']).next().unwrap_or("");
                    modules.push(first.to_string());
                    item.clear();
                    if c == '}' {
                        break;
                    }
                }
                '}' => depth -= 1,
                _ if depth == 1 => item.push(c),
                _ => {}
            }
        }
    }
    modules
}

/// The `static` items whose type holds interior-mutable state.
fn mutable_statics(code: &str, mask: &[bool]) -> Vec<String> {
    let chars: Vec<char> = code.chars().collect();
    let pattern: Vec<char> = "static".chars().collect();
    // A `'` before it makes a `'static` lifetime, not an item.
    let joined =
        |c: Option<&char>| c.is_some_and(|c| c.is_alphanumeric() || *c == '_' || *c == '\'');
    let mut found = Vec::new();
    for at in 0..chars.len() {
        if mask[at]
            || !chars[at..].starts_with(&pattern)
            || (at > 0 && joined(chars.get(at - 1)))
            || joined(chars.get(at + pattern.len()))
        {
            continue;
        }
        let item: String = chars[at..]
            .iter()
            .take_while(|c| **c != '=' && **c != ';')
            .collect();
        if FORBIDDEN_STATIC_TYPES.iter().any(|t| item.contains(t)) {
            found.push(item.trim().to_string());
        }
    }
    found
}

/// What in one source breaks the library's purity.
fn purity_violations(src: &str) -> Vec<String> {
    let (code, mask) = production_code(src);
    let mut found: Vec<String> = FORBIDDEN_LIB_CODE
        .iter()
        .filter(|needle| code_contains(&code, &mask, needle))
        .map(|needle| needle.to_string())
        .collect();
    for module in grouped_std_modules(&code) {
        if FORBIDDEN_STD_MODULES.contains(&module.as_str()) {
            found.push(format!("std::{{{module}}}"));
        }
    }
    found.extend(mutable_statics(&code, &mask));
    found
}

#[test]
fn test_purity_lib_manifest_has_no_runtime_io_or_paykit_dependency() {
    let manifest = Manifest::read(&Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"));
    let names: Vec<&str> = manifest
        .of(Kind::Normal)
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert!(names.contains(&"pubky-dispatch-core"));
    for forbidden in FORBIDDEN_LIB_DEPENDENCIES {
        assert!(
            !names.contains(forbidden),
            "paykit-lib [dependencies] names {forbidden}: the library is pure (Paykit spec 1)"
        );
    }
}

#[test]
fn test_purity_lib_source_has_no_async_clock_io_or_global_state() {
    let files = production_files(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
    assert!(files.len() > 5, "expected paykit-lib sources");
    for path in files {
        let found = purity_violations(&fs::read_to_string(&path).expect("read source"));
        assert!(
            found.is_empty(),
            "{} uses {found:?}: paykit-lib does no I/O, reads no clock and holds no global state",
            path.display()
        );
    }
}

#[test]
fn test_purity_no_paykit_source_uses_a_dispatch_label() {
    let root = root();
    let members = members(&fs::read_to_string(root.join("Cargo.toml")).expect("root manifest"));
    let mut files = Vec::new();
    for member in members {
        files.extend(production_files(&root.join(member).join("src")));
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
               { \"std::env\" }\nconst Q: char = '\"';\nconst R: &CStr = cr#\"println!(\"x\")\"#;\n\
               static S: &'static str = \"Mutex\";\n#[cfg(test)]\nmod tests { fn b() { \
               async {}; } }\nfn c() {}\n";
    assert!(
        purity_violations(src).is_empty(),
        "{:?}",
        purity_violations(src)
    );
    let (code, _) = production_code(src);
    assert!(code.contains("fn c()") && code.contains("\"std::env\""));
}

#[test]
fn test_purity_scanner_finds_code_constructs() {
    let src = "use std::time::SystemTime;\nstatic mut X: u8 = 0;\npub/**/async fn f() { \
               g().await }\nfn h() -> &'static str { r#\"x\"# }\nuse std::fs as files;\n\
               use std::{io, net::TcpStream, env as e};\nfn d() { dbg!(1); eprintln!(\"x\"); }\n\
               static COUNT: AtomicU64 = AtomicU64::new(0);\n\
               pub(crate) static CACHE: Mutex<Vec<u8>> = Mutex::new(Vec::new());\n";
    let found = purity_violations(src);
    for needle in [
        "SystemTime",
        "static mut",
        "async",
        ".await",
        "std::fs",
        "std::{net}",
        "std::{env}",
        "dbg!",
        "eprintln!",
        "static COUNT: AtomicU64",
        "static CACHE: Mutex<Vec<u8>>",
    ] {
        assert!(
            found.iter().any(|f| f == needle),
            "{needle} missed: {found:?}"
        );
    }
    assert!(!found
        .iter()
        .any(|f| f == "Instant" || f == "println!" || f == "std::{io}"));
}

#[test]
fn test_purity_test_modules_come_from_their_declarations() {
    let src = "#[cfg(test)]\nmod tests;\n#[cfg(test)]\n#[allow(dead_code)]\npub(crate) mod \
               fixtures;\nmod helpers;\n#[cfg(test)]\nmod inline {}\n";
    assert_eq!(test_module_names(src), vec!["tests", "fixtures"]);
}
