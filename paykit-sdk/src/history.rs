//! What a record that isn't at the Dispatch says (Paykit spec 6.1, "Not here"): it was never
//! written, or it may have been moved to the user's Homeserver.
//!
//! One rule for every place that would take an absent record as never written:
//! [`Paykit::absent`], and [`step_absent`] in the receive step. It answers from the app's copy
//! of the shared records alone, with no request and no commit. A payer's `payer_history`
//! record, and a payee's `payee_history` record under the same label, says that records of its
//! side were moved: while there is none, an absent record is a new one, as everywhere else
//! (Paykit wire 5.11).
//!
//! The rule comes after the checks of continuous history (Paykit spec 6, "Continuous
//! history"), which the callers make first: a delete the app hasn't read yet is theirs.
//!
//! A copy the app keeps over a delete ([`SharedRecord::deleted`]) is such a record too
//! ([`over_a_delete`]).

use paykit_lib::bodies::Body;
use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::history::{billing_period_date, kept_by_deadline, old};
use paykit_lib::periods::PeriodRef;
use paykit_lib::records::{ActivityRecord, ActivitySide, StoredMessage};
use paykit_lib::scopes::{PaykitScope, ScopeName};
use paykit_lib::Label;
use pubky_dispatch_client::app::{
    History, Initiator, ReceiveContext, RecordContent, RecordTarget, SharedRecord,
};
use pubky_dispatch_core::ident::Policy;

use crate::activity::{self, ActivityTarget, Role};
use crate::error::{PaykitError, Result};
use crate::hold::RecordSide;
use crate::journal::JournalEntry;
use crate::paykit::Paykit;
use crate::receive::{
    awaits_named_details, holds_activity, kept_request_target, period_or_request, Fail,
};
use crate::records::KeptMessage;
use crate::state::key;
use crate::waiting::KeptProof;

/// What a record that isn't at the Dispatch says (Paykit spec 6.1, "Not here").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Absent {
    /// It was never written.
    New,
    /// Its subject is old and records of its side were moved, so it may have been too, with a
    /// payment in it.
    MayBeMoved,
    /// The app read its delete: there was a record, whatever its date.
    Deleted,
}

/// A proof kept for a payee's record that isn't here, which its user may credit by hand
/// ([`Paykit::credits_by_hand`]).
pub(crate) struct CreditByHand {
    /// The key of the record the credit writes.
    pub(crate) record: [u8; 32],
    pub(crate) target: ActivityTarget,
    /// What the app holds of the record, with the proof in it.
    pub(crate) activity: ActivityRecord,
    pub(crate) kept: KeptProof,
}

impl Absent {
    /// The one rule. `deleted`: the app read a delete of the record, so there was one, whatever
    /// its date. `history`: records of its side were moved, or the app can't tell. `old`: the
    /// record's subject is old ([`old`]).
    fn of(deleted: bool, history: bool, old: bool) -> Self {
        if deleted {
            Self::Deleted
        } else if history && old {
            Self::MayBeMoved
        } else {
            Self::New
        }
    }

    /// Whether the record may be at the Homeserver, so that its place isn't an empty one.
    pub(crate) fn may_be_moved(self) -> bool {
        self != Self::New
    }

    /// Whether a payment `by` of its subject goes only over the doubt that it may already be
    /// paid, where the claim holds none against it. By hand a subject whose deadline shows that
    /// its record never moved (`kept`, [`kept_by_deadline`]) is left to its claim, but never one
    /// whose delete the app read; an automatic payment is refused both.
    fn doubtful(self, by: Initiator, kept: bool) -> bool {
        match self {
            Self::New => false,
            Self::MayBeMoved => by == Initiator::Automatic || !kept,
            Self::Deleted => true,
        }
    }
}

/// The client's target of the identity's `payer_history` or `payee_history` record under the
/// policy of `label` (Paykit wire 5.11).
pub(crate) fn history_target(
    own: &[u8; 32],
    history: Collection,
    label: Option<&Label>,
) -> RecordTarget {
    RecordTarget::new(
        activity::dispatch_collection(history, label),
        &natural_key::history(own),
    )
}

/// The history of the records of `collection` under `policy`, a history record's own included
/// (Dispatch spec 10.4; Paykit wire 5.11): its record, and the folder of its files, which lies
/// in the one of the role that reads it. `None` for records that never leave the Dispatch.
pub(crate) fn history(own: &[u8; 32], collection: &str, policy: &Policy) -> Option<History> {
    let collection = Collection::from_name(collection)?;
    let label = collection.policy_label(policy)?;
    let history = match collection {
        Collection::PayerHistory | Collection::PayeeHistory => collection,
        _ => collection.history()?,
    };
    let ScopeName::Paykit(role) = PaykitScope::classify(&policy.read_scope) else {
        return None;
    };
    Some(History {
        record: history_target(own, history, label.as_ref()),
        folder: format!("{}history/", role.homeserver_folder()?),
    })
}

/// `record` as read from `held`, the app's copy of it. Over a delete, a payer's request or
/// Billing Period counts as one opened over the place of a moved record (Paykit spec 6.1, "A
/// copy over a delete"): paid only by hand (`manual_only`, Paykit wire 5.3), as is the record
/// that a later write puts back from the copy.
pub(crate) fn over_a_delete(mut record: ActivityRecord, held: &SharedRecord) -> ActivityRecord {
    if held.deleted && record.side == ActivitySide::Payer && record.unrequested.is_none() {
        record.manual_only = true;
    }
    record
}

/// Whether the app read a delete of the record it holds `held` of: with a copy it keeps, or
/// with none.
pub(crate) fn read_deleted(held: &SharedRecord) -> bool {
    held.deleted || held.content == RecordContent::Deleted
}

/// Whether the payer's record the app holds as `held`, with or without `manual_only`, was there
/// from the start ([`Paykit::record_may_be_moved`]). Not so with the mark, nor under a write at
/// the Dispatch that the app doesn't take: that may be the delete of the moved record, for which
/// the app has no date, certificate or key yet (Dispatch spec 8.2).
pub(crate) fn from_the_start(held: Option<&SharedRecord>, manual_only: bool) -> bool {
    !manual_only && held.is_some_and(|held| !held.not_taken)
}

/// The history record that speaks for the record at `target`, under the same label, with the
/// side whose listing shows it; `None` for a record that never moves.
fn history_of(own: &[u8; 32], target: &RecordTarget) -> Option<(RecordTarget, RecordSide)> {
    let collection = Collection::from_name(&target.collection.name)?;
    let label = collection.policy_label(&target.collection.policy)?;
    let history = collection.history()?;
    let side = match history {
        Collection::PayeeHistory => RecordSide::Payee,
        _ => RecordSide::Payer,
    };
    Some((history_target(own, history, label.as_ref()), side))
}

/// [`Paykit::absent`] in the receive step, which has no device clock: the highest service time
/// verified, this read's included, decides alone. A record is deleted at the Dispatch only
/// once its subject is old by that clock (Paykit wire 5.11).
pub(crate) fn step_absent(
    cx: &ReceiveContext<'_>,
    target: &RecordTarget,
    date_ms: u64,
) -> std::result::Result<Absent, Fail> {
    let deleted = cx.record(target)?.as_ref().is_some_and(read_deleted);
    let old = old(date_ms, 0, cx.highest_service_time());
    let history = match history_of(&cx.identity(), target) {
        Some((record, side)) if old => {
            cx.record(&record)?.is_some() || crate::receive::side_may_lack(cx, side)?
        }
        _ => false,
    };
    Ok(Absent::of(deleted, history, old))
}

/// Whether the record `stored` goes into at `target`, which the app doesn't hold, may have
/// been moved ([`step_absent`]); `request` is the request a message naming a Billing Period is
/// about. Not over the place of a request or period details, the entry at `seq`, that
/// [`never_moved`].
pub(crate) fn step_may_be_moved(
    cx: &ReceiveContext<'_>,
    target: &RecordTarget,
    stored: &StoredMessage,
    seq: u64,
    request: Option<&StoredMessage>,
) -> std::result::Result<bool, Fail> {
    let date = subject_date(stored, request)
        .map_err(|_| Fail::Drop("Paykit spec 6.1: a Billing Period without a date".into()))?;
    let Some(date) = date else {
        return Ok(false);
    };
    Ok(match step_absent(cx, target, date)? {
        Absent::New => false,
        Absent::MayBeMoved => !never_moved(cx.held_cursor(), stored, seq, date),
        Absent::Deleted => true,
    })
}

/// Whether the request or period details `stored`, the entry at `seq` about a subject dated
/// `date`, open a record that was never written, however late the app reads them (Paykit spec
/// 6.1, "A request that arrives"): the inbox accepted them before the subject was old, and
/// `held_cursor`, the cursor the service holds for the app, hasn't passed them. A record is
/// moved only once its subject is old, so its delete would come after them, and the service
/// keeps a delete until every current app's cursor has passed it: the write that opens the
/// record would fail on it. `None` for an entry from the app's own store, which the cursor has
/// passed.
fn never_moved(held_cursor: Option<u64>, stored: &StoredMessage, seq: u64, date: u64) -> bool {
    matches!(
        stored.body(),
        Body::PaymentRequest(_) | Body::PaymentPeriodDetails(_)
    ) && held_cursor.is_some_and(|held| held < seq)
        && stored.accepted_at().is_some_and(|at| !old(date, at, None))
}

/// The date of what the record `stored` goes into is about (Paykit spec 6.1): the signed
/// `created_at` of a request, or the date of the Billing Period `stored` names, of `request`,
/// the request it is about. `None` for a message that names no period: what it is about is
/// dated by its request, whose record is here.
fn subject_date(stored: &StoredMessage, request: Option<&StoredMessage>) -> Result<Option<u64>> {
    let period = match stored.body() {
        Body::PaymentRequest(_) => return Ok(Some(stored.message().created_at_ms)),
        Body::PaymentPeriodDetails(details) => Some(details.billing_period),
        body => body.billing_period().copied(),
    };
    match (period, request.map(StoredMessage::body)) {
        (Some(period), Some(Body::PaymentRequest(request))) => {
            Ok(Some(billing_period_date(request, &period)?))
        }
        _ => Ok(None),
    }
}

impl Paykit {
    /// What the record at `target`, which isn't at the Dispatch, says, its subject dated
    /// `date_ms` (Paykit spec 6.1, "Not here"). A history record counts whatever it holds, one
    /// the app can't read too, and so does a copy of the side's records that may lack it.
    pub(crate) async fn absent(&self, target: &RecordTarget, date_ms: u64) -> Result<Absent> {
        let key = self.app.record_key(target)?;
        let held = self.app.shared_record(&key).await?;
        let deleted = held.as_ref().is_some_and(read_deleted);
        let old = old(date_ms, self.now(), self.service_time());
        let history = match history_of(&self.identity(), target) {
            // Its delete may be the write the app doesn't take ([`from_the_start`]).
            Some(_) if old && held.is_some_and(|held| held.not_taken) => true,
            Some((record, side)) if old => {
                let key = self.app.record_key(&record)?;
                self.app.shared_record(&key).await?.is_some() || self.side_unlisted(side).await?
            }
            _ => false,
        };
        Ok(Absent::of(deleted, history, old))
    }

    /// Whether the payee's record at `target` of a Billing Period dated `date_ms`, which isn't
    /// at the Dispatch, may have been moved, so that no details of the period are sent.
    /// [`Paykit::absent`], and after a provider loss also an old period from before the end of
    /// its window: the history record that would say so may be lost with the service (Paykit
    /// spec 6.1, "Histories"). Everywhere else the loss itself leaves such a payment or credit
    /// to the user (Paykit spec 7.3; 8.1 step 4).
    pub(crate) async fn payee_period_may_be_moved(
        &self,
        target: &RecordTarget,
        date_ms: u64,
    ) -> Result<bool> {
        Ok(self.absent(target, date_ms).await?.may_be_moved()
            || old(date_ms, self.now(), self.service_time())
                && self.dated_before_a_loss(date_ms).await?)
    }

    /// Whether the payer's record of `request`, or of its Billing Period `period`, may have
    /// been moved, for a payment `by`: a payment, a rejection or a cancellation may be in it
    /// (Paykit spec 6.1, "Not here"). `from_the_start`: [`from_the_start`] of the record.
    ///
    /// Such a record was there from the start. One with the mark may have been opened over the
    /// place of a moved one, as the record of an old request sent again is, or written back by
    /// an app that couldn't tell what was moved, also with an acceptance (Paykit spec 6.1, "Here
    /// counts"). A payment by hand sets the mark too, so an occurrence one left unpaid counts as
    /// not here as well, which is the safe side. So does a copy over a delete
    /// ([`over_a_delete`]).
    pub(crate) async fn record_may_be_moved(
        &self,
        request: &StoredMessage,
        period: Option<PeriodRef>,
        from_the_start: bool,
        by: Initiator,
    ) -> Result<bool> {
        if from_the_start {
            return Ok(false);
        }
        let Body::PaymentRequest(body) = request.body() else {
            return Err(PaykitError::corrupt());
        };
        let date = occurrence_date(request, period)?;
        let named = period
            .map(|period| body.named_period(&period))
            .transpose()?;
        let target = occurrence_target(request, period);
        let absent = self.absent(&target.record_target(), date).await?;
        let deadline = match named {
            None if body.is_recurring() => body.acceptance_end(),
            named => body.attempt_deadline(named.as_ref())?,
        };
        let kept = kept_by_deadline(deadline, self.now(), self.service_time());
        Ok(absent.doubtful(by, kept))
    }

    /// [`Paykit::record_may_be_moved`] for a payment `by` of the one-time `request`, or of its
    /// Billing Period `period`: the check a payment makes before it is planned, which judges
    /// what the app holds, with no request.
    ///
    /// A recurring request decides for its Billing Periods, whatever their own records, dates
    /// and deadlines: a record of it that was moved may hold a cancellation.
    pub(crate) async fn payment_may_be_moved(
        &self,
        request: &StoredMessage,
        period: Option<PeriodRef>,
        by: Initiator,
    ) -> Result<bool> {
        for record in period.map(|_| None).into_iter().chain([period]) {
            let target = occurrence_target(request, record);
            let held = self.app.shared_record(&self.activity_key(&target)?).await?;
            let read = self.read_activity(&target, held.as_ref());
            let from_the_start =
                read.is_some_and(|read| from_the_start(held.as_ref(), read.manual_only));
            if self
                .record_may_be_moved(request, record, from_the_start, by)
                .await?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the record `held` at `target`, of the payment `entry` this app made, was moved, or
    /// may have been: over a delete, or with none held once records of its side were moved and
    /// its subject is old. The outcome of the payment then writes nothing into it (Paykit spec
    /// 6.1, "A late message or payment"). A payment without a request has no date of its own;
    /// its record was written no earlier than its entry, and no record moves before 30 days
    /// after its last write (Paykit wire 5.11).
    pub(crate) async fn payment_record_moved(
        &self,
        entry: &JournalEntry,
        target: &ActivityTarget,
        held: Option<&SharedRecord>,
    ) -> Result<bool> {
        if let Some(held) = held {
            return Ok(read_deleted(held));
        }
        let date = match &entry.request {
            None => entry.journaled_at_ms,
            Some(kept) => occurrence_date(&kept.stored(&self.identity())?, entry.period()?)?,
        };
        Ok(old(date, self.now(), self.service_time()) && self.side_moved(target).await?)
    }

    /// Whether records of the side of `target` were moved, by the history record in a copy of
    /// that side that lacks none.
    async fn side_moved(&self, target: &ActivityTarget) -> Result<bool> {
        let Some((history, side)) = history_of(&self.identity(), &target.record_target()) else {
            return Ok(false);
        };
        let history = self.app.record_key(&history)?;
        Ok(self.app.shared_record(&history).await?.is_some() && !self.side_unlisted(side).await?)
    }

    /// Whether the payment without a request at `target`, a payee's record, was credited and its
    /// record moved: it is a copy over a delete, or isn't here while records of its side were
    /// moved, and a mark this app has seen credits its settlement `id` to it (Paykit spec 6.1,
    /// "Not here"). It has no date: the mark alone decides.
    pub(crate) async fn credited_then_moved(
        &self,
        id: &[u8],
        target: &ActivityTarget,
    ) -> Result<bool> {
        let held = self.app.shared_record(&self.activity_key(target)?).await?;
        let moved = match &held {
            Some(held) if held.deleted => true,
            held if holds_activity(held.as_ref()) => false,
            _ => self.side_moved(target).await?,
        };
        Ok(moved && self.marked_as_credited(id, target).await?)
    }

    /// Whether what the app holds at `target` is a copy it keeps over a delete. An attempt by
    /// hand then writes the record back, so none exists without its mark (Paykit spec 8.3,
    /// "Manual only").
    pub(crate) async fn kept_over_a_delete(&self, target: &ActivityTarget) -> Result<bool> {
        let held = self.app.shared_record(&self.activity_key(target)?).await?;
        Ok(held.is_some_and(|held| held.deleted))
    }

    /// The kept proofs whose record may have been moved, credited already: the earliest of
    /// each record this app keeps a copy of over a delete, or of a Billing Period that isn't
    /// here. Its user may credit one by hand, once shown that ([`crate::Refusal::MaybeCredited`];
    /// Paykit spec 6.1, "A late message or payment"). A proof whose signed request the app
    /// doesn't hold, or that names period details it doesn't hold, isn't one.
    ///
    /// # Errors
    ///
    /// A store failure, or a kept message that doesn't read.
    pub(crate) async fn credits_by_hand(&self) -> Result<Vec<CreditByHand>> {
        let own = self.identity();
        let mut proofs = Vec::new();
        for (rest, kept) in self.local_scan::<KeptMessage>(key::KEPT_REPLIES).await? {
            let stored = kept.stored(&own)?;
            let request = stored.message().refs.first().copied();
            if let (Body::PaymentProof(_), Some(request)) = (stored.body(), request) {
                let kept_key = format!("{}{rest}", key::KEPT_REPLIES);
                let order = kept.order()?;
                let kept = KeptProof {
                    kept_key,
                    stored,
                    order,
                };
                proofs.push((request, kept));
            }
        }
        proofs.sort_by(|(_, a), (_, b)| (a.order, &a.kept_key).cmp(&(b.order, &b.kept_key)));
        let mut out: Vec<CreditByHand> = Vec::new();
        for (request, kept) in proofs {
            let proof = &kept.stored;
            let parent = kept_request_target(&own, proof, &request);
            let Some(signed) = self
                .held_activity(&parent)
                .await?
                .filter(|record| record.counterparty == proof.sender())
            else {
                continue;
            };
            let Some(target) = period_or_request(&own, &parent, &signed, proof, &request) else {
                continue;
            };
            let record = self.activity_key(&target)?;
            if out.iter().any(|earlier| earlier.record == record) {
                continue;
            }
            let held = self.app.shared_record(&record).await?;
            let mut activity = match self.read_activity(&target, held.as_ref()) {
                Some(copy) if held.as_ref().is_some_and(|held| held.deleted) => copy,
                Some(_) => continue,
                None => {
                    let at = target.record_target();
                    if holds_activity(held.as_ref())
                        || !self
                            .may_be_moved(&at, proof, signed.request.as_ref())
                            .await?
                    {
                        continue;
                    }
                    activity::opened(&target, proof.sender())
                }
            };
            if awaits_named_details(Some(&activity), ActivitySide::Payee, proof)
                || !activity::place(&mut activity, Role::Proof, proof.clone())
            {
                continue;
            }
            out.push(CreditByHand {
                record,
                target,
                activity,
                kept,
            });
        }
        Ok(out)
    }

    /// [`step_may_be_moved`] outside the receive step, for a message the cursor has passed.
    pub(crate) async fn may_be_moved(
        &self,
        target: &RecordTarget,
        stored: &StoredMessage,
        request: Option<&StoredMessage>,
    ) -> Result<bool> {
        Ok(match subject_date(stored, request)? {
            Some(date) => self.absent(target, date).await?.may_be_moved(),
            None => false,
        })
    }

    /// Whether `stored`, a request or period details whose later write opens the payer's record
    /// at `target`, opens it over the place of one that may have been moved: it is then paid
    /// only by hand (`manual_only`, Paykit wire 5.3), as at its first read (`receive.rs`).
    pub(crate) async fn opens_over_a_move(
        &self,
        target: &ActivityTarget,
        stored: &StoredMessage,
    ) -> Result<bool> {
        let parent = match (stored.body(), stored.message().refs.first()) {
            (Body::PaymentPeriodDetails(_), Some(request)) => {
                let parent = kept_request_target(&self.identity(), stored, request);
                self.held_activity(&parent).await?
            }
            _ => None,
        };
        let request = parent.as_ref().and_then(|record| record.request.as_ref());
        self.may_be_moved(&target.record_target(), stored, request)
            .await
    }
}

/// The date of `request`, or of its Billing Period `period` (Paykit spec 6.1).
fn occurrence_date(request: &StoredMessage, period: Option<PeriodRef>) -> Result<u64> {
    let Body::PaymentRequest(body) = request.body() else {
        return Err(PaykitError::corrupt());
    };
    Ok(match period {
        None => request.message().created_at_ms,
        Some(period) => billing_period_date(body, &period)?,
    })
}

/// The payer's record of `request`, or of its Billing Period `period`.
fn occurrence_target(request: &StoredMessage, period: Option<PeriodRef>) -> ActivityTarget {
    let (payee, hash) = (request.sender(), request.hash());
    ActivityTarget::payer(match period {
        None => natural_key::request_record(&payee, &hash),
        Some(period) => crate::periods::period_key(&payee, &hash, &period),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{object, Party, NOW};

    const OWN: [u8; 32] = [7; 32];

    #[test]
    fn test_history_absent_is_new_without_a_history_record() {
        assert_eq!(Absent::of(false, false, true), Absent::New);
        assert_eq!(Absent::of(false, false, false), Absent::New);
    }

    #[test]
    fn test_history_absent_may_be_moved_once_old() {
        assert_eq!(Absent::of(false, true, false), Absent::New);
        assert_eq!(Absent::of(false, true, true), Absent::MayBeMoved);
    }

    #[test]
    fn test_history_absent_after_a_delete_whatever_its_date() {
        for (history, old) in [(false, false), (false, true), (true, false), (true, true)] {
            assert_eq!(Absent::of(true, history, old), Absent::Deleted);
        }
    }

    #[test]
    fn test_history_absent_doubtful_by_hand_only_where_no_deadline_kept_it() {
        for (absent, kept, doubtful) in [
            (Absent::New, false, false),
            (Absent::MayBeMoved, true, false),
            (Absent::MayBeMoved, false, true),
            (Absent::Deleted, true, true),
        ] {
            assert_eq!(absent.doubtful(Initiator::User, kept), doubtful);
        }
    }

    #[test]
    fn test_history_absent_doubtful_for_every_automatic_payment_but_of_a_new_one() {
        for kept in [true, false] {
            assert!(!Absent::New.doubtful(Initiator::Automatic, kept));
            assert!(Absent::MayBeMoved.doubtful(Initiator::Automatic, kept));
            assert!(Absent::Deleted.doubtful(Initiator::Automatic, kept));
        }
    }

    #[test]
    fn test_history_request_read_first_and_accepted_in_time_was_never_moved() {
        let scopes = ["paykit_pay", "paykit_request", "paykit_contacts"];
        let [alice, bob] = ["alice", "bob"].map(|name| Party::new(name, "app", &scopes));
        let request = |accepted_at| {
            let body = object(serde_json::json!({
                "amount": { "asset": "btc", "value": "1" },
                "payment_reference": "order-1",
                "proposal_expires_at": null
            }));
            bob.message_accepted(&alice, "paykit.payment_request", body, NOW, accepted_at)
        };
        let in_time = NOW + paykit_lib::history::MOVED_AFTER_MS - 1;
        for (held_cursor, accepted_at, never) in [
            (Some(6), Some(in_time), true),
            // An install of this app may have read the entry before, and the record have moved
            // since, its delete forgotten.
            (Some(7), Some(in_time), false),
            (None, Some(in_time), false),
            (Some(6), Some(in_time + 1), false),
            (Some(6), None, false),
        ] {
            let stored = request(accepted_at);
            assert_eq!(never_moved(held_cursor, &stored, 7, NOW), never);
        }
    }

    #[tokio::test]
    async fn test_history_absent_may_be_moved_while_the_records_are_not_listed() {
        use crate::state::Tx;
        use pubky_dispatch_client::clock::Clock;

        // Until the records are listed, the app's copy may lack the history record.
        let w = crate::testkit::Dispatches::new();
        let scopes = crate::AppScopes::new().pay().build().unwrap();
        let mut wallet = w.join(&w.alice, "wallet", scopes).await;
        let request = natural_key::request_record(&[2; 32], &[3; 32]);
        let target = ActivityTarget::payer(request).record_target();
        let old = w.clock.now_ms() - paykit_lib::history::MOVED_AFTER_MS;
        assert!(!wallet.side_unlisted(RecordSide::Payer).await.unwrap());
        assert_eq!(wallet.absent(&target, old).await.unwrap(), Absent::New);
        let mut tx = Tx::default();
        tx.put(key::RECORDS_UNLISTED, &true).unwrap();
        wallet.local_commit(tx).await.unwrap();
        for (date, absent) in [(old, Absent::MayBeMoved), (old + 60_000, Absent::New)] {
            assert_eq!(wallet.absent(&target, date).await.unwrap(), absent);
        }
    }

    #[tokio::test]
    async fn test_history_proof_is_credited_by_hand_only_once_its_record_may_be_moved() {
        use crate::state::Tx;
        use paykit_lib::kinds::Kind;
        use paykit_lib::periods::{AnchoredRule, Recurrence, Unit};
        use pubky_dispatch_client::app::FeedPosition;
        use pubky_dispatch_client::clock::Clock;

        let w = crate::testkit::Dispatches::new();
        let scopes = || crate::AppScopes::new();
        let mut shop = w
            .join(&w.bob, "shop", scopes().request().build().unwrap())
            .await;
        let wallet = w
            .join(&w.alice, "wallet", scopes().pay().build().unwrap())
            .await;
        let start = w.clock.now_ms();
        let rule = AnchoredRule::new(start, 1, Unit::Month).unwrap();
        let schedule = Recurrence::new(rule, start, None).unwrap();
        let period = PeriodRef::from(schedule.periods(1).unwrap()[0]);
        // A one-time request and a monthly one, and a proof kept for each.
        for (seq, schedule) in [(1, None), (2, Some(schedule))] {
            let mut endpoints = std::collections::BTreeMap::new();
            let endpoint = paykit_lib::PaymentEndpointIdentifier::new("btc-lightning-bolt11");
            let endpoint = endpoint.unwrap();
            let payload = crate::PaymentEndpointPayload::new("lnbc1invoice").unwrap();
            endpoints.insert(endpoint.clone(), payload);
            let mut draft = crate::RequestDraft::new(
                paykit_lib::PaymentAmount {
                    value: paykit_lib::Decimal::new("1").unwrap(),
                    asset: paykit_lib::Asset::new("btc").unwrap(),
                },
                paykit_lib::PaymentReference::new("order-1").unwrap(),
                crate::RequestDestination::Endpoints(endpoints),
            );
            if let Some(schedule) = schedule {
                draft = draft.with_recurrence(schedule);
            }
            let sent = Box::pin(shop.send_request(wallet.identity(), draft)).await;
            let request = sent.unwrap().request.unwrap();
            let body = paykit_lib::bodies::PaymentProof {
                attempt_id: paykit_lib::AttemptId::from_bytes([9; 16]),
                billing_period: schedule.map(|_| period),
                payment_endpoint_identifier: endpoint,
                payment_app_id: shop.app_id(),
                list_version: None,
                amount: None,
                allowance_id: None,
                label: None,
                payment_reference: None,
                proof: object(serde_json::json!({ "preimage": "00" })),
            }
            .to_body(1)
            .unwrap();
            let refs = vec![request.request_hash];
            let signed = wallet.sign(shop.identity(), Kind::PaymentProof, refs, body);
            let plaintext = signed.unwrap().plaintext().clone();
            let opaque = paykit_lib::kinds::OPAQUE_MEMBERS;
            let message = pubky_dispatch_core::message::Message::parse(plaintext.json(), opaque);
            let proof = StoredMessage::from_received(
                wallet.identity(),
                wallet.app.cert().clone(),
                plaintext,
                message.unwrap(),
                Some(start),
            )
            .unwrap();
            let position = FeedPosition { generation: 1, seq };
            let id = &proof.message().msg_id;
            let of_request = kept_request_target(&shop.identity(), &proof, &request.request_hash);
            let record = shop.activity_key(&of_request).unwrap();
            let kept = key::kept_reply(&wallet.identity(), &record, id);
            let mut tx = Tx::default();
            tx.put(&kept, &KeptMessage::taken_at(&proof, position))
                .unwrap();
            shop.local_commit(tx).await.unwrap();
        }

        // The request's record is here, and the period's was never written.
        assert!(shop.credits_by_hand().await.unwrap().is_empty());
        w.clock
            .set_ms(period.ends_at + paykit_lib::history::MOVED_AFTER_MS);
        assert!(shop.credits_by_hand().await.unwrap().is_empty());
        // Now the period's may have been moved.
        let mut tx = Tx::default();
        tx.put(key::RECORDS_UNLISTED, &true).unwrap();
        shop.local_commit(tx).await.unwrap();
        let by_hand = shop.credits_by_hand().await.unwrap();
        assert_eq!(by_hand.len(), 1);
        let proof = by_hand[0].activity.proof.as_ref().unwrap();
        assert_eq!(proof.body().billing_period(), Some(&period));
    }

    #[test]
    fn test_history_record_of_each_side_and_label() {
        let label = Label::parse("shop1").unwrap();
        let request = natural_key::request_record(&OWN, &[1; 32]);
        for (target, history, label) in [
            (
                ActivityTarget::payer(request.clone()),
                Collection::PayerHistory,
                None,
            ),
            (
                ActivityTarget::payee(request.clone(), None),
                Collection::PayeeHistory,
                None,
            ),
            (
                ActivityTarget::payee(request, Some(&label)),
                Collection::PayeeHistory,
                Some(&label),
            ),
        ] {
            let (record, side) = history_of(&OWN, &target.record_target()).unwrap();
            assert_eq!(record, history_target(&OWN, history, label));
            let payee = history == Collection::PayeeHistory;
            assert_eq!(side == RecordSide::Payee, payee);
        }
        let list = crate::records::list_target(&[2; 32], &[3; 16]);
        let (record, _) = history_of(&OWN, &list).unwrap();
        assert_eq!(record, history_target(&OWN, Collection::PayerHistory, None));
    }

    #[test]
    fn test_history_files_lie_in_the_folder_of_the_side_and_label() {
        let label = Label::parse("shop1").unwrap();
        for (records, label, folder) in [
            (Collection::PayerActivity, None, "payer/history/"),
            (Collection::PaymentLists, None, "payer/history/"),
            (Collection::PayeeActivity, None, "payee/history/"),
            (
                Collection::PayeeActivity,
                Some(&label),
                "payee/labels/shop1/history/",
            ),
        ] {
            let policy = records.policy(label);
            let history = history(&OWN, records.name(), &policy).unwrap();
            assert_eq!(history.folder, format!("/priv/paykit/v1/{folder}"));
        }
    }

    #[test]
    fn test_history_none_for_a_record_that_never_moves() {
        assert!(history_of(&OWN, &crate::floor::floor_target(&OWN)).is_none());
        assert!(history_of(&OWN, &crate::settlement_marks::target(3)).is_none());
    }
}
