//! The note of a subscription's paid Billing Periods in the record of its request, written before
//! their own records move (Paykit spec 6.1, "Paid periods"; Paykit wire 5.3).

use std::collections::BTreeSet;

use paykit_lib::records::PaidPeriods;
use pubky_dispatch_client::app::OpBatch;

use super::{takes_note, Finishing, Past};
use crate::error::Result;
use crate::paykit::Paykit;
use crate::records::builds_on_write_at;
use crate::requests::request_of;
use crate::stored::{submitted, Placed};

impl Past {
    /// The start of the Billing Period in the record, where its request's record as the app read
    /// it doesn't note it yet.
    fn not_noted(&self) -> Option<u64> {
        let request = self.request.as_ref()?;
        let noted = request.record.paid_periods.notes(request.period);
        (!noted).then_some(request.period)
    }
}

impl Finishing {
    /// Take the records of a history found finished: those that may go now, and the Billing Periods
    /// to note first. Until a file is full none of its records goes, and none is noted.
    pub(super) fn take_judged(&mut self) {
        let file = std::mem::take(&mut self.file);
        if !file.full && !file.again {
            self.left.extend(file.left);
        }
        for payment in file.payments {
            match payment.not_noted() {
                None => self.finished.push(payment.finished()),
                Some(_) if file.full => self.to_note.push(payment),
                Some(_) => {}
            }
        }
    }

    /// The Billing Periods left to note that are of one request, and none of another.
    fn next_to_note(&mut self) -> Vec<Past> {
        let request = |of: &Past| of.request.as_ref().map(|of| of.held.key);
        let Some(next) = self.to_note.last().map(request) else {
            return Vec::new();
        };
        let left = std::mem::take(&mut self.to_note).into_iter();
        let (ours, others) = left.partition(|of| request(of) == next);
        self.to_note = others;
        ours
    }
}

impl Paykit {
    /// Note the next Billing Periods of one request, and let the records of those go that the
    /// request's record notes then. Returns `false` when none is left.
    pub(super) async fn note_next(&mut self, finishing: &mut Finishing) -> Result<bool> {
        let periods = finishing.next_to_note();
        if periods.is_empty() {
            return Ok(false);
        }
        let noted = self.note_paid(&periods).await?;
        for period in periods {
            if period.not_noted().is_some_and(|start| noted.notes(start)) {
                finishing.finished.push(period.finished());
            } else {
                self.judged.stays_from(&period.held, u64::MAX);
            }
        }
        Ok(true)
    }

    /// Note `periods`, finished ones of one request, the earliest first, in the request's record,
    /// by a write of it at the version they were judged with, in a batch of its own. Returns the
    /// note written: none where that isn't the version the app holds any more or takes no note
    /// ([`takes_note`]), while the record waits for the user or for a message kept over it, and
    /// where the Dispatch didn't take the write.
    async fn note_paid(&mut self, periods: &[Past]) -> Result<PaidPeriods> {
        let none = PaidPeriods::default();
        let Some(request) = periods.first().and_then(|period| period.request.as_ref()) else {
            return Ok(none);
        };
        let mut record = request.record.clone();
        let recurrence = request_of(&record).and_then(|(_, asked)| asked.recurrence);
        let Some(recurrence) = recurrence else {
            return Ok(none);
        };
        let mut added = false;
        let starts: BTreeSet<_> = periods.iter().filter_map(Past::not_noted).collect();
        for start in starts {
            added |= record.paid_periods.add(&recurrence, start);
        }
        if !added || !self.reads_again_after_a_loss(&request.target).await? {
            return Ok(none);
        }
        let held = self.app.shared_record(&request.held.key).await?;
        let version = request.held.version;
        let held = held.filter(|held| builds_on_write_at(held, version) && takes_note(held));
        let Some(held) = held else {
            return Ok(none);
        };
        if Box::pin(self.pause_of(&held)).await?.adds_no_stop_waits() {
            return Ok(none);
        }
        let target = request.target.record_target();
        let value = record.to_json()?;
        let write = self
            .app
            .record_op(&target, Some(&value), Vec::new())
            .await?;
        let batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME).entry(write);
        Ok(match submitted(self.submit(batch).await)? {
            Placed::Done => record.paid_periods,
            _ => none,
        })
    }
}

#[cfg(test)]
mod tests {
    use paykit_lib::collections::Collection;
    use paykit_lib::periods::BillingPeriod;
    use paykit_lib::records::{ActivitySide, MAX_PAID_RANGES};
    use pubky_dispatch_core::records::DAY_MS;

    use super::super::tests::{a_month_passes, asked_for, monthly, past_records};
    use super::*;
    use crate::testkit::Dispatches;
    use crate::PayOptions;

    /// Alice's wallet with the record of a Billing Period it paid, two months after it began. A
    /// period's payment deadline is `deadline_s` after its start, if there is one.
    async fn paid_month(deadline_s: Option<u64>) -> (Dispatches, Paykit, Past, BillingPeriod) {
        let plan = |w: &Dispatches, draft| match deadline_s {
            Some(deadline_s) => monthly(w, draft).with_period_deadline_s(deadline_s),
            None => monthly(w, draft),
        };
        let (w, mut shop, mut wallet, request) = asked_for(plan).await;
        wallet.accept_subscription(&request).await.unwrap();
        let payers = Collection::PayerActivity.name();
        let asked = wallet.app.records_of(payers).await.unwrap();
        let bound = wallet.bound_record(ActivitySide::Payer, &asked[0]);
        let (_, record) = bound.unwrap().unwrap();
        let (_, plan) = request_of(&record).unwrap();
        let first = plan.recurrence.as_ref().unwrap().periods(1).unwrap()[0];
        let january = first.into();
        let paid = wallet.pay_period(&request, &january, PayOptions::default());
        paid.await.outcome.unwrap();
        for _ in 0..3 {
            a_month_passes(&w, [&mut wallet, &mut shop]).await;
        }
        let mut past = past_records(&mut wallet, ActivitySide::Payer).await;
        let period = past.pop().unwrap();
        assert!(past.is_empty() && period.not_noted() == Some(first.start_secs()));
        (w, wallet, period, first)
    }

    /// Whether a note of `period` was written, as the request's record at the wallet shows it.
    async fn notes(wallet: &mut Paykit, period: &Past) -> bool {
        let request = &period.request.as_ref().unwrap().held.key;
        let before = wallet.app.shared_record(request).await.unwrap().unwrap();
        let noted = wallet.note_paid(std::slice::from_ref(period)).await;
        let after = wallet.app.shared_record(request).await.unwrap().unwrap();
        let written = after.version != before.version;
        assert_eq!(noted.unwrap().notes(period.not_noted().unwrap()), written);
        written
    }

    /// A Billing Period is over at its payment deadline, before or after its end, and without one
    /// at its end.
    #[tokio::test]
    async fn test_history_period_is_over_at_its_deadline_or_its_end() {
        let (_w, _wallet, period, first) = paid_month(None).await;
        assert_eq!(period.since_ms, first.ends_at);
        for days in [1, 45] {
            let (_w, _wallet, period, first) = paid_month(Some(days * DAY_MS / 1_000)).await;
            assert_eq!(period.since_ms, first.starts_at + days * DAY_MS + 1);
        }
    }

    /// The note is a write over the version the period was judged with: over another one it would
    /// take back what that holds.
    #[tokio::test]
    async fn test_history_note_is_written_over_the_version_judged_alone() {
        let (_w, mut wallet, mut period, _) = paid_month(None).await;
        period.request.as_mut().unwrap().held.version.version += 1;
        assert!(!notes(&mut wallet, &period).await);
        period.request.as_mut().unwrap().held.version.version -= 1;
        assert!(notes(&mut wallet, &period).await);
    }

    /// A period that needs a range of its own isn't noted where the note is full.
    #[tokio::test]
    async fn test_history_full_note_takes_no_other_range() {
        let (_w, mut wallet, mut period, _) = paid_month(None).await;
        let record = &mut period.request.as_mut().unwrap().record;
        let recurrence = request_of(record).and_then(|(_, asked)| asked.recurrence);
        let recurrence = recurrence.unwrap();
        let others = recurrence.periods(2 * MAX_PAID_RANGES + 1).unwrap();
        for other in others.iter().skip(2).step_by(2) {
            assert!(record.paid_periods.add(&recurrence, other.start_secs()));
        }
        assert_eq!(record.paid_periods.ranges().len(), MAX_PAID_RANGES);
        assert!(!notes(&mut wallet, &period).await);
    }
}
