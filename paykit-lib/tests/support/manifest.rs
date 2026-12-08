//! A small reader for the workspace's Cargo manifests, shared by the structural tests.
//!
//! It reads the TOML shapes Cargo manifests use in practice: inline and table dependency
//! entries, dotted keys, `target` sections, renamed packages and arrays over several lines.

use std::fs;
use std::path::{Path, PathBuf};

/// Which table of a manifest an entry sits in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// `[dependencies]` or `[build-dependencies]`, also under `[target.*]`.
    Normal,
    /// `[dev-dependencies]`, also under `[target.*]`.
    Dev,
    /// `[workspace.dependencies]`.
    Workspace,
    /// `[features]`.
    Features,
}

/// One dependency or feature entry.
pub struct Entry {
    /// The table the entry sits in.
    pub kind: Kind,
    /// The dependency's package name (after any `package = "..."` rename), or the feature name.
    pub name: String,
    /// The entry's value, with a table section's keys joined into one inline value.
    pub value: String,
}

/// The dependency and feature entries of one manifest.
pub struct Manifest(pub Vec<Entry>);

/// The workspace root, the parent of `paykit-lib`.
pub fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("paykit-lib sits in the workspace root")
        .to_path_buf()
}

/// The strings of a TOML value, in double or single quotes.
pub fn quoted(value: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut open: Option<(char, usize)> = None;
    for (i, c) in value.char_indices() {
        match open {
            Some((quote, start)) if c == quote => {
                out.push(&value[start..i]);
                open = None;
            }
            None if c == '"' || c == '\'' => open = Some((c, i + 1)),
            _ => {}
        }
    }
    out
}

/// The text of a line before any `#` comment outside quotes.
fn without_comment(line: &str) -> &str {
    let mut quote = None;
    for (i, c) in line.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '#' => return &line[..i],
            _ => {}
        }
    }
    line
}

/// The parts of a dotted header or key, keeping quoted parts whole.
fn dotted(text: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut quote = None;
    for c in text.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => parts.last_mut().expect("a part").push(c),
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '.' => parts.push(String::new()),
            None if !c.is_whitespace() => parts.last_mut().expect("a part").push(c),
            None => {}
        }
    }
    parts
}

/// Whether brackets and braces opened in `text` are all closed.
fn balanced(text: &str) -> bool {
    let quotes_removed: String = text
        .split(['"', '\''])
        .step_by(2)
        .collect::<Vec<_>>()
        .concat();
    let open = quotes_removed.matches(['[', '{']).count();
    open <= quotes_removed.matches([']', '}']).count()
}

/// The kind of a dependency or feature table, and the dependency a table section names.
fn classify(header: &str) -> Option<(Kind, Option<String>)> {
    let parts = dotted(header);
    let rest = match parts.first().map(String::as_str) {
        Some("target") if parts.len() > 2 => &parts[2..],
        Some("workspace") if parts.get(1).is_some_and(|p| p == "dependencies") => {
            return Some((Kind::Workspace, parts.get(2).cloned()))
        }
        _ => &parts[..],
    };
    let kind = match rest.first().map(String::as_str) {
        Some("dependencies") | Some("build-dependencies") => Kind::Normal,
        Some("dev-dependencies") => Kind::Dev,
        Some("features") if rest.len() == 1 && parts.len() == 1 => Kind::Features,
        _ => return None,
    };
    Some((kind, rest.get(1).cloned()))
}

impl Manifest {
    /// Reads the manifest at `path`.
    pub fn read(path: &Path) -> Self {
        Self::parse(&fs::read_to_string(path).expect("read manifest"))
    }

    /// Parses manifest text.
    pub fn parse(text: &str) -> Self {
        let mut entries: Vec<Entry> = Vec::new();
        let mut table: Option<(Kind, Option<String>)> = None;
        let mut pending = String::new();
        for line in text.lines() {
            pending.push_str(without_comment(line).trim());
            pending.push(' ');
            if !balanced(&pending) {
                continue;
            }
            let line = std::mem::take(&mut pending);
            let line = line.trim();
            if line.starts_with("[[") {
                table = None;
            } else if let Some(header) = line.strip_prefix('[') {
                table = classify(header.trim_end_matches(']'));
            } else if let (Some((kind, section)), Some((key, value))) =
                (&table, line.split_once('='))
            {
                let keys = dotted(key);
                let (name, value) = match section {
                    Some(name) => (name.clone(), format!("{} = {}", keys.join("."), value)),
                    None if keys.len() > 1 => (
                        keys[0].clone(),
                        format!("{} = {}", keys[1..].join("."), value),
                    ),
                    None => (keys[0].clone(), value.to_string()),
                };
                match entries
                    .iter_mut()
                    .find(|e| e.kind == *kind && e.name == name)
                {
                    Some(entry) => {
                        entry.value.push_str(", ");
                        entry.value.push_str(&value);
                    }
                    None => entries.push(Entry {
                        kind: *kind,
                        name,
                        value,
                    }),
                }
            }
        }
        // A renamed dependency is the package it names.
        for entry in entries.iter_mut().filter(|e| e.kind != Kind::Features) {
            if let Some(package) = field(&entry.value, "package") {
                entry.name = package;
            }
        }
        Manifest(entries)
    }

    /// The entries of one kind, as `(name, value)`.
    pub fn of(&self, kind: Kind) -> Vec<(&str, &str)> {
        self.0
            .iter()
            .filter(|e| e.kind == kind)
            .map(|e| (e.name.as_str(), e.value.as_str()))
            .collect()
    }
}

/// The string a `key = "..."` member of an inline value holds.
pub fn field(value: &str, key: &str) -> Option<String> {
    let compact: String = value.chars().filter(|c| !c.is_whitespace()).collect();
    let start = compact.find(&format!("{key}="))? + key.len() + 1;
    quoted(&compact[start..]).first().map(|s| s.to_string())
}

/// Whether an inline value sets `key = true`, however it is spaced.
pub fn is_true(value: &str, key: &str) -> bool {
    let compact: String = value.chars().filter(|c| !c.is_whitespace()).collect();
    compact.contains(&format!("{key}=true"))
}

/// The features an inline dependency value turns on.
pub fn enabled_features(value: &str) -> Vec<&str> {
    value
        .split_once("features")
        .map(|(_, rest)| quoted(rest.split(']').next().unwrap_or("")))
        .unwrap_or_default()
}

/// The workspace members, from the root manifest's `members` array.
pub fn members(root_manifest: &str) -> Vec<String> {
    let start = root_manifest
        .lines()
        .position(|l| l.trim_start().starts_with("members"))
        .expect("workspace members array");
    let array = root_manifest
        .lines()
        .skip(start)
        .map(without_comment)
        .collect::<Vec<_>>()
        .join("\n");
    let array = &array[..array.find(']').expect("members array ends")];
    quoted(array).into_iter().map(str::to_string).collect()
}
