//! The summary table: one Markdown row per action of the targets table, with its requests
//! and rounds up to the mark it is judged at, or, for an action that counts background work,
//! until that work is done, as its observed file holds them, its Paykit spec 14 ceiling, and
//! its known gap, if it has one. CI shows it on the run's page: a run
//! with [`SUMMARY`] set appends the table to the file it names. With [`base::BASE`] set too,
//! the table is followed by the section that lists the files that differ from the base
//! branch's copy (`base.rs`).
//!
//! The table reads the committed files, not this run's counts. A run that passes counted
//! exactly what the files hold; a run that fails says what changed in its own output.

use std::io::Write as _;

use crate::base::{self, Report};
use crate::observed;
use crate::targets::{counts_at, Row, Target, TARGETS};
use crate::TestResult;

/// The environment variable that names the file a run appends the summary table to, as
/// CI names its step summary: `PAYKIT_REQUEST_COUNTS_SUMMARY=<path>`.
pub const SUMMARY: &str = "PAYKIT_REQUEST_COUNTS_SUMMARY";

/// The marks an action without a spec ceiling shows its counts at, the first its file has:
/// a payment until money can move, another action until the user sees the result, and a
/// window of time, such as idling, to its end.
const UNJUDGED_MARKS: [&str; 3] = ["money_can_move", "user_sees_result", "background_done"];

/// The actions without a spec ceiling that exist to count background work, the payer's
/// follow-ups after paying and the payee's handling (Paykit spec 14, "reported
/// separately"): they show their counts at `background_done`, when that work is done.
const BACKGROUND_ACTIONS: [&str; 2] = [
    "pay_request_until_receipt_visible",
    "record_public_payment_late",
];

/// The table, one row per row of [`TARGETS`], in that order.
fn table() -> String {
    let mut table = String::from(
        "### Request counts per action (Paykit spec 14)\n\n\
         Requests and sequential rounds up to the mark each action is judged at, or until \
         the background work is done for an action that counts it, as the \
         observed files in `paykit-sdk/tests/request_counts/observed/` hold them. See \
         `paykit-sdk/tests/request_counts/README.md`.\n\n\
         | Action | Up to | Requests | Rounds | Spec ceiling (requests / rounds) | Known gap |\n\
         | --- | --- | ---: | ---: | --- | --- |\n",
    );
    for row in TARGETS {
        let text = std::fs::read_to_string(observed::shared_path(row.action)).unwrap_or_default();
        table.push_str(&line(row, &text));
    }
    table
}

/// The marks `row`'s counts are shown at, in order: the first its file has is used. An
/// action with a ceiling is shown at the mark it is judged at.
fn marks(row: &Row) -> Vec<&'static str> {
    match row.target {
        Target::Ceiling { upto, .. } => vec![upto.mark()],
        Target::None { .. } if BACKGROUND_ACTIONS.contains(&row.action) => vec!["background_done"],
        Target::None { .. } => UNJUDGED_MARKS.to_vec(),
    }
}

/// The mark `row` is shown at in `text`, its observed file, and the requests and rounds up
/// to it, or none when the text has none of [`marks`].
pub fn judged(row: &Row, text: &str) -> Option<(&'static str, (u64, Option<u64>))> {
    marks(row)
        .into_iter()
        .find_map(|mark| counts_at(text, mark).map(|counts| (mark, counts)))
}

/// The spec ceiling of `row` as the table shows it, `<requests> / <rounds>`, or none when
/// the spec sets none.
pub fn ceiling(row: &Row) -> Option<String> {
    match row.target {
        Target::Ceiling { ceiling, .. } => {
            Some(format!("{} / {}", ceiling.requests, ceiling.rounds))
        }
        Target::None { .. } => None,
    }
}

/// The table's line of `row`, its counts read from `text`, its observed file.
fn line(row: &Row, text: &str) -> String {
    let gap = match row.target {
        Target::Ceiling {
            known_gap: Some(gap),
            ..
        } => match gap.tracking {
            Some(issue) => format!("known gap, {issue}"),
            None => "known gap".to_owned(),
        },
        _ => String::new(),
    };
    let ceiling = ceiling(row).unwrap_or_else(|| "none set".to_owned());
    let (mark, requests, rounds) = match judged(row, text) {
        Some((mark, (requests, rounds))) => (
            format!("`{mark}`"),
            requests.to_string(),
            rounds.map_or_else(|| "-".to_owned(), |rounds| rounds.to_string()),
        ),
        None => (
            "no observed count".to_owned(),
            "-".to_owned(),
            "-".to_owned(),
        ),
    };
    format!(
        "| `{}` | {mark} | {requests} | {rounds} | {ceiling} | {gap} |\n",
        row.action
    )
}

/// What a run writes: the summary, the table followed by the section of `report`, the files
/// against the base branch's copy, and the annotations of `report`; with no report, the table
/// alone and no annotations.
fn outputs(report: Option<&Report>) -> (String, Option<String>) {
    let mut summary = table();
    let annotations = report.map(|report| {
        summary.push_str(&report.section());
        report.annotations()
    });
    (summary, annotations)
}

/// Append the summary to the file [`SUMMARY`] names, when it names one, and write the
/// annotations to the file [`base::ANNOTATIONS`] names, when [`base::BASE`] is set too.
#[test]
fn test_request_counts_summary_is_written_when_asked() -> TestResult {
    let summary_path = std::env::var_os(SUMMARY);
    let annotations_path = std::env::var_os(base::ANNOTATIONS);
    if summary_path.is_none() && annotations_path.is_none() {
        return Ok(());
    }
    let report = Report::from_env()?;
    let (summary, annotations) = outputs(report.as_ref());
    if let Some(path) = summary_path {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?
            .write_all(summary.as_bytes())?;
    }
    if let (Some(path), Some(annotations)) = (annotations_path, annotations) {
        std::fs::write(path, annotations)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::targets::{Cost, KnownGap, Upto};

    const MARKS: &str = "marks\n  start: 0 ms, rounds 0, requests 0\n  \
                         money_can_move: 480 ms, rounds 6, requests 7\n  \
                         user_sees_result: 560 ms, rounds 7, requests 8\n";

    #[test]
    fn test_request_counts_summary_without_a_base_is_the_table_alone() {
        // While writing, another test may replace a file between two reads of the table.
        if observed::writing() {
            return;
        }
        assert_eq!(outputs(None), (table(), None));
        let (summary, annotations) = outputs(Some(&Report::default()));
        assert_eq!(
            summary,
            format!("{}{}", table(), Report::default().section())
        );
        assert_eq!(annotations, Some(String::new()));
    }

    #[test]
    fn test_request_counts_summary_has_a_line_per_target() {
        let table = table();
        for row in TARGETS {
            let start = format!("| `{}` |", row.action);
            assert_eq!(
                table
                    .lines()
                    .filter(|line| line.starts_with(&start))
                    .count(),
                1,
                "{table}"
            );
        }
        // Every action's file holds its counts. While writing, a new action's file may not be
        // in place yet: another test writes it.
        assert!(
            observed::writing() || !table.contains("no observed count"),
            "{table}"
        );
    }

    #[test]
    fn test_request_counts_summary_reads_the_judged_mark_and_the_gap() {
        let row = Row {
            action: "pay",
            cite: "Paykit spec 14, Pay a request",
            target: Target::Ceiling {
                upto: Upto::UserSeesResult,
                ceiling: Cost {
                    requests: 3,
                    rounds: 2,
                },
                known_gap: Some(KnownGap {
                    measured: Cost {
                        requests: 8,
                        rounds: 7,
                    },
                    reason: "an extra read",
                    tracking: Some("pubky/paykit-rs#1"),
                }),
            },
        };
        assert_eq!(
            line(&row, MARKS),
            "| `pay` | `user_sees_result` | 8 | 7 | 3 / 2 | known gap, pubky/paykit-rs#1 |\n"
        );
    }

    #[test]
    fn test_request_counts_summary_shows_an_action_without_a_ceiling() {
        let row = Row {
            action: "pay",
            cite: "Paykit spec 14",
            target: Target::None { why: "none" },
        };
        // A payment until money can move.
        assert_eq!(
            line(&row, MARKS),
            "| `pay` | `money_can_move` | 7 | 6 | none set |  |\n"
        );
        // A window to its end, with no rounds.
        let window =
            "marks\n  start: 0 ms, requests 0\n  background_done: 602160 ms, requests 27\n";
        assert_eq!(
            line(&row, window),
            "| `pay` | `background_done` | 27 | - | none set |  |\n"
        );
        assert_eq!(
            line(&row, ""),
            "| `pay` | no observed count | - | - | none set |  |\n"
        );
    }

    #[test]
    fn test_request_counts_summary_shows_background_work_until_done() {
        let row = Row {
            action: "pay_request_until_receipt_visible",
            cite: "Paykit spec 14",
            target: Target::None { why: "background" },
        };
        let marks = format!("{MARKS}  background_done: 1440 ms, rounds 18, requests 18\n");
        assert_eq!(
            line(&row, &marks),
            "| `pay_request_until_receipt_visible` | `background_done` | 18 | 18 | none set |  |\n"
        );
        assert_eq!(
            line(&row, MARKS),
            "| `pay_request_until_receipt_visible` | no observed count | - | - | none set |  |\n"
        );
    }

    #[test]
    fn test_request_counts_summary_background_actions_have_no_ceiling() {
        for action in BACKGROUND_ACTIONS {
            let row = TARGETS.iter().find(|row| row.action == action);
            assert!(
                row.is_some_and(|row| matches!(row.target, Target::None { .. })),
                "{action} is no action without a ceiling in the targets table"
            );
        }
    }
}
