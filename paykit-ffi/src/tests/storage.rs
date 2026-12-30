use crate::{StorageError, StoreEntry, StoreWrite, WalletStore};
use pubky_dispatch_core::enc::{b64, hash};
use rusqlite::{params, Connection, OptionalExtension};
use std::{
    collections::BTreeMap,
    fs::File,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
};

/// A connection to a test database file. The file is in WAL mode, set when it is created, so a
/// reader never blocks a commit; a writer waits up to 30 seconds for another, so a loaded
/// machine slows a test's write rather than failing it.
pub(super) fn connect(path: &Path) -> Connection {
    let db = Connection::open(path).unwrap();
    db.busy_timeout(std::time::Duration::from_secs(30)).unwrap();
    db
}

/// Creates the test database at `path` in WAL mode with `schema`.
pub(super) fn create(path: &Path, schema: &str) {
    let db = connect(path);
    let mode: String = db
        .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    db.execute_batch(schema).unwrap();
}

/// The first key after every key that starts with `prefix`; `None` when no key is.
fn next_prefix(prefix: &[u8]) -> Option<Vec<u8>> {
    let last = prefix.iter().rposition(|byte| *byte < 0xFF)?;
    let mut next = prefix[..=last].to_vec();
    next[last] += 1;
    Some(next)
}

/// The rows of namespace `?1` whose keys start with a prefix, as a range of the key itself,
/// so the index finds them: from `?2`, that key left out when `after` it, and below `?3`,
/// null when `open`, with nothing past the prefix.
fn in_prefix(after: bool, open: bool) -> String {
    let from = if after { ">" } else { ">=" };
    let to = if open { "?3 IS NULL" } else { "k<?3" };
    format!("ns=?1 AND k{from}?2 AND {to}")
}

/// The search of [`DeviceStore`], its limit at `?4`.
fn scan_sql(after: bool, open: bool) -> String {
    let rows = in_prefix(after, open);
    format!("SELECT k,v FROM wallet WHERE {rows} ORDER BY k LIMIT ?4")
}

/// Device files opened independently by each host instance.
pub(super) struct DeviceStore {
    root: PathBuf,
    /// The store's one connection to its database, held open for as long as the store is:
    /// closing a database's last connection checkpoints and syncs it, on every call.
    db: Mutex<Connection>,
    leases: Mutex<BTreeMap<String, (Vec<u8>, File)>>,
}
impl DeviceStore {
    pub(super) fn open(root: &Path) -> Self {
        let path = root.join("wallet.sqlite");
        create(
            &path,
            "PRAGMA secure_delete=ON; CREATE TABLE IF NOT EXISTS wallet(ns TEXT,k BLOB,v BLOB,PRIMARY KEY(ns,k));",
        );
        Self {
            root: root.to_owned(),
            db: Mutex::new(connect(&path)),
            leases: Mutex::new(BTreeMap::new()),
        }
    }
    pub(super) fn hold_enrollment_completion(root: &Path, hold: bool) {
        let db = connect(&root.join("wallet.sqlite"));
        if hold {
            db.execute_batch(
                "CREATE TRIGGER hold_completion BEFORE INSERT ON wallet
                WHEN new.ns LIKE 'paykit-enrollment/%'
                AND json_type(CAST(new.v AS TEXT), '$.Joined') = 'object'
                BEGIN SELECT RAISE(ABORT, 'enrollment completion held'); END;",
            )
            .unwrap();
        } else {
            db.execute_batch("DROP TRIGGER hold_completion").unwrap();
        }
    }
    /// Interrupt the native app's write after the enrollment has pinned its approval.
    pub(super) fn hold_installation(root: &Path, hold: bool) {
        let db = connect(&root.join("wallet.sqlite"));
        let statement = if hold {
            "CREATE TRIGGER hold_app BEFORE INSERT ON wallet
             WHEN new.ns NOT LIKE 'paykit-enrollment/%'
             BEGIN SELECT RAISE(ABORT, 'app installation held'); END;"
        } else {
            "DROP TRIGGER hold_app"
        };
        db.execute_batch(statement).unwrap();
    }
    /// Take the native app's data out of its reach, reads included, or give it back.
    pub(super) fn withhold(root: &Path, withheld: bool) {
        let (from, to) = if withheld {
            ("wallet", "withheld")
        } else {
            ("withheld", "wallet")
        };
        connect(&root.join("wallet.sqlite"))
            .execute_batch(&format!("ALTER TABLE {from} RENAME TO {to}"))
            .unwrap();
    }

    /// Fail each scan of the entries of payments, or answer them again. A read of one entry by
    /// its key is answered all the while.
    pub(super) fn hold_payment_scans(root: &Path, hold: bool) {
        let held = root.join("hold-payment-scans");
        if hold {
            std::fs::write(held, []).unwrap();
        } else {
            std::fs::remove_file(held).unwrap();
        }
    }

    /// Hold a read that is made to take back a replaced private list, or let it go: whether a
    /// restored wallet still has messages to hold.
    pub(super) fn hold_take_back(root: &Path, hold: bool) {
        let held = root.join("hold-take-back");
        if hold {
            std::fs::write(held, []).unwrap();
        } else {
            std::fs::remove_file(held).unwrap();
        }
    }

    /// Whether [`Self::hold_take_back`] held a read.
    pub(super) fn held_take_back(root: &Path) -> bool {
        root.join("held-take-back").exists()
    }

    /// Refuse the signer's write that clears `alert`, or take it again.
    pub(super) fn keep_signer_alert(root: &Path, alert: &str, keep: bool) {
        let db = connect(&root.join("wallet.sqlite"));
        let statement = if keep {
            format!(
                "CREATE TRIGGER keep_alert BEFORE INSERT ON wallet
                 WHEN new.ns LIKE 'signer/%' AND instr(CAST(new.v AS TEXT), '{alert}') = 0
                 AND EXISTS(SELECT 1 FROM wallet WHERE ns = new.ns AND k = new.k
                    AND instr(CAST(v AS TEXT), '{alert}') > 0)
                 BEGIN SELECT RAISE(ABORT, 'signer alert held'); END;"
            )
        } else {
            "DROP TRIGGER keep_alert".into()
        };
        db.execute_batch(&statement).unwrap();
    }

    /// Refuse each write whose value holds `text`, or accept them all again.
    pub(super) fn refuse_values_with(root: &Path, text: Option<&str>) {
        let statement = match text {
            Some(text) => format!(
                "CREATE TRIGGER refuse_value BEFORE INSERT ON wallet
                 WHEN instr(CAST(new.v AS TEXT), '{text}') > 0
                 BEGIN SELECT RAISE(ABORT, 'write refused'); END;"
            ),
            None => "DROP TRIGGER refuse_value".into(),
        };
        connect(&root.join("wallet.sqlite"))
            .execute_batch(&statement)
            .unwrap();
    }
    /// Every stored value that holds `text`.
    pub(super) fn values_with(root: &Path, text: &str) -> Vec<String> {
        let db = connect(&root.join("wallet.sqlite"));
        let mut query = db
            .prepare("SELECT CAST(v AS TEXT) FROM wallet WHERE instr(CAST(v AS TEXT), ?1) > 0")
            .unwrap();
        let values = query.query_map([text], |row| row.get(0)).unwrap();
        values.collect::<Result<_, _>>().unwrap()
    }

    /// A call that panicked leaves no transaction open, so the connection goes on.
    fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(PoisonError::into_inner)
    }
    fn reserve(&self, ns: &str) -> Result<Option<File>, StorageError> {
        let path = self.root.join(b64(&hash(ns.as_bytes())));
        let f = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|_| StorageError::Unavailable)?;
        match f.try_lock() {
            Ok(()) => Ok(Some(f)),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(_) => Err(StorageError::Unavailable),
        }
    }
    fn apply(&self, namespace: &str, writes: Vec<StoreWrite>) -> Result<(), StorageError> {
        let mut db = self.db();
        let tx = db.transaction().map_err(|_| StorageError::Unavailable)?;
        for w in writes {
            match w {
                StoreWrite::Put { key, value } => tx.execute(
                    "INSERT OR REPLACE INTO wallet VALUES(?1,?2,?3)",
                    params![namespace, key, value],
                ),
                StoreWrite::Delete { key } => tx.execute(
                    "DELETE FROM wallet WHERE ns=?1 AND k=?2",
                    params![namespace, key],
                ),
                StoreWrite::DeletePrefix { prefix } => {
                    let end = next_prefix(&prefix);
                    let rows = in_prefix(false, end.is_none());
                    tx.execute(
                        &format!("DELETE FROM wallet WHERE {rows}"),
                        params![namespace, prefix, end],
                    )
                }
            }
            .map_err(|_| StorageError::Unavailable)?;
        }
        tx.commit().map_err(|_| StorageError::Unknown)
    }
}
impl WalletStore for DeviceStore {
    fn get(&self, namespace: String, key: Vec<u8>) -> Result<Option<Vec<u8>>, StorageError> {
        while key == b"p/paykit/hm" && self.root.join("hold-take-back").exists() {
            std::fs::write(self.root.join("held-take-back"), []).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        self.db()
            .query_row(
                "SELECT v FROM wallet WHERE ns=?1 AND k=?2",
                params![namespace, key],
                |r| r.get(0),
            )
            .optional()
            .map_err(|_| StorageError::Unavailable)
    }
    fn scan(
        &self,
        namespace: String,
        prefix: Vec<u8>,
        after: Option<Vec<u8>>,
        limit: u32,
    ) -> Result<Vec<StoreEntry>, StorageError> {
        if prefix.starts_with(b"p/paykit/j/") && self.root.join("hold-payment-scans").exists() {
            return Err(StorageError::Unavailable);
        }
        let db = self.db();
        let end = next_prefix(&prefix);
        let after = after.filter(|after| *after >= prefix);
        let sql = scan_sql(after.is_some(), end.is_none());
        let from = after.unwrap_or(prefix);
        let mut q = db.prepare(&sql).unwrap();
        let rows = q
            .query_map(params![namespace, from, end, limit], |r| {
                Ok(StoreEntry {
                    key: r.get(0)?,
                    value: r.get(1)?,
                })
            })
            .map_err(|_| StorageError::Unavailable)?;
        rows.collect::<Result<_, _>>()
            .map_err(|_| StorageError::Unavailable)
    }
    fn acquire(&self, namespace: String, owner: Vec<u8>) -> Result<bool, StorageError> {
        let Some(file) = self.reserve(&namespace)? else {
            return Ok(false);
        };
        self.leases.lock().unwrap().insert(namespace, (owner, file));
        if self.root.join("acquired-without-answer").exists() {
            return Err(StorageError::Unknown);
        }
        Ok(true)
    }
    fn release(&self, namespace: String, owner: Vec<u8>) -> Result<(), StorageError> {
        if self.root.join("hold-release").exists() {
            return Err(StorageError::Unavailable);
        }
        while self.root.join("slow-release").exists() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let mut locks = self.leases.lock().unwrap();
        if let Some((id, file)) = locks.get(&namespace) {
            if id == &owner {
                file.unlock().map_err(|_| StorageError::Unavailable)?;
                locks.remove(&namespace);
            }
        }
        Ok(())
    }
    fn commit_if(
        &self,
        namespace: String,
        owner: Vec<u8>,
        writes: Vec<StoreWrite>,
    ) -> Result<bool, StorageError> {
        let leases = self.leases.lock().unwrap();
        if !leases.get(&namespace).is_some_and(|(id, _)| id == &owner) {
            return Ok(false);
        }
        self.apply(&namespace, writes)?;
        Ok(true)
    }
}

#[test]
fn test_device_store_finds_a_prefix_by_a_range_of_the_key() {
    let root = tempfile::tempdir().unwrap();
    let store = DeviceStore::open(root.path());
    let keys: [&[u8]; 9] = [
        b"",
        b"a",
        b"a/",
        b"a/1",
        b"a/\xFF",
        b"a0",
        b"\xFE\xFF",
        b"\xFF",
        b"\xFF\xFF1",
    ];
    let put = |ns: &str| {
        let row = |key: &&[u8]| StoreWrite::Put {
            key: key.to_vec(),
            value: vec![1],
        };
        store.apply(ns, keys.iter().map(row).collect()).unwrap();
    };
    put("one");
    put("two");
    let found = |ns: &str, prefix: &[u8], after: Option<&[u8]>, limit| -> Vec<Vec<u8>> {
        let after = after.map(<[u8]>::to_vec);
        let rows = store.scan(ns.into(), prefix.to_vec(), after, limit);
        rows.unwrap().into_iter().map(|row| row.key).collect()
    };
    for prefix in keys.into_iter().chain([&b"b"[..], b"\xFF\xFF"]) {
        for after in std::iter::once(None).chain(keys.map(Some)) {
            let expected: Vec<_> = keys
                .iter()
                .filter(|key| key.starts_with(prefix) && after.is_none_or(|after| **key > after))
                .map(|key| key.to_vec())
                .collect();
            let all = found("one", prefix, after, 100);
            assert_eq!(all, expected, "{prefix:?} after {after:?}");
            let first = found("one", prefix, after, 1);
            assert_eq!(first, expected[..expected.len().min(1)]);
        }
    }

    // The index finds the range: neither bound is left to a look at every row.
    let db = store.db();
    for (after, open) in [(false, false), (true, false), (false, true), (true, true)] {
        let plan: String = db
            .query_row(
                &format!("EXPLAIN QUERY PLAN {}", scan_sql(after, open)),
                params!["one", b"a/", b"a0", 1],
                |row| row.get("detail"),
            )
            .unwrap();
        let range = if open {
            "(ns=? AND k>?)"
        } else {
            "(ns=? AND k>? AND k<?)"
        };
        assert!(
            plan.starts_with("SEARCH") && plan.ends_with(range),
            "{plan}"
        );
    }
    drop(db);

    let prefix = b"a/".to_vec();
    store
        .apply("one", vec![StoreWrite::DeletePrefix { prefix }])
        .unwrap();
    let kept = keys.into_iter().filter(|key| !key.starts_with(b"a/"));
    assert_eq!(
        found("one", b"", None, 100),
        kept.map(<[u8]>::to_vec).collect::<Vec<_>>()
    );
    assert_eq!(found("two", b"", None, 100).len(), keys.len());
}

/// A reader with a transaction open on the store's file doesn't make a commit fail: the commit
/// goes through while the reader holds its snapshot, so a loaded machine can't fail a test's
/// write on a read in flight.
#[test]
fn test_device_store_commits_while_a_reader_is_open() {
    let root = tempfile::tempdir().unwrap();
    let store = DeviceStore::open(root.path());
    let ns = "app".to_owned();
    let owner = vec![1; 32];
    assert!(store.acquire(ns.clone(), owner.clone()).unwrap());
    let reader = connect(&root.path().join("wallet.sqlite"));
    reader.execute_batch("BEGIN").unwrap();
    let before: i64 = reader
        .query_row("SELECT count(*) FROM wallet", [], |row| row.get(0))
        .unwrap();
    let put = vec![StoreWrite::Put {
        key: vec![1],
        value: vec![1],
    }];
    assert!(matches!(store.commit_if(ns.clone(), owner, put), Ok(true)));
    // The reader keeps the snapshot it began with.
    let during: i64 = reader
        .query_row("SELECT count(*) FROM wallet", [], |row| row.get(0))
        .unwrap();
    assert_eq!(during, before);
    reader.execute_batch("COMMIT").unwrap();
    assert_eq!(store.get(ns, vec![1]).unwrap(), Some(vec![1]));
}

#[test]
fn test_device_store_fences_a_second_process_and_a_reopened_writer() {
    const ROOT: &str = "PAYKIT_TEST_ENROLLMENT_STORE";
    let ns = "app".to_owned();
    let old = vec![1; 32];
    let new = vec![2; 32];
    let put = |value| {
        vec![StoreWrite::Put {
            key: vec![1],
            value: vec![value],
        }]
    };
    if let Some(path) = std::env::var_os(ROOT) {
        let second = DeviceStore::open(Path::new(&path));
        assert!(!second.acquire(ns.clone(), new.clone()).unwrap());
        assert!(!second.commit_if(ns.clone(), new, put(2)).unwrap());
        assert_eq!(second.get(ns, vec![1]).unwrap(), Some(vec![1]));
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let device = root.path().join("device");
    std::fs::create_dir(&device).unwrap();
    #[cfg(unix)]
    let other_path = {
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(&device, &alias).unwrap();
        alias
    };
    #[cfg(not(unix))]
    let other_path = device.clone();
    let original = DeviceStore::open(&device);
    assert!(original.acquire(ns.clone(), old.clone()).unwrap());
    assert!(original.commit_if(ns.clone(), old.clone(), put(1)).unwrap());
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .env(ROOT, &other_path)
        .args([
            "--exact",
            "tests::storage::test_device_store_fences_a_second_process_and_a_reopened_writer",
        ])
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "{}",
        String::from_utf8_lossy(&child.stderr)
    );
    assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed; 0 failed"));

    // A child starting while the host unlocks can briefly inherit the open file
    // description. A successful release must free the physical lock immediately.
    let inherited = original.leases.lock().unwrap()[&ns].1.try_clone().unwrap();
    original.release(ns.clone(), old.clone()).unwrap();
    let reopened = DeviceStore::open(&other_path);
    assert!(reopened.acquire(ns.clone(), new.clone()).unwrap());
    original.release(ns.clone(), old.clone()).unwrap();
    assert!(!original.commit_if(ns.clone(), old, put(1)).unwrap());
    assert!(reopened.commit_if(ns.clone(), new.clone(), put(2)).unwrap());
    assert_eq!(original.get(ns.clone(), vec![1]).unwrap(), Some(vec![2]));
    reopened.release(ns, new).unwrap();
    drop(inherited);
}
