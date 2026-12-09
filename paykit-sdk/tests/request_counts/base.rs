//! The observed files against the base branch's copy of them. A pull request that changes a
//! recorded count passes: it wrote the files again. So that it still says so, CI copies the
//! base branch's `observed/` folder out and names that copy in [`BASE`]. The summary then
//! gets a section that lists each file that differs, and the file [`ANNOTATIONS`] names gets
//! one GitHub workflow command per line: a warning where an action got more expensive or a
//! record is gone, a notice for any other change.
//!
//! For an action of the targets table, the counts compared are its requests and rounds up
//! to the mark the summary table shows it at, and until its background work is done
//! (`background_done`). A count that one of the two files lacks can't be shown to be no
//! higher, so it counts as one that rose.
//!
//! An action's service file is kept only while the Dispatch service's text differs from the
//! shared file (`observed.rs`). So the service's text on a branch is its service file's, or,
//! where it has none, its shared file's, and the service side is compared on those texts: a
//! service file that appears or goes away is a change only where that text changed. A change
//! that repeats the shared file's is left out.

use std::cmp::Ordering;
use std::path::Path;

use crate::observed;
use crate::summary;
use crate::targets::{counts_at, Row, TARGETS};

/// The environment variable that names the folder holding the base branch's copy of the
/// observed folder, in the same layout: `PAYKIT_REQUEST_COUNTS_BASE=<folder>`. A file the
/// folder lacks is one the base branch has no record of.
pub const BASE: &str = "PAYKIT_REQUEST_COUNTS_BASE";

/// The environment variable that names the file a run writes the annotations to, one GitHub
/// workflow command per line, when [`BASE`] is set: `PAYKIT_REQUEST_COUNTS_ANNOTATIONS=<path>`.
pub const ANNOTATIONS: &str = "PAYKIT_REQUEST_COUNTS_ANNOTATIONS";

/// The folders of the observed files: the observed folder itself, the service's own files
/// and the growth with history.
const FOLDERS: [&str; 3] = ["", "service", "growth"];

/// The mark of a whole action, background work included.
const WHOLE: &str = "background_done";

/// The annotations of each level a run writes. GitHub shows 10 of each level per step: past
/// this many, one more line says how many are left out.
const SHOWN_PER_LEVEL: usize = 9;

/// An annotation's level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Level {
    /// An action got more expensive, or a record is gone.
    Warning,
    /// Any other change.
    Notice,
}

impl Level {
    /// The level's workflow command.
    fn command(self) -> &'static str {
        match self {
            Level::Warning => "warning",
            Level::Notice => "notice",
        }
    }
}

/// One observed file that differs from the base branch's copy.
#[derive(Debug, PartialEq, Eq)]
struct Change {
    /// The annotation's level.
    level: Level,
    /// The file, relative to the observed folder, such as `service/pay_request_warm.txt`.
    file: String,
    /// The file of this branch the annotation points at, relative to the observed folder:
    /// `file`, or the shared file where the service's file of this branch is gone.
    annotated: String,
    /// The line of `annotated` the annotation points at, none when this branch has no such
    /// file.
    line: Option<usize>,
    /// The annotation's title.
    title: &'static str,
    /// The annotation's message.
    message: String,
    /// What changed, as the summary says it.
    what: String,
    /// The base branch's value, as the summary shows it.
    base: String,
    /// This branch's value, as the summary shows it.
    head: String,
}

/// One observed file against the base branch's copy.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// The two texts are the same, or the change is one another file's change says.
    Same,
    /// The base branch has no such file, or, for a service file, no file of its action: it
    /// is recorded for the first time.
    First,
    /// The file differs, or this branch has no such file.
    Changed(Change),
}

/// Compare one observed file, `file` relative to the observed folder, with the base branch's
/// copy: `base` and `head` are the two texts, none where there is no such file.
fn compare(file: &str, base: Option<&str>, head: Option<&str>) -> Outcome {
    let (base, head) = match (base, head) {
        (None, None) => return Outcome::Same,
        (None, Some(_)) => return Outcome::First,
        (Some(base), Some(head)) if base == head => return Outcome::Same,
        (Some(_), None) => {
            return Outcome::Changed(Change {
                level: Level::Warning,
                file: file.to_owned(),
                annotated: file.to_owned(),
                line: None,
                title: "Request count record removed",
                message: format!(
                    "{file}: recorded on the base branch, no longer recorded on this branch"
                ),
                what: "no longer recorded".to_owned(),
                base: "recorded".to_owned(),
                head: "none".to_owned(),
            })
        }
        (Some(base), Some(head)) => (base, head),
    };
    let row = file
        .strip_suffix(".txt")
        .and_then(|action| TARGETS.iter().find(|row| row.action == action));
    let change = match row {
        Some(row) => counts_changed(file, row, base, head, false),
        None if file.starts_with("growth/") => plain(
            Level::Warning,
            file,
            "Growth with history record changed",
            "the growth with history record changed: read the diff",
            "growth record changed, read the diff",
        ),
        None => plain(
            Level::Notice,
            file,
            "Recorded request counts changed",
            "the recorded file changed",
            "file changed",
        ),
    };
    Outcome::Changed(change)
}

/// The folder of the service's own files, as a prefix of a file relative to the observed
/// folder.
const SERVICE: &str = "service/";

/// One branch's files of an action, none where the branch has no such file.
#[derive(Clone, Copy, Debug, Default)]
struct Files<'a> {
    /// The text of the shared file, `<action>.txt`.
    shared: Option<&'a str>,
    /// The text of the service's own file, `service/<action>.txt`.
    service: Option<&'a str>,
}

impl<'a> Files<'a> {
    /// The file that holds the service's text: its own file, or the shared file where its
    /// text matched that one.
    fn service_file(self) -> Option<&'a str> {
        self.service.or(self.shared)
    }

    /// The text the service produced: [`Files::service_file`] without the lines that open
    /// the service's own file.
    fn service_text(self) -> Option<&'a str> {
        self.service.map(observed::service_text).or(self.shared)
    }
}

/// Compare the service side of an action, `file` its service file relative to the observed
/// folder, with the base branch's: `base` and `head` are the two branches' files of the
/// action. The service's text is compared, not its file: [`Outcome::Same`] where it is the
/// same, also when a service file appeared or went away, and where the change says nothing
/// the shared file's change does not.
fn compare_service(file: &str, base: Files, head: Files) -> Outcome {
    if base.service_text() == head.service_text() {
        return Outcome::Same;
    }
    let shared = file.strip_prefix(SERVICE).unwrap_or(file);
    let (old, new) = match (base.service_file(), head.service_file()) {
        // A new action: the base branch has neither file.
        (None, _) if head.service.is_some() => return Outcome::First,
        // An action gone altogether: the shared file's removal says it.
        (Some(_), None) if base.shared.is_some() => return Outcome::Same,
        (Some(old), Some(new)) => (old, new),
        _ => return compare(file, base.service, head.service),
    };
    let row = shared
        .strip_suffix(".txt")
        .and_then(|action| TARGETS.iter().find(|row| row.action == action));
    let mut change = match row {
        Some(row) => counts_changed(file, row, old, new, true),
        None => plain(
            Level::Notice,
            file,
            "Service record changed",
            "the Dispatch service's text of this action changed",
            "service record changed",
        ),
    };
    if head.service.is_none() {
        change.annotated = shared.to_owned();
    }
    // The shared file changed too, at the same level and with the same counts: its change
    // says it.
    match compare(shared, base.shared, head.shared) {
        Outcome::Changed(alike)
            if (alike.level, &alike.base, &alike.head)
                == (change.level, &change.base, &change.head) =>
        {
            Outcome::Same
        }
        _ => Outcome::Changed(change),
    }
}

/// A change of a file without counts to compare, pointing at its first line: `message`
/// follows the file's name, `what` is the summary's.
fn plain(level: Level, file: &str, title: &'static str, message: &str, what: &str) -> Change {
    Change {
        level,
        file: file.to_owned(),
        annotated: file.to_owned(),
        line: Some(1),
        title,
        message: format!("{file}: {message}"),
        what: what.to_owned(),
        base: "-".to_owned(),
        head: "-".to_owned(),
    }
}

/// Whether a count went up, down or stayed from `base` to `head`. A count only one side has
/// can't be shown to be no higher: it counts as one that rose.
fn direction(base: Option<u64>, head: Option<u64>) -> Ordering {
    match (base, head) {
        (Some(base), Some(head)) => head.cmp(&base),
        (None, None) => Ordering::Equal,
        _ => Ordering::Greater,
    }
}

/// A count as the messages show it.
fn number(count: Option<u64>) -> String {
    count.map_or_else(|| "none".to_owned(), |count| count.to_string())
}

/// The requests and rounds up to a mark as the summary shows them.
fn counts(counts: Option<(u64, Option<u64>)>) -> String {
    match counts {
        None => "none".to_owned(),
        Some((requests, None)) => format!("requests {requests}"),
        Some((requests, Some(rounds))) => format!("requests {requests}, rounds {rounds}"),
    }
}

/// The change of the observed file of `row`'s action, from `base` to `head`: its requests and
/// rounds up to the mark it is judged at and until its background work is done. With
/// `service`, the texts are the Dispatch service's, and the message and the summary say so.
fn counts_changed(file: &str, row: &Row, base: &str, head: &str, service: bool) -> Change {
    let judged = summary::judged(row, head)
        .or_else(|| summary::judged(row, base))
        .map(|(mark, _)| mark);
    let mut marks: Vec<&str> = judged.into_iter().collect();
    if !marks.contains(&WHOLE) {
        marks.push(WHOLE);
    }
    let (mut rose, mut fell) = (false, false);
    let (mut moved, mut was, mut is) = (Vec::new(), Vec::new(), Vec::new());
    for mark in &marks {
        let (old, new) = (counts_at(base, mark), counts_at(head, mark));
        let pairs = [
            ("requests", old.map(|c| c.0), new.map(|c| c.0)),
            ("rounds", old.and_then(|c| c.1), new.and_then(|c| c.1)),
        ];
        let mut changed = Vec::new();
        for (name, old, new) in pairs {
            match direction(old, new) {
                Ordering::Equal => continue,
                Ordering::Greater => rose = true,
                Ordering::Less => fell = true,
            }
            changed.push(format!("{name} {} -> {}", number(old), number(new)));
        }
        if !changed.is_empty() {
            moved.push(format!("up to {mark} {}", changed.join(", ")));
            was.push(format!("`{mark}`: {}", counts(old)));
            is.push(format!("`{mark}`: {}", counts(new)));
        }
    }
    // The line of the first mark compared in this branch's file, or its first line.
    let first = marks.first().copied().unwrap_or(WHOLE);
    let prefix = format!("  {first}: ");
    let line = head
        .lines()
        .position(|line| line.starts_with(&prefix))
        .map_or(1, |at| at + 1);
    let ceiling = summary::ceiling(row)
        .map(|ceiling| format!(" (spec ceiling {ceiling})"))
        .unwrap_or_default();
    let (level, title, what) = match (rose, fell) {
        (true, _) => (Level::Warning, "Request count rose", "rose"),
        (false, true) => (Level::Notice, "Request count fell", "fell"),
        (false, false) => {
            let same = format!("`{first}`: {}", counts(counts_at(head, first)));
            was.push(same.clone());
            is.push(same);
            (
                Level::Notice,
                "Recorded request counts changed",
                "file changed, requests and rounds unchanged",
            )
        }
    };
    let (action, on) = if service {
        (
            format!("{} on the Dispatch service", row.action),
            "on the Dispatch service, ",
        )
    } else {
        (row.action.to_owned(), "")
    };
    let message = if moved.is_empty() {
        format!("{action}: the recorded file changed, requests and rounds are unchanged")
    } else {
        format!("{action}: {}{ceiling}", moved.join("; "))
    };
    Change {
        level,
        file: file.to_owned(),
        annotated: file.to_owned(),
        line: Some(line),
        title,
        message,
        what: format!("{on}{what}{ceiling}"),
        base: was.join("; "),
        head: is.join("; "),
    }
}

/// `text` escaped for a workflow command's message, as GitHub's own toolkit escapes it.
fn data(text: &str) -> String {
    text.replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

/// `text` escaped for a workflow command's property, such as its title.
fn property(text: &str) -> String {
    data(text).replace(':', "%3A").replace(',', "%2C")
}

/// One workflow command line: an annotation of `level`, at `at`, a file in the repository
/// and a line in it, when given.
fn command(level: Level, at: Option<(&str, usize)>, title: &str, message: &str) -> String {
    let place = at
        .map(|(file, line)| format!("file={},line={line},", property(file)))
        .unwrap_or_default();
    format!(
        "::{} {place}title={}::{}\n",
        level.command(),
        property(title),
        data(message)
    )
}

/// The observed files against the base branch's copy: each that differs, and the ones
/// recorded for the first time.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// The files that differ, or that this branch no longer has, the most important first.
    changes: Vec<Change>,
    /// The files the base branch has no copy of, relative to the observed folder.
    first: Vec<String>,
}

/// The text of the file at `path`, or none when there is no such file.
fn read(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

/// The names of the files in `folder`, none when there is no such folder.
fn listed(folder: &Path) -> Result<Vec<String>, String> {
    match observed::files_in(folder) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        listed => listed.map_err(|error| format!("{}: {error}", folder.display())),
    }
}

/// Where `file`, relative to the observed folder, comes in the report: the files of the
/// targets' actions first, in the table's order, then the growth with history, then the
/// service's own files.
fn order(file: &str) -> (u8, usize, &str) {
    let (folder, name) = file.split_once('/').unwrap_or(("", file));
    let group = match folder {
        "" => 0,
        "growth" => 1,
        _ => 2,
    };
    let action = name.strip_suffix(".txt").unwrap_or(name);
    let row = TARGETS
        .iter()
        .position(|row| row.action == action)
        .unwrap_or(TARGETS.len());
    (group, row, file)
}

impl Report {
    /// The report of the variable [`BASE`], or none when it names no folder.
    pub fn from_env() -> Result<Option<Report>, String> {
        match std::env::var_os(BASE) {
            Some(base) if !base.is_empty() => Report::read(Path::new(&base)).map(Some),
            _ => Ok(None),
        }
    }

    /// Compare this branch's observed files with the base branch's copy in `base`.
    fn read(base: &Path) -> Result<Report, String> {
        let head = observed::folder();
        let mut files = Vec::new();
        for folder in FOLDERS {
            let mut names = listed(&base.join(folder))?;
            names.extend(listed(&head.join(folder))?);
            names.sort();
            names.dedup();
            for name in names {
                let file = if folder.is_empty() {
                    name
                } else {
                    format!("{folder}/{name}")
                };
                let (old, new) = (read(&base.join(&file))?, read(&head.join(&file))?);
                files.push((file, old, new));
            }
        }
        Ok(Report::of(&files))
    }

    /// The report of `files`: each file relative to the observed folder, with the base
    /// branch's text and this branch's, none where there is no such file.
    fn of(files: &[(String, Option<String>, Option<String>)]) -> Report {
        // The two texts of the file `file`, none where neither branch has it.
        let texts = |file: &str| {
            files
                .iter()
                .find(|(name, _, _)| name == file)
                .map_or((None, None), |(_, base, head)| {
                    (base.as_deref(), head.as_deref())
                })
        };
        let mut ordered: Vec<_> = files.iter().collect();
        ordered.sort_by(|a, b| order(&a.0).cmp(&order(&b.0)));
        let mut report = Report::default();
        for (file, base, head) in ordered {
            let outcome = match file.strip_prefix(SERVICE) {
                Some(shared) => {
                    let (shared_base, shared_head) = texts(shared);
                    compare_service(
                        file,
                        Files {
                            shared: shared_base,
                            service: base.as_deref(),
                        },
                        Files {
                            shared: shared_head,
                            service: head.as_deref(),
                        },
                    )
                }
                None => compare(file, base.as_deref(), head.as_deref()),
            };
            match outcome {
                Outcome::Same => {}
                Outcome::First => report.first.push(file.clone()),
                Outcome::Changed(change) => report.changes.push(change),
            }
        }
        report
    }

    /// The summary's section: a table of the files that differ and a line that names the
    /// ones recorded for the first time, or a line that says none differs.
    pub fn section(&self) -> String {
        let mut text = String::from("\n### Changed against the base branch\n\n");
        if self.changes.is_empty() && self.first.is_empty() {
            text.push_str("No recorded count differs from the base branch.\n");
            return text;
        }
        if !self.changes.is_empty() {
            text.push_str(
                "The observed files that differ from the base branch's copy, with an action's \
                 requests and rounds up to the mark it is judged at and until its background \
                 work is done.\n\n\
                 | File | Change | Base branch | This branch |\n\
                 | --- | --- | --- | --- |\n",
            );
            for change in &self.changes {
                text.push_str(&format!(
                    "| `{}` | {} | {} | {} |\n",
                    change.file, change.what, change.base, change.head
                ));
            }
        }
        if !self.first.is_empty() {
            if !self.changes.is_empty() {
                text.push('\n');
            }
            let files: Vec<String> = self.first.iter().map(|file| format!("`{file}`")).collect();
            text.push_str(&format!(
                "Recorded for the first time ({}): {}.\n",
                files.len(),
                files.join(", ")
            ));
        }
        text
    }

    /// The annotations, one workflow command per line: the warnings, then the notices, at
    /// most [`SHOWN_PER_LEVEL`] of each, and one more line of a level that has more.
    pub fn annotations(&self) -> String {
        let mut text = String::new();
        for level in [Level::Warning, Level::Notice] {
            let mut lines = Vec::new();
            if level == Level::Notice && !self.first.is_empty() {
                lines.push(command(
                    level,
                    None,
                    "Request counts recorded for the first time",
                    &format!(
                        "observed files recorded for the first time: {}; the job summary \
                         lists them",
                        self.first.len()
                    ),
                ));
            }
            for change in self.changes.iter().filter(|change| change.level == level) {
                let shown = observed::shown(&observed::folder().join(&change.annotated));
                let at = change.line.map(|line| (shown.as_str(), line));
                lines.push(command(level, at, change.title, &change.message));
            }
            let more = lines.len().saturating_sub(SHOWN_PER_LEVEL);
            lines.truncate(SHOWN_PER_LEVEL);
            if more > 0 {
                lines.push(command(
                    level,
                    None,
                    "More request count changes",
                    &format!(
                        "{more} more {}s not shown here; the job summary lists them all",
                        level.command()
                    ),
                ));
            }
            text.extend(lines);
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A warm payment's marks, up to money can move and until its background work is done.
    fn pay(money: (u64, u64), done: (u64, u64)) -> String {
        format!(
            "action: pay_request_warm\n\nmarks\n  start: 0 ms, rounds 0, requests 0\n  \
             money_can_move: 480 ms, rounds {}, requests {}\n  \
             background_done: 720 ms, rounds {}, requests {}\n",
            money.1, money.0, done.1, done.0
        )
    }

    /// The change `compare` makes of `file` from `base` to `head`, or a failure.
    fn changed(file: &str, base: &str, head: &str) -> Result<Change, String> {
        match compare(file, Some(base), Some(head)) {
            Outcome::Changed(change) => Ok(change),
            outcome => Err(format!("{file}: {outcome:?}")),
        }
    }

    #[test]
    fn test_request_counts_base_warns_when_counts_rise() -> Result<(), String> {
        let change = changed(
            "pay_request_warm.txt",
            &pay((6, 6), (9, 9)),
            &pay((7, 7), (10, 9)),
        )?;
        assert_eq!(change.level, Level::Warning);
        assert_eq!(
            change.message,
            "pay_request_warm: up to money_can_move requests 6 -> 7, rounds 6 -> 7; up to \
             background_done requests 9 -> 10 (spec ceiling 3 / 2)"
        );
        // The judged mark's line in this branch's file.
        assert_eq!(change.line, Some(5));
        assert_eq!(change.what, "rose (spec ceiling 3 / 2)");
        assert_eq!(
            change.base,
            "`money_can_move`: requests 6, rounds 6; `background_done`: requests 9, rounds 9"
        );
        assert_eq!(
            change.head,
            "`money_can_move`: requests 7, rounds 7; `background_done`: requests 10, rounds 9"
        );
        // One count rose and one fell: still a warning.
        let mixed = changed(
            "pay_request_warm.txt",
            &pay((6, 6), (9, 9)),
            &pay((5, 7), (9, 9)),
        )?;
        assert_eq!(mixed.level, Level::Warning);
        Ok(())
    }

    #[test]
    fn test_request_counts_base_notes_counts_that_fall() -> Result<(), String> {
        let change = changed(
            "pay_request_warm.txt",
            &pay((6, 6), (9, 9)),
            &pay((5, 5), (9, 9)),
        )?;
        assert_eq!(change.level, Level::Notice);
        assert_eq!(change.title, "Request count fell");
        assert_eq!(
            change.message,
            "pay_request_warm: up to money_can_move requests 6 -> 5, rounds 6 -> 5 (spec \
             ceiling 3 / 2)"
        );
        Ok(())
    }

    #[test]
    fn test_request_counts_base_notes_a_changed_file_with_the_same_counts() -> Result<(), String> {
        let base = pay((6, 6), (9, 9));
        let change = changed(
            "pay_request_warm.txt",
            &base,
            &format!("{base}  round 1 | a changed call\n"),
        )?;
        assert_eq!(change.level, Level::Notice);
        assert_eq!(
            change.message,
            "pay_request_warm: the recorded file changed, requests and rounds are unchanged"
        );
        assert_eq!(change.base, "`money_can_move`: requests 6, rounds 6");
        assert_eq!(change.base, change.head);
        assert_eq!(
            compare("pay_request_warm.txt", Some(&base), Some(&base)),
            Outcome::Same
        );
        Ok(())
    }

    #[test]
    fn test_request_counts_base_compares_a_window_without_rounds() -> Result<(), String> {
        let window = |requests: u64| {
            format!(
                "marks\n  start: 0 ms, requests 0\n  background_done: 602160 ms, requests \
                 {requests}\n"
            )
        };
        let change = changed("idle_foreground_10_minutes.txt", &window(27), &window(28))?;
        assert_eq!(change.level, Level::Warning);
        assert_eq!(
            change.message,
            "idle_foreground_10_minutes: up to background_done requests 27 -> 28"
        );
        assert_eq!(change.base, "`background_done`: requests 27");
        Ok(())
    }

    #[test]
    fn test_request_counts_base_handles_a_text_without_the_mark() -> Result<(), String> {
        // The mark is gone from this branch's file: a count it can't show is no higher.
        let change = changed("pay_request_warm.txt", &pay((6, 6), (9, 9)), "action: x\n")?;
        assert_eq!(change.level, Level::Warning);
        assert_eq!(change.line, Some(1));
        assert_eq!(
            change.message,
            "pay_request_warm: up to money_can_move requests 6 -> none, rounds 6 -> none; up \
             to background_done requests 9 -> none, rounds 9 -> none (spec ceiling 3 / 2)"
        );
        // Neither file has a mark: no count to compare.
        let change = changed("pay_request_warm.txt", "a\n", "b\n")?;
        assert_eq!(change.level, Level::Notice);
        assert_eq!(change.base, "`background_done`: none");
        Ok(())
    }

    #[test]
    fn test_request_counts_base_counts_first_recordings() {
        let files = [
            (
                "send_request_warm.txt".to_owned(),
                None,
                Some("a".to_owned()),
            ),
            (
                "growth/receive_warm.txt".to_owned(),
                None,
                Some("b".to_owned()),
            ),
        ];
        let report = Report::of(&files);
        assert!(report.changes.is_empty());
        assert_eq!(
            report.first,
            ["send_request_warm.txt", "growth/receive_warm.txt"]
        );
        assert_eq!(
            report.section(),
            "\n### Changed against the base branch\n\nRecorded for the first time (2): \
             `send_request_warm.txt`, `growth/receive_warm.txt`.\n"
        );
        assert_eq!(
            report.annotations(),
            "::notice title=Request counts recorded for the first time::observed files \
             recorded for the first time: 2; the job summary lists them\n"
        );
    }

    #[test]
    fn test_request_counts_base_warns_about_a_removed_file() {
        let files = [(
            "send_request_warm.txt".to_owned(),
            Some("a".to_owned()),
            None,
        )];
        let report = Report::of(&files);
        assert_eq!(
            report.annotations(),
            "::warning title=Request count record removed::send_request_warm.txt: recorded on \
             the base branch, no longer recorded on this branch\n"
        );
        assert!(report
            .section()
            .contains("| `send_request_warm.txt` | no longer recorded | recorded | none |\n"));
    }

    #[test]
    fn test_request_counts_base_warns_about_a_changed_growth_file() -> Result<(), String> {
        let change = changed("growth/pay_request_warm.txt", "a", "b")?;
        assert_eq!(change.level, Level::Warning);
        assert_eq!(change.title, "Growth with history record changed");
        assert_eq!(
            command(
                change.level,
                Some(("x/growth.txt", 1)),
                change.title,
                &change.message
            ),
            "::warning file=x/growth.txt,line=1,title=Growth with history record \
             changed::growth/pay_request_warm.txt: the growth with history record changed: \
             read the diff\n"
        );
        Ok(())
    }

    #[test]
    fn test_request_counts_base_notes_a_service_file_changed_alone() {
        let text = |text: &str| Some(text.to_owned());
        let service = (
            "service/pay_request_warm.txt".to_owned(),
            text("a"),
            text("b"),
        );
        let shared =
            |base: &str, head: &str| ("pay_request_warm.txt".to_owned(), text(base), text(head));
        // Its shared file is the same: the service's change is a notice of its own.
        let alone = Report::of(&[service.clone(), shared("same", "same")]);
        assert_eq!(alone.changes.len(), 1);
        assert_eq!(alone.changes[0].level, Level::Notice);
        assert_eq!(alone.changes[0].title, "Recorded request counts changed");
        assert!(alone.changes[0]
            .message
            .starts_with("pay_request_warm on the Dispatch service: "));
        // Its shared file changed too: that change says it.
        let both = Report::of(&[service, shared("a\n", "b\n")]);
        assert_eq!(both.changes.len(), 1);
        assert_eq!(both.changes[0].file, "pay_request_warm.txt");
    }

    /// `text` with one more call line: a changed text with the same counts.
    fn and_call(text: &str, call: &str) -> String {
        format!("{text}  round 1 | {call}\n")
    }

    /// The report of a warm payment's two files: the shared file's texts and the service
    /// file's, each the base branch's first, none where there is no such file. A service
    /// text is written with the lines that open the service's own file.
    fn payment(shared: [Option<&str>; 2], service: [Option<&str>; 2]) -> Report {
        let owned = |text: Option<&str>| text.map(str::to_owned);
        let own =
            |text: Option<&str>| text.map(|text| format!("{}{text}", observed::SERVICE_HEADER));
        Report::of(&[
            (
                "pay_request_warm.txt".to_owned(),
                owned(shared[0]),
                owned(shared[1]),
            ),
            (
                "service/pay_request_warm.txt".to_owned(),
                own(service[0]),
                own(service[1]),
            ),
        ])
    }

    #[test]
    fn test_request_counts_base_ignores_a_service_file_gone_with_the_same_text() {
        let (old, new) = (
            pay((6, 6), (9, 9)),
            and_call(&pay((6, 6), (9, 9)), "a call"),
        );
        // The service's text is the shared file's of this branch: nothing to report for it.
        let report = payment([Some(&old), Some(&new)], [Some(&new), None]);
        assert_eq!(report.changes.len(), 1, "{report:?}");
        assert_eq!(report.changes[0].file, "pay_request_warm.txt");
        assert!(report.first.is_empty());
        // Its shared file unchanged too: nothing at all.
        assert_eq!(
            payment([Some(&old), Some(&old)], [Some(&old), None]),
            Report::default()
        );
    }

    #[test]
    fn test_request_counts_base_notes_a_service_text_changed_as_its_file_went() {
        let (old, new) = (
            pay((6, 6), (9, 9)),
            and_call(&pay((6, 6), (9, 9)), "a call"),
        );
        // The service's text was its own file's and is now the shared file's.
        let report = payment([Some(&old), Some(&old)], [Some(&new), None]);
        assert_eq!(report.changes.len(), 1, "{report:?}");
        let change = &report.changes[0];
        assert_eq!(change.level, Level::Notice);
        assert_eq!(change.title, "Recorded request counts changed");
        assert_eq!(
            change.message,
            "pay_request_warm on the Dispatch service: the recorded file changed, requests and \
             rounds are unchanged"
        );
        assert_eq!(change.file, "service/pay_request_warm.txt");
        // This branch has no service file: the annotation points at the shared file.
        assert_eq!(change.annotated, "pay_request_warm.txt");
        assert_eq!(change.line, Some(5));
        assert!(!report.annotations().contains("record removed"));
    }

    #[test]
    fn test_request_counts_base_compares_a_new_service_file_with_the_shared_text() {
        let (old, new) = (
            pay((6, 6), (9, 9)),
            and_call(&pay((6, 6), (9, 9)), "a call"),
        );
        let report = payment([Some(&old), Some(&old)], [None, Some(&new)]);
        assert!(report.first.is_empty(), "{report:?}");
        assert_eq!(report.changes.len(), 1, "{report:?}");
        let change = &report.changes[0];
        assert_eq!(change.level, Level::Notice);
        assert_eq!(
            change.what,
            "on the Dispatch service, file changed, requests and rounds unchanged (spec ceiling \
             3 / 2)"
        );
        // The judged mark's line in this branch's service file, after its opening lines.
        assert_eq!(change.annotated, "service/pay_request_warm.txt");
        assert_eq!(change.line, Some(8));
        // A service file whose text is the base branch's shared one: nothing to report.
        assert_eq!(
            payment([Some(&old), Some(&old)], [None, Some(&old)]),
            Report::default()
        );
    }

    #[test]
    fn test_request_counts_base_warns_when_the_service_alone_rises() {
        let shared = pay((6, 6), (9, 9));
        let (old, new) = (and_call(&shared, "a call"), pay((7, 6), (10, 9)));
        // With a service file on both branches, and with one on this branch alone.
        for base in [Some(old.as_str()), None] {
            let report = payment([Some(&shared), Some(&shared)], [base, Some(&new)]);
            assert_eq!(report.changes.len(), 1, "{report:?}");
            let change = &report.changes[0];
            assert_eq!(change.level, Level::Warning);
            assert_eq!(change.title, "Request count rose");
            assert_eq!(
                change.message,
                "pay_request_warm on the Dispatch service: up to money_can_move requests 6 -> 7; \
                 up to background_done requests 9 -> 10 (spec ceiling 3 / 2)"
            );
            assert_eq!(
                change.what,
                "on the Dispatch service, rose (spec ceiling 3 / 2)"
            );
        }
    }

    #[test]
    fn test_request_counts_base_counts_a_new_action_service_file_as_first() {
        let (shared, service) = (
            pay((6, 6), (9, 9)),
            and_call(&pay((6, 6), (9, 9)), "a call"),
        );
        let report = payment([None, Some(&shared)], [None, Some(&service)]);
        assert!(report.changes.is_empty(), "{report:?}");
        assert_eq!(
            report.first,
            ["pay_request_warm.txt", "service/pay_request_warm.txt"]
        );
    }

    #[test]
    fn test_request_counts_base_warns_once_about_a_removed_action() {
        let (shared, service) = (
            pay((6, 6), (9, 9)),
            and_call(&pay((6, 6), (9, 9)), "a call"),
        );
        let report = payment([Some(&shared), None], [Some(&service), None]);
        assert_eq!(report.changes.len(), 1, "{report:?}");
        assert_eq!(report.changes[0].file, "pay_request_warm.txt");
        assert_eq!(report.changes[0].title, "Request count record removed");
        assert_eq!(report.annotations().lines().count(), 1);
    }

    #[test]
    fn test_request_counts_base_reports_a_service_change_once_unless_it_differs() {
        let (old, new) = (pay((6, 6), (9, 9)), pay((7, 7), (10, 9)));
        let (old_service, new_service) = (and_call(&old, "a call"), and_call(&new, "a call"));
        // Both rose alike: the shared file's change says it.
        let alike = payment(
            [Some(&old), Some(&new)],
            [Some(&old_service), Some(&new_service)],
        );
        assert_eq!(alike.changes.len(), 1, "{alike:?}");
        assert_eq!(alike.changes[0].file, "pay_request_warm.txt");
        // The shared file's counts rose and the service's stayed: two entries.
        let unlike = payment(
            [Some(&old), Some(&new)],
            [Some(&old_service), Some(&and_call(&old, "another call"))],
        );
        assert_eq!(unlike.changes.len(), 2, "{unlike:?}");
        assert_eq!(unlike.changes[0].level, Level::Warning);
        assert_eq!(unlike.changes[1].file, "service/pay_request_warm.txt");
        assert_eq!(unlike.changes[1].level, Level::Notice);
        assert!(unlike.changes[1]
            .message
            .starts_with("pay_request_warm on the Dispatch service: "));
        // The same level with other counts: two entries as well.
        let other = payment(
            [Some(&old), Some(&new)],
            [Some(&old_service), Some(&pay((8, 7), (10, 9)))],
        );
        assert_eq!(other.changes.len(), 2, "{other:?}");
    }

    #[test]
    fn test_request_counts_base_compares_the_service_text_not_its_file() {
        let text = pay((6, 6), (9, 9));
        let own = format!("{}{text}", observed::SERVICE_HEADER);
        let shared = Files {
            shared: Some(&text),
            service: None,
        };
        let service = Files {
            shared: Some(&text),
            service: Some(&own),
        };
        assert_eq!(
            compare_service("service/pay_request_warm.txt", shared, service),
            Outcome::Same
        );
        assert_eq!(
            compare_service(
                "service/pay_request_warm.txt",
                Files::default(),
                Files::default()
            ),
            Outcome::Same
        );
    }

    #[test]
    fn test_request_counts_base_caps_the_annotations_of_each_level() {
        // A removed file each: 12 warnings, in the targets table's order.
        let files: Vec<_> = TARGETS
            .iter()
            .take(12)
            .map(|row| (format!("{}.txt", row.action), Some("a".to_owned()), None))
            .collect();
        let report = Report::of(&files);
        let annotations = report.annotations();
        let lines: Vec<&str> = annotations.lines().collect();
        assert_eq!(lines.len(), SHOWN_PER_LEVEL + 1, "{annotations}");
        assert!(lines[0].contains(&format!("::{}.txt: ", TARGETS[0].action)));
        assert_eq!(
            lines[SHOWN_PER_LEVEL],
            "::warning title=More request count changes::3 more warnings not shown here; the \
             job summary lists them all"
        );
        // The summary lists them all.
        assert_eq!(
            report.section().matches("| no longer recorded |").count(),
            12
        );
    }

    #[test]
    fn test_request_counts_base_escapes_annotations() {
        assert_eq!(
            command(
                Level::Notice,
                Some(("a,b:c.txt", 3)),
                "t",
                "100% done\r\nnext"
            ),
            "::notice file=a%2Cb%3Ac.txt,line=3,title=t::100%25 done%0D%0Anext\n"
        );
    }

    #[test]
    fn test_request_counts_base_of_this_branch_differs_nowhere() -> Result<(), String> {
        // While writing, another test may replace a file between the two reads.
        if observed::writing() {
            return Ok(());
        }
        let report = Report::read(&observed::folder())?;
        assert_eq!(report, Report::default());
        assert_eq!(
            report.section(),
            "\n### Changed against the base branch\n\nNo recorded count differs from the base \
             branch.\n"
        );
        assert_eq!(report.annotations(), "");
        Ok(())
    }

    #[test]
    fn test_request_counts_base_reads_a_folder_that_is_missing_as_empty() -> Result<(), String> {
        // While writing, a new action's file may appear between the two listings.
        if observed::writing() {
            return Ok(());
        }
        let report = Report::read(&Path::new(env!("CARGO_TARGET_TMPDIR")).join("no such folder"))?;
        assert!(report.changes.is_empty());
        assert_eq!(
            report.first.len(),
            FOLDERS
                .iter()
                .map(|sub| observed::committed(sub).map_or(0, |names| names.len()))
                .sum::<usize>()
        );
        Ok(())
    }
}
