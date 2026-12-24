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

use paykit_lib::bodies::Body;
use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::history::{billing_period_date, claim_decides, old};
use paykit_lib::periods::PeriodRef;
use paykit_lib::records::StoredMessage;
use paykit_lib::Label;
use pubky_dispatch_client::app::{Initiator, ReceiveContext, RecordContent, RecordTarget};

use crate::activity::{self, ActivityTarget};
use crate::error::{PaykitError, Result};
use crate::hold::RecordSide;
use crate::paykit::Paykit;
use crate::receive::Fail;

/// What a record that isn't at the Dispatch says (Paykit spec 6.1, "Not here").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Absent {
    /// It was never written.
    New,
    /// Its subject is old and records of its side were moved, so it may have been too, with a
    /// payment in it.
    MayBeMoved,
    /// The app read its delete and holds no copy: there was a record, whatever its date.
    Deleted,
}

impl Absent {
    /// The one rule. `deleted`: the app read a delete of the record and holds no copy of it, so
    /// there was one, whatever its date. `history`: records of its side were moved, or the
    /// app can't tell. `old`: the record's subject is old ([`old`]).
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
    /// paid, where the claim holds none against it. By hand the claim decides an old subject
    /// while the service must still hold it (`claim_decides`), but never one whose delete the
    /// app read; an automatic payment is refused both.
    fn doubtful(self, by: Initiator, claim_decides: bool) -> bool {
        match self {
            Self::New => false,
            Self::MayBeMoved => by == Initiator::Automatic || !claim_decides,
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
    let deleted = cx
        .record(target)?
        .is_some_and(|held| held.content == RecordContent::Deleted);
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
/// about.
pub(crate) fn step_may_be_moved(
    cx: &ReceiveContext<'_>,
    target: &RecordTarget,
    stored: &StoredMessage,
    request: Option<&StoredMessage>,
) -> std::result::Result<bool, Fail> {
    let date = subject_date(stored, request)
        .map_err(|_| Fail::Drop("Paykit spec 6.1: a Billing Period without a date".into()))?;
    Ok(match date {
        Some(date) => step_absent(cx, target, date)?.may_be_moved(),
        None => false,
    })
}

/// The date of what the record `stored` goes into is about (Paykit spec 6.1): the signed
/// `created_at` of a request or a Private Payment List, or the date of the Billing Period
/// `stored` names, of `request`, the request it is about. `None` for a message that names no
/// period: what it is about is dated by its request, whose record is here.
fn subject_date(stored: &StoredMessage, request: Option<&StoredMessage>) -> Result<Option<u64>> {
    let period = match stored.body() {
        Body::PaymentRequest(_) | Body::PrivatePaymentList(_) => {
            return Ok(Some(stored.message().created_at_ms));
        }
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
        let deleted = self
            .app
            .shared_record(&key)
            .await?
            .is_some_and(|held| held.content == RecordContent::Deleted);
        let old = old(date_ms, self.now(), self.service_time());
        let history = match history_of(&self.identity(), target) {
            Some((record, side)) if old => {
                let key = self.app.record_key(&record)?;
                self.app.shared_record(&key).await?.is_some() || self.side_unlisted(side).await?
            }
            _ => false,
        };
        Ok(Absent::of(deleted, history, old))
    }

    /// Whether a payment `by` of the one-time `request`, or of its Billing Period `period`, is
    /// in doubt because the payer may have paid it under a record that was moved (Paykit spec
    /// 6.1, "Not here"). `from_the_start` is whether the app holds the occurrence's record
    /// without `manual_only`.
    ///
    /// Such a record was there from the start. One with the mark may have been opened over the
    /// place of a moved one: that is how an app opens the record of an old request sent again.
    /// A payment by hand sets the mark too, so an occurrence one left unpaid counts as not
    /// here as well, which is the safe side.
    pub(crate) async fn occurrence_may_be_moved(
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
        let created_at = request.message().created_at_ms;
        let (date, named) = match &period {
            None => (created_at, None),
            Some(period) => (
                billing_period_date(body, period)?,
                Some(body.named_period(period)?),
            ),
        };
        let target = occurrence_target(request, period);
        let absent = self.absent(&target.record_target(), date).await?;
        let deadline = body.attempt_deadline(named.as_ref())?;
        let claim_decides = claim_decides(created_at, deadline, self.now(), self.service_time());
        Ok(absent.doubtful(by, claim_decides))
    }

    /// [`Paykit::occurrence_may_be_moved`], the occurrence's record read first: the check a
    /// payment makes before it is planned, one call that judges what the app holds, with no
    /// request.
    pub(crate) async fn payment_may_be_moved(
        &self,
        request: &StoredMessage,
        period: Option<PeriodRef>,
        by: Initiator,
    ) -> Result<bool> {
        let here = self
            .held_activity(&occurrence_target(request, period))
            .await?;
        let from_the_start = here.is_some_and(|record| !record.manual_only);
        self.occurrence_may_be_moved(request, period, from_the_start, by)
            .await
    }

    /// Whether the payment without a request at `target`, a payee's record that isn't here, was
    /// credited and its record moved: records of its side were moved, and a mark this app has
    /// seen credits its settlement `id` to it (Paykit spec 6.1, "Not here"). It has no date:
    /// the mark alone decides.
    pub(crate) async fn credited_then_moved(
        &self,
        id: &[u8],
        target: &ActivityTarget,
    ) -> Result<bool> {
        let Some((history, side)) = history_of(&self.identity(), &target.record_target()) else {
            return Ok(false);
        };
        let history = self.app.record_key(&history)?;
        if self.app.shared_record(&history).await?.is_none() || self.side_unlisted(side).await? {
            return Ok(false);
        }
        self.marked_as_credited(id, target).await
    }

    /// [`step_may_be_moved`] outside the receive step.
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
                let parent = crate::receive::kept_request_target(&self.identity(), stored, request);
                self.held_activity(&parent).await?
            }
            _ => None,
        };
        let request = parent.as_ref().and_then(|record| record.request.as_ref());
        self.may_be_moved(&target.record_target(), stored, request)
            .await
    }
}

/// The payer's record of the one-time `request`, or of its Billing Period `period`.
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
    fn test_history_absent_doubtful_by_hand_only_where_no_claim_decides() {
        for (absent, claim_decides, doubtful) in [
            (Absent::New, false, false),
            (Absent::MayBeMoved, true, false),
            (Absent::MayBeMoved, false, true),
            (Absent::Deleted, true, true),
        ] {
            assert_eq!(absent.doubtful(Initiator::User, claim_decides), doubtful);
        }
    }

    #[test]
    fn test_history_absent_doubtful_for_every_automatic_payment_but_of_a_new_one() {
        for claim_decides in [true, false] {
            assert!(!Absent::New.doubtful(Initiator::Automatic, claim_decides));
            assert!(Absent::MayBeMoved.doubtful(Initiator::Automatic, claim_decides));
            assert!(Absent::Deleted.doubtful(Initiator::Automatic, claim_decides));
        }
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
    fn test_history_none_for_a_record_that_never_moves() {
        assert!(history_of(&OWN, &crate::floor::floor_target(&OWN)).is_none());
        assert!(history_of(&OWN, &crate::settlement_marks::target(3)).is_none());
    }
}
