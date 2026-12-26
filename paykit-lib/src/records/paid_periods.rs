//! The paid Billing Periods a subscription's request record notes, before their own records
//! move to the user's Homeserver (Paykit spec 6.1 "Paid periods", Paykit wire 5.3).

use pubky_dispatch_core::time::MAX_TIME_MS;
use serde::Serialize;

use super::{Origin, Origins, ACTIVITY};
use crate::error::{ensure, Result};
use crate::json::Obj;
use crate::periods::{BillingPeriod, Recurrence};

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
    /// Where it was read, for the members its writer doesn't know (Paykit wire 5).
    #[serde(skip)]
    pub origin: Origin,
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
                origin: Origin::default(),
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

    /// Give each range its origin of `origins`, those of the value the ranges were just read from.
    pub(super) fn set_origins(&mut self, origins: &Origins) {
        for (i, range) in self.0.iter_mut().enumerate() {
            range.origin = origins.at(&pointer(i));
        }
    }

    /// The origin of each range, by where the record writes it.
    pub(super) fn origins(&self) -> Vec<(String, Origin)> {
        let ranges = self.0.iter().enumerate();
        ranges.map(|(i, r)| (pointer(i), r.origin)).collect()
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
        self.range_of(start).is_some()
    }

    /// The range that notes the period starting at `start`.
    fn range_of(&self, start: u64) -> Option<PaidRange> {
        let at = self.0.partition_point(|range| range.last < start);
        let range = self.0.get(at).copied();
        range.filter(|range| range.first <= start)
    }

    /// The noted Billing Periods of `recurrence`, latest first, at most `most` of them. An end of
    /// a range that starts none changes nothing (Paykit wire 5.3 "Paid periods"), and a range
    /// whose periods can't be computed shows none.
    pub fn periods(&self, recurrence: &Recurrence, most: usize) -> Vec<BillingPeriod> {
        let rule = recurrence.rule();
        let (Ok(first), Ok(last)) = (recurrence.first(), recurrence.last()) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for range in self.0.iter().rev() {
            // The last millisecond of the second that names the range's last period.
            let end = range.last.saturating_mul(1000).saturating_add(999);
            let mut next = match last {
                Some(last) if last.starts_at <= end => Some(last.index),
                _ => rule.index_at(end.min(MAX_TIME_MS)).ok(),
            };
            while let Some(k) = next.filter(|k| *k >= first.index) {
                let period = rule.period(k).ok();
                let Some(period) = period.filter(|p| p.start_secs() >= range.first) else {
                    break;
                };
                if out.len() >= most {
                    return out;
                }
                out.push(period);
                next = k.checked_sub(1);
            }
        }
        out
    }

    /// Note the Billing Period of `recurrence` starting at `start`, in Unix seconds. Periods that
    /// follow each other share a range (Paykit wire 5.3 "Paid periods"). A range that grows keeps
    /// its members that this version doesn't know, and of two that become one, the earlier does.
    ///
    /// Returns whether the period is noted now. It isn't where it needs a range of its own and
    /// [`MAX_PAID_RANGES`] are there, or where no period of `recurrence` starts at `start`, also
    /// if that lies in a range.
    #[must_use = "the record of a period that isn't noted stays at the Dispatch"]
    pub fn add(&mut self, recurrence: &Recurrence, start: u64) -> bool {
        let Some(period) = recurrence.by_start_secs(start).ok().flatten() else {
            return false;
        };
        if self.notes(start) {
            return true;
        }
        let earlier = period.index.checked_sub(1);
        let earlier = earlier.and_then(|index| recurrence.rule().period(index).ok());
        let before = earlier.and_then(|period| self.range_of(period.start_secs()));
        let behind = self.range_of(period.ends_at / 1000);
        let grows = before.or(behind);
        if grows.is_none() && self.0.len() >= MAX_PAID_RANGES {
            return false;
        }
        let range = PaidRange {
            first: before.map_or(start, |range| range.first),
            last: behind.map_or(start, |range| range.last),
            origin: grows.map(|range| range.origin).unwrap_or_default(),
        };
        // A range read may also lie between two periods that follow each other: it holds no period,
        // and the grown one covers it.
        self.0
            .retain(|other| other.last < range.first || range.last < other.first);
        let at = self.0.partition_point(|other| other.last < range.first);
        self.0.insert(at, range);
        true
    }

    /// Note the periods that `other`, another copy of the same record's notes, has too. For what an
    /// app shows, not for a record it writes: it may take more than [`MAX_PAID_RANGES`].
    pub fn take(&mut self, other: &Self) {
        let mut ranges = std::mem::take(&mut self.0);
        // A member its writer doesn't know belongs to the value it was read from.
        ranges.extend(other.0.iter().map(|range| PaidRange {
            origin: Origin::default(),
            ..*range
        }));
        ranges.sort_by_key(|range| range.first);
        for range in ranges {
            match self.0.last_mut() {
                Some(last) if range.first <= last.last => last.last = last.last.max(range.last),
                _ => self.0.push(range),
            }
        }
    }

    /// The first and the last start of each run of noted periods, ascending.
    pub(super) fn runs(&self) -> Vec<(u64, u64)> {
        self.0
            .iter()
            .map(|range| (range.first, range.last))
            .collect()
    }
}

/// Whether the runs `now` note every period the runs `seen` note, as in every later write of the
/// record (Paykit wire 5.3 "Paid periods").
pub(super) fn keep(now: &[(u64, u64)], seen: &[(u64, u64)]) -> bool {
    seen.iter().all(|(first, last)| {
        let at = now.partition_point(|(_, end)| end < last);
        now.get(at).is_some_and(|(start, _)| start <= first)
    })
}

/// Where the record holds its range `i`.
fn pointer(i: usize) -> String {
    format!("/paid_periods/{i}")
}

#[cfg(test)]
mod tests {
    use super::super::{UnknownMembers, ACTIVITY_SHAPE};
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
    fn test_paid_periods_take_notes_what_either_copy_notes() {
        let noted = |ranges: &[(u64, u64)]| {
            let ranges = ranges.iter().map(|(a, b)| json!({ "first": a, "last": b }));
            read(Value::Array(ranges.collect())).unwrap()
        };
        for (one, other, both) in [
            (vec![], vec![(2, 4)], vec![(2, 4)]),
            (vec![(2, 4)], vec![(2, 4)], vec![(2, 4)]),
            (vec![(5, 6)], vec![(1, 2)], vec![(1, 2), (5, 6)]),
            (vec![(1, 3)], vec![(3, 5)], vec![(1, 5)]),
            (vec![(1, 9)], vec![(2, 3), (5, 5)], vec![(1, 9)]),
            (
                vec![(1, 2), (6, 7)],
                vec![(2, 6), (9, 9)],
                vec![(1, 7), (9, 9)],
            ),
        ] {
            for (first, second) in [(&one, &other), (&other, &one)] {
                let mut now = noted(first);
                now.take(&noted(second));
                assert_eq!(ranges(&now), both);
            }
        }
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
    fn test_paid_periods_lists_the_noted_ones_latest_first() {
        let (recurrence, at) = monthly();
        let mut noted = PaidPeriods::default();
        for k in [0, 1, 2, 5, 7] {
            assert!(noted.add(&recurrence, at[k]));
        }
        let listed = |noted: &PaidPeriods, recurrence: &Recurrence, most| -> Vec<u64> {
            let periods = noted.periods(recurrence, most);
            periods.iter().map(BillingPeriod::start_secs).collect()
        };
        let latest_first = [7, 5, 2, 1, 0].map(|k| at[k]);
        assert_eq!(listed(&noted, &recurrence, 100), latest_first);
        assert_eq!(listed(&noted, &recurrence, 3), latest_first[..3]);
        assert!(listed(&noted, &recurrence, 0).is_empty());
        // Ends between two starts name no period of their own.
        let between = json!([{ "first": at[1] + 1, "last": at[4] - 1 }]);
        assert_eq!(
            listed(&read(between).unwrap(), &recurrence, 100),
            [at[3], at[2]]
        );
        // Only periods of the request, whatever a range holds.
        let all = read(json!([{ "first": 0, "last": at[3] }])).unwrap();
        assert_eq!(listed(&all, &recurrence, 100), [3, 2, 1, 0].map(|k| at[k]));
        let end = recurrence.periods(3).unwrap()[2].ends_at;
        let ended = Recurrence::new(*recurrence.rule(), recurrence.starts_at(), Some(end)).unwrap();
        let far = read(json!([{ "first": at[1], "last": 1_u64 << 52 }])).unwrap();
        assert_eq!(listed(&far, &ended, 100), [at[2], at[1]]);
        assert!(listed(&far, &recurrence, 100).is_empty());
    }

    #[test]
    fn test_paid_periods_add_refuses_a_time_that_starts_no_period() {
        let (recurrence, at) = monthly();
        let mut noted = PaidPeriods::default();
        assert!(!noted.add(&recurrence, at[1] + 1));
        assert!(!noted.add(&recurrence, at[0] - 86_400));
        assert!(noted.is_empty());
        // Nor one that a range covers.
        assert!(noted.add(&recurrence, at[1]) && noted.add(&recurrence, at[2]));
        assert!(!noted.add(&recurrence, at[1] + 1));
        assert_eq!(ranges(&noted), [(at[1], at[2])]);
    }

    #[test]
    fn test_paid_periods_add_takes_in_ranges_that_hold_no_period() {
        // A reader takes a range whose ends start no period (Paykit wire 5.3).
        let (recurrence, at) = monthly();
        let range = |first, last| json!({ "first": first, "last": last });
        let between = |k: usize| range(at[k] + 1, at[k] + 2);
        for (held, add, now) in [
            (
                vec![range(at[0], at[0]), between(0)],
                1,
                vec![(at[0], at[1])],
            ),
            (
                vec![between(0), range(at[1], at[1])],
                0,
                vec![(at[0], at[1])],
            ),
            (
                vec![
                    range(at[0], at[0]),
                    between(0),
                    between(1),
                    range(at[2], at[3]),
                ],
                1,
                vec![(at[0], at[3])],
            ),
            (
                vec![between(0)],
                1,
                vec![(at[0] + 1, at[0] + 2), (at[1], at[1])],
            ),
        ] {
            let mut noted = read(json!(held)).unwrap();
            assert!(noted.add(&recurrence, at[add]));
            assert_eq!(ranges(&noted), now);
            // As this version reads it again.
            assert_eq!(read(serde_json::to_value(&noted).unwrap()).unwrap(), noted);
        }
    }

    #[test]
    fn test_paid_periods_add_joins_ranges_that_end_between_two_periods() {
        // An end that is no period's start changes nothing (Paykit wire 5.3).
        let (recurrence, at) = monthly();
        let own = |k: usize| json!({ "first": at[2 * k], "last": at[2 * k] });
        let others: Vec<_> = (2..MAX_PAID_RANGES).map(own).collect();
        for others in [&[][..], &others] {
            let mut held = vec![
                json!({ "first": at[0], "last": at[1] - 1 }),
                json!({ "first": at[1] + 1, "last": at[2] }),
            ];
            held.extend_from_slice(others);
            let mut noted = read(json!(held)).unwrap();
            assert!(noted.add(&recurrence, at[1]));
            assert_eq!(ranges(&noted)[0], (at[0], at[2]));
            assert_eq!(noted.ranges().len(), 1 + others.len());
        }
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

    /// A reader takes any number of ranges (Paykit wire 5.3), so what a record costs to read and
    /// to write again grows with its size alone: compared each with each, these take minutes.
    #[test]
    fn test_paid_periods_many_ranges_keep_their_members_without_comparing_all() {
        const RANGES: u64 = 100_000;
        let ranges = (0..RANGES).map(|k| json!({ "first": 2 * k, "last": 2 * k, "note": k }));
        let read = json!({ "paid_periods": ranges.collect::<Vec<_>>() });
        let record = read.as_object().unwrap();
        let mut noted = read_member(record).unwrap();
        let (unknown, origins) = UnknownMembers::read(record, &ACTIVITY_SHAPE);
        noted.set_origins(&origins);
        assert!(keep(&noted.runs(), &noted.runs()) && !keep(&noted.runs(), &[(0, 2)]));
        // Without the first, each of the others keeps its own.
        noted.0.remove(0);
        let written = serde_json::to_vec(&json!({ "paid_periods": noted })).unwrap();
        let written = unknown.write_into(written, &ACTIVITY_SHAPE, &noted.origins());
        let written: Value = serde_json::from_slice(&written.unwrap()).unwrap();
        let ranges = read["paid_periods"].as_array().unwrap();
        assert!(written["paid_periods"].as_array().unwrap()[..] == ranges[1..]);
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
            assert!(keep(&noting(later).runs(), &seen.runs()), "{later:?}");
        }
        for later in [&[][..], &[1, 2], &[2, 5], &[0, 1, 5, 6]] {
            assert!(!keep(&noting(later).runs(), &seen.runs()), "{later:?}");
        }
        assert!(keep(&seen.runs(), &[]));
    }
}
