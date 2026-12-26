//! Short lists of keys in Paykit's local state, empty in ordinary use: one entry per member
//! (`<list>/<key>`) and their number (`<list>`), absent for none. An empty list is so known by
//! one read by key, which matters in an encrypted store, where a search by prefix opens every
//! key held.

use pubky_dispatch_client::app::ReceiveContext;
use pubky_dispatch_core::enc::{b64, unb64_array};

use crate::error::{PaykitError, Result};
use crate::paykit::Paykit;
use crate::receive::Fail;
use crate::state::{self, Tx};

/// A short list of 32-byte keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShortList {
    /// The receipts kept (`rc/`), by hash, whose proof this app's payment method has named no
    /// settlement for (`deletions/lookup.rs`).
    UnnamedReceipts,
    /// The receipts kept (`rc/`), by hash, that a settlement finds which the copy kept doesn't
    /// name: another copy of the payee's record, or another record with the receipt, names it
    /// (`deletions/lookup.rs`).
    SharedReceipts,
    /// The `payee_activity` records held whose value opens but doesn't read (Paykit wire
    /// 5.3): whether one is credited can't be told (`waiting.rs`).
    UnreadRecords,
}

impl ShortList {
    pub(crate) const ALL: [Self; 3] = [
        Self::UnnamedReceipts,
        Self::SharedReceipts,
        Self::UnreadRecords,
    ];

    /// Where its number is kept, and, after a `/`, each member.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::UnnamedReceipts => "rcu",
            Self::SharedReceipts => "rco",
            Self::UnreadRecords => "ur",
        }
    }

    pub(crate) fn entry(self, member: &[u8; 32]) -> String {
        format!("{}/{}", self.name(), b64(member))
    }

    /// Whether `member` is listed, as the receive step sees the store.
    pub(crate) fn lists_in_step(
        self,
        cx: &ReceiveContext<'_>,
        member: &[u8; 32],
    ) -> std::result::Result<bool, Fail> {
        Ok(state::cx_get::<bool>(cx, &self.entry(member))?.is_some())
    }

    /// List `member`, or take it off, in `tx`, which the step returns. One step changes one
    /// member of a list.
    pub(crate) fn set_in_step(
        self,
        cx: &ReceiveContext<'_>,
        member: &[u8; 32],
        listed: bool,
        tx: &mut Tx,
    ) -> std::result::Result<(), Fail> {
        if self.lists_in_step(cx, member)? == listed {
            return Ok(());
        }
        let count = state::cx_get::<u64>(cx, self.name())?.unwrap_or(0);
        self.set(member, listed, count, tx)
            .map_err(|_| Fail::corrupt())
    }

    /// Write `members`, each once, to a store that holds none of the list.
    pub(crate) fn install(self, members: &[[u8; 32]], tx: &mut Tx) -> Result<()> {
        for (count, member) in (0..).zip(members) {
            self.set(member, true, count, tx)?;
        }
        Ok(())
    }

    /// Change `member`, not as `listed` says so far, in a list of `count`.
    fn set(self, member: &[u8; 32], listed: bool, count: u64, tx: &mut Tx) -> Result<()> {
        let row = self.entry(member);
        let count = if listed {
            tx.put(&row, &true)?;
            count.checked_add(1)
        } else {
            tx.delete(&row);
            count.checked_sub(1)
        }
        .ok_or_else(PaykitError::corrupt)?;
        if count == 0 {
            tx.delete(self.name());
        } else {
            tx.put(self.name(), &count)?;
        }
        Ok(())
    }
}

impl Paykit {
    /// Every member of `list`.
    ///
    /// # Errors
    ///
    /// A store failure; a corrupt store when the number kept isn't that of the entries, or is
    /// zero, which is never kept.
    pub(crate) async fn short_list(&self, list: ShortList) -> Result<Vec<[u8; 32]>> {
        let Some(count) = self.local_get::<u64>(list.name()).await? else {
            return Ok(Vec::new());
        };
        let members = self
            .local_scan::<bool>(&format!("{}/", list.name()))
            .await?
            .iter()
            .map(|(member, _)| unb64_array(member).map_err(|_| PaykitError::corrupt()))
            .collect::<Result<Vec<_>>>()?;
        if count == 0 || u64::try_from(members.len()).ok() != Some(count) {
            return Err(PaykitError::corrupt());
        }
        Ok(members)
    }

    /// Take `member`, listed, off `list` in `tx`.
    pub(crate) async fn leave_short_list(
        &self,
        list: ShortList,
        member: &[u8; 32],
        tx: &mut Tx,
    ) -> Result<()> {
        let count = self
            .local_get::<u64>(list.name())
            .await?
            .ok_or_else(PaykitError::corrupt)?;
        list.set(member, false, count, tx)
    }
}
