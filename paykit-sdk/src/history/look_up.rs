//! Reading the history files at the user's Homeserver (Paykit spec 6.1; Dispatch spec 10.4):
//! before the user makes a payment whose record may have been moved, and their index while the
//! app is idle. No automatic payment waits for them.
//!
//! The wallet itself never asks the Homeserver about a moved record: a call judges by the index
//! on the device ([`Paykit::absent`]) and by the files read before it, and a listed file that
//! wasn't read is one the app can't tell of. The host reads them in steps, each without the
//! wallet, so no other call waits for the Homeserver.

use std::collections::BTreeMap;

use paykit_lib::history::old;
use paykit_lib::periods::PeriodRef;
use paykit_lib::records::{ActivityRecord, StoredMessage};
use pubky_dispatch_client::app::{
    Found, HistoryAnswer, HistoryHomeserver, HistoryRun, HistoryTask, Initiator, LookUp,
    LookUpRead, OpBatch, RecordTarget, Wanted,
};

use super::join::join;
use super::{occurrence_date, occurrence_target, request_decides, takes_from_files};
use crate::activity::ActivityTarget;
use crate::error::{Refusal, Result};
use crate::heap::on_heap;
use crate::paykit::Paykit;
use crate::requests::{cancelled, rejected, request_of, RequestRef};
use crate::short_list::ShortList;
use crate::state::Tx;
use crate::stored::submitted;

/// Work at the user's Homeserver on the records that were moved there (Paykit spec 6.1), one
/// step at a time. The host runs each step without the wallet, and other calls may go in
/// between:
///
/// ```ignore
/// let mut work = HistoryWork::idle();
/// while let Some(step) = wallet.next_history_step(&mut work).await? {
///     let answer = step.run(&homeserver).await;
///     wallet.finish_history_step(&mut work, answer).await?;
/// }
/// ```
///
/// Work dropped at any point loses nothing: later work goes on from what the app holds.
pub struct HistoryWork {
    about: About,
    stage: Stage,
}

/// What the files are read for.
enum About {
    /// Nothing the user does now.
    Idle,
    /// The user's payment of a request, or of one of its Billing Periods.
    Pay(RequestRef, Option<PeriodRef>),
}

enum Stage {
    Begin,
    /// The index first: which files there are to read.
    Index(Box<HistoryRun>),
    /// The files with the record of this target. What was read is written back afterwards.
    Files(ActivityTarget),
    Done,
}

/// What was read of one record in the history files, in memory only.
pub(crate) struct Filed {
    target: ActivityTarget,
    /// The record as each file has it, by its value there. What a file once showed stays.
    records: BTreeMap<Vec<u8>, ActivityRecord>,
}

/// One step of a [`HistoryWork`], for [`HistoryStep::run`].
pub struct HistoryStep(Step);

enum Step {
    Index(Box<HistoryTask>),
    Files(LookUp),
}

/// What came of a [`HistoryStep`], for [`Paykit::finish_history_step`].
pub struct HistoryStepAnswer(Answer);

enum Answer {
    Index(Box<HistoryAnswer>),
    Files(LookUpRead),
}

impl HistoryWork {
    /// The work for a time the app is idle, such as after a [`Paykit::receive`] with nothing
    /// left to read: it keeps the index on the device current.
    /// With no history record at the Dispatch, and no provider lost, it has no step.
    pub fn idle() -> Self {
        Self::about(About::Idle)
    }

    /// What to read before the user is shown the payment of `request`, or of its Billing Period
    /// `period`, and before it is made (Paykit spec 6.1, "Not here"). It has no step where its
    /// record can't have been moved. Without it, or where it is cut off, the call that follows
    /// judges as an app that can't tell.
    pub fn before(request: RequestRef, period: Option<PeriodRef>) -> Self {
        Self::about(About::Pay(request, period))
    }

    fn about(about: About) -> Self {
        Self {
            about,
            stage: Stage::Begin,
        }
    }
}

impl HistoryStep {
    /// Do it at `homeserver`, without the wallet.
    pub async fn run(self, homeserver: &dyn HistoryHomeserver) -> HistoryStepAnswer {
        HistoryStepAnswer(match self.0 {
            Step::Index(task) => Answer::Index(Box::new(task.run(homeserver).await)),
            Step::Files(files) => Answer::Files(files.read(homeserver).await),
        })
    }
}

impl Paykit {
    /// The next thing to read, or for idle work also to write, at the user's Homeserver, `None`
    /// when nothing is left.
    ///
    /// # Errors
    ///
    /// A store failure, or the refusal or failure of a write at the Dispatch. Nothing is lost by
    /// one: later work goes on.
    pub async fn next_history_step(
        &mut self,
        work: &mut HistoryWork,
    ) -> Result<Option<HistoryStep>> {
        on_heap(|| self.next_step(work)).await
    }

    async fn next_step(&mut self, work: &mut HistoryWork) -> Result<Option<HistoryStep>> {
        if matches!(work.stage, Stage::Begin) {
            work.stage = match &work.about {
                About::Idle => Stage::Index(Box::new(HistoryRun::reading())),
                About::Pay(request, period) => match self.before_paying(request, *period).await? {
                    Some((_, wanted)) => Stage::Index(Box::new(HistoryRun::index_of(&[wanted]))),
                    None => Stage::Done,
                },
            };
        }
        if let Stage::Index(run) = &mut work.stage {
            if let Some(task) = self.app.next_history_task(run).await? {
                return Ok(Some(HistoryStep(Step::Index(Box::new(task)))));
            }
            work.stage = Stage::Done;
            match &work.about {
                About::Idle => {
                    self.forget_unread().await?;
                    // What an earlier write didn't place is tried again.
                    let read: Vec<_> = self.filed.values().map(|f| f.target.clone()).collect();
                    for target in &read {
                        self.join_filed(target).await?;
                    }
                }
                About::Pay(request, period) => {
                    if let Some((target, wanted)) = self.before_paying(request, *period).await? {
                        // Also with nothing to read, which makes no request: what the app
                        // has of the record already comes with the answer.
                        let files = self.app.look_up(&[wanted]).await?;
                        work.stage = Stage::Files(target);
                        return Ok(Some(HistoryStep(Step::Files(files))));
                    }
                }
            }
        }
        // What was read is in memory by now, so a write that fails loses nothing of it.
        if let Stage::Files(target) = std::mem::replace(&mut work.stage, Stage::Done) {
            self.join_filed(&target).await?;
        }
        Ok(None)
    }

    /// Take the records the app holds no more off its list of those that open but don't read
    /// ([`ShortList::UnreadRecords`]): the copy of one that moved goes once a file accounts for
    /// it, and no observation tells of that.
    async fn forget_unread(&mut self) -> Result<()> {
        for record in self.short_list(ShortList::UnreadRecords).await? {
            if self.app.shared_record(&record).await?.is_some() {
                continue;
            }
            let mut tx = Tx::default();
            self.leave_short_list(ShortList::UnreadRecords, &record, &mut tx)
                .await?;
            self.local_commit(tx).await?;
        }
        Ok(())
    }

    /// Take what came of a step. A Homeserver that doesn't answer is no error: what it would have
    /// told stays untold until later work.
    ///
    /// # Errors
    ///
    /// As [`Paykit::next_history_step`].
    pub async fn finish_history_step(
        &mut self,
        work: &mut HistoryWork,
        answer: HistoryStepAnswer,
    ) -> Result<()> {
        on_heap(|| self.finish_step(work, answer)).await
    }

    async fn finish_step(
        &mut self,
        work: &mut HistoryWork,
        answer: HistoryStepAnswer,
    ) -> Result<()> {
        match (answer.0, &mut work.stage) {
            (Answer::Index(answer), Stage::Index(run)) => {
                self.app.finish_history_task(run, *answer).await?;
            }
            (Answer::Files(read), Stage::Files(target)) => {
                for found in self.app.finish_look_up(read).await? {
                    if let Found::Values(values) | Found::CantTell { values, .. } = found {
                        self.take_filed(target, values)?;
                    }
                }
            }
            // An answer of other work says nothing here.
            _ => {}
        }
        Ok(())
    }

    /// Keep what the files hold of the record at `target`, `values`, for the call the user makes
    /// next. Each that is a record of that key counts, whatever another file has there or whether
    /// it could be read (Paykit spec 6.1, "Joining").
    ///
    /// They only ever show what happened to the record, never that nothing else did: what may be
    /// paid without a doubt is the index's to say ([`Paykit::moved`]).
    fn take_filed(&mut self, target: &ActivityTarget, values: Vec<Vec<u8>>) -> Result<()> {
        let key = self.activity_key(target)?;
        let (side, label) = (target.side.side(), target.label());
        let mut read = Vec::with_capacity(values.len());
        for value in values {
            if let Some(record) = self.bind_value(&value, side, label.as_ref(), &key) {
                read.push((value, record));
            }
        }
        if read.is_empty() {
            return Ok(());
        }
        let filed = self.filed.entry(key).or_insert_with(|| Filed {
            target: target.clone(),
            records: BTreeMap::new(),
        });
        filed.records.extend(read);
        Ok(())
    }

    /// Write into the record at `target`, where it is at the Dispatch, what the files read of it
    /// hold and it lacks (Paykit spec 6.1, "Joining"). After a provider loss it is read again
    /// first: another app's upload may conflict with it, which only a read shows, and a write
    /// would end that unseen (Paykit spec 6, "Divergent records").
    async fn join_filed(&mut self, target: &ActivityTarget) -> Result<()> {
        let mut joined = self.joined(target).await?;
        if joined.is_some() && self.lost_a_provider() {
            on_heap(|| self.read_before_write(target)).await?;
            joined = self.joined(target).await?;
        }
        let Some(value) = joined else {
            return Ok(());
        };
        let entry = self
            .app
            .record_op(&target.record_target(), Some(&value), Vec::new())
            .await?;
        let batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME).entry(entry);
        // One that isn't placed now is tried again the next time the app is idle.
        submitted(self.submit(batch).await)?;
        Ok(())
    }

    /// The value of the record at `target` with what the files read of it hold and it lacks;
    /// `None` where it lacks nothing or the app may not write it. While its upload may hold what
    /// nobody has seen, that is until its user confirmed it (Paykit spec 6, "Divergent records").
    async fn joined(&mut self, target: &ActivityTarget) -> Result<Option<Vec<u8>>> {
        let key = self.activity_key(target)?;
        let held = self.app.shared_record(&key).await?;
        let Some(held) = held.filter(takes_from_files) else {
            return Ok(None);
        };
        let Some(mut record) = self.read_activity(target, Some(&held)) else {
            return Ok(None);
        };
        let mut took = false;
        for filed in self.files_of(&key) {
            took |= join(&mut record, filed);
        }
        // Every own write takes the record's view first (`divergent.rs`).
        if !took || Box::pin(self.pause_of(&held)).await?.adds_no_stop_waits() {
            return Ok(None);
        }
        // Messages that can't be in one record leave it as it is.
        Ok(record.to_json().ok())
    }

    /// The record at `key` as each file read has it.
    fn files_of(&self, key: &[u8; 32]) -> impl Iterator<Item = &ActivityRecord> {
        let filed = self.filed.get(key).into_iter();
        filed.flat_map(|filed| filed.records.values())
    }

    /// The payer's record to look up before the user pays `request`, or its Billing Period
    /// `period` (Paykit spec 6.1, "Not here" and "Here counts"), if it may have been moved for a
    /// payment by hand. After a provider loss also one from before the end of its window, whose
    /// copy at the new service may be an older one. The request's own record of a recurring
    /// request never moves, so none is looked up (Paykit spec 6.1, "Which records move"), nor is a
    /// Billing Period that one decides for ([`request_decides`]).
    async fn before_paying(
        &self,
        request: &RequestRef,
        period: Option<PeriodRef>,
    ) -> Result<Option<(ActivityTarget, Wanted)>> {
        let at = request.record();
        let parent_held = self.app.shared_record(&self.activity_key(&at)?).await?;
        let Some(parent) = self.read_activity(&at, parent_held.as_ref()) else {
            return Ok(None);
        };
        let Some((stored, body)) = request_of(&parent) else {
            return Ok(None);
        };
        let noted = |period: PeriodRef| parent.paid_periods.notes(period.start_secs());
        if body.is_recurring() && period.is_none_or(noted) {
            return Ok(None);
        }
        let target = occurrence_target(stored, period);
        let held = self.app.shared_record(&self.activity_key(&target)?).await?;
        let read = self.read_activity(&target, held.as_ref());
        let date = occurrence_date(stored, period)?;
        let manual_only = read.as_ref().map(|read| read.manual_only);
        let by_note =
            period.and_then(|_| request_decides(&parent, parent_held.as_ref(), held.as_ref()));
        let may_be_moved = self
            .record_may_be_moved(
                stored,
                period,
                held.as_ref(),
                manual_only,
                Initiator::User,
                by_note,
            )
            .await?;
        if !may_be_moved && (read.is_none() || !self.before_a_loss_and_old(date).await?) {
            return Ok(None);
        }
        let wanted = self.to_look_up(target.record_target(), date)?;
        Ok(Some((target, wanted)))
    }

    /// The record at `target`, dated `dated_ms`, as the client looks it up.
    pub(super) fn to_look_up(&self, target: RecordTarget, dated_ms: u64) -> Result<Wanted> {
        Ok(Wanted {
            key: self.app.record_key(&target)?,
            collection: target.collection.name,
            policy: target.collection.policy,
            dated_ms,
        })
    }

    async fn before_a_loss_and_old(&self, date_ms: u64) -> Result<bool> {
        Ok(old(date_ms, self.now(), self.service_time())
            && self.dated_before_a_loss(date_ms).await?)
    }

    /// Whether the files read hold of `request`, or of its Billing Period `period`, what refuses
    /// its payment (Paykit spec 6.1, "Not here"): the payer's own proof, a rejection or a
    /// cancellation.
    ///
    /// # Errors
    ///
    /// [`Refusal::AlreadyPaid`], [`Refusal::Rejected`] or [`Refusal::Cancelled`].
    pub(crate) fn refuse_by_files(
        &self,
        request: &StoredMessage,
        period: Option<PeriodRef>,
    ) -> Result<()> {
        let key = self.activity_key(&occurrence_target(request, period))?;
        if self.files_of(&key).any(ActivityRecord::shows_paid) {
            return Err(Refusal::AlreadyPaid.into());
        }
        if self.files_of(&key).any(rejected) {
            return Err(Refusal::Rejected.into());
        }
        if self.files_of(&key).any(cancelled) {
            return Err(Refusal::Cancelled.into());
        }
        Ok(())
    }
}
