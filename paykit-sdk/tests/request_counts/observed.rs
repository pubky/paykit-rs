//! The committed observed files and the check of each run against them. A run compares its
//! text with the file line for line; it writes the files instead only when
//! [`WRITE_REQUEST_COUNTS`] is set to `1`.
//!
//! Both backends count the same requests, so an action has one file, `observed/<action>.txt`,
//! which both backends' runs must match. Only where the service's text differs does it have a
//! file of its own, `observed/service/<action>.txt`, which its run matches instead; a diff of
//! the two files shows the difference. Writing the files writes the shared one from the
//! scripted run, and then the service's own only if the service's text differs from it.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use pubky_dispatch_harness::Backend;

/// The environment variable that makes a run write the observed files instead of comparing
/// with them, after an intended change: `PAYKIT_WRITE_REQUEST_COUNTS=1`.
pub const WRITE_REQUEST_COUNTS: &str = "PAYKIT_WRITE_REQUEST_COUNTS";

/// The command that writes the files again.
const REGENERATE: &str = "PAYKIT_WRITE_REQUEST_COUNTS=1 PUBKY_DISPATCH_TEST_DATABASE_URL=<url> \
     cargo test -p paykit-sdk --test request_counts";

/// Whether this run writes the observed files.
pub fn writing() -> bool {
    std::env::var_os(WRITE_REQUEST_COUNTS).is_some_and(|value| value == "1")
}

/// The folder of the observed files.
pub fn folder() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/request_counts/observed")
}

/// The observed file of `action` that both backends share.
pub fn shared_path(action: &str) -> PathBuf {
    folder().join(format!("{action}.txt"))
}

/// The service's own observed file of `action`, kept only where its text differs.
pub fn service_path(action: &str) -> PathBuf {
    folder().join("service").join(format!("{action}.txt"))
}

/// The names of the files committed in the observed folder `sub` (`""` for the folder
/// itself, `service` or `growth`), sorted ([`files_in`]).
pub fn committed(sub: &str) -> std::io::Result<Vec<String>> {
    files_in(&folder().join(sub))
}

/// The names of the files in `folder`, sorted. Hidden files are left out before their type
/// is read: a writer on another thread may rename its temporary file away at any time.
pub fn files_in(folder: &Path) -> std::io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with('.') && entry.file_type()?.is_file() {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// The file's path as a reader of the repository finds it.
pub fn shown(path: &Path) -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let relative = path.strip_prefix(&root).unwrap_or(path);
    format!("paykit-sdk/{}", relative.display())
}

fn read(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", shown(path))),
    }
}

/// The number of the next temporary file this process writes ([`replace`]).
static TEMPORARY: AtomicU64 = AtomicU64::new(0);

/// Write `text` to `path` in one step for its readers: to a temporary file beside it, then
/// renamed into place. While writing, the summary and the other tests read these files on
/// other threads, and they then see the old text or the new, never a part of it. The
/// temporary file's name holds the process ID and a number of its own, so no two writers
/// share one, and starts with `.`, so [`committed`] leaves it out. A failed write removes it.
/// A run stopped between the write and the rename leaves it behind; `.gitignore` ignores
/// such files, so they are never committed.
fn replace(path: &Path, text: &str) -> std::io::Result<()> {
    let folder = path.parent().unwrap_or(path);
    std::fs::create_dir_all(folder)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let temporary = folder.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        TEMPORARY.fetch_add(1, Ordering::Relaxed)
    ));
    let written = std::fs::write(&temporary, text).and_then(|()| std::fs::rename(&temporary, path));
    if written.is_err() {
        // It may not exist: the write may have failed before creating it.
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

/// The lines that open the service's own file, before its text.
pub const SERVICE_HEADER: &str = "\
# The Dispatch service's own file of this action: the service's text differs from the file\n\
# of the same name one folder up, which the scripted backend matches. Diff the two files to\n\
# see where.\n";

/// The text the service's run produced, from the text of its own file: the file without the
/// lines that open it ([`SERVICE_HEADER`]).
pub fn service_text(file: &str) -> &str {
    file.strip_prefix(SERVICE_HEADER).unwrap_or(file)
}

/// What writing the files does with one backend's text of an action.
#[derive(Debug, PartialEq, Eq)]
enum Write {
    /// Write the shared file.
    Shared,
    /// Write the service's own file: its text differs from the shared one.
    Service,
    /// Remove the service's own file, if there is one: its text is the shared one.
    NoService,
}

/// What to write for `backend`'s `text`, given the shared file's text as the scripted run
/// of this same scenario just wrote it.
fn to_write(backend: Backend, text: &str, shared: Option<&str>) -> Write {
    match backend {
        Backend::Scripted => Write::Shared,
        Backend::Service if shared == Some(text) => Write::NoService,
        Backend::Service => Write::Service,
    }
}

/// Compare `backend`'s text of `action` with its observed file (the service's own if it has
/// one, the shared file otherwise), or write the files when [`writing`]. A mismatch is the
/// readable failure of [`compare`].
pub fn check(backend: Backend, action: &str, text: &str) -> Result<(), String> {
    let (shared, service) = (shared_path(action), service_path(action));
    let service_text = format!("{SERVICE_HEADER}{text}");
    if writing() {
        let write = |path: &Path, text: &str| {
            replace(path, text).map_err(|error| format!("{}: {error}", shown(path)))
        };
        return match to_write(backend, text, read(&shared)?.as_deref()) {
            Write::Shared => write(&shared, text),
            Write::Service => write(&service, &service_text),
            Write::NoService => match std::fs::remove_file(&service) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    Err(format!("{}: {error}", shown(&service)))
                }
                _ => Ok(()),
            },
        };
    }
    if backend == Backend::Service {
        if let Some(observed) = read(&service)? {
            return compare(&shown(&service), &observed, &service_text);
        }
    }
    let observed = read(&shared)?.ok_or_else(|| {
        format!(
            "{}: no such file. A new action has no observed file yet: write it with\n  \
             {REGENERATE}\nand commit it.",
            shown(&shared)
        )
    })?;
    compare(&shown(&shared), &observed, text)
}

/// One line of a diff.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change<'a> {
    Same(&'a str),
    Removed(&'a str),
    Added(&'a str),
}

/// The changes that turn `old` into `new`, line by line: a longest common subsequence, so
/// that one added call shows as one added line.
fn diff<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<Change<'a>> {
    // common[i][j]: the longest common subsequence of old[i..] and new[j..].
    let mut common = vec![vec![0usize; new.len() + 1]; old.len() + 1];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            common[i][j] = if old[i] == new[j] {
                common[i + 1][j + 1] + 1
            } else {
                common[i + 1][j].max(common[i][j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut changes = Vec::new();
    while i < old.len() || j < new.len() {
        if i < old.len() && j < new.len() && old[i] == new[j] {
            changes.push(Change::Same(old[i]));
            i += 1;
            j += 1;
        } else if i < old.len() && (j == new.len() || common[i + 1][j] >= common[i][j + 1]) {
            changes.push(Change::Removed(old[i]));
            i += 1;
        } else {
            changes.push(Change::Added(new[j]));
            j += 1;
        }
    }
    changes
}

/// The calls of a file's `calls in order` section, without their place: what each call is,
/// so that a call added early doesn't show every later call as changed for its new round.
fn calls_of(text: &str) -> Vec<&str> {
    text.lines()
        .skip_while(|line| *line != "calls in order")
        .skip(1)
        .filter_map(|line| line.split_once(" | ").map(|(_, call)| call))
        .filter(|call| !call.starts_with("mark "))
        .collect()
}

/// Compare `actual`, this run's text, with `observed`, the file at `shown`. On a mismatch,
/// the error names each call added or removed, shows the changed lines with their context,
/// and says what to do.
pub fn compare(shown: &str, observed: &str, actual: &str) -> Result<(), String> {
    if observed == actual {
        return Ok(());
    }
    let mut message = format!("request counts differ from {shown}:\n");
    for change in diff(&calls_of(observed), &calls_of(actual)) {
        match change {
            Change::Added(call) => message.push_str(&format!("  added call: {call}\n")),
            Change::Removed(call) => message.push_str(&format!("  removed call: {call}\n")),
            Change::Same(_) => {}
        }
    }
    message.push_str("changed lines (- observed file, + this run):\n");
    let old: Vec<&str> = observed.lines().collect();
    let new: Vec<&str> = actual.lines().collect();
    let changes = diff(&old, &new);
    // Each change with two lines of context around it.
    let near_change = |at: usize| {
        let from = at.saturating_sub(2);
        let to = (at + 3).min(changes.len());
        changes[from..to]
            .iter()
            .any(|change| !matches!(change, Change::Same(_)))
    };
    let mut skipped = false;
    for (at, change) in changes.iter().enumerate() {
        match change {
            Change::Same(line) if near_change(at) => {
                message.push_str(&format!("    {line}\n"));
                skipped = false;
            }
            Change::Same(_) => {
                if !skipped {
                    message.push_str("    ...\n");
                    skipped = true;
                }
            }
            Change::Removed(line) => {
                message.push_str(&format!("  - {line}\n"));
                skipped = false;
            }
            Change::Added(line) => {
                message.push_str(&format!("  + {line}\n"));
                skipped = false;
            }
        }
    }
    message.push_str(&format!(
        "Fix the code that changed this action's cost. If the change is intended, write the \
         files again with\n  {REGENERATE}\nand explain the change in the pull request. Never \
         write them again only to make CI pass.\n"
    ));
    Err(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OBSERVED: &str = "action: send\n\ntotals\n  requests: 2\n\ncalls in order\n  \
        round 1, 0 ms | shop -> own-dispatch POST /v1/{seller}/ops [ops] -> 200, up 1, down 2\n  \
        round 2, 80 ms | shop -> peer-dispatch POST /v1/{payer}/inbox [append] -> 200, up 3, down 4\n  \
        160 ms | mark background_done\n";

    #[test]
    fn test_request_counts_compare_accepts_the_same_text() {
        assert_eq!(compare("file", OBSERVED, OBSERVED), Ok(()));
    }

    #[test]
    fn test_request_counts_compare_names_an_added_call() {
        let actual = OBSERVED
            .replace("requests: 2", "requests: 3")
            .replace(
                "  round 2, 80 ms | shop -> peer-dispatch POST",
                "  round 2, 80 ms | shop -> peer-dispatch GET /v1/{payer}/directory [directory] -> 200, up 0, down 9\n  \
                 round 3, 160 ms | shop -> peer-dispatch POST",
            )
            .replace("160 ms | mark", "240 ms | mark");
        let error = compare("file", OBSERVED, &actual).expect_err("an added call passed");
        assert!(
            error.contains(
                "  added call: shop -> peer-dispatch GET /v1/{payer}/directory [directory] -> 200, up 0, down 9\n"
            ),
            "{error}"
        );
        // The call that only moved to a later round is not named.
        assert!(!error.contains("removed call"), "{error}");
        assert!(
            error.contains("  -   requests: 2\n  +   requests: 3\n"),
            "{error}"
        );
        assert!(error.contains(REGENERATE), "{error}");
        assert!(
            error.contains("Never write them again only to make CI pass"),
            "{error}"
        );
    }

    #[test]
    fn test_request_counts_compare_names_a_removed_call() {
        let actual = OBSERVED.replace(
            "  round 1, 0 ms | shop -> own-dispatch POST /v1/{seller}/ops [ops] -> 200, up 1, down 2\n",
            "",
        );
        let error = compare("file", OBSERVED, &actual).expect_err("a removed call passed");
        assert!(
            error.contains("  removed call: shop -> own-dispatch POST /v1/{seller}/ops"),
            "{error}"
        );
        assert!(!error.contains("added call"), "{error}");
    }

    #[test]
    fn test_request_counts_compare_shows_a_changed_byte_count_as_both() {
        let actual = OBSERVED.replace("up 3, down 4", "up 3, down 5");
        let error = compare("file", OBSERVED, &actual).expect_err("a changed answer passed");
        assert!(error.contains("  removed call: shop -> peer-dispatch POST /v1/{payer}/inbox [append] -> 200, up 3, down 4\n"), "{error}");
        assert!(error.contains("  added call: shop -> peer-dispatch POST /v1/{payer}/inbox [append] -> 200, up 3, down 5\n"), "{error}");
    }

    #[test]
    fn test_request_counts_diff_keeps_common_lines() {
        let changes = diff(&["a", "b", "c"], &["a", "x", "c"]);
        assert_eq!(
            changes,
            vec![
                Change::Same("a"),
                Change::Removed("b"),
                Change::Added("x"),
                Change::Same("c"),
            ]
        );
        assert_eq!(diff(&[], &["a"]), vec![Change::Added("a")]);
        assert_eq!(diff(&["a"], &[]), vec![Change::Removed("a")]);
    }

    #[test]
    fn test_request_counts_observed_files_live_beside_the_test() {
        let file = shared_path("send_request_warm");
        assert!(file.ends_with("tests/request_counts/observed/send_request_warm.txt"));
        assert_eq!(
            shown(&file),
            "paykit-sdk/tests/request_counts/observed/send_request_warm.txt"
        );
        assert_eq!(
            shown(&service_path("send_request_warm")),
            "paykit-sdk/tests/request_counts/observed/service/send_request_warm.txt"
        );
    }

    /// A fresh folder of its own for the test `test`, under Cargo's folder for test files.
    fn scratch(test: &str) -> std::io::Result<PathBuf> {
        let folder = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("request_counts_{test}_{}", std::process::id()));
        if folder.exists() {
            std::fs::remove_dir_all(&folder)?;
        }
        std::fs::create_dir_all(&folder)?;
        Ok(folder)
    }

    /// The names in `folder`, hidden ones included, sorted.
    fn names_in(folder: &Path) -> std::io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(folder)? {
            names.push(entry?.file_name().to_string_lossy().into_owned());
        }
        names.sort();
        Ok(names)
    }

    #[test]
    fn test_request_counts_writing_replaces_a_file_and_leaves_no_temporary_file(
    ) -> std::io::Result<()> {
        let folder = scratch("replace")?;
        let file = folder.join("send.txt");
        replace(&file, "old")?;
        replace(&file, "new")?;
        assert_eq!(std::fs::read_to_string(&file)?, "new");
        assert_eq!(names_in(&folder)?, ["send.txt"]);
        std::fs::remove_dir_all(&folder)
    }

    #[test]
    fn test_request_counts_writing_that_fails_leaves_no_temporary_file() -> std::io::Result<()> {
        let folder = scratch("replace_fails")?;
        // A folder that isn't empty where the file goes: the rename into place fails.
        let file = folder.join("send.txt");
        std::fs::create_dir_all(file.join("inside"))?;
        assert!(replace(&file, "new").is_err());
        assert_eq!(names_in(&folder)?, ["send.txt"]);
        std::fs::remove_dir_all(&folder)
    }

    #[test]
    fn test_request_counts_writing_keeps_a_service_file_only_where_it_differs() {
        assert_eq!(to_write(Backend::Scripted, "a", Some("b")), Write::Shared);
        assert_eq!(to_write(Backend::Service, "a", Some("a")), Write::NoService);
        assert_eq!(to_write(Backend::Service, "a", Some("b")), Write::Service);
        // No shared file to share: the service keeps its own.
        assert_eq!(to_write(Backend::Service, "a", None), Write::Service);
    }
}
