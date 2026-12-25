//! Reading the history files at the user's Homeserver (Paykit spec 6.1; Dispatch spec 10.4):
//! before the user acts on a payment whose record may have been moved, and while the app is
//! idle.
//!
//! The wallet itself never asks the Homeserver about a moved record: a call judges by the index
//! on the device ([`Paykit::absent`]) and by the files read before it, and a listed file that
//! wasn't read is one the app can't tell of. The host reads them in steps, each without the
//! wallet, so no other call waits for the Homeserver.

use std::collections::{BTreeMap, BTreeSet};

use paykit_lib::history::old;
use paykit_lib::periods::PeriodRef;
use paykit_lib::records::{ActivityRecord, StoredMessage};
use pubky_dispatch_client::app::{
    Found, HistoryAnswer, HistoryHomeserver, HistoryRun, HistoryTask, Initiator, LookUp,
    LookUpRead, Moved, OpBatch, RecordTarget, Wanted,
};

use super::join::{join, join_stops};
use super::{occurrence_date, occurrence_target, takes_from_files};
use crate::activity::ActivityTarget;
use crate::error::{Refusal, Result};
use crate::heap::on_heap;
use crate::paykit::Paykit;
use crate::requests::{cancelled, rejected, request_of, RequestRef};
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
    /// Everything the app has to do there.
    Idle,
    /// What the user is about to do with a request, or with one of its Billing Periods.
    Act(RequestRef, Option<PeriodRef>),
}

enum Stage {
    Begin,
    /// The index first: which files there are to read.
    Index(Box<HistoryRun>),
    /// The files with the records of these targets, each with those that the index lists it in.
    /// What was read is written back afterwards.
    Files(Vec<(ActivityTarget, Vec<[u8; 32]>)>),
    Done,
}

/// What was read of one record in the history files, in memory only.
pub(crate) struct Filed {
    target: ActivityTarget,
    /// The files that the index listed it in when they were last read.
    files: BTreeSet<[u8; 32]>,
    /// The record as each file has it, by its value there. What a file once showed stays.
    records: BTreeMap<Vec<u8>, ActivityRecord>,
    /// Whether nobody can tell what one of `files` held: it isn't there, or has something else at
    /// the record's key. That takes nothing from what the others hold.
    untold: bool,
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
    /// left to read: it keeps the index on the device current and reads the files the app needs.
    /// With no history record at the Dispatch, and no provider lost, it has no step.
    pub fn idle() -> Self {
        Self::about(About::Idle)
    }

    /// What to read before the user is shown the payment or the acceptance of `request`, or the
    /// payment of its Billing Period `period`, and before each is made (Paykit spec 6.1, "Not
    /// here"). It has no step where nothing about it may have been moved. Without it, or where
    /// it is cut off, the call that follows judges as an app that can't tell.
    pub fn before(request: RequestRef, period: Option<PeriodRef>) -> Self {
        Self::about(About::Act(request, period))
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
                About::Act(request, period) => {
                    let wanted = self.before_acting(request, *period).await?;
                    if wanted.is_empty() {
                        Stage::Done
                    } else {
                        let wanted: Vec<_> = wanted.into_iter().map(|(_, wanted)| wanted).collect();
                        Stage::Index(Box::new(HistoryRun::index_of(&wanted)))
                    }
                }
            };
        }
        if let Stage::Index(run) = &mut work.stage {
            if let Some(task) = self.app.next_history_task(run).await? {
                return Ok(Some(HistoryStep(Step::Index(Box::new(task)))));
            }
            work.stage = Stage::Done;
            let wanted = match &work.about {
                About::Idle => self.subscriptions_before_a_loss().await?,
                About::Act(request, period) => self.before_acting(request, *period).await?,
            };
            let mut reading = Vec::with_capacity(wanted.len());
            for (target, wanted) in &wanted {
                let record = target.record_target();
                let files = match self.moved(&record, wanted.dated_ms).await? {
                    Moved::Listed(files) => files,
                    _ => Vec::new(),
                };
                reading.push((target.clone(), files));
            }
            let wanted: Vec<_> = wanted.into_iter().map(|(_, wanted)| wanted).collect();
            let files = self.app.look_up(&wanted).await?;
            work.stage = Stage::Files(reading);
            if !files.is_local() {
                return Ok(Some(HistoryStep(Step::Files(files))));
            }
        }
        // Everything read is in memory by now, so a write that fails loses nothing of it.
        if let Stage::Files(read) = std::mem::replace(&mut work.stage, Stage::Done) {
            let read: Vec<_> = match work.about {
                // What an earlier write didn't place is tried again.
                About::Idle => self.filed.values().map(|f| f.target.clone()).collect(),
                About::Act(..) => read.into_iter().map(|(target, _)| target).collect(),
            };
            for target in &read {
                self.join_filed(target).await?;
            }
        }
        Ok(None)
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
            (Answer::Files(read), Stage::Files(reading)) => {
                let found = self.app.finish_look_up(read).await?;
                for ((target, files), found) in reading.iter().zip(found) {
                    match found {
                        Found::Values(values) => self.take_filed(target, files, values, false)?,
                        Found::NotListed => self.take_filed(target, files, Vec::new(), false)?,
                        // Reading these files again would say no more.
                        Found::CantTell { later: false } => {
                            self.take_filed(target, files, Vec::new(), true)?;
                        }
                        Found::NoHistory | Found::CantTell { later: true } => {}
                    }
                }
            }
            // An answer of other work says nothing here.
            _ => {}
        }
        Ok(())
    }

    /// Keep what the index's `files` hold of the record at `target`, `values`, for the call the user
    /// makes next. Each that is a record of that key counts, whatever another file has there
    /// (Paykit spec 6.1, "Joining"). Any other leaves the app unable to tell, as `untold` says of
    /// a file that isn't there.
    fn take_filed(
        &mut self,
        target: &ActivityTarget,
        files: &[[u8; 32]],
        values: Vec<Vec<u8>>,
        mut untold: bool,
    ) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let key = self.activity_key(target)?;
        let (side, label) = (target.side.side(), target.label());
        let mut read = Vec::with_capacity(values.len());
        for value in values {
            match self.bind_value(&value, side, label.as_ref(), &key) {
                Some(record) => read.push((value, record)),
                None => untold = true,
            }
        }
        let filed = self.filed.entry(key).or_insert_with(|| Filed {
            target: target.clone(),
            files: BTreeSet::new(),
            records: BTreeMap::new(),
            untold,
        });
        filed.files = files.iter().copied().collect();
        filed.records.extend(read);
        filed.untold = untold;
        Ok(())
    }

    /// Write into the record at `target`, where it is at the Dispatch, what the files read of it
    /// hold and it lacks (Paykit spec 6.1, "Joining"). While its upload may hold what nobody has
    /// seen, only a stop is written, and the rest once its user confirmed it (Paykit spec 6,
    /// "Divergent records").
    async fn join_filed(&mut self, target: &ActivityTarget) -> Result<()> {
        let key = self.activity_key(target)?;
        let held = self.app.shared_record(&key).await?;
        let Some(held) = held.filter(takes_from_files) else {
            return Ok(());
        };
        let Some(record) = self.read_activity(target, Some(&held)) else {
            return Ok(());
        };
        let Some(mut joined) = self.with_files(&key, &record, join) else {
            return Ok(());
        };
        // Every own write takes the record's view first (`divergent.rs`).
        if Box::pin(self.pause_of(&held)).await?.adds_no_stop_waits() {
            let Some(stopped) = self.with_files(&key, &record, join_stops) else {
                return Ok(());
            };
            joined = stopped;
        }
        // Messages that can't be in one record leave it as it is.
        let Ok(value) = joined.to_json() else {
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

    /// `record`, the one at `key`, with what `join` takes into it from the files read. `None` where
    /// it takes nothing.
    fn with_files(
        &self,
        key: &[u8; 32],
        record: &ActivityRecord,
        join: fn(&mut ActivityRecord, &ActivityRecord) -> bool,
    ) -> Option<ActivityRecord> {
        let mut joined = record.clone();
        let mut took = false;
        for filed in self
            .filed
            .get(key)
            .into_iter()
            .flat_map(|f| f.records.values())
        {
            took |= join(&mut joined, filed);
        }
        took.then_some(joined)
    }

    /// The payer's records to look up before the user pays or accepts `request`, or pays its
    /// Billing Period `period` (Paykit spec 6.1, "Not here" and "Here counts"): each that may
    /// have been moved for a payment by hand, and, after a provider loss, each from before the
    /// end of its window, whose copy at the new service may be an older one. The request's own
    /// first: a recurring request decides for its periods.
    async fn before_acting(
        &self,
        request: &RequestRef,
        period: Option<PeriodRef>,
    ) -> Result<Vec<(ActivityTarget, Wanted)>> {
        let mut wanted = Vec::new();
        let Some(parent) = self.held_activity(&request.record()).await? else {
            return Ok(wanted);
        };
        let Some((stored, _)) = request_of(&parent) else {
            return Ok(wanted);
        };
        for record in period.map(|_| None).into_iter().chain([period]) {
            let target = occurrence_target(stored, record);
            let held = self.app.shared_record(&self.activity_key(&target)?).await?;
            let read = self.read_activity(&target, held.as_ref());
            if read.as_ref().is_some_and(ActivityRecord::shows_paid) {
                continue;
            }
            let date = occurrence_date(stored, record)?;
            let manual_only = read.as_ref().map(|read| read.manual_only);
            let may_be_moved = self
                .record_may_be_moved(stored, record, held.as_ref(), manual_only, Initiator::User)
                .await?;
            if may_be_moved || read.is_some() && self.before_a_loss_and_old(date).await? {
                wanted.push(self.wanted(target, date)?);
            }
        }
        Ok(wanted)
    }

    /// The payer's request records of the subscriptions from before a provider loss that are at
    /// the Dispatch and in a file nobody read since the app was opened: their later Billing
    /// Periods wait for it ([`Paykit::subscription_untold`]).
    async fn subscriptions_before_a_loss(&self) -> Result<Vec<(ActivityTarget, Wanted)>> {
        let mut wanted = Vec::new();
        if !self.dated_before_a_loss(0).await? {
            return Ok(wanted);
        }
        for record in self.payer_records().await? {
            let Some((stored, body)) = request_of(&record) else {
                continue;
            };
            if !body.is_recurring() || record.response.is_none() || stopped(&record) {
                continue;
            }
            let date = occurrence_date(stored, None)?;
            let target = occurrence_target(stored, None);
            if self.before_a_loss_and_old(date).await? && !self.was_read(&target, date).await? {
                wanted.push(self.wanted(target, date)?);
            }
        }
        Ok(wanted)
    }

    /// Whether the files that the index lists the record at `target`, dated `dated_ms`, in were read
    /// since the app was opened. A file never changes, so none is read again, whatever it gave.
    async fn was_read(&self, target: &ActivityTarget, dated_ms: u64) -> Result<bool> {
        let Some(filed) = self.filed.get(&self.activity_key(target)?) else {
            return Ok(false);
        };
        let moved = self.moved(&target.record_target(), dated_ms).await?;
        let Moved::Listed(files) = moved else {
            return Ok(false);
        };
        Ok(filed.files == files.into_iter().collect())
    }

    fn wanted(&self, target: ActivityTarget, dated_ms: u64) -> Result<(ActivityTarget, Wanted)> {
        let wanted = self.to_look_up(target.record_target(), dated_ms)?;
        Ok((target, wanted))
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
    /// its payment and its acceptance (Paykit spec 6.1, "Not here"): the payer's own proof, a
    /// rejection or a cancellation.
    ///
    /// # Errors
    ///
    /// [`Refusal::AlreadyPaid`], [`Refusal::Rejected`] or [`Refusal::Cancelled`].
    pub(crate) fn refuse_by_files(
        &self,
        request: &StoredMessage,
        period: Option<PeriodRef>,
    ) -> Result<()> {
        let parent = self.activity_key(&occurrence_target(request, None))?;
        let own = self.activity_key(&occurrence_target(request, period))?;
        let filed = |key| {
            self.filed
                .get(key)
                .into_iter()
                .flat_map(|f| f.records.values())
        };
        if filed(&own).any(ActivityRecord::shows_paid) {
            return Err(Refusal::AlreadyPaid.into());
        }
        if filed(&parent).any(rejected) {
            return Err(Refusal::Rejected.into());
        }
        if filed(&parent).any(cancelled) {
            return Err(Refusal::Cancelled.into());
        }
        Ok(())
    }

    /// Whether the later Billing Periods of the subscription `request`, which its user confirmed
    /// after a provider loss, wait: its record at the new service may lack a stop that was moved,
    /// and the app hasn't looked it up yet (Paykit spec 6.1, "Automatic payments"). Where nobody
    /// can tell, without the folder or with that part of the index lost, the confirmation alone
    /// decides.
    pub(crate) async fn subscription_untold(&self, request: &StoredMessage) -> Result<bool> {
        let date = occurrence_date(request, None)?;
        let target = occurrence_target(request, None);
        if let Some(filed) = self.filed.get(&self.activity_key(&target)?) {
            // The record here has these from then on, unless they couldn't be written.
            if filed.records.values().any(|f| stopped(f) || f.manual_only) {
                return Ok(true);
            }
            if !filed.untold {
                return Ok(false);
            }
        }
        Ok(match self.moved(&target.record_target(), date).await? {
            Moved::NoHistory | Moved::NotListed => false,
            // Only the record of a stopped or ended one moves.
            Moved::Listed(_) => true,
            Moved::CantTell { later } => later,
        })
    }
}

/// Whether `record` shows its request rejected or cancelled.
fn stopped(record: &ActivityRecord) -> bool {
    rejected(record) || cancelled(record)
}
