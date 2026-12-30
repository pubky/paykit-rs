//! First-delivery evidence and the withdrawal interval for a recipient (Paykit spec 8.4).

use super::{
    counter_unavailable, target, ListRecipient, ListReservation, ListRun, UnknownListDelivery, DAY,
    HOUR,
};
use crate::error::Result;
use crate::notices::{KeptNotice, NoticeKind};
use crate::protocol::BACKUP_NAME;
use crate::restore_held::HeldPass;
use crate::send_holds::first_delivery_end;
use crate::state::{key, StateKey, Tx};
use crate::Paykit;
use paykit_lib::bodies::PRIVATE_LIST_MAX_AGE_MS;
use paykit_lib::records::{ListPublicationRecord, UnknownMembers};
use paykit_lib::{Kind, ListVersion};
use pubky_dispatch_client::app::{ReceiveReport, RecordApplication};
use pubky_dispatch_core::ops::Condition;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Latest possible expiry of an older nonempty list. A counter observed without its
/// original signed list gives no expiry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(super) enum Payable {
    /// There is no older version, empty or not, that can have left the app, so the
    /// counterparty holds none.
    NeverSent,
    Until(u64),
    Unknown,
}

impl Payable {
    pub(super) fn union(self, other: Self) -> Self {
        match (self, other) {
            (Self::NeverSent, other) | (other, Self::NeverSent) => other,
            (Self::Until(left), Self::Until(right)) => Self::Until(left.max(right)),
            _ => Self::Unknown,
        }
    }

    /// When the last older offer ends; `None` when that isn't known.
    fn end(self) -> Option<u64> {
        match self {
            Self::NeverSent => Some(0),
            Self::Until(end) => Some(end),
            Self::Unknown => None,
        }
    }

    fn ended(self, now: u64) -> bool {
        self.end().is_some_and(|end| end <= now)
    }
}

/// What the client reported about a list's first delivery (Pubky Dispatch spec 11).
/// `Undelivered` proves the recipient never got it. `Unknown` means it may have: no
/// replacement follows without the user's confirmation (Paykit spec 8.4, 9).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FirstDelivery {
    Open,
    Undelivered,
    Unknown,
}

impl FirstDelivery {
    /// Two observations of the same signed list. A possible delivery outweighs proof of
    /// a non-delivery from another give-up, which outweighs none.
    pub(super) fn with(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unknown, _) | (_, Self::Unknown) => Self::Unknown,
            (Self::Undelivered, _) | (_, Self::Undelivered) => Self::Undelivered,
            _ => Self::Open,
        }
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Withdrawal {
    pub(super) first: u64,
    pub(super) issued: u64,
}

impl ListReservation {
    pub(super) fn payable_after(&self, accepted: Option<u64>) -> Payable {
        if self.delivery == FirstDelivery::Undelivered && accepted.is_none() {
            return self.predecessors;
        }
        if self.revision.is_none() {
            // An empty version ends every older offer once it arrived.
            let older = self.predecessors.union(Payable::Until(0));
            return accepted.map_or(older, |_| Payable::Until(0));
        }
        let expires = accepted.map_or(self.expires, |at| {
            self.expires.min(at.saturating_add(PRIVATE_LIST_MAX_AGE_MS))
        });
        self.predecessors.union(Payable::Until(expires))
    }

    /// Whether this version was signed right after `prior`, no other installation of the app
    /// having published one between them.
    fn follows(&self, prior: &Self) -> bool {
        self.generation == prior.generation && self.counter.checked_sub(1) == Some(prior.counter)
    }

    /// Whether less than half of this nonempty list's lifetime is left at the service time
    /// `now` (Paykit wire 4.13, Renewal), `accepted` when its recipient accepted it. One of
    /// unknown delivery is never renewed: another version waits for the user (Paykit spec
    /// 8.4, "Publishing"; 9).
    pub(super) fn renewal_due(&self, accepted: Option<u64>, now: u64) -> bool {
        (accepted.is_some() || self.delivery != FirstDelivery::Unknown) && self.aging(now)
    }

    /// Whether less than half of this list's lifetime is left at the service time `now`.
    pub(super) fn aging(&self, now: u64) -> bool {
        now > self.expires.saturating_sub(PRIVATE_LIST_MAX_AGE_MS / 2)
    }

    pub(super) fn withdrawal_due(&self, now: u64) -> bool {
        let Some(withdrawal) = self.withdrawal else {
            return false;
        };
        if self.delivery != FirstDelivery::Undelivered || self.predecessors.ended(now) {
            return false;
        }
        let interval = if now.saturating_sub(withdrawal.first) < DAY {
            HOUR
        } else {
            DAY
        };
        now.checked_sub(withdrawal.issued)
            .is_some_and(|elapsed| elapsed >= interval)
    }
}

impl Paykit {
    /// Whether the withdrawal `issue` is to be sent again by the last service time told.
    pub(super) fn withdrawal_due_now(&self, issue: &ListReservation) -> bool {
        self.service_time()
            .is_some_and(|now| issue.withdrawal_due(now))
    }

    /// What a version that repeats what this copy of the app offered or withdrew is built on:
    /// the record of the generation of `newest`, this copy's newest version, read now and still
    /// naming exactly it, with the condition that the batch applies only while it does. After a
    /// move the version is the first of `generation`, and goes only when no generation after
    /// `newest`'s holds one. `None` when the app reserved a newer version since: another copy
    /// of it replaced or withdrew the list, its counter doesn't tell which, and a version built
    /// here could put back what that copy ended (Paykit spec 8.4.1).
    pub(super) async fn repeated_base(
        &mut self,
        recipient: &[u8; 32],
        newest: ListVersion,
        generation: u64,
        report: Option<&ReceiveReport>,
    ) -> Result<Option<(u64, UnknownMembers, Vec<Condition>)>> {
        if generation < newest.generation() {
            return Err(counter_unavailable().into());
        }
        let target = target(&self.app_id(), recipient, newest.generation());
        let Some(RecordApplication {
            record: held,
            application,
            ..
        }) = self.app.read_record_application(&target).await?
        else {
            return Err(counter_unavailable().into());
        };
        // Its generation is `newest`'s, which its key names, and at `newest`'s counter it is
        // `newest`'s own message: the app's history holds another one there as a conflict.
        let current = self.publication_at(&held).await?;
        if current.counter > newest.counter() {
            return Ok(None);
        }
        if current.counter < newest.counter() {
            return Err(counter_unavailable().into());
        }
        let conditions = vec![Condition::RecordCurrent {
            key: held.key,
            revision: application,
            deleted: false,
        }];
        if generation == newest.generation() {
            return Ok(Some((current.counter, current.unknown, conditions)));
        }
        if self
            .newer_list_reserved(recipient, newest.generation(), generation, report)
            .await?
        {
            return Ok(None);
        }
        Ok(Some((0, UnknownMembers::default(), conditions)))
    }

    /// Take back versions of a recipient's list that are still queued. `newest` is the version
    /// signed last.
    ///
    /// Before a withdrawal, without `replaced`, all of them: only one that may have left needs
    /// an empty version after it (Paykit spec 8.4, "Withdrawing a list"). The withdrawals of a
    /// turn look through one listing of the queue, kept in `run`. Once `newest` took the place
    /// of `replaced`, that one alone, if it can't have left: it is never sent, and no deadline
    /// would end it (Dispatch spec 11). One that may have left keeps its delivery.
    ///
    /// `replaced` is looked up by its ID. Listing the queue would read more for each further
    /// recipient that gets a new list. Each version takes back the one before it, so a still
    /// older one is queued only after a lost answer to a version's batch, or a failure here. It
    /// stays queued, never sent ([`super::may_send`]), until a withdrawal takes it back.
    ///
    /// Two limits. After such a lost answer, `newest` doesn't tell that the older versions
    /// never left, so a later withdrawal may issue an empty version that wasn't needed. After a
    /// stop between the client's removal and the commit here, it may too.
    ///
    /// What the client reports of them is kept with `newest` at once, since the recipient's
    /// counter may not be readable until later. The host withdrew or replaced them, so it is
    /// told of none.
    ///
    /// A list a restore carried isn't taken back: the restore ends it, and the host is told
    /// (Paykit spec 7.2). Its first pass ends every list that isn't current, held or not, so
    /// none is taken back until that pass is done.
    pub(super) async fn take_back_lists(
        &mut self,
        newest: &mut ListReservation,
        replaced: Option<&ListReservation>,
        run: &mut ListRun,
    ) -> Result<()> {
        let queued: Vec<String> = if let Some(prior) = replaced {
            vec![prior.id.clone()]
        } else {
            if run.queued.is_none() {
                run.queued = Some(self.app.owed_messages(BACKUP_NAME).await?);
            }
            let queued = run.queued.iter().flatten().filter(|queued| {
                queued.to == newest.recipient && queued.kind == Kind::PrivatePaymentList.as_str()
            });
            queued.map(|queued| queued.msg_id.clone()).collect()
        };
        if queued.is_empty() {
            return Ok(());
        }
        let pass = self.local_get::<HeldPass>(key::HELD_MESSAGES_OWED).await?;
        if pass == Some(HeldPass::CarriedLists) {
            return Ok(());
        }
        let mut taken = BTreeSet::new();
        for id in queued {
            let took = match replaced {
                Some(_) => self.app.withdraw_unsent_message(BACKUP_NAME, &id).await?,
                None => self.app.withdraw_message(BACKUP_NAME, &id).await?,
            };
            if took {
                taken.insert(id);
            }
        }
        if taken.is_empty() {
            return Ok(());
        }
        let mut tx = Tx::default();
        let mut unsent = 0_u64;
        for duty in self.app.pending_duty_events().await? {
            let (Some((id, undelivered)), Some(event)) =
                (first_delivery_end(&duty.event), duty.event.id())
            else {
                continue;
            };
            if !taken.contains(id) {
                continue;
            }
            tx.put(&key::taken(&event), &false)?;
            unsent += u64::from(undelivered);
            if id == newest.id {
                newest.delivery = newest.delivery.with(if undelivered {
                    FirstDelivery::Undelivered
                } else {
                    FirstDelivery::Unknown
                });
            }
        }
        // Each version has a counter of its own, from 1 on in the first generation, whichever
        // copy of the app reserved it. A later generation's counter tells of none before it.
        let signed = unsent.saturating_add(u64::from(replaced.is_some()));
        if newest.generation == 1 && newest.counter == signed {
            newest.predecessors = Payable::NeverSent;
        } else if let Some(prior) = replaced.filter(|prior| newest.follows(prior)) {
            newest.predecessors = prior.predecessors;
        }
        tx.put(&key::list_reservation(&newest.recipient), newest)?;
        self.local_commit(tx).await
    }

    /// Take back `prior`, whose place `issue`, just recorded, took, if it is still queued and
    /// can't have left.
    pub(super) async fn take_back_replaced(
        &mut self,
        prior: &ListReservation,
        issue: &ListPublicationRecord,
    ) -> Result<()> {
        let at = key::list_reservation(&issue.recipient);
        let newest = self.local_get::<ListReservation>(&at).await?;
        if let Some(mut newest) = newest.filter(|newest| newest.matches(issue)) {
            self.take_back_lists(&mut newest, Some(prior), &mut ListRun::default())
                .await?;
        }
        Ok(())
    }

    pub(super) async fn retire_obsolete_withdrawal(
        &mut self,
        prior: &ListReservation,
    ) -> Result<()> {
        let at = key::list_reservation(&prior.recipient);
        if let Some(mut held) = self.local_get::<ListReservation>(&at).await? {
            if held.id == prior.id && held.hash == prior.hash && held.choice == prior.choice {
                held.withdrawal = None;
                self.local_put(&at, &held).await?;
            }
        }
        Ok(())
    }

    /// Keep the client's report of a list's first delivery with the original issue, in
    /// the commit that takes its native duty. Definite non-delivery lets the withdrawal
    /// schedule replace an empty list. An unknown outcome is kept with a notice for the
    /// host while the list is the counterparty's current one and its outcome still
    /// matters ([`ListReservation::unknown_matters`]): only the user can authorize
    /// another version ([`Paykit::send_list_again`]; Paykit spec 8.4, 9). A list whose
    /// endpoints the host changed since is replaced without the user, and one with a
    /// single-use endpoint is never sent again, so neither gets a notice. A
    /// failed resend or permanent refusal records nothing. Whether `id` is the recipient's
    /// current issue.
    pub(crate) async fn take_list_delivery(
        &self,
        tx: &mut Tx,
        id: &str,
        observed: FirstDelivery,
    ) -> Result<bool> {
        for (_, mut issue) in self
            .local_scan::<ListReservation>(key::LIST_RESERVATIONS)
            .await?
        {
            if issue.id != id {
                continue;
            }
            issue.delivery = issue.delivery.with(observed);
            tx.put(&key::list_reservation(&issue.recipient), &issue)?;
            if observed == FirstDelivery::Unknown {
                let current = self
                    .local_get::<ListRecipient>(&key::list_recipient(&issue.recipient))
                    .await?
                    .filter(|recipient| {
                        recipient.choice == issue.choice
                            && recipient.revision() == issue.revision
                            && recipient.answers.first(&issue).is_none()
                            && !issue.single_use
                    });
                let now = self.service_time().unwrap_or(0);
                let at = key::restored_delivery(&issue.recipient, &issue.id, &issue.hash);
                if current.is_some()
                    && issue.unknown_matters(now)
                    && self.kept_notice(&at).await?.is_none()
                {
                    let notice = KeptNotice::list_delivery_unknown(
                        &issue.recipient,
                        &issue.id,
                        &issue.hash,
                        now,
                    );
                    tx.put(&at, &notice)?;
                }
            }
            return Ok(true);
        }
        Ok(false)
    }

    /// Keep the unknown-delivery notice of a carried list before it is withdrawn at a
    /// restore, while its outcome still matters: the device the backup came from may have
    /// delivered it, and the recipient state a restore makes no longer names its choice
    /// (Paykit spec 7.2, 9). Kept once; [`Paykit::take_list_delivery`] then finds it. None is
    /// kept for a list with a single-use endpoint: no confirmation sends it again (Paykit
    /// spec 8.4).
    pub(crate) async fn note_carried_list(
        &mut self,
        queued: &pubky_dispatch_client::app::QueuedMessage,
    ) -> Result<()> {
        // A re-send of a list the recipient accepted is told undelivered, not unknown.
        if queued.resend {
            return Ok(());
        }
        let issue = self
            .local_get::<ListReservation>(&key::list_reservation(&queued.to))
            .await?
            .filter(|issue| issue.id == queued.msg_id && issue.hash == queued.hash);
        let Some(issue) = issue.filter(|issue| !issue.single_use) else {
            return Ok(());
        };
        let now = self.service_time().unwrap_or(0);
        let at = key::restored_delivery(&issue.recipient, &issue.id, &issue.hash);
        if issue.unknown_matters(now) && self.kept_notice(&at).await?.is_none() {
            let notice =
                KeptNotice::list_delivery_unknown(&issue.recipient, &issue.id, &issue.hash, now);
            self.local_put(&at, &notice).await?;
        }
        Ok(())
    }

    /// Drop each list notice whose list's outcome is settled: that recipient's list was
    /// superseded by a newer version, or the recipient is known to hold it, or nothing it
    /// offered or withdrew can be paid any more (Paykit spec 9, "Deliveries of unknown
    /// outcome"). None of these raises it again ([`Paykit::take_list_delivery`]), so an
    /// acknowledged notice needn't be kept for good. A backup taken before the prune can
    /// bring the notice back, unacknowledged, until the next receive prunes it again.
    pub(super) async fn prune_list_notices(&mut self) -> Result<()> {
        let now = self.service_time().unwrap_or(0);
        let mut tx = Tx::default();
        let mut settled_any = false;
        for (rest, notice) in self
            .local_scan::<KeptNotice>(key::RESTORED_DELIVERIES)
            .await?
        {
            let at = format!("{}{rest}", key::RESTORED_DELIVERIES);
            // `local_scan` read every key of the family bound to its notice already.
            let Some(StateKey::RestoredDelivery { to, msg_id, hash }) =
                StateKey::parse(at.as_bytes())
            else {
                continue;
            };
            if notice.kind != NoticeKind::ListDeliveryUnknown {
                continue;
            }
            let issue = self
                .local_get::<ListReservation>(&key::list_reservation(&to))
                .await?;
            let recipient = self
                .local_get::<ListRecipient>(&key::list_recipient(&to))
                .await?;
            let settled = match (issue, recipient) {
                (Some(issue), Some(recipient)) if issue.id == msg_id && issue.hash == hash => {
                    recipient.answers.first(&issue).is_some() || !issue.unknown_matters(now)
                }
                _ => true,
            };
            if settled {
                tx.delete(&at);
                settled_any = true;
            }
        }
        if !settled_any {
            return Ok(());
        }
        self.local_commit(tx).await
    }

    /// The recipient's current list, under its current choice, whose delivery ended
    /// unknown and whose outcome still matters, unless the recipient has accepted it
    /// since or the user already confirmed another version. A list whose endpoints the host
    /// changed since is none: the changed one goes without a confirmation. Nor is one with a
    /// single-use endpoint: no confirmation sends it again (Paykit spec 8.4).
    pub(super) async fn unknown_issue(
        &mut self,
        recipient: &mut ListRecipient,
    ) -> Result<Option<(ListReservation, UnknownListDelivery)>> {
        let at = key::list_reservation(&recipient.recipient);
        let Some(mut issue) = self.local_get::<ListReservation>(&at).await? else {
            return Ok(None);
        };
        if issue.choice != recipient.choice {
            return Ok(None);
        }
        if issue.delivery == FirstDelivery::Open
            && self.take_delivery_duty(&issue.id).await?.is_some()
        {
            let Some(taken) = self.local_get::<ListReservation>(&at).await? else {
                return Ok(None);
            };
            issue = taken;
        }
        let now = self.service_time().unwrap_or(0);
        if issue.delivery != FirstDelivery::Unknown
            || issue.confirmed
            || !issue.unknown_matters(now)
            || issue.revision != recipient.revision()
            || issue.single_use
            || self
                .observe_list_acceptance(recipient, &issue)
                .await?
                .is_some()
        {
            return Ok(None);
        }
        let withdrawal = issue.revision.is_none();
        let shown = UnknownListDelivery {
            recipient: issue.recipient,
            version: ListVersion::new(issue.generation, issue.counter)?,
            msg_id: issue.id.clone(),
            withdrawal,
            payable_until_ms: if withdrawal {
                issue.predecessors.end()
            } else {
                Some(issue.expires)
            },
        };
        Ok(Some((issue, shown)))
    }
}

impl ListReservation {
    /// Whether an unknown outcome of this list can still matter at `now`: a withdrawal
    /// while an earlier offer may be paid, a nonempty list until it expires.
    pub(super) fn unknown_matters(&self, now: u64) -> bool {
        if self.revision.is_some() {
            return self.expires > now;
        }
        !self.predecessors.ended(now)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::publish) fn issue(predecessors: Payable) -> ListReservation {
        ListReservation {
            publisher: [1; 16],
            recipient: [2; 32],
            generation: 1,
            counter: 2,
            choice: [3; 16],
            revision: None,
            single_use: false,
            id: "37463d05-59a1-4267-bdd5-f152b03476dc".into(),
            hash: [4; 32],
            expires: 5 * DAY,
            answers: Vec::new(),
            word: None,
            paid: false,
            predecessors,
            delivery: FirstDelivery::Undelivered,
            confirmed: false,
            withdrawal: Some(Withdrawal {
                first: 1,
                issued: HOUR + 1,
            }),
        }
    }

    #[test]
    fn test_withdrawal_retries_hourly_then_daily_while_an_older_offer_is_payable() {
        let mut empty = issue(Payable::Until(3 * DAY));
        for (now, due) in [
            (0, false),
            (2 * HOUR, false),
            (2 * HOUR + 1, true),
            (DAY + 1, false),
            (DAY + HOUR, false),
            (DAY + HOUR + 1, true),
            (3 * DAY - 1, true),
            (3 * DAY, false),
        ] {
            assert_eq!(empty.withdrawal_due(now), due, "clock {now}");
        }
        empty.delivery = FirstDelivery::Open;
        assert!(!empty.withdrawal_due(2 * HOUR + 1));
        empty.predecessors = Payable::Unknown;
        assert!(!empty.withdrawal_due(3 * DAY));
        empty.delivery = FirstDelivery::Undelivered;
        assert!(empty.withdrawal_due(3 * DAY));
        empty.delivery = FirstDelivery::Unknown;
        assert!(!empty.withdrawal_due(3 * DAY));
    }

    #[test]
    fn test_publication_renewal_is_due_once_less_than_half_the_lifetime_is_left() {
        let mut list = issue(Payable::Until(0));
        list.revision = Some([8; 16]);
        list.withdrawal = None;
        list.expires = 40 * DAY;
        for delivery in [FirstDelivery::Open, FirstDelivery::Undelivered] {
            list.delivery = delivery;
            assert!(!list.renewal_due(None, 25 * DAY));
            assert!(list.renewal_due(None, 25 * DAY + 1));
            assert!(list.renewal_due(None, 41 * DAY));
        }
        // An unknown delivery waits for the user, unless the recipient accepted the list.
        list.delivery = FirstDelivery::Unknown;
        assert!(!list.renewal_due(None, 25 * DAY + 1));
        assert!(list.renewal_due(Some(10 * DAY), 25 * DAY + 1));
    }

    #[test]
    fn test_withdrawal_unknown_outcome_matters_while_something_can_be_paid() {
        let mut empty = issue(Payable::Until(3 * DAY));
        assert!(empty.unknown_matters(3 * DAY - 1));
        assert!(!empty.unknown_matters(3 * DAY));
        empty.predecessors = Payable::Unknown;
        assert!(empty.unknown_matters(60 * DAY));
        let mut list = issue(Payable::Until(0));
        list.revision = Some([8; 16]);
        list.withdrawal = None;
        assert!(list.unknown_matters(5 * DAY - 1));
        assert!(!list.unknown_matters(5 * DAY));
    }

    #[test]
    fn test_withdrawal_delivery_keeps_a_possible_delivery_over_proof_of_none() {
        use FirstDelivery::{Open, Undelivered, Unknown};
        for (left, right, expected) in [
            (Open, Open, Open),
            (Open, Undelivered, Undelivered),
            (Undelivered, Unknown, Unknown),
            (Open, Unknown, Unknown),
        ] {
            assert_eq!(left.with(right), expected);
            assert_eq!(right.with(left), expected);
        }
    }

    #[test]
    fn test_publication_retains_the_longest_possible_earlier_offer() {
        let mut prior = issue(Payable::Until(7 * DAY));
        assert_eq!(prior.payable_after(None), Payable::Until(7 * DAY));
        assert_eq!(prior.payable_after(Some(DAY)), Payable::Until(0));
        prior.revision = Some([8; 16]);
        prior.withdrawal = None;
        assert_eq!(prior.payable_after(None), Payable::Until(7 * DAY));
        prior.predecessors = Payable::Until(0);
        assert_eq!(prior.payable_after(None), Payable::Until(0));
        prior.delivery = FirstDelivery::Open;
        assert_eq!(prior.payable_after(None), Payable::Until(5 * DAY));
        prior.expires = 60 * DAY;
        assert_eq!(prior.payable_after(Some(DAY)), Payable::Until(31 * DAY));
        prior.predecessors = Payable::Unknown;
        assert_eq!(prior.payable_after(Some(DAY)), Payable::Unknown);
    }

    #[test]
    fn test_withdrawal_version_follows_the_one_signed_right_before_it() {
        let version = |generation, counter| {
            let mut issue = issue(Payable::NeverSent);
            (issue.generation, issue.counter) = (generation, counter);
            issue
        };
        assert!(version(2, 4).follows(&version(2, 3)));
        for (generation, counter) in [(2, 2), (2, 4), (2, 5), (1, 3)] {
            assert!(!version(2, 4).follows(&version(generation, counter)));
        }
    }

    #[test]
    fn test_withdrawal_none_is_due_after_versions_that_never_left() {
        use Payable::{NeverSent, Unknown, Until};
        for (left, right, expected) in [
            (NeverSent, NeverSent, NeverSent),
            (NeverSent, Until(DAY), Until(DAY)),
            (NeverSent, Unknown, Unknown),
            (Until(DAY), Until(2 * DAY), Until(2 * DAY)),
            (Until(DAY), Unknown, Unknown),
        ] {
            assert_eq!(left.union(right), expected);
            assert_eq!(right.union(left), expected);
        }
        let empty = issue(NeverSent);
        let mut list = issue(NeverSent);
        list.revision = Some([8; 16]);
        list.withdrawal = None;
        for (mut only, ends) in [(empty, 0), (list, 5 * DAY)] {
            assert_eq!(only.payable_after(None), NeverSent);
            // The counterparty holds it after all, or may.
            assert_eq!(only.payable_after(Some(0)), Until(ends));
            for delivery in [FirstDelivery::Open, FirstDelivery::Unknown] {
                only.delivery = delivery;
                assert_eq!(only.payable_after(None), Until(ends));
            }
        }
        let retried = issue(NeverSent);
        assert!(!retried.withdrawal_due(DAY));
        assert!(!retried.unknown_matters(0));
    }
}
