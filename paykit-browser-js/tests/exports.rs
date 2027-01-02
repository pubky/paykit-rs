//! The names that JavaScript calls, as `src/exports` declares them, against the tables under "Calls"
//! in the README, and with their arguments against those of the npm package. Native only, as it reads
//! the sources.

#![cfg(not(target_arch = "wasm32"))]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

const README: &str = include_str!("../README.md");
const NPM_CALLS: &str = include_str!("../../paykit-browser-npm/src/calls.ts");

/// The names of a call's arguments, by the name of the call.
type Calls = BTreeMap<String, Vec<String>>;

/// The exported functions and the `Wallet`'s calls.
#[derive(Debug, Default, PartialEq)]
struct Exports {
    functions: Calls,
    calls: Calls,
}

/// Add the call `name`, which no other has.
fn add(calls: &mut Calls, name: &str, arguments: Vec<String>) {
    let other = calls.insert(name.to_owned(), arguments);
    assert_eq!(other, None, "{name} is there twice");
}

/// The arguments of the exported function whose declaration starts `source`, in lowerCamelCase.
fn arguments(source: &str) -> Vec<String> {
    let (_, declared) = source.split_once('(').unwrap();
    let (declared, _) = declared.split_once(')').unwrap();
    let declared = declared.split(',').map(str::trim);
    let declared = declared.filter(|argument| !matches!(*argument, "" | "&self"));
    let names = declared.map(|argument| {
        let name = argument.strip_suffix(": &JsValue");
        let mut words = name.expect("an unknown form").split('_');
        let first = words.next().unwrap().to_owned();
        words.fold(first, |name, word| {
            name + &word[..1].to_uppercase() + &word[1..]
        })
    });
    names.collect()
}

/// Add what the Rust file `source` exports to `exports`. It knows the forms of the attribute and of a
/// function that `src/exports` uses, and panics at another one, so that no name is missed.
fn read_source(source: &str, exports: &mut Exports) {
    let (mut in_wallet, mut renamed) = (false, None);
    let mut rest = source;
    for line in source.lines() {
        let from_here = rest;
        rest = rest.split_once('\n').map_or("", |(_, rest)| rest);
        let code = line.trim_start();
        let top_level = code.len() == line.len();
        if line == "}" {
            in_wallet = false;
        } else if code == "#[wasm_bindgen(js_class = Wallet)]" {
            in_wallet = true;
        } else if let Some(attribute) = code.strip_prefix("#[wasm_bindgen") {
            let name = attribute
                .strip_prefix("(js_name = ")
                .and_then(|rest| rest.strip_suffix(")]"));
            assert_eq!(renamed, None, "not read");
            renamed = Some(name.unwrap_or_else(|| panic!("unknown form: {line}")));
        } else if let Some(function) = code.strip_prefix("pub fn ") {
            let own = function.split('(').next().unwrap();
            match (renamed.take(), top_level) {
                (Some(name), true) => add(&mut exports.functions, name, arguments(from_here)),
                (name, false) if in_wallet => {
                    add(
                        &mut exports.calls,
                        name.unwrap_or(own),
                        arguments(from_here),
                    );
                }
                (None, _) => {}
                (Some(name), false) => panic!("{name} is exported outside the wallet"),
            }
        } else if code.starts_with("pub async fn ") {
            panic!("unknown form: {line}");
        } else if code.starts_with("pub struct ") {
            assert!(matches!(renamed.take(), None | Some("Wallet")), "{line}");
        }
    }
    assert_eq!(renamed, None, "not read");
}

/// Read every file under `folder` but the tests.
fn read_folder(folder: &Path, exports: &mut Exports) {
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            read_folder(&path, exports);
        } else if path.file_name().unwrap() != "tests.rs" {
            read_source(&fs::read_to_string(path).unwrap(), exports);
        }
    }
}

/// The names in the first column of the table with `header` in `section`: what stands between a
/// backtick and a bracket.
fn column(section: &str, header: &str) -> Vec<String> {
    let (_, table) = section.split_once(header).expect("the table is there");
    let rows = table.lines().skip(2).take_while(|row| row.starts_with('|'));
    let cells = rows.map(|row| row.split(" | ").next().unwrap());
    let names = cells.flat_map(|cell| {
        let calls = cell.split('`').skip(1).step_by(2);
        calls.map(|call| call.split_once('(').expect(call).0.to_owned())
    });
    names.collect()
}

/// The sorted names of the functions and of the wallet's calls in the README.
fn documented(readme: &str) -> [Vec<String>; 2] {
    let (_, section) = readme.split_once("\n## Calls\n").unwrap();
    let section = section.split("\n## ").next().unwrap();
    ["| Function |", "| Call |"].map(|header| {
        let mut names = column(section, header);
        names.sort_unstable();
        names
    })
}

/// The table `name` in the TypeScript `source`: a line for each call, with its arguments. It panics at
/// a line of another form.
fn npm_table(source: &str, name: &str) -> Calls {
    let header = format!("\nexport const {name} = {{\n");
    let (_, table) = source.split_once(&header).expect("the table is there");
    let (table, _) = table
        .split_once("\n} as const satisfies ")
        .expect("its end");
    let mut calls = Calls::new();
    for line in table.lines() {
        let entry = line.strip_prefix("  ").and_then(|line| {
            let (name, arguments) = line.strip_suffix("],")?.split_once(": [")?;
            let arguments = arguments
                .split(", ")
                .filter(|argument| !argument.is_empty());
            let arguments =
                arguments.map(|argument| word(argument.strip_prefix('"')?.strip_suffix('"')?));
            Some((word(name)?, arguments.collect::<Option<_>>()?))
        });
        let (name, arguments) = entry.unwrap_or_else(|| panic!("unknown form: {line}"));
        add(&mut calls, &name, arguments);
    }
    calls
}

/// `text`, if it is a name.
fn word(text: &str) -> Option<String> {
    let is_word = !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric());
    is_word.then(|| text.to_owned())
}

fn exported() -> Exports {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut exports = Exports::default();
    let file = fs::read_to_string(source.join("exports.rs")).unwrap();
    read_source(&file, &mut exports);
    read_folder(&source.join("exports"), &mut exports);
    exports
}

#[test]
fn test_exports_are_those_of_the_readme() {
    let Exports { functions, calls } = exported();
    assert!(functions.contains_key("openWallet") && calls.contains_key("close"));
    let exported = [functions, calls].map(|calls| calls.into_keys().collect::<Vec<_>>());
    assert_eq!(exported, documented(README));
}

#[test]
fn test_exports_have_the_arguments_of_the_npm_package() {
    let mut exported = exported();
    // `ref` is a keyword of Rust. An error names the argument `ref`.
    let confirm = exported.calls.get_mut("confirmPossiblyCancelled").unwrap();
    assert_eq!(confirm[1], "reference");
    confirm[1] = "ref".to_owned();
    let npm = Exports {
        functions: npm_table(NPM_CALLS, "paykitCalls"),
        calls: npm_table(NPM_CALLS, "walletCalls"),
    };
    assert_eq!(exported, npm);
}

#[test]
fn test_exports_npm_table_of_an_unknown_form_is_refused() {
    let read = |lines: &str| {
        let source = format!("\nexport const calls = {{\n{lines}\n}} as const satisfies Calls;\n");
        std::panic::catch_unwind(|| npm_table(&source, "calls")).ok()
    };
    let known = read("  close: [],\n  keepIt: [\"peer\", \"why\"],").unwrap();
    assert_eq!(known["close"], Vec::<String>::new());
    assert_eq!(known["keepIt"], ["peer", "why"]);
    for unknown in [
        "  // A comment.",
        "  ...others,",
        "  close: [], open: [],",
        "  close: [],\n  close: [],",
        "  close: [name],",
        "  close: [\"a\",\"b\"],",
        "  keepIt: [\n    \"peer\",\n  ],",
    ] {
        assert_eq!(read(unknown), None, "{unknown}");
    }
}

#[test]
fn test_exports_are_read_by_every_form_of_their_attribute() {
    let source = "
#[wasm_bindgen(js_name = openIt)]
pub fn open_it(host: &JsValue) -> Promise {
}

pub fn no_export() {
}

#[wasm_bindgen(js_class = Wallet)]
impl JsWallet {
    /// Docs.
    pub fn close(&self) -> Promise {
    }

    #[wasm_bindgen(js_name = keepPeer)]
    pub fn keep_peer(&self, peer: &JsValue) -> Promise {
    }

    #[wasm_bindgen(js_name = removePeer)]
    pub fn remove_peer(
        &self,
        peer: &JsValue,
        why_it_goes: &JsValue,
    ) -> Promise {
    }
}

impl JsWallet {
    pub fn no_call(&self) {
    }
}
";
    let mut exports = Exports::default();
    read_source(source, &mut exports);
    let calls = |calls: &[(&str, &[&str])]| {
        let calls = calls.iter().map(|(name, arguments)| {
            let arguments = arguments.iter().map(|argument| argument.to_string());
            (name.to_string(), arguments.collect())
        });
        calls.collect::<Calls>()
    };
    assert_eq!(exports.functions, calls(&[("openIt", &["host"])]));
    let expected: [(_, &[_]); 3] = [
        ("close", &[]),
        ("keepPeer", &["peer"]),
        ("removePeer", &["peer", "whyItGoes"]),
    ];
    assert_eq!(exports.calls, calls(&expected));
}

#[test]
fn test_exports_source_that_would_hide_a_name_is_refused() {
    let named = "#[wasm_bindgen(js_name = hidden)]";
    for source in [
        "#[wasm_bindgen]\npub fn hidden() {}".to_owned(),
        named.to_owned(),
        format!("{named}\n{named}\npub fn hidden() {{}}"),
        format!("{named}\npub struct Hidden;"),
        format!("{named}\npub async fn hidden() {{}}"),
        "#[wasm_bindgen(js_class = Wallet)]\nimpl JsWallet {\n    pub async fn hidden(&self) {}\n}"
            .to_owned(),
        format!("{named}\npub fn hidden(peer: JsValue) {{}}"),
        format!("{named}\npub fn hidden() {{}}\n{named}\npub fn other() {{}}"),
        format!("impl Other {{\n    {named}\n    pub fn hidden(&self) {{}}\n}}"),
    ] {
        let read = std::panic::catch_unwind(|| read_source(&source, &mut Exports::default()));
        assert!(read.is_err(), "{source}");
    }
}
