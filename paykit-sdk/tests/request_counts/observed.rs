//! The committed observed files, one per action under `observed/<backend>/`, and the check
//! of each run against them. A run compares its text with the file line for line; it
//! writes the files instead only when [`WRITE_REQUEST_COUNTS`] is set to `1`.

use std::path::PathBuf;

/// The environment variable that makes a run write the observed files instead of comparing
/// with them, after an intended change: `PAYKIT_WRITE_REQUEST_COUNTS=1`.
pub const WRITE_REQUEST_COUNTS: &str = "PAYKIT_WRITE_REQUEST_COUNTS";

/// The command that writes the files again.
const REGENERATE: &str =
    "PAYKIT_WRITE_REQUEST_COUNTS=1 cargo test -p paykit-sdk --test request_counts";

/// Whether this run writes the observed files.
pub fn writing() -> bool {
    std::env::var_os(WRITE_REQUEST_COUNTS).is_some_and(|value| value == "1")
}

/// The observed file of `action` on `backend`.
pub fn path(backend: &str, action: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/request_counts/observed")
        .join(backend)
        .join(format!("{action}.txt"))
}

/// The file's path as a reader of the repository finds it.
fn shown(path: &std::path::Path) -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let relative = path.strip_prefix(&root).unwrap_or(path);
    format!("paykit-sdk/{}", relative.display())
}

/// Compare the text of this run with the observed file of `action` on `backend`, or write
/// the file when [`writing`]. A mismatch is the readable failure of [`compare`].
pub fn check(backend: &str, action: &str, text: &str) -> Result<(), String> {
    let path = path(backend, action);
    if writing() {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("{}: {error}", shown(&path)))?;
        }
        return std::fs::write(&path, text).map_err(|error| format!("{}: {error}", shown(&path)));
    }
    let observed = std::fs::read_to_string(&path).map_err(|error| {
        format!(
            "{}: {error}. A new action has no observed file yet: write it with\n  {REGENERATE}\nand commit it.",
            shown(&path)
        )
    })?;
    compare(&shown(&path), &observed, text)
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
        let file = path("scripted", "send_request_warm");
        assert!(file.ends_with("tests/request_counts/observed/scripted/send_request_warm.txt"));
        assert_eq!(
            shown(&file),
            "paykit-sdk/tests/request_counts/observed/scripted/send_request_warm.txt"
        );
    }
}
