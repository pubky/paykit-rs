//! Reading the history files at the user's Homeserver (Paykit spec 6.1; Dispatch spec 10.4):
//! before the user acts on a payment whose record may have been moved, and while the app is
//! idle.
//!
//! The wallet itself never asks the Homeserver about a moved record: a call judges by the index
//! on the device ([`Paykit::absent`]) and by the files read before it, and a listed file that
//! wasn't read is one the app can't tell of. The host reads them in steps, each without the
//! wallet, so no other call waits for the Homeserver.

use paykit_lib::history::old;
use paykit_lib::periods::PeriodRef;
use paykit_lib::records::{ActivityRecord, StoredMessage};
use pubky_dispatch_client::app::{
    Found, HistoryAnswer, HistoryHomeserver, HistoryRun, HistoryTask, Initiator, LookUp,
    LookUpRead, Moved, OpBatch, RecordTarget, Wanted,
};

use super::{is_over_a_delete, occurrence_date, occurrence_target};
use crate::activity::{self, ActivityTarget, Role};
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
    /// The files with the records of these targets.
    Files(Vec<ActivityTarget>),
    Done,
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
        let Stage::Index(run) = &mut work.stage else {
            work.stage = Stage::Done;
            return Ok(None);
        };
        if let Some(task) = self.app.next_history_task(run).await? {
            return Ok(Some(HistoryStep(Step::Index(Box::new(task)))));
        }
        work.stage = Stage::Done;
        let wanted = match &work.about {
            About::Idle => self.subscriptions_before_a_loss().await?,
            About::Act(request, period) => self.before_acting(request, *period).await?,
        };
        let (targets, wanted): (Vec<_>, Vec<_>) = wanted.into_iter().unzip();
        let files = self.app.look_up(&wanted).await?;
        if files.is_local() {
            return Ok(None);
        }
        work.stage = Stage::Files(targets);
        Ok(Some(HistoryStep(Step::Files(files))))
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
            (Answer::Files(read), Stage::Files(targets)) => {
                let targets = std::mem::take(targets);
                work.stage = Stage::Done;
                let found = self.app.finish_look_up(read).await?;
                for (target, found) in targets.into_iter().zip(found) {
                    if let Found::Values(values) = found {
                        self.take_filed(&target, &values).await?;
                    }
                }
            }
            // An answer of other work says nothing here.
            _ => {}
        }
        Ok(())
    }

    /// Keep what the files hold of the record at `target`, for the call the user makes next, and
    /// write what the record at the Dispatch lacks of it. A value this app can't take as a
    /// record of that key leaves it one the app can't tell of.
    async fn take_filed(&mut self, target: &ActivityTarget, values: &[Vec<u8>]) -> Result<()> {
        let key = self.activity_key(target)?;
        let (side, label) = (target.side.side(), target.label());
        let filed: Option<Vec<ActivityRecord>> = values
            .iter()
            .map(|value| self.bind_value(value, side, label.as_ref(), &key))
            .collect();
        let Some(filed) = filed else {
            return Ok(());
        };
        self.filed.insert(key, filed);
        self.join_filed(target).await
    }

    /// Write into the record at `target`, where it is at the Dispatch, the messages and the
    /// `manual_only` that the files read of it hold and it lacks (Paykit spec 6.1, "Joining").
    async fn join_filed(&mut self, target: &ActivityTarget) -> Result<()> {
        let key = self.activity_key(target)?;
        let held = self.app.shared_record(&key).await?;
        if held.as_ref().is_none_or(is_over_a_delete) {
            return Ok(());
        }
        let Some(record) = self.read_activity(target, held.as_ref()) else {
            return Ok(());
        };
        let mut joined = record.clone();
        for filed in self.filed.get(&key).into_iter().flatten() {
            join(&mut joined, filed);
        }
        let value = joined.to_json()?;
        if value == record.to_json()? {
            return Ok(());
        }
        if let Some(held) = self.activity_write_base(&key).await? {
            // Every own write takes the record's view first (`divergent.rs`).
            Box::pin(self.pause_of(&held)).await?;
        }
        let entry = self
            .app
            .record_op(&target.record_target(), Some(&value), Vec::new())
            .await?;
        let batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME).entry(entry);
        submitted(self.submit(batch).await)?;
        Ok(())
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
            if self.before_a_loss_and_old(date).await?
                && !self.filed.contains_key(&self.activity_key(&target)?)
            {
                wanted.push(self.wanted(target, date)?);
            }
        }
        Ok(wanted)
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
        let filed = |key| self.filed.get(key).into_iter().flatten();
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
            return Ok(filed
                .iter()
                .any(|filed| stopped(filed) || filed.manual_only));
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

/// Take into `record` what `filed`, the same record in a history file, holds and it lacks
/// (Paykit spec 6.1, "Joining"): each message whose role is empty here, and `manual_only`. Of
/// two different messages of one role `record` keeps its own.
fn join(record: &mut ActivityRecord, filed: &ActivityRecord) {
    for (_, message) in filed.stored() {
        if let Some(role) = Role::of(message.body()) {
            activity::place(record, role, message.clone());
        }
    }
    record.manual_only |= filed.manual_only;
}
