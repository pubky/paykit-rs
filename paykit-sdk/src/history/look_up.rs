//! The work at the user's Homeserver on finished payments (Paykit spec 6.1; Dispatch spec 10.4):
//! reading the history files before the user makes or credits a payment whose record may have been
//! moved, and, while the app is idle, reading them for the lists and for late messages, and moving
//! finished records there. No automatic payment waits for it.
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
    LookUpRead, Moved, OpBatch, RecordContent, RecordTarget, ToJudge, Wanted,
};

use super::finished::Finishing;
use super::join::join;
use super::{occurrence_date, occurrence_target, request_decides, takes_from_files};
use crate::activity::ActivityTarget;
use crate::error::{PaykitError, Refusal, Result};
use crate::heap::on_heap;
use crate::pay::unless_stop;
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
    /// The generation of the Dispatch that the app followed when it began.
    generation: Option<u64>,
    stage: Stage,
    /// The keys of the records the run under way may move.
    moving: Vec<[u8; 32]>,
    /// Those it leaves, which later work needn't judge again once this went through.
    left: Vec<ToJudge>,
}

/// What the files are read for.
enum About {
    /// Nothing the user does now: what late messages are about, and what may have been credited
    /// before a provider loss.
    Idle,
    /// The user's payment of a request, or of one of its Billing Periods.
    Pay(RequestRef, Option<PeriodRef>),
    /// The credit by a payee's user of the payment in the payee's record with this key.
    Credit([u8; 32]),
}

enum Stage {
    Begin,
    /// Which records are finished: one payment of the payer's, or the note of one request's paid
    /// Billing Periods, in each step.
    Finished(Box<Finishing>),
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
    /// Whether each of these files came, and what they have of the record can be read. Without
    /// that, they show what happened to it, and never all that did.
    whole: bool,
    /// The record as each file has it, by its value there. What a file once showed stays.
    records: BTreeMap<Vec<u8>, ActivityRecord>,
}

impl Filed {
    /// Whether these are the files that were read.
    fn is_of(&self, files: &[[u8; 32]]) -> bool {
        self.files == files.iter().copied().collect()
    }

    /// Whether they hold all that `files`, where the index lists the record now, have of it.
    pub(super) fn has_all_of(&self, files: &[[u8; 32]]) -> bool {
        self.whole && self.is_of(files)
    }
}

/// One step of a [`HistoryWork`], for [`HistoryStep::run`].
pub struct HistoryStep(Step);

enum Step {
    /// The app asked its own Dispatch for a claim, or wrote a record there: other calls to the
    /// wallet may go first.
    Nothing,
    Index(Box<HistoryTask>),
    Files(LookUp),
}

/// What came of a [`HistoryStep`], for [`Paykit::finish_history_step`].
pub struct HistoryStepAnswer(Answer);

enum Answer {
    Nothing,
    Index(Box<HistoryAnswer>),
    Files(LookUpRead),
}

impl HistoryWork {
    /// The work for a time the app is idle, such as after a [`Paykit::receive`] with nothing
    /// left to read: it keeps the index on the device current, reads the files the device has
    /// nothing of, the latest first, so that the lists show the payments in them, and those that a
    /// late message or a credit needs, and moves the records of finished payments, a full file at a
    /// time. With nothing to move, no history record at the Dispatch and no provider lost, it asks
    /// the Homeserver nothing.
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

    /// What to read before a payee's user credits the payment of the payee's record at `record`
    /// ([`Paykit::confirm_payment`]; Paykit spec 6.1, "Here counts" and "Not here"). It has no step
    /// where that can't have been moved. Without it, or where it is cut off, the call that follows
    /// judges as an app that can't tell.
    pub fn before_credit(record: &[u8; 32]) -> Self {
        Self::about(About::Credit(*record))
    }

    fn about(about: About) -> Self {
        Self {
            about,
            generation: None,
            stage: Stage::Begin,
            moving: Vec::new(),
            left: Vec::new(),
        }
    }
}

impl HistoryStep {
    /// Do it at `homeserver`, without the wallet.
    pub async fn run(self, homeserver: &dyn HistoryHomeserver) -> HistoryStepAnswer {
        HistoryStepAnswer(match self.0 {
            Step::Nothing => Answer::Nothing,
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
        // The Dispatch that the app follows since a provider loss may lack what the work goes by,
        // such as the mark of a payment found finished. So all of it begins again.
        let followed = Some(self.app.own_identity().generation());
        if work.generation != followed {
            work.generation = followed;
            work.stage = Stage::Begin;
            work.moving.clear();
            work.left.clear();
        }
        let mut step = self.step_of_a_round(work).await?;
        // Only one file of each history is filled at a time, so another may be full now.
        while step.is_none() && self.any_is_gone(&std::mem::take(&mut work.moving)).await? {
            work.stage = Stage::Begin;
            step = self.step_of_a_round(work).await?;
        }
        Ok(step)
    }

    /// Whether the Dispatch holds one of the records at `keys` no more.
    async fn any_is_gone(&self, keys: &[[u8; 32]]) -> Result<bool> {
        for key in keys {
            let held = self.app.shared_record(key).await?;
            if held.is_none_or(|held| held.deleted || held.content == RecordContent::Deleted) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn step_of_a_round(&mut self, work: &mut HistoryWork) -> Result<Option<HistoryStep>> {
        if matches!(work.stage, Stage::Begin) {
            work.stage = match &work.about {
                About::Idle => Stage::Finished(Box::new(self.begin_finishing().await?)),
                about => {
                    let records = self.look_ups(about).await?;
                    match records.is_empty() {
                        true => Stage::Done,
                        false => {
                            let wanted = self.wanted(&records)?;
                            Stage::Index(Box::new(HistoryRun::index_of(&wanted)))
                        }
                    }
                }
            };
        }
        if let Stage::Finished(finishing) = &mut work.stage {
            if self.finish_next(finishing).await? {
                return Ok(Some(HistoryStep(Step::Nothing)));
            }
        }
        work.stage = match std::mem::replace(&mut work.stage, Stage::Done) {
            Stage::Finished(finishing) => {
                let (finished, left) = finishing.finished();
                work.left = left;
                work.moving = finished.iter().map(|record| record.key).collect();
                Stage::Index(Box::new(HistoryRun::moving(finished)))
            }
            stage => stage,
        };
        if let Stage::Index(run) = &mut work.stage {
            if let Some(task) = self.app.next_history_task(run).await? {
                return Ok(Some(HistoryStep(Step::Index(Box::new(task)))));
            }
            work.stage = Stage::Done;
            if matches!(work.about, About::Idle) {
                self.judged.leave(std::mem::take(&mut work.left));
                self.forget_unread().await?;
            }
            let records = self.look_ups(&work.about).await?;
            let wanted = self.wanted(&records)?;
            let mut reading = Vec::with_capacity(records.len());
            for (target, date) in records {
                let files = match self.moved(&target.record_target(), date, None).await? {
                    Moved::Listed(files) => files,
                    _ => Vec::new(),
                };
                reading.push((target, files));
            }
            work.stage = Stage::Files(reading);
            if !wanted.is_empty() {
                // Also with nothing to read, which makes no request: what the app has of the
                // record already comes with the answer.
                let files = self.app.look_up(&wanted).await?;
                return Ok(Some(HistoryStep(Step::Files(files))));
            }
        }
        // What was read is in memory by now, so a write that fails loses nothing of it.
        if let Stage::Files(read) = std::mem::replace(&mut work.stage, Stage::Done) {
            let read: Vec<_> = match work.about {
                // What an earlier write didn't place is tried again.
                About::Idle => self.filed.values().map(|f| f.target.clone()).collect(),
                _ => read.into_iter().map(|(target, _)| target).collect(),
            };
            for target in &read {
                match self.join_filed(target).await {
                    // While idle, one that fails holds up nothing else, and is tried again too.
                    Err(error) if matches!(work.about, About::Idle) => unless_stop(error)?,
                    joined => joined?,
                }
            }
            // A payment by hand needs no late message.
            if !read.is_empty() && !matches!(work.about, About::Pay(..)) {
                self.place_late().await?;
            }
        }
        Ok(None)
    }

    /// The records to look up for `about`, each with the date of its subject.
    async fn look_ups(&self, about: &About) -> Result<Vec<(ActivityTarget, u64)>> {
        match about {
            About::Idle => {
                let mut late = self.credits_before_a_loss().await?;
                late.extend(self.late_records().await?);
                Ok(late)
            }
            About::Pay(request, period) => {
                let one = self.before_paying(request, *period).await?;
                Ok(one.into_iter().collect())
            }
            About::Credit(record) => self.before_a_credit(record).await,
        }
    }

    /// These records with the dates of their subjects, as the client looks them up.
    fn wanted(&self, records: &[(ActivityTarget, u64)]) -> Result<Vec<Wanted>> {
        let one =
            |(target, date): &(ActivityTarget, u64)| self.to_look_up(target.record_target(), *date);
        records.iter().map(one).collect()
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
            (Answer::Files(read), Stage::Files(reading)) => {
                let found = self.app.finish_look_up(read).await?;
                for ((target, files), found) in reading.iter().zip(found) {
                    self.take_filed(target, files, found)?;
                }
            }
            // Nothing was asked, or it is an answer of other work.
            _ => {}
        }
        Ok(())
    }

    /// Keep what was `found` of the record at `target` in the index's `files`, for the call the user
    /// makes next. Each value that is a record of that key counts, whatever another file has there
    /// or whether it could be read (Paykit spec 6.1, "Joining"). While one may be read later, all of
    /// them are read again.
    ///
    /// They only ever show what happened to the record, never that nothing else did: what may be
    /// paid without a doubt is the index's to say ([`Paykit::moved`]).
    fn take_filed(
        &mut self,
        target: &ActivityTarget,
        files: &[[u8; 32]],
        found: Found,
    ) -> Result<()> {
        let mut whole = matches!(found, Found::Values(_));
        let (values, later) = match found {
            Found::Values(values) => (values, false),
            // The files came, and none has it.
            Found::NotListed => (Vec::new(), false),
            Found::CantTell { values, later } => (values, later),
            Found::NoHistory => return Ok(()),
        };
        let key = self.activity_key(target)?;
        let (side, label) = (target.side.side(), target.label());
        let mut read = Vec::with_capacity(values.len());
        for value in values {
            match self.bind_value(&value, side, label.as_ref(), &key) {
                Some(record) => read.push((value, record)),
                None => whole = false,
            }
        }
        let came = !later && !files.is_empty();
        if read.is_empty() && !came {
            return Ok(());
        }
        let filed = self.filed.entry(key).or_insert_with(|| Filed {
            target: target.clone(),
            files: BTreeSet::new(),
            whole: false,
            records: BTreeMap::new(),
        });
        filed.records.extend(read);
        if came {
            // A file never changes: what was read whole once stays so.
            filed.whole = whole || filed.has_all_of(files);
            filed.files = files.iter().copied().collect();
        }
        Ok(())
    }

    /// After a provider loss, read the record at `target` again before this work writes it by
    /// itself: another app's upload may conflict with it, which only a read shows, and a write
    /// would end that unseen, also one at the version held (Paykit spec 6, "Divergent records").
    /// Returns `false` where the Dispatch refuses that read: the write waits, and nothing else.
    ///
    /// # Errors
    ///
    /// A store failure, a Dispatch that doesn't answer, or a refusal that stops the whole wallet.
    pub(super) async fn reads_again_after_a_loss(
        &mut self,
        target: &ActivityTarget,
    ) -> Result<bool> {
        if !self.lost_a_provider() {
            return Ok(true);
        }
        match on_heap(|| self.read_before_write(target)).await {
            Ok(()) => Ok(true),
            Err(PaykitError::Client(error)) if error.code().is_some() => {
                unless_stop(error)?;
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    /// Write into the record at `target`, where it is at the Dispatch, what the files read of it
    /// hold and it lacks (Paykit spec 6.1, "Joining").
    async fn join_filed(&mut self, target: &ActivityTarget) -> Result<()> {
        let mut joined = self.joined(target).await?;
        if joined.is_some() && self.lost_a_provider() {
            joined = match self.reads_again_after_a_loss(target).await? {
                true => self.joined(target).await?,
                false => None,
            };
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
    pub(super) fn files_of(&self, key: &[u8; 32]) -> impl Iterator<Item = &ActivityRecord> {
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
    ) -> Result<Option<(ActivityTarget, u64)>> {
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
        Ok(Some((target, date)))
    }

    /// Whether the files that the index lists the record at `target`, dated `dated_ms`, in were read
    /// since the app was opened. A file never changes, so none is read again, whatever it gave.
    pub(super) async fn was_read(&self, target: &ActivityTarget, dated_ms: u64) -> Result<bool> {
        let Some(filed) = self.filed.get(&self.activity_key(target)?) else {
            return Ok(false);
        };
        let moved = self.moved(&target.record_target(), dated_ms, None).await?;
        Ok(matches!(moved, Moved::Listed(files) if filed.is_of(&files)))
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

    pub(super) async fn before_a_loss_and_old(&self, date_ms: u64) -> Result<bool> {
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
