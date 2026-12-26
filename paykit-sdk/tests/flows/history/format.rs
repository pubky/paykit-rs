//! The formats of a history as the mover of these tests writes them: files of records, index
//! pages that say which file has which record, a root that names the pages, and the history
//! record with the root's name. All that the tests know of the formats and of the places is here.

use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::Label;
use pubky_dispatch_client::app::{Collection as DispatchCollection, RecordTarget};
use pubky_dispatch_core::enc::{b64, derive, hash, unb64, unb64_array};
use serde_json::{json, Value};

/// The name of a file: the hash of its bytes.
pub(super) type Name = [u8; 32];

/// How much of a record key a page holds.
const TAG_LEN: usize = 12;

/// Whose records a history has: there is one for the payer, one for the payee, and one for each
/// label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Side {
    Payer,
    Payee(Option<Label>),
}

/// What a file at the Homeserver is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Records,
    Page,
    Root,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Records => "file",
            Self::Page => "page",
            Self::Root => "root",
        }
    }

    /// What a file of this kind is sealed for, `history` being the history record's key.
    pub(super) fn sealed_for(self, history: &[u8; 32]) -> [u8; 32] {
        let parts: [&[u8]; 2] = [history, self.as_str().as_bytes()];
        derive("pubky-dispatch/v1/history-file", &parts)
    }
}

impl Side {
    /// The collection of the records the history has.
    pub(super) fn activity(&self) -> Collection {
        match self {
            Self::Payer => Collection::PayerActivity,
            Self::Payee(_) => Collection::PayeeActivity,
        }
    }

    pub(super) fn label(&self) -> Option<&Label> {
        match self {
            Self::Payer => None,
            Self::Payee(label) => label.as_ref(),
        }
    }

    /// The scope that reads and writes the records, the history record and the files.
    pub(super) fn scope(&self) -> String {
        self.activity().policy(self.label()).read_scope
    }

    /// The target of the activity record at `natural`.
    pub(super) fn record(&self, natural: &[u8]) -> RecordTarget {
        let policy = self.activity().policy(self.label());
        RecordTarget::new(
            DispatchCollection::new(self.activity().name(), policy),
            natural,
        )
    }

    /// Where the history record of the identity `own` is.
    pub(super) fn history(&self, own: &[u8; 32]) -> RecordTarget {
        let history = self.activity().history().unwrap();
        let policy = history.policy(self.label());
        RecordTarget::new(
            DispatchCollection::new(history.name(), policy),
            &natural_key::history(own),
        )
    }

    /// The folder of the history's files of `kind`.
    pub(super) fn folder(&self, kind: Kind) -> String {
        let role = match self {
            Self::Payer => "payer".to_owned(),
            Self::Payee(None) => "payee".to_owned(),
            Self::Payee(Some(label)) => format!("payee/labels/{}", label.as_str()),
        };
        format!("/priv/paykit/v1/{role}/history/{}/", kind.as_str())
    }

    /// The path of the file `name`.
    pub(super) fn path(&self, kind: Kind, name: &Name) -> String {
        format!("{}{}", self.folder(kind), b64(name))
    }
}

/// The name of a file with `bytes`.
pub(super) fn name_of(bytes: &[u8]) -> Name {
    hash(bytes)
}

fn text(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}

fn name(value: &Value) -> Option<Name> {
    unb64_array(value.as_str()?).ok()
}

/// A record in a file: its key, and its value as the Dispatch held it.
pub(super) type InFile = ([u8; 32], Value);

/// A file of records of `side`.
pub(super) fn records(side: &Side, records: &[InFile]) -> Vec<u8> {
    let mut records: Vec<_> = records.iter().collect();
    records.sort_by_key(|(key, _)| *key);
    let records: Vec<_> = records
        .into_iter()
        .map(|(key, value)| {
            json!({ "collection": side.activity().name(), "key": b64(key), "value": value })
        })
        .collect();
    text(&json!({ "v": 1, "records": records }))
}

pub(super) fn read_records(bytes: &[u8]) -> Option<Vec<InFile>> {
    let file: Value = serde_json::from_slice(bytes).ok()?;
    let records = file["records"].as_array()?.iter();
    records
        .map(|record| Some((name(&record["key"])?, record["value"].clone())))
        .collect()
}

/// One file as a page has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Listed {
    pub(super) file: Name,
    /// The first bytes of each of its record keys.
    tags: Vec<u8>,
    /// Its member of the page.
    entry: Value,
}

impl Listed {
    /// The file `file`, which has the records at `keys`.
    pub(super) fn new(file: Name, keys: &[[u8; 32]]) -> Self {
        let mut keys = keys.to_vec();
        keys.sort_unstable();
        let tags: Vec<u8> = keys
            .iter()
            .flat_map(|key| &key[..TAG_LEN])
            .copied()
            .collect();
        let entry = json!({ "name": b64(&file), "keys": b64(&tags) });
        Self { file, tags, entry }
    }

    /// Whether the page says that this file has the record at `key`.
    pub(super) fn has(&self, key: &[u8; 32]) -> bool {
        self.tags.chunks(TAG_LEN).any(|tag| *tag == key[..TAG_LEN])
    }
}

/// An index page.
pub(super) fn page(files: &[Listed]) -> Vec<u8> {
    let files: Vec<_> = files.iter().map(|file| &file.entry).collect();
    text(&json!({ "v": 1, "files": files }))
}

pub(super) fn read_page(bytes: &[u8]) -> Option<Vec<Listed>> {
    let page: Value = serde_json::from_slice(bytes).ok()?;
    let files = page["files"].as_array()?.iter();
    files
        .map(|entry| {
            Some(Listed {
                file: name(&entry["name"])?,
                tags: unb64(entry["keys"].as_str()?).ok()?,
                entry: entry.clone(),
            })
        })
        .collect()
}

/// An index root.
pub(super) struct Root {
    pub(super) pages: Vec<Name>,
    /// A part of the index was lost at this time, so a record from before may have been in it.
    pub(super) lost_before: Option<String>,
}

pub(super) fn root(root: &Root) -> Vec<u8> {
    let pages: Vec<_> = root.pages.iter().map(|page| b64(page)).collect();
    let mut value = json!({ "v": 1, "pages": pages });
    if let Some(at) = &root.lost_before {
        value["lost_before"] = at.as_str().into();
    }
    text(&value)
}

pub(super) fn read_root(bytes: &[u8]) -> Option<Root> {
    let root: Value = serde_json::from_slice(bytes).ok()?;
    let pages = root["pages"].as_array()?.iter().map(name);
    Some(Root {
        pages: pages.collect::<Option<_>>()?,
        lost_before: root["lost_before"].as_str().map(str::to_owned),
    })
}

/// The history record's value.
pub(super) fn history(index: &Name) -> Vec<u8> {
    text(&json!({ "v": 1, "index": b64(index) }))
}

pub(super) fn read_history(bytes: &[u8]) -> Option<Name> {
    let record: Value = serde_json::from_slice(bytes).ok()?;
    name(&record["index"]).filter(|_| record["v"] == 1)
}
