//! The counterparties whose single-use list waits for the host's next endpoints (Paykit
//! spec 8.4, "Reusable and single-use endpoints").

use super::{FirstDelivery, ListRecipient, ListReservation, SCOPE};
use crate::error::Result;
use crate::state::key;
use crate::Paykit;
use paykit_lib::ListVersion;

/// Why a counterparty's Private Payment List waits for new endpoints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ListWaitReason {
    /// The counterparty used the list up: its payment proof names a single-use endpoint of
    /// it, or its list request names the list as the one it holds. Paying a single-use
    /// endpoint uses the list up even if the payment fails, so neither shows that money
    /// arrived.
    Used,
    /// Less than half of the list's 30 days is left, or it has expired. The SDK renews a
    /// list of reusable endpoints from the same moment on.
    Expiring,
    /// The counterparty asked for a list, naming none or one that this list doesn't replace
    /// for it.
    Requested,
    /// The list never reached the counterparty, or may not have: its delivery was given up.
    /// Not given while the list before it didn't arrive either: the counterparty then comes
    /// back as [`ListWaitReason::Requested`] or [`ListWaitReason::Expiring`].
    NotDelivered,
}

/// A counterparty whose Private Payment List waits for new endpoints, from
/// [`Paykit::lists_waiting_for_endpoints`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ListWaitingForEndpoints {
    /// The counterparty to publish the next set to.
    pub recipient: [u8; 32],
    /// Why it waits: the first that applies, in the order of [`ListWaitReason`].
    pub reason: ListWaitReason,
}

impl Paykit {
    /// The counterparties to give a new set of endpoints with [`Paykit::publish_list_to`],
    /// each with one reason. Only a set with a single-use endpoint waits for the host: it is
    /// signed once, while the SDK renews any other set and answers list requests from it
    /// (Paykit spec 8.4, "Reusable and single-use endpoints"). Call it after a receive. It
    /// reads the local store only, makes no request and changes nothing, and a counterparty
    /// leaves the answer once its next set is stored.
    ///
    /// Left out: a counterparty the user blocked, until the unblock; one whose list was
    /// withdrawn; one whose newest list another installation of the app published or
    /// withdrew, or whose publication counter can't be verified (Paykit spec 8.4.1); every one while the
    /// app doesn't hold plain `paykit_request`; and,
    /// after a restore, every counterparty the host hasn't set a list for since.
    ///
    /// What a counterparty's proofs and list requests ask for is bounded, so that it can't
    /// use up the host's addresses: once four sets answered them within 24 hours, `Used` and
    /// `Requested` wait until fewer did (Paykit spec 8.4, "Answering a list request"). One
    /// whose Dispatch refuses every list can't either: after two in a row that didn't arrive,
    /// `NotDelivered` names it no more until one arrives. It comes back once it asks for a
    /// list and names none or an expired one, or as its newest one nears its end.
    ///
    /// The SDK learns of a payment from the counterparty's proof or list request. An address
    /// paid without either shows only in the host's wallet, which then publishes a new set
    /// without waiting for this answer. A set refused with
    /// [`Refusal::EndpointReused`](crate::Refusal::EndpointReused) isn't stored: the set
    /// before it stays the one judged here.
    ///
    /// # Errors
    ///
    /// A store failure.
    pub async fn lists_waiting_for_endpoints(&self) -> Result<Vec<ListWaitingForEndpoints>> {
        let mut waiting = Vec::new();
        // `publish_list_to` refuses without it.
        if !self.holds(SCOPE) {
            return Ok(waiting);
        }
        let newest = self.newest_list_generations().await?;
        for (_, mut recipient) in self
            .local_scan::<ListRecipient>(key::LIST_RECIPIENTS)
            .await?
        {
            // A withdrawn list, and one a restore withdraws, has no endpoints.
            if !recipient.single_use() {
                continue;
            }
            // A set not signed yet goes at a later receive: it waits for no other.
            let Some(issue) = self
                .local_get::<ListReservation>(&key::list_reservation(&recipient.recipient))
                .await?
                .filter(|issue| {
                    issue.choice == recipient.choice && issue.revision == recipient.revision()
                })
            else {
                continue;
            };
            let Some(reason) = self.wait_reason(&mut recipient, &issue).await? else {
                continue;
            };
            if newest
                .get(&issue.recipient)
                .is_some_and(|newest| *newest > issue.generation)
                || self.renewal_ruled_out(&issue).await?
                || self.counterparty_blocked(&issue.recipient).await?
            {
                continue;
            }
            waiting.push(ListWaitingForEndpoints {
                recipient: issue.recipient,
                reason,
            });
        }
        Ok(waiting)
    }

    /// Why `issue`, the signed version of the single-use set `recipient` holds, waits for the
    /// host's next one. `recipient` is the caller's copy: what this drops isn't stored.
    async fn wait_reason(
        &self,
        recipient: &mut ListRecipient,
        issue: &ListReservation,
    ) -> Result<Option<ListWaitReason>> {
        let now = self.service_time().unwrap_or(0);
        let version = ListVersion::new(issue.generation, issue.counter)?;
        let missing = if recipient.answers.has_requests() {
            self.earlier_list_answers(recipient, issue.missing, now)
                .await?
        } else {
            issue.missing
        };
        // As at a publication, no request asks for more while the version signed last is still
        // on its way, and only one that arrived was used (Paykit spec 8.4).
        let arrived = recipient.answers.first(issue).is_some();
        let on_its_way = !arrived && issue.delivery == FirstDelivery::Open;
        let owed = if on_its_way {
            None
        } else {
            recipient.answers.owes_newer(now, issue, version, missing)
        };
        Ok(if arrived && owed == Some(true) {
            Some(ListWaitReason::Used)
        } else if issue.aging(now) {
            Some(ListWaitReason::Expiring)
        } else if owed.is_some() {
            Some(ListWaitReason::Requested)
        } else if !arrived && !on_its_way && recipient.answers.arrived_before(version) {
            Some(ListWaitReason::NotDelivered)
        } else {
            None
        })
    }
}
