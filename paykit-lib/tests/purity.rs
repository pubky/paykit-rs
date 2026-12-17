//! `paykit-lib` stays pure: no I/O, no clock, no global state and no async, and no Paykit crate
//! signs or derives under a Dispatch label (Paykit spec 1, Paykit wire 1.5, Dispatch spec 1).
//!
//! The checks read each crate's production modules as Rust tokens, so comments don't count,
//! and they leave out items that only tests build.

use std::fs;
use std::path::{Path, PathBuf};

use proc_macro2::{Delimiter, Spacing, TokenStream, TokenTree};

#[path = "support/packages.rs"]
mod support;

use support::{packages, Package};

/// All that `paykit-lib` is built on. None of them does I/O, reads a clock or runs a task.
const LIB_DEPENDENCIES: &[&str] = &[
    "pubky-dispatch-core",
    "pubky-dispatch-signer",
    "serde",
    "serde_json",
    "thiserror",
];

/// The std modules that do I/O, read a clock or reach the process or its environment.
const IMPURE_STD_MODULES: &[&str] = &["env", "fs", "io", "net", "os", "path", "process", "thread"];

/// Names that read a clock, run async code, print or hold state that can change behind a shared
/// reference.
const IMPURE_NAMES: &[&str] = &[
    "async",
    "await",
    "SystemTime",
    "Instant",
    "UNIX_EPOCH",
    "Cell",
    "RefCell",
    "Once",
    "OnceCell",
    "OnceLock",
    "LazyCell",
    "LazyLock",
    "Mutex",
    "RwLock",
    "thread_local",
    "lazy_static",
    "once_cell",
    "print",
    "println",
    "eprint",
    "eprintln",
    "dbg",
];

/// What the production code of a crate says, in order.
#[derive(Default)]
struct Code {
    /// Names, punctuation and brackets.
    tokens: Vec<String>,
    /// Literals as written, documentation left out.
    literals: Vec<String>,
}

/// Whether a `cfg` predicate holds in test builds only.
fn is_test_predicate(predicate: &[TokenTree]) -> bool {
    match predicate {
        [TokenTree::Ident(name)] => name == "test" || name == "doctest",
        [TokenTree::Ident(name), TokenTree::Punct(_), TokenTree::Literal(value)] => {
            name == "feature" && value.to_string().starts_with("\"test-")
        }
        [TokenTree::Ident(name), TokenTree::Group(group)] => {
            let parts: Vec<TokenTree> = group.stream().into_iter().collect();
            let mut parts = parts
                .split(|t| matches!(t, TokenTree::Punct(p) if p.as_char() == ','))
                .filter(|p| !p.is_empty());
            match name.to_string().as_str() {
                "any" => parts.all(is_test_predicate),
                "all" => parts.any(is_test_predicate),
                _ => false,
            }
        }
        _ => false,
    }
}

/// Where the syntax node that starts at `start`, after a test-only attribute, ends: after its
/// body or its `;`, or before the `,` that ends a match arm, field, variant or element. A `,`
/// inside `<...>` belongs to the node.
fn end_of_attributed(tokens: &[TokenTree], start: usize) -> usize {
    let mut angles = 0usize;
    let mut i = start;
    while let Some(token) = tokens.get(i) {
        // The punctuation `token` is joined to, as `-` in `->` and `=` in `=>`.
        let joined = match i.checked_sub(1).and_then(|j| tokens.get(j)) {
            Some(TokenTree::Punct(p)) if p.spacing() == Spacing::Joint => Some(p.as_char()),
            _ => None,
        };
        i += 1;
        match token {
            TokenTree::Group(g) if g.delimiter() == Delimiter::Brace => return i,
            TokenTree::Punct(p) => match (p.as_char(), joined) {
                (';', _) => return i,
                (',', _) if angles == 0 => return i - 1,
                ('<', _) => angles += 1,
                // An arm's body starts after `=>`.
                ('>', Some('=')) => angles = 0,
                ('>', Some('-')) => {}
                ('>', _) => angles = angles.saturating_sub(1),
                _ => {}
            },
            _ => {}
        }
    }
    i
}

/// The name and the rest of an attribute's content.
fn attribute(content: TokenStream) -> (String, Vec<TokenTree>) {
    let mut content = content.into_iter();
    let name = content.next().map(|t| t.to_string()).unwrap_or_default();
    (name, content.collect())
}

/// Reads `stream`, the content of `file`, into `code`, with the modules it declares. `modules`
/// is the directory its `mod name;` files are in.
fn read_tokens(stream: TokenStream, file: &Path, modules: &Path, code: &mut Code) {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut path = None;
    let mut i = 0;
    while let Some(token) = tokens.get(i) {
        i += 1;
        match token {
            TokenTree::Punct(p) if p.as_char() == '#' => {
                if matches!(tokens.get(i), Some(TokenTree::Punct(p)) if p.as_char() == '!') {
                    i += 1;
                }
                let Some(TokenTree::Group(group)) = tokens.get(i) else {
                    continue;
                };
                i += 1;
                let (name, rest) = attribute(group.stream());
                match (name.as_str(), rest.as_slice()) {
                    ("doc", _) => {}
                    ("path", [_, TokenTree::Literal(value)]) => {
                        path = Some(value.to_string().trim_matches('"').to_string());
                    }
                    ("cfg", [TokenTree::Group(predicate)])
                        if is_test_predicate(
                            &predicate.stream().into_iter().collect::<Vec<_>>(),
                        ) =>
                    {
                        i = end_of_attributed(&tokens, i);
                        path = None;
                    }
                    _ => read_tokens(group.stream(), file, modules, code),
                }
            }
            TokenTree::Ident(word) if word == "mod" => {
                let name = tokens.get(i).map(ToString::to_string).unwrap_or_default();
                match tokens.get(i + 1) {
                    Some(TokenTree::Group(body)) => {
                        read_tokens(body.stream(), file, &modules.join(&name), code);
                    }
                    _ => {
                        let parent = file.parent().expect("a source directory");
                        let nested = modules.join(&name).join("mod.rs");
                        let target = match path.take() {
                            Some(path) => parent.join(path),
                            None if nested.is_file() => nested,
                            None => modules.join(format!("{name}.rs")),
                        };
                        read_file(&target, code);
                    }
                }
                i += 2;
            }
            TokenTree::Group(group) => {
                if group.delimiter() == Delimiter::Parenthesis
                    && i >= 3
                    && matches!(&tokens[i - 3], TokenTree::Ident(n) if n == "concat")
                    && matches!(&tokens[i - 2], TokenTree::Punct(p) if p.as_char() == '!')
                {
                    // `concat!` makes one literal of its arguments.
                    let joined: String = group
                        .stream()
                        .into_iter()
                        .filter_map(|t| match t {
                            TokenTree::Literal(l) => {
                                Some(l.to_string().trim_matches('"').to_string())
                            }
                            _ => None,
                        })
                        .collect();
                    code.literals.push(format!("\"{joined}\""));
                }
                let (open, close) = match group.delimiter() {
                    Delimiter::Parenthesis => ("(", ")"),
                    Delimiter::Brace => ("{", "}"),
                    Delimiter::Bracket => ("[", "]"),
                    Delimiter::None => ("", ""),
                };
                code.tokens.push(open.into());
                read_tokens(group.stream(), file, modules, code);
                code.tokens.push(close.into());
            }
            TokenTree::Literal(literal) => code.literals.push(literal.to_string()),
            TokenTree::Ident(_) | TokenTree::Punct(_) => code.tokens.push(token.to_string()),
        }
    }
}

fn read_file(file: &Path, code: &mut Code) {
    let source =
        fs::read_to_string(file).unwrap_or_else(|error| panic!("read {}: {error}", file.display()));
    let stream = source
        .parse()
        .unwrap_or_else(|error| panic!("parse {}: {error}", file.display()));
    let parent = file.parent().expect("a source directory");
    let modules = match file.file_stem().and_then(|stem| stem.to_str()) {
        Some("lib" | "main" | "mod") | None => parent.to_path_buf(),
        Some(stem) => parent.join(stem),
    };
    read_tokens(stream, file, &modules, code);
}

/// The production code of a package: its libraries and binaries, with their modules.
fn production_code(package: &Package) -> Code {
    let mut code = Code::default();
    for target in &package.targets {
        if target.kind.iter().any(|k| k.contains("lib") || k == "bin") {
            read_file(&target.src_path, &mut code);
        }
    }
    code
}

/// The code of one source text without modules of its own.
fn code_of(source: &str) -> Code {
    let mut code = Code::default();
    let file = PathBuf::from("src/lib.rs");
    read_tokens(
        source.parse().expect("Rust tokens"),
        &file,
        Path::new("src"),
        &mut code,
    );
    code
}

/// The std modules the code names, in paths and in grouped imports.
fn std_modules(tokens: &[String]) -> Vec<&str> {
    let mut modules = Vec::new();
    for (i, _) in tokens.iter().enumerate().filter(|(_, t)| *t == "std") {
        match tokens.get(i + 1..i + 4) {
            Some([a, b, open]) if a == ":" && b == ":" && open == "{" => {
                let mut depth = 1;
                let mut first = true;
                for token in &tokens[i + 4..] {
                    match token.as_str() {
                        "{" => depth += 1,
                        "}" => depth -= 1,
                        "," if depth == 1 => first = true,
                        name if depth == 1 && first => {
                            modules.push(name);
                            first = false;
                        }
                        _ => {}
                    }
                    if depth == 0 {
                        break;
                    }
                }
            }
            Some([a, b, name]) if a == ":" && b == ":" => modules.push(name),
            // `std` under another name.
            _ => modules.push("std"),
        }
    }
    modules
}

/// The roots `std`, `core` and `alloc` that the code imports everything of, as `use std::*;` or
/// `use std::{*};`, which would hide the module names checked here.
fn root_wildcards(tokens: &[String]) -> Vec<&str> {
    let mut found = Vec::new();
    for (i, root) in tokens.iter().enumerate() {
        if !["std", "core", "alloc"].contains(&root.as_str()) {
            continue;
        }
        let rest = match tokens.get(i + 1..) {
            Some([a, b, rest @ ..]) if a == ":" && b == ":" => rest,
            _ => continue,
        };
        // `*` right after `root::`, or first in a segment of the group after it.
        let mut depth = 0;
        for (j, token) in rest.iter().enumerate() {
            match token.as_str() {
                "{" => depth += 1,
                "}" => depth -= 1,
                "*" if depth <= 1 && (j == 0 || matches!(rest[j - 1].as_str(), "{" | ",")) => {
                    found.push(root.as_str());
                    break;
                }
                _ => {}
            }
            if depth == 0 {
                break;
            }
        }
    }
    found
}

/// What in the code breaks the library's purity.
fn impurities(code: &Code) -> Vec<String> {
    let names = code
        .tokens
        .iter()
        .filter(|t| IMPURE_NAMES.contains(&t.as_str()) || t.starts_with("Atomic"))
        .cloned();
    let modules = std_modules(&code.tokens)
        .into_iter()
        .filter(|m| *m == "std" || IMPURE_STD_MODULES.contains(m))
        .map(|m| format!("std::{m}"));
    let wildcards = root_wildcards(&code.tokens)
        .into_iter()
        .map(|r| format!("{r}::*"));
    let statics = code
        .tokens
        .windows(2)
        .filter(|w| w[0] == "static" && w[1] == "mut")
        .map(|_| "static mut".to_string());
    names
        .chain(modules)
        .chain(wildcards)
        .chain(statics)
        .collect()
}

fn lib() -> Package {
    packages()
        .into_iter()
        .find(|p| p.name == "paykit-lib")
        .expect("paykit-lib is a member")
}

/// The literals of the code that name a Dispatch label.
fn dispatch_labels(code: &Code) -> Vec<&String> {
    code.literals
        .iter()
        .filter(|l| l.contains("pubky-dispatch/v1/"))
        .collect()
}

#[test]
fn test_purity_lib_is_built_on_known_pure_crates() {
    for dependency in lib().dependencies {
        assert!(
            dependency.kind.as_deref() == Some("dev")
                || LIB_DEPENDENCIES.contains(&dependency.name.as_str()),
            "paykit-lib depends on {}: list it once it is known to do no I/O, read no clock and \
             run no task (Paykit spec 1)",
            dependency.name
        );
    }
}

#[test]
fn test_purity_lib_has_no_io_clock_async_or_global_state() {
    let code = production_code(&lib());
    assert!(code.tokens.iter().any(|t| t == "PaykitScope"));
    let found = impurities(&code);
    assert!(
        found.is_empty(),
        "paykit-lib uses {found:?}: it does no I/O, reads no clock and holds no global state"
    );
}

#[test]
fn test_purity_no_paykit_crate_uses_a_dispatch_label() {
    for package in packages() {
        let code = production_code(&package);
        let labels = dispatch_labels(&code);
        assert!(
            labels.is_empty(),
            "{} names {labels:?}: Paykit signs and derives under paykit/v1/ (Paykit wire 1.5) \
             and takes Dispatch paths from the Dispatch crates",
            package.name
        );
    }
}

#[test]
fn test_purity_finds_every_impure_construct() {
    for (source, expected) in [
        ("use std::time::SystemTime;", "SystemTime"),
        ("static mut X: u8 = 0;", "static mut"),
        ("pub async fn f() {}", "async"),
        ("fn f() { g().await }", "await"),
        ("use std::fs as files;", "std::fs"),
        ("fn f() { std::io::stdin(); }", "std::io"),
        ("use std::{fmt, net::{TcpStream, Ipv4Addr}};", "std::net"),
        ("use std::{fmt::{self, Debug}, env as e};", "std::env"),
        ("use std as s;", "std::std"),
        ("type Count = std::sync::atomic::AtomicU64;", "AtomicU64"),
        ("static C: Mutex<u8> = Mutex::new(0);", "Mutex"),
        ("fn f() { dbg!(1); }", "dbg"),
        ("mod a { fn f() { println!(); } }", "println"),
        (
            "#[cfg(any(test, feature = \"signer\"))] async fn f() {}",
            "async",
        ),
        ("#[cfg(not(test))] async fn f() {}", "async"),
        (
            "fn f(x: u8) -> bool { match x { #[cfg(test)] 0 => false, _ => std::fs::read(\"p\").is_ok() } }",
            "std::fs",
        ),
        ("struct S { #[cfg(test)] a: Map<K, V>, b: RefCell<u8> }", "RefCell"),
        ("enum E { #[cfg(test)] A, B(Cell<u8>) }", "Cell"),
        ("fn f() { #[cfg(test)] let a = 1; std::env::var(\"x\"); }", "std::env"),
        ("fn f() { [#[cfg(test)] 1, std::process::id()]; }", "std::process"),
        ("use std::*; fn f() { fs::read(\"p\"); }", "std::*"),
        ("use std::{*};", "std::*"),
        ("use core::{fmt, *};", "core::*"),
        ("static RUN: std::sync::Once = std::sync::Once::new();", "Once"),
    ] {
        let found = impurities(&code_of(source));
        assert!(
            found.iter().any(|f| f == expected),
            "{source}: {expected} missed in {found:?}"
        );
    }
}

#[test]
fn test_purity_leaves_out_comments_literals_and_test_items() {
    let source = "/// async fn\n// std::fs\n/* SystemTime */\n\
        fn a() -> &'static str { \"std::env\" }\n\
        static S: &str = \"Mutex\";\nuse std::{collections::BTreeMap, fmt::{self, Debug}};\n\
        #[cfg(test)] mod tests { async fn b() {} }\n\
        #[cfg(test)] mod elsewhere;\n\
        #[cfg(any(test, feature = \"test-vectors\"))] #[allow(unused)] fn c() { dbg!(1); }\n\
        fn m(x: u8) -> bool { match x { #[cfg(test)] 0 => std::fs::read(\"p\").is_ok(), _ => after_arm() } }\n\
        struct S { #[cfg(test)] a: Map<K, RefCell<V>>, b: u8 }\n\
        #[cfg(test)] fn t() -> Result<A, B> { std::fs::read(\"p\") }\n\
        use std::{collections::*, iter::once};\nfn o() { std::iter::once(1); }\n\
        const L: &str = concat!(\"paykit/v1/\", \"x\");\n\
        fn last() {}\n";
    let code = code_of(source);
    assert!(impurities(&code).is_empty(), "{:?}", impurities(&code));
    assert!(code.tokens.iter().any(|t| t == "last"));
    assert!(code.tokens.iter().any(|t| t == "after_arm"));
    assert!(code.tokens.iter().any(|t| t == "b"));
    assert_eq!(
        code.literals,
        [
            "\"std::env\"",
            "\"Mutex\"",
            "1",
            "\"paykit/v1/x\"",
            "\"paykit/v1/\"",
            "\"x\""
        ]
    );
}

#[test]
fn test_purity_finds_a_dispatch_label_split_by_concat() {
    let code = code_of("const L: &str = concat!(\"pubky-dispatch\", \"/v1/example\");");
    assert_eq!(dispatch_labels(&code), ["\"pubky-dispatch/v1/example\""]);
    let code = code_of("const L: &str = concat!(\"pubky-dispatch\", \"-core\");");
    assert!(dispatch_labels(&code).is_empty());
}
