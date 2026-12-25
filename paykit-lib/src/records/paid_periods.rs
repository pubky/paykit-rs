//! The paid Billing Periods a subscription's request record notes, before their own records
//! move to the user's Homeserver (Paykit spec 6.1 "Paid periods", Paykit wire 5.3).

use serde::Serialize;

use super::ACTIVITY;
use crate::error::{ensure, Result};
use crate::json::Obj;
use crate::periods::Recurrence;

/// The most ranges a writer notes paid periods in (Paykit wire 5.3 "Paid periods"). A reader
/// takes any number.
pub const MAX_PAID_RANGES: usize = 64;

/// A run of paid Billing Periods that follow each other.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct PaidRange {
    /// The start of the first, in Unix seconds as in
    /// [`attempted_periods`](super::ActivityRecord::attempted_periods).
    pub first: u64,
    /// The start of the last, itself included.
    pub last: u64,
}

/// The Billing Periods that a request record notes as paid, on the payee's side as credited:
/// the `paid_periods` member (Paykit wire 5.3).
///
/// An app that moves a paid period's record to the user's Homeserver notes the period first. So
/// a period without a record of its own that isn't noted wasn't paid by a record that moved. An app
/// that has read a delete of the period's record goes by a request record read after that delete
/// (Paykit spec 6.1 "Not here").
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct PaidPeriods(Vec<PaidRange>);

impl PaidPeriods {
    /// Read the member; none where it is absent.
    pub(super) fn read(obj: &Obj<'_>) -> Result<Self> {
        let mut ranges = Vec::new();
        for item in obj.opt_arr("paid_periods")?.into_iter().flatten() {
            let range = Obj::of(item, ACTIVITY, "paid_periods")?;
            ranges.push(PaidRange {
                first: range.req_int("first")?,
                last: range.req_int("last")?,
            });
        }
        ensure(
            ranges.iter().all(|range| range.first <= range.last)
                && ranges
                    .windows(2)
                    .all(|w| matches!(w, [a, b] if a.last < b.first)),
            "Paykit wire 5.3: paid_periods is ascending, each range from its first to its last",
        )?;
        Ok(Self(ranges))
    }

    /// Whether no period is noted.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The runs of noted periods, ascending.
    pub fn ranges(&self) -> &[PaidRange] {
        &self.0
    }

    /// Whether the Billing Period starting at `start`, in Unix seconds, is noted. It was paid
    /// then: no app pays it, and no payee app credits it again (Paykit spec 6.1).
    pub fn notes(&self, start: u64) -> bool {
        self.0
            .iter()
            .any(|range| range.first <= start && start <= range.last)
    }

    /// Note the Billing Period of `recurrence` starting at `start`, in Unix seconds. Periods that
    /// follow each other share a range (Paykit wire 5.3 "Paid periods").
    ///
    /// Returns whether the period is noted now. It isn't where it needs a range of its own and
    /// [`MAX_PAID_RANGES`] are there, or where no period of `recurrence` starts at `start`.
    #[must_use = "the record of a period that isn't noted stays at the Dispatch"]
    pub fn add(&mut self, recurrence: &Recurrence, start: u64) -> bool {
        if self.notes(start) {
            return true;
        }
        let next = |start: u64| {
            let period = recurrence.by_start_secs(start).ok().flatten()?;
            Some(period.ends_at / 1000)
        };
        let Some(after) = next(start) else {
            return false;
        };
        let mut range = PaidRange {
            first: start,
            last: start,
        };
        let ranges = self.0.len();
        self.0.retain(|other| {
            if next(other.last) == Some(start) {
                range.first = other.first;
                return false;
            }
            if other.first == after {
                range.last = other.last;
                return false;
            }
            true
        });
        if self.0.len() == ranges && ranges >= MAX_PAID_RANGES {
            return false;
        }
        let at = self.0.partition_point(|other| other.last < range.first);
        self.0.insert(at, range);
        true
    }

    /// Whether every period `seen` notes is noted here too, as in every later write of the record
    /// (Paykit wire 5.3 "Paid periods").
    pub(super) fn keeps(&self, seen: &Self) -> bool {
        seen.0.iter().all(|seen| {
            self.0
                .iter()
                .any(|range| range.first <= seen.first && seen.last <= range.last)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::periods::{AnchoredRule, Unit};
    use serde_json::{json, Map, Value};

    /// The starts of the first periods of a monthly recurrence from the end of a January, half a
    /// second into the second that names each.
    fn monthly() -> (Recurrence, Vec<u64>) {
        let anchor = 1_769_817_600_500;
        let rule = AnchoredRule::new(anchor, 1, Unit::Month).unwrap();
        let recurrence = Recurrence::new(rule, anchor, None).unwrap();
        let periods = recurrence.periods(200).unwrap();
        let starts = periods.iter().map(|period| period.start_secs()).collect();
        (recurrence, starts)
    }

    fn ranges(periods: &PaidPeriods) -> Vec<(u64, u64)> {
        periods.ranges().iter().map(|r| (r.first, r.last)).collect()
    }

    fn read(ranges: Value) -> Result<PaidPeriods> {
        let Value::Object(record) = json!({ "paid_periods": ranges }) else {
            return Ok(PaidPeriods::default());
        };
        read_member(&record)
    }

    fn read_member(record: &Map<String, Value>) -> Result<PaidPeriods> {
        PaidPeriods::read(&Obj::new(record, ACTIVITY))
    }

    #[test]
    fn test_paid_periods_add_joins_periods_that_follow_each_other() {
        let (recurrence, at) = monthly();
        let mut noted = PaidPeriods::default();
        assert!(noted.is_empty());
        for (add, now) in [
            (4, vec![(4, 4)]),
            (2, vec![(2, 2), (4, 4)]),
            (5, vec![(2, 2), (4, 5)]),
            (1, vec![(1, 2), (4, 5)]),
            (3, vec![(1, 5)]),
            (3, vec![(1, 5)]),
            (0, vec![(0, 5)]),
        ] {
            assert!(noted.add(&recurrence, at[add]));
            let now: Vec<_> = now.into_iter().map(|(a, b)| (at[a], at[b])).collect();
            assert_eq!(ranges(&noted), now, "after {add}");
        }
        assert!((0..=5).all(|k| noted.notes(at[k])));
        assert!(!noted.notes(at[6]) && !noted.notes(at[0] - 1));
    }

    #[test]
    fn test_paid_periods_add_refuses_a_time_that_starts_no_period() {
        let (recurrence, at) = monthly();
        let mut noted = PaidPeriods::default();
        assert!(!noted.add(&recurrence, at[1] + 1));
        assert!(!noted.add(&recurrence, at[0] - 86_400));
        assert!(noted.is_empty());
    }

    #[test]
    fn test_paid_periods_add_stops_at_the_most_ranges() {
        let (recurrence, at) = monthly();
        let mut noted = PaidPeriods::default();
        for k in 0..MAX_PAID_RANGES {
            assert!(noted.add(&recurrence, at[2 * k]));
        }
        let full = noted.clone();
        let next = at[2 * MAX_PAID_RANGES];
        assert!(!noted.add(&recurrence, next));
        assert_eq!(noted, full);
        assert!(!noted.notes(next));
        // One that lengthens a range or closes a gap needs no range of its own.
        assert!(noted.add(&recurrence, at[2 * MAX_PAID_RANGES - 1]));
        assert_eq!(noted.ranges().len(), MAX_PAID_RANGES);
        assert!(noted.add(&recurrence, at[1]));
        assert!(noted.add(&recurrence, at[2 * MAX_PAID_RANGES + 1]));
        assert_eq!(noted.ranges().len(), MAX_PAID_RANGES);
    }

    #[test]
    fn test_paid_periods_read_takes_any_number_in_order() {
        let many: Vec<_> = (0..200)
            .map(|k| json!({ "first": 10 * k, "last": 10 * k + 5 }))
            .collect();
        let noted = read(json!(many)).unwrap();
        assert_eq!(noted.ranges().len(), 200);
        assert!(noted.notes(1_995) && !noted.notes(1_996));
        assert!(read_member(&Map::new()).unwrap().is_empty());
        assert!(read(json!([])).unwrap().is_empty());
        for refused in [
            json!([{ "first": 2, "last": 1 }]),
            json!([{ "first": 1, "last": 2 }, { "first": 2, "last": 3 }]),
            json!([{ "first": 5, "last": 6 }, { "first": 1, "last": 2 }]),
            json!([{ "first": 1 }]),
            json!([{ "first": 1, "last": "2" }]),
            json!([1]),
            json!({ "first": 1, "last": 2 }),
        ] {
            assert!(read(refused.clone()).is_err(), "{refused}");
        }
    }

    #[test]
    fn test_paid_periods_kept_only_where_all_seen_are_noted() {
        let (recurrence, at) = monthly();
        let noting = |starts: &[usize]| {
            let mut noted = PaidPeriods::default();
            assert!(starts.iter().all(|k| noted.add(&recurrence, at[*k])));
            noted
        };
        let seen = noting(&[1, 2, 5]);
        for later in [&[1, 2, 5][..], &[0, 1, 2, 5], &[1, 2, 3, 4, 5]] {
            assert!(noting(later).keeps(&seen), "{later:?}");
        }
        for later in [&[][..], &[1, 2], &[2, 5], &[0, 1, 5, 6]] {
            assert!(!noting(later).keeps(&seen), "{later:?}");
        }
        assert!(seen.keeps(&PaidPeriods::default()));
    }
}
