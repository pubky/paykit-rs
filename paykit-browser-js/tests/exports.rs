//! The names that JavaScript calls, as `src/exports` declares them, against the tables under "Calls"
//! in the README. Native only, as it reads the sources.

#![cfg(not(target_arch = "wasm32"))]

use std::fs;
use std::path::Path;

const README: &str = include_str!("../README.md");

/// The sorted names of the exported functions and of the `Wallet`'s calls.
#[derive(Debug, Default, PartialEq)]
struct Names {
    functions: Vec<String>,
    calls: Vec<String>,
}

impl Names {
    fn sorted(mut self) -> Self {
        self.functions.sort_unstable();
        self.calls.sort_unstable();
        self
    }
}

/// Add what the Rust file `source` exports to `names`. It knows the forms of the attribute that
/// `src/exports` uses, and panics at another one, so that no name is missed.
fn read_source(source: &str, names: &mut Names) {
    let (mut in_wallet, mut renamed) = (false, None);
    for line in source.lines() {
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
        } else if let Some(function) = function_of(code) {
            let own = function.split(['(', '<']).next().unwrap();
            match (renamed.take(), top_level) {
                (Some(name), true) => names.functions.push(name.to_owned()),
                (name, false) if in_wallet => names.calls.push(name.unwrap_or(own).to_owned()),
                (None, _) => {}
                (Some(name), false) => panic!("{name} is exported outside the wallet"),
            }
        } else if code.starts_with("pub struct ") {
            assert!(matches!(renamed.take(), None | Some("Wallet")), "{line}");
        }
    }
    assert_eq!(renamed, None, "not read");
}

/// What follows `fn` in the line that begins a public function.
fn function_of(code: &str) -> Option<&str> {
    let code = code.strip_prefix("pub ")?;
    code.strip_prefix("async ")
        .unwrap_or(code)
        .strip_prefix("fn ")
}

/// Read every file under `folder` but the tests.
fn read_folder(folder: &Path, names: &mut Names) {
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            read_folder(&path, names);
        } else if path.file_name().unwrap() != "tests.rs" {
            read_source(&fs::read_to_string(path).unwrap(), names);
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

fn documented(readme: &str) -> Names {
    let (_, section) = readme.split_once("\n## Calls\n").unwrap();
    let section = section.split("\n## ").next().unwrap();
    Names {
        functions: column(section, "| Function |"),
        calls: column(section, "| Call |"),
    }
    .sorted()
}

fn exported() -> Names {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut names = Names::default();
    let file = fs::read_to_string(source.join("exports.rs")).unwrap();
    read_source(&file, &mut names);
    read_folder(&source.join("exports"), &mut names);
    names.sorted()
}

#[test]
fn test_exports_are_those_of_the_readme() {
    let exported = exported();
    assert!(exported.functions.iter().any(|name| name == "openWallet"));
    assert!(exported.calls.iter().any(|name| name == "close"));
    assert_eq!(exported, documented(README));
}

#[test]
fn test_exports_name_that_only_one_side_has_is_found() {
    // A row less, and a row more.
    let close = "| `close()` | closes the wallet and releases its store |\n";
    assert!(README.contains(close));
    let less = README.replace(close, "");
    let more = README.replace(close, &format!("{close}| `open()` | opens |\n"));
    for readme in [less, more] {
        assert_ne!(exported(), documented(&readme));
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
    pub async fn keep_peer(&self, peer: &JsValue) -> Promise {
    }
}

impl JsWallet {
    pub fn no_call(&self) {
    }
}
";
    let mut names = Names::default();
    read_source(source, &mut names);
    assert_eq!(names.functions, ["openIt"]);
    assert_eq!(names.calls, ["close", "keepPeer"]);
}

#[test]
fn test_exports_source_that_would_hide_a_name_is_refused() {
    let named = "#[wasm_bindgen(js_name = hidden)]";
    for source in [
        "#[wasm_bindgen]\npub fn hidden() {}".to_owned(),
        named.to_owned(),
        format!("{named}\n{named}\npub fn hidden() {{}}"),
        format!("{named}\npub struct Hidden;"),
        format!("impl Other {{\n    {named}\n    pub fn hidden(&self) {{}}\n}}"),
    ] {
        let read = std::panic::catch_unwind(|| read_source(&source, &mut Names::default()));
        assert!(read.is_err(), "{source}");
    }
}
