//! The holds a restore installs, and what they still owe (Paykit spec 7.2, "What a restore
//! loses"): the restore's own, which waits for the client's verdict, and those from before
//! it, which stay whatever that verdict is.
//!
//! Those from before are the backup's and, at a restore in place, the replaced
//! installation's. Together they reach up to the later of the two sides' bounds, with no
//! bound while a hold on either side has none, and the app owes what either side owes: each
//! widening not applied yet and each `resend_request` not sent yet. The user's answers in the
//! backup stand only where the installation holds nothing: none says that the user saw what
//! the installation held back. An approval of automatic payments its user took back, on either
//! side, stays taken back over both (Paykit spec 8.3.1).

use std::collections::{BTreeMap, BTreeSet};

use pubky_dispatch_client::app::LocalWrite;

use super::{HoldEpoch, MissedHold, RestoreHold, RestoreVerdict};
use crate::error::{PaykitError, Result};
use crate::marks::{MissedWidening, QueuedRequest};
use crate::protocol::{MissedItemMark, QueuedAsk, Restoring};
use crate::state::{self, key, Binder, StateKey, Tx};

/// What one side of a restore holds back, and what its holds still owe.
#[derive(Default)]
struct Side {
    restore: Option<RestoreHold>,
    missed: Option<MissedHold>,
    end_unknown: bool,
    consents_unconfirmed: bool,
    widenings: BTreeMap<[u8; 16], MissedWidening>,
    items: BTreeMap<u64, MissedItemMark>,
    asks: BTreeMap<([u8; 32], u64), QueuedAsk>,
}

impl Side {
    /// Take the value at `key` where it is a hold's, read bound to its key as its later use
    /// reads it.
    fn take(&mut self, key: &[u8], value: &[u8], binder: &Binder<'_>) -> Result<()> {
        match StateKey::parse(key) {
            Some(StateKey::RestoreHold) => {
                self.restore = Some(state::restored(key, value, binder)?);
            }
            Some(StateKey::MissedHold) => {
                self.missed = Some(state::restored(key, value, binder)?);
            }
            Some(StateKey::MissedEndUnknown) => {
                state::restored::<bool>(key, value, binder)?;
                self.end_unknown = true;
            }
            Some(StateKey::MissedConsents) => {
                state::restored::<bool>(key, value, binder)?;
                self.consents_unconfirmed = true;
            }
            Some(StateKey::BlockedWidening(id)) => {
                self.widenings
                    .insert(id, state::restored(key, value, binder)?);
            }
            Some(StateKey::MissedItem { .. }) => {
                let item: MissedItemMark = state::restored(key, value, binder)?;
                self.items.insert(item.from_ms, item);
            }
            Some(StateKey::Ask { .. }) => {
                let ask: QueuedAsk = state::restored(key, value, binder)?;
                self.asks.insert((ask.sender, ask.from_ms), ask);
            }
            _ => {}
        }
        Ok(())
    }

    /// The side of the installation a restore in place replaces. Its own last restore leaves
    /// no hold while its verdict isn't known, since the new restore's verdict covers the same
    /// entries. An earlier hold that restore carried stays, with what it owes.
    fn installed(restoring: &Restoring<'_, '_>, binder: &Binder<'_>) -> Result<Self> {
        let mut side = Self::default();
        for prefix in [
            key::RESTORE_HOLD,
            key::MISSED_HOLD,
            key::MISSED_END_UNKNOWN,
            key::MISSED_CONSENTS,
            key::BLOCKED_WIDENINGS,
            key::MISSED_ITEMS,
            key::ASKS,
        ] {
            for (key, value) in restoring.previous_local_scan(prefix.as_bytes())? {
                side.take(&key, &value, binder)?;
            }
        }
        if let Some(hold) = &mut side.restore {
            if hold.verdict == RestoreVerdict::Open {
                hold.verdict = RestoreVerdict::Clean;
            }
        }
        Ok(side)
    }

    /// The approvals of automatic payments the user of the replaced installation took back.
    fn taken_back(
        restoring: &Restoring<'_, '_>,
        binder: &Binder<'_>,
    ) -> Result<BTreeSet<[u8; 32]>> {
        let mut epoch = None;
        for (key, value) in restoring.previous_local_scan(key::HOLD_EPOCH.as_bytes())? {
            if key == key::HOLD_EPOCH.as_bytes() {
                epoch = Some(*state::restored::<HoldEpoch>(&key, &value, binder)?.as_bytes());
            }
        }
        let mut taken_back = BTreeSet::new();
        for (key, value) in restoring.previous_local_scan(key::EXECUTION_APPROVALS.as_bytes())? {
            let approved = state::restored::<bool>(&key, &value, binder)?;
            let Some(StateKey::ExecutionApproval { record, hold }) = StateKey::parse(&key) else {
                return Err(PaykitError::corrupt());
            };
            if !approved && hold == epoch {
                taken_back.insert(record);
            }
        }
        Ok(taken_back)
    }

    /// Whether a hold of this side is in force.
    fn holds(&self) -> bool {
        self.end_unknown
            || self.missed.is_some()
            || self.restore.as_ref().is_some_and(|h| h.reach().is_some())
    }

    /// Write the `missed` items' hold both sides keep together, and what their holds owe.
    /// The restore's hold carries its own part ([`RestoreHold::of`]).
    ///
    /// An ask names the `resend_request` made with it only while the replaced store still owes
    /// that one (`still_owed`), which goes on. Any other goes anew: it may go twice and is
    /// never dropped.
    fn write_both(
        self,
        other: Self,
        still_owed: &impl Fn(&QueuedRequest) -> bool,
        tx: &mut Tx,
    ) -> Result<()> {
        let bound = |side: &Self| side.missed.map(|hold| hold.bound_ms);
        if let Some(bound) = bound(&self).max(bound(&other)) {
            tx.put(key::MISSED_HOLD, &MissedHold::bounded_by(bound))?;
        }
        if self.end_unknown || other.end_unknown {
            tx.put(key::MISSED_END_UNKNOWN, &true)?;
        }
        if self.consents_unconfirmed || other.consents_unconfirmed {
            tx.put(key::MISSED_CONSENTS, &true)?;
        }
        for (id, widening) in both(self.widenings, other.widenings, MissedWidening::covering) {
            tx.put(&key::blocked_widening(&id), &widening)?;
        }
        for (from_ms, item) in both(self.items, other.items, MissedItemMark::covering) {
            tx.put(&key::missed_item(from_ms), &item)?;
        }
        let named = |asks: BTreeMap<([u8; 32], u64), QueuedAsk>| {
            asks.into_iter()
                .map(|(key, mut ask)| {
                    ask.queued = ask.queued.filter(still_owed);
                    (key, ask)
                })
                .collect()
        };
        let asks = both(named(self.asks), named(other.asks), QueuedAsk::covering);
        for ((sender, from_ms), ask) in asks {
            tx.put(&key::ask(&sender, from_ms), &ask)?;
        }
        Ok(())
    }
}

/// The values of both sides, with `covering` of the two kept under one key.
fn both<K: Ord, V>(
    mut one: BTreeMap<K, V>,
    other: BTreeMap<K, V>,
    covering: impl Fn(V, V) -> V,
) -> BTreeMap<K, V> {
    for (key, value) in other {
        let value = match one.remove(&key) {
            Some(held) => covering(held, value),
            None => value,
        };
        one.insert(key, value);
    }
    one
}

/// The holds a restore installs, read from the backup and from the installation it replaces
/// before anything is written.
pub(crate) struct RestoredHolds {
    backup: Side,
    installed: Side,
    /// The requests the backup's user let go on over the backup's hold.
    confirmed: BTreeSet<[u8; 32]>,
    /// The Allowances the backup's user approved for execution under the backup's hold.
    approved: BTreeSet<[u8; 32]>,
    /// The Allowances whose approval the user of either side took back since, by rejecting or
    /// withdrawing the proposal.
    taken_back: BTreeSet<[u8; 32]>,
}

impl RestoredHolds {
    /// Read both sides: `state` is the backup's local state, each key once. `Err` names what
    /// doesn't read, without content.
    pub(crate) fn read(
        restoring: &Restoring<'_, '_>,
        binder: &Binder<'_>,
        state: &[(Vec<u8>, Vec<u8>)],
    ) -> std::result::Result<Self, String> {
        let installed = Side::installed(restoring, binder)
            .map_err(|_| "the installation's holds cannot be read")?;
        let mut taken_back = Side::taken_back(restoring, binder)
            .map_err(|_| "the installation's approvals cannot be read")?;
        let mut backup = Side::default();
        let mut epoch = None;
        for (key, value) in state {
            backup.take(key, value, binder).map_err(|_| {
                if key.as_slice() == key::RESTORE_HOLD.as_bytes() {
                    "the backup's restore hold cannot be read"
                } else {
                    UNREAD
                }
            })?;
            if key.as_slice() == key::HOLD_EPOCH.as_bytes() {
                let held = state::restored::<HoldEpoch>(key, value, binder)
                    .map_err(|_| "the backup's hold identifier cannot be read")?;
                epoch = Some(*held.as_bytes());
            }
        }
        // An answer counts under the identifier of the hold it was given to. One given under
        // an older identifier counted for nothing in the backup, and carries nothing here. A
        // confirmation the backup carried itself (`hb/`) released only the holds from before
        // the backup's own restore, so it counts only once that restore's hold is lifted.
        let own_hold = backup.restore.as_ref().is_some_and(RestoreHold::in_force);
        let mut confirmed = BTreeSet::new();
        let mut approved = BTreeSet::new();
        for (key, value) in state {
            let family = StateKey::parse(key);
            let given = match &family {
                Some(
                    StateKey::HoldConfirmed { .. }
                    | StateKey::HoldConfirmedBefore { .. }
                    | StateKey::RestoreConsent(_)
                    | StateKey::RestoreApproval(_)
                    | StateKey::ExecutionApproval { .. },
                ) => state::restored::<bool>(key, value, binder).map_err(|_| UNREAD)?,
                _ => continue,
            };
            match family {
                Some(StateKey::HoldConfirmed { record, epoch: of }) if Some(of) == epoch => {
                    confirmed.insert(record);
                }
                Some(StateKey::HoldConfirmedBefore { record, epoch: of })
                    if Some(of) == epoch && !own_hold =>
                {
                    confirmed.insert(record);
                }
                Some(StateKey::ExecutionApproval { record, hold }) if hold == epoch => {
                    if given {
                        approved.insert(record);
                    } else {
                        taken_back.insert(record);
                    }
                }
                _ => {}
            }
        }
        approved.retain(|record| !taken_back.contains(record));
        Ok(Self {
            backup,
            installed,
            confirmed,
            approved,
            taken_back,
        })
    }

    /// Whether the answers the backup's user gave stand: only where the installation holds
    /// nothing.
    pub(crate) fn answers_stand(&self) -> bool {
        !self.installed.holds()
    }

    /// The writes that install the holds of a restore whose backup's cursor had passed entries
    /// accepted up to `cursor_time_ms`. `still_owed` tells the re-send requests the replaced
    /// store still owes.
    pub(crate) fn writes(
        self,
        cursor_time_ms: u64,
        still_owed: &impl Fn(&QueuedRequest) -> bool,
    ) -> std::result::Result<Vec<LocalWrite>, String> {
        let epoch =
            HoldEpoch::new().map_err(|_| "the restore's hold identifier can't be created")?;
        let mut tx = Tx::default();
        self.write(cursor_time_ms, &epoch, still_owed, &mut tx)
            .map_err(|_| "the restore's holds can't be written")?;
        Ok(tx.into_writes())
    }

    fn write(
        self,
        cursor_time_ms: u64,
        epoch: &HoldEpoch,
        still_owed: &impl Fn(&QueuedRequest) -> bool,
        tx: &mut Tx,
    ) -> Result<()> {
        if self.answers_stand() {
            // A carried confirmation holds this restore's identifier, so a later hold ends it.
            for record in &self.confirmed {
                tx.put(&key::hold_confirmed_before(record, epoch), &true)?;
            }
            // A carried approval waits for the restore's verdict: a clean one makes it the
            // current hold's approval, and one that isn't clean drops it, so its Allowance is
            // held until the user confirms again, as every first grant needs the current hold's
            // approval.
            for record in &self.approved {
                tx.put(&key::restore_approval(record), &true)?;
            }
        }
        // Under this restore's hold, whatever its verdict.
        for record in &self.taken_back {
            tx.put(&key::execution_approval(record, Some(epoch)), &false)?;
        }
        tx.put(key::HOLD_EPOCH, epoch)?;
        let before = [&self.backup.restore, &self.installed.restore];
        let hold = RestoreHold::of(cursor_time_ms, before.into_iter().flatten());
        tx.put(key::RESTORE_HOLD, &hold)?;
        self.backup.write_both(self.installed, still_owed, tx)
    }
}

/// The refusal of a backup's value that doesn't read as its family's.
const UNREAD: &str = "Paykit's local state in the backup doesn't read";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::marks::BlockedWindow;

    #[test]
    fn test_restored_holds_cover_what_both_sides_owe_under_one_key() {
        let window = |from_ms| BlockedWindow {
            from_ms,
            until_ms: from_ms + 1,
            floor_ms: from_ms + 2,
        };
        let id = HoldEpoch::new().unwrap();
        let widening = |windows: &[u64], deny: Option<&[u8]>| MissedWidening {
            id,
            windows: windows.iter().copied().map(window).collect(),
            deny: deny.map(|deny| deny.iter().map(|id| [*id; 32]).collect()),
        };
        for (one, other, covering) in [
            // Neither read the lists: the item's one window, still to be read for.
            (
                widening(&[1], None),
                widening(&[1], None),
                widening(&[1], None),
            ),
            // One did: its windows and the other's, for who that list blocked.
            (
                widening(&[1, 3], Some(&[5])),
                widening(&[1], None),
                widening(&[1, 3], Some(&[5])),
            ),
            (
                widening(&[1], None),
                widening(&[1, 3], Some(&[5])),
                widening(&[1, 3], Some(&[5])),
            ),
            // Both did: everyone either list blocked, each once and in order.
            (
                widening(&[1], Some(&[5, 7])),
                widening(&[1, 3], Some(&[4, 7])),
                widening(&[1, 3], Some(&[4, 5, 7])),
            ),
        ] {
            assert_eq!(one.covering(other), covering);
        }

        // Only a counterparty both sides asked counts as asked.
        let item = |asked: &[u8]| MissedItemMark {
            from_ms: 1,
            asked: asked.iter().map(|id| [*id; 32]).collect(),
        };
        let covering = item(&[2, 3]).covering(item(&[3, 4]));
        assert_eq!(covering.asked, item(&[3]).asked);

        // Up to the later end, and to none where either has none.
        let ask = |until_ms| QueuedAsk {
            sender: [2; 32],
            from_ms: 1,
            until_ms,
            queued: None,
        };
        for (one, other, until_ms) in [
            (Some(5), Some(9), Some(9)),
            (Some(9), Some(5), Some(9)),
            (Some(9), None, None),
            (None, Some(9), None),
        ] {
            assert_eq!(ask(one).covering(ask(other)).until_ms, until_ms);
        }

        // It names a request of either only where that one asks for all of it.
        let request = |id: &str| QueuedRequest {
            msg_id: id.into(),
            hash: [0; 32],
        };
        let made = |until_ms, id| QueuedAsk {
            queued: Some(request(id)),
            ..ask(until_ms)
        };
        for (one, other, named) in [
            (made(None, "a"), ask(None), Some("a")),
            (ask(None), made(None, "b"), Some("b")),
            (made(None, "a"), made(None, "b"), Some("b")),
            (made(None, "a"), made(Some(9), "b"), Some("a")),
            (made(Some(5), "a"), ask(Some(9)), None),
            (ask(None), made(Some(9), "b"), None),
        ] {
            assert_eq!(one.covering(other).queued, named.map(request));
        }
    }
}
