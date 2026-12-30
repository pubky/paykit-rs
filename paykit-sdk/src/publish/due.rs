//! Which counterparties' Private Payment Lists a receive has work for (Paykit spec 8.4), told
//! from one read of what the store holds of all of them.

use std::collections::{BTreeMap, BTreeSet};

use super::{FirstDelivery, ListRecipient, ListReservation};
use crate::error::Result;
use crate::state::key;
use crate::Paykit;

/// Why a receive looks at a counterparty's list ([`Paykit::publish_recipient`]). Every case in
/// which that would write, sign, queue, renew or fail has a reason here: a list with none is
/// signed as chosen, known to have arrived, asked for by nobody and not due for renewal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListDue {
    /// A batch that publishes a version of it is unresolved (Paykit spec 8.4.1).
    Unresolved,
    /// No version is signed for the choice held: a first list, or a withdrawal owed since a
    /// restore.
    NotSigned,
    /// What is held of the version signed last doesn't read, which the visit reports.
    Unreadable,
    /// The host chose other endpoints, chose the counterparty again or withdrew since.
    Changed,
    /// The withdrawal signed is still marked as owed.
    WithdrawalMarked,
    /// The user confirmed another version after a delivery of unknown outcome (Paykit
    /// spec 9).
    Confirmed,
    /// The version signed last isn't known to have arrived, and its delivery ended (a
    /// withdrawal is then signed again) or something else is due for it as well.
    NotArrived,
    /// The version signed last was still on its way when the app last looked, and nothing else
    /// is due: a receive only notes that it arrived, with the time it did
    /// ([`Paykit::note_arrivals`]).
    OnItsWay,
    /// A list request or a used endpoint isn't answered yet, or the list is owed again.
    Asked,
    /// Less than half of its lifetime is left (Paykit wire 4.13, Renewal).
    Renewal,
}

/// What the store holds of every counterparty's list besides its choice, each family read
/// once. A counterparty is named by the rest of its key, the same in all of them.
struct SignedLists {
    /// The version signed last for each, `None` for one that doesn't read.
    signed: BTreeMap<String, Option<ListReservation>>,
    /// Those with an unresolved publication batch, whether or not its entry reads.
    unresolved: BTreeSet<String>,
}

impl SignedLists {
    /// Why the list of `recipient`, whose choice is kept under `at`, is due at the service
    /// time `now`; `None` when a receive has nothing to do for it.
    fn due(&self, at: &str, recipient: &ListRecipient, now: Option<u64>) -> Option<ListDue> {
        if self.unresolved.contains(at) {
            return Some(ListDue::Unresolved);
        }
        let issue = match self.signed.get(at) {
            None => return Some(ListDue::NotSigned),
            Some(None) => return Some(ListDue::Unreadable),
            Some(Some(issue)) => issue,
        };
        if !issue.signs(recipient) {
            return Some(ListDue::Changed);
        }
        if recipient.withdraw {
            return Some(ListDue::WithdrawalMarked);
        }
        if issue.confirmed {
            return Some(ListDue::Confirmed);
        }
        let arrived = recipient.answers.first(issue);
        // An empty list is asked for and renewed no more.
        let kept = issue.revision.is_some();
        let asked = kept && (recipient.answers.has_requests() || recipient.answers.owes_repeat());
        // A set with a single-use endpoint is signed once (Paykit spec 8.4, "Reusable and
        // single-use endpoints").
        let renewal = kept
            && !recipient.single_use()
            && now.is_some_and(|now| issue.renewal_due(arrived, now));
        if arrived.is_none() {
            let on_its_way = issue.delivery == FirstDelivery::Open && !asked && !renewal;
            return Some(if on_its_way {
                ListDue::OnItsWay
            } else {
                ListDue::NotArrived
            });
        }
        if asked {
            return Some(ListDue::Asked);
        }
        renewal.then_some(ListDue::Renewal)
    }
}

/// The lists a receive has work for, as one read of the store showed them.
#[derive(Default)]
pub(super) struct DueLists {
    /// Those to visit ([`Paykit::publish_recipient`]).
    pub(super) visits: Vec<ListRecipient>,
    /// Those only on their way, each with the version signed last ([`Paykit::note_arrivals`]).
    pub(super) on_their_way: Vec<(ListRecipient, ListReservation)>,
}

impl Paykit {
    /// The counterparties whose list is due ([`ListDue`]), from one scan of each list family,
    /// whatever their number. A visit reads its own counterparty's list again, and changes
    /// another's only by settling a kept batch, which made that one due already.
    ///
    /// Those with a list that is only on its way are left to the read that gets to the feed's
    /// end, when this one `reads_on`: noting an arrival can wait, and after a call for many
    /// contacts all of them may be on their way at each of many reads cut short.
    pub(super) async fn due_lists(&self, reads_on: bool) -> Result<DueLists> {
        let recipients = self
            .local_scan::<ListRecipient>(key::LIST_RECIPIENTS)
            .await?;
        if recipients.is_empty() {
            return Ok(DueLists::default());
        }
        let signed = self
            .local_scan_or_damaged::<ListReservation>(key::LIST_RESERVATIONS)
            .await?;
        let mut lists = SignedLists {
            signed: signed.into_iter().collect(),
            unresolved: self.publication_recipients().await?,
        };
        let now = self.service_time();
        let mut due = DueLists::default();
        for (at, recipient) in recipients {
            match lists.due(&at, &recipient, now) {
                None => {}
                Some(ListDue::OnItsWay) if reads_on => {}
                // A visit judges the proofs kept from its counterparty as well.
                Some(ListDue::OnItsWay) if !recipient.answers.has_proofs() => {
                    let signed = lists.signed.remove(&at).flatten();
                    due.on_their_way
                        .extend(signed.map(|issue| (recipient, issue)));
                }
                Some(_) => due.visits.push(recipient),
            }
        }
        Ok(due)
    }
}

#[cfg(test)]
mod tests {
    use super::super::answers::tests::{ask, begin_repeat};
    use super::super::withdrawal::{tests::issue, Payable};
    use super::super::{ChosenEndpoint, ChosenEndpoints, DAY};
    use super::*;

    /// When the settled list arrived.
    const ARRIVED: u64 = DAY;
    /// When the settled list expires.
    const EXPIRES: u64 = 31 * DAY;

    /// What the store holds of one counterparty's list, and the service time.
    struct Held {
        recipient: ListRecipient,
        signed: Option<Option<ListReservation>>,
        unresolved: bool,
        now: Option<u64>,
    }

    fn endpoints(payload: &str, single_use: bool) -> ChosenEndpoints {
        let endpoint = ChosenEndpoint {
            payload: payload.to_owned(),
            single_use,
        };
        [("btc-lightning-bolt12".to_owned(), endpoint)]
            .into_iter()
            .collect()
    }

    /// A list of `endpoints`, a withdrawal when there are none, signed as chosen and known to
    /// have arrived, with nothing asked and more than half of its lifetime left.
    fn settled(endpoints: ChosenEndpoints) -> Held {
        let mut signed = issue(Payable::Until(0));
        let mut recipient = ListRecipient::new(signed.recipient, endpoints).unwrap();
        recipient.withdraw = false;
        signed.choice = recipient.choice;
        signed.revision = recipient.revision();
        signed.single_use = recipient.single_use();
        signed.withdrawal = signed.withdrawal.filter(|_| signed.revision.is_none());
        signed.delivery = FirstDelivery::Open;
        signed.expires = EXPIRES;
        assert!(recipient.answers.observe(&signed, ARRIVED, true).unwrap());
        Held {
            recipient,
            signed: Some(Some(signed)),
            unresolved: false,
            now: Some(2 * DAY),
        }
    }

    impl Held {
        fn issue(&mut self) -> &mut ListReservation {
            self.signed.as_mut().unwrap().as_mut().unwrap()
        }

        fn due(self) -> Option<ListDue> {
            let at = "counterparty";
            let lists = SignedLists {
                signed: self
                    .signed
                    .into_iter()
                    .map(|signed| (at.to_owned(), signed))
                    .collect(),
                unresolved: self.unresolved.then(|| at.to_owned()).into_iter().collect(),
            };
            lists.due(at, &self.recipient, self.now)
        }
    }

    /// Why a settled reusable list is due once `change` was made to it.
    fn due_after(change: impl FnOnce(&mut Held)) -> Option<ListDue> {
        let mut held = settled(endpoints("lno1offer", false));
        change(&mut held);
        held.due()
    }

    #[test]
    fn test_list_due_nothing_once_it_arrived() {
        for held in [
            settled(endpoints("lno1offer", false)),
            settled(endpoints("lno1offer", true)),
            settled(ChosenEndpoints::new()),
        ] {
            assert_eq!(held.due(), None);
        }
        // Its time isn't known, so nothing says that it ages.
        assert_eq!(due_after(|held| held.now = None), None);
    }

    #[test]
    fn test_list_due_while_a_batch_is_unresolved() {
        assert_eq!(
            due_after(|held| held.unresolved = true),
            Some(ListDue::Unresolved)
        );
    }

    #[test]
    fn test_list_due_with_no_version_signed() {
        assert_eq!(
            due_after(|held| held.signed = None),
            Some(ListDue::NotSigned)
        );
    }

    #[test]
    fn test_list_due_when_its_version_does_not_read() {
        assert_eq!(
            due_after(|held| held.signed = Some(None)),
            Some(ListDue::Unreadable)
        );
    }

    #[test]
    fn test_list_due_after_a_changed_choice_or_set() {
        let chosen_again = |held: &mut Held| held.recipient.choice = [9; 16];
        let other_set = |held: &mut Held| held.recipient.endpoints = endpoints("lno1next", false);
        let used_once = |held: &mut Held| held.recipient.endpoints = endpoints("lno1offer", true);
        for change in [chosen_again, other_set, used_once] {
            assert_eq!(due_after(change), Some(ListDue::Changed));
        }
    }

    #[test]
    fn test_list_due_while_its_withdrawal_is_marked() {
        let mut held = settled(ChosenEndpoints::new());
        held.recipient.withdraw = true;
        assert_eq!(held.due(), Some(ListDue::WithdrawalMarked));
    }

    #[test]
    fn test_list_due_once_another_version_is_confirmed() {
        // Whether or not the version of unknown delivery is known to have arrived since.
        let confirmed = |held: &mut Held| {
            held.issue().delivery = FirstDelivery::Unknown;
            held.issue().confirmed = true;
        };
        assert_eq!(due_after(confirmed), Some(ListDue::Confirmed));
        let not_arrived = |held: &mut Held| {
            confirmed(held);
            held.recipient.answers = Default::default();
        };
        assert_eq!(due_after(not_arrived), Some(ListDue::Confirmed));
    }

    #[test]
    fn test_list_due_until_it_is_known_to_have_arrived() {
        for (delivery, due) in [
            (FirstDelivery::Open, ListDue::OnItsWay),
            (FirstDelivery::Undelivered, ListDue::NotArrived),
            (FirstDelivery::Unknown, ListDue::NotArrived),
        ] {
            for endpoints in [endpoints("lno1offer", false), ChosenEndpoints::new()] {
                let mut held = settled(endpoints);
                held.issue().delivery = delivery;
                held.recipient.answers = Default::default();
                assert_eq!(held.due(), Some(due), "{delivery:?}");
            }
        }
        // The arrival of the version before it says nothing of it.
        assert_eq!(
            due_after(|held| held.issue().counter += 1),
            Some(ListDue::OnItsWay)
        );
    }

    #[test]
    fn test_list_due_on_its_way_with_more_owed_waits_for_no_later_read() {
        let asked = |held: &mut Held| {
            held.recipient.answers = Default::default();
            ask(&mut held.recipient.answers);
        };
        let aging = |held: &mut Held| {
            held.recipient.answers = Default::default();
            held.now = Some(EXPIRES);
        };
        for more_owed in [asked, aging] {
            assert_eq!(due_after(more_owed), Some(ListDue::NotArrived));
        }
    }

    #[test]
    fn test_list_due_while_a_request_or_repeat_is_owed() {
        for single_use in [false, true] {
            let mut asked = settled(endpoints("lno1offer", single_use));
            ask(&mut asked.recipient.answers);
            assert_eq!(asked.due(), Some(ListDue::Asked));
            let mut repeating = settled(endpoints("lno1offer", single_use));
            let issue = repeating.signed.as_ref().unwrap().as_ref().unwrap();
            begin_repeat(&mut repeating.recipient.answers, issue);
            assert_eq!(repeating.due(), Some(ListDue::Asked));
        }
    }

    #[test]
    fn test_list_due_for_renewal_past_half_its_lifetime() {
        let half = EXPIRES - paykit_lib::bodies::PRIVATE_LIST_MAX_AGE_MS / 2;
        assert_eq!(due_after(|held| held.now = Some(half)), None);
        assert_eq!(
            due_after(|held| held.now = Some(half + 1)),
            Some(ListDue::Renewal)
        );
        // Neither a withdrawal nor a set signed once is renewed.
        for endpoints in [ChosenEndpoints::new(), endpoints("lno1offer", true)] {
            let mut held = settled(endpoints);
            held.now = Some(EXPIRES + DAY);
            assert_eq!(held.due(), None);
        }
    }

    #[test]
    fn test_list_due_for_every_counterparty_after_a_restore() {
        // A restore keeps no choice: each counterparty is owed a fresh withdrawal, whatever
        // version was signed for it before (Paykit spec 8.4, "Withdrawing a list").
        for endpoints in [
            endpoints("lno1offer", false),
            endpoints("lno1offer", true),
            ChosenEndpoints::new(),
        ] {
            let mut held = settled(endpoints);
            let answers = std::mem::take(&mut held.recipient.answers);
            held.recipient = ListRecipient::restored(held.recipient.recipient).unwrap();
            held.recipient.answers = answers;
            assert_eq!(held.due(), Some(ListDue::Changed));
        }
        let mut held = settled(ChosenEndpoints::new());
        held.recipient = ListRecipient::restored(held.recipient.recipient).unwrap();
        held.signed = None;
        assert_eq!(held.due(), Some(ListDue::NotSigned));
    }
}
