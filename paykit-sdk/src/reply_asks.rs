//! The requests made for senders' dropped replies (Paykit spec 9, "Messages dropped for a
//! bound"), kept apart from the marks that made them: a mark can expire or go for the bound on
//! marks before the outbox shows whether its request was delivered, and only a delivered one
//! keeps the host from being told of a loss.

use pubky_dispatch_core::enc::b64;
use std::collections::{BTreeMap, BTreeSet};

use pubky_dispatch_client::app::{Delivery, Initiator, LocalWrite};
use serde::{Deserialize, Serialize};

use crate::error::{PaykitError, Result};
use crate::marks::{DropMark, QueuedRequest, MAX_DROPPED_MARKS};
use crate::notices::{KeptNotice, NoticeKind};
use crate::state::{self, key, Binder, Tx};
use crate::Paykit;

/// The delivery of a request: when this app saw it, on the device clock, and when the
/// sender's inbox accepted it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Accepted {
    observed_at_ms: u64,
    accepted_at_ms: u64,
}

/// A request signed for a mark, and the times the mark held then.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ask {
    request: QueuedRequest,
    from_ms: u64,
    latest_ms: u64,
    /// `None` while the outbox owes it. One given up leaves the row.
    #[serde(deserialize_with = "Option::deserialize")]
    accepted: Option<Accepted>,
}

impl Ask {
    fn covers_window(&self, from: u64, until: u64) -> bool {
        self.from_ms <= from && until <= self.latest_ms
    }

    /// Whether this is the request `mark` names as queued, or, when it names none, as after a
    /// restore in place from an earlier backup, one that covers all it holds.
    fn is_for(&self, mark: &DropMark) -> bool {
        match &mark.queued {
            Some(queued) => *queued == self.request,
            None => self.covers_window(mark.earliest_ms, mark.latest_ms),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RetiredWindow {
    from_ms: u64,
    until_ms: u64,
    raised_ms: u64,
}

/// The requests made for a sender's dropped replies, and the windows retired while the outbox
/// still owed one.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReplyAsks {
    asks: Vec<Ask>,
    retired: Vec<RetiredWindow>,
}

impl ReplyAsks {
    fn is_empty(&self) -> bool {
        self.asks.is_empty() && self.retired.is_empty()
    }

    /// Whether the outbox still owes a request, as far as this app has seen
    /// ([`Paykit::reconcile_reply_asks`]).
    fn owes_one(&self) -> bool {
        self.asks.iter().any(|ask| ask.accepted.is_none())
    }

    pub(crate) fn check(&self) -> Result<()> {
        let mut windows = BTreeSet::new();
        let mut ids = BTreeSet::new();
        if self.asks.len() > MAX_DROPPED_MARKS
            || self
                .retired
                .iter()
                .any(|w| w.from_ms > w.until_ms || !windows.insert(w.from_ms))
            || self
                .asks
                .iter()
                .any(|ask| ask.from_ms > ask.latest_ms || !ids.insert(&ask.request.msg_id))
        {
            return Err(PaykitError::corrupt());
        }
        Ok(())
    }

    /// A delivered ask covers only the dropped times it was prepared for, and only
    /// when the sender accepted it while that window could still be recovered.
    pub(crate) fn delivered_in_time(&self, from: u64, until: u64) -> bool {
        self.asks.iter().any(|ask| {
            ask.covers_window(from, until)
                && ask.accepted.is_some_and(|accepted| {
                    accepted.accepted_at_ms < until.saturating_add(crate::KEPT_MESSAGE_MS)
                })
        })
    }

    pub(crate) fn lost_notice(
        &self,
        sender: &[u8; 32],
        from: u64,
        until: u64,
        raised: u64,
    ) -> Option<(String, crate::notices::KeptNotice)> {
        if self.delivered_in_time(from, until) {
            return None;
        }
        Some((
            key::dropped_lost(sender, "pd", from),
            crate::notices::KeptNotice::dropped_lost(*sender, from, until, raised),
        ))
    }

    fn retire(&mut self, window: RetiredWindow) {
        if let Some(before) = self
            .retired
            .iter_mut()
            .find(|older| older.from_ms == window.from_ms)
        {
            before.raised_ms = before.raised_ms.min(window.raised_ms);
            before.until_ms = before.until_ms.max(window.until_ms);
        } else {
            self.retired.push(window);
        }
    }

    /// Take what `other`, the row of the installation or of a backup, still says at a restore:
    /// the windows retired, the requests seen delivered, and those the installation still owes.
    /// Any other is taken out of the restored outbox (Paykit spec 7.2, "What a restore loses").
    fn import(&mut self, other: Self, still_owed: &impl Fn(&QueuedRequest) -> bool) -> Result<()> {
        for window in other.retired {
            self.retire(window);
        }
        for ask in other.asks {
            if ask.accepted.is_none() && !still_owed(&ask.request) {
                continue;
            }
            let held = self
                .asks
                .iter_mut()
                .find(|held| held.request.msg_id == ask.request.msg_id);
            match held {
                None => self.asks.push(ask),
                Some(held)
                    if held.request == ask.request
                        && (held.from_ms, held.latest_ms) == (ask.from_ms, ask.latest_ms) =>
                {
                    held.accepted = held.accepted.or(ask.accepted);
                }
                Some(_) => return Err(PaykitError::corrupt()),
            }
        }
        Ok(())
    }
}

/// Pending checks and unacknowledged loss notices share one budget. Converting a
/// pending check to its notice in one commit uses the slot it already occupies.
fn loss_windows_fit<'a>(
    retired: impl Iterator<Item = (String, &'a ReplyAsks)>,
    notices: impl Iterator<Item = &'a KeptNotice>,
    new: Option<(&[u8; 32], u64)>,
) -> bool {
    let pending = retired.flat_map(|(sender, asks)| {
        asks.retired
            .iter()
            .map(move |w| (sender.clone(), w.from_ms))
    });
    let shown = notices
        .filter(|n| n.kind == NoticeKind::DroppedMessagesLost)
        .filter_map(|n| Some((n.counterparty.clone()?, n.lost?.0)));
    let new = new.map(|(sender, from)| (b64(sender), from));
    let mut windows = BTreeSet::new();
    pending.chain(shown).chain(new).all(|window| {
        windows.insert(window);
        windows.len() <= crate::marks::MAX_LOST_OWED
    })
}

/// Independent observations at the same notice key can enlarge the lost window.
fn joined_loss(mut notice: KeptNotice, previous: Option<&KeptNotice>) -> KeptNotice {
    if let Some(previous) = previous {
        notice.raised_at_ms = notice.raised_at_ms.min(previous.raised_at_ms);
        notice.lost = notice.lost.max(previous.lost);
    }
    notice
}

/// Retire the recovery obligation in the intake commit. While a request may have been
/// delivered since the last pass, the next one checks it before telling the host.
///
/// `asks` holds the asks kept for each sender, by their keys.
pub(crate) fn retire_in_receive(
    cx: &mut pubky_dispatch_client::app::ReceiveContext<'_>,
    asks: BTreeMap<String, ReplyAsks>,
    retired: &[([u8; 32], u64, u64)],
) -> std::result::Result<(), crate::receive::Fail> {
    if retired.is_empty() {
        return Ok(());
    }
    let writes = retired_writes(
        asks,
        state::cx_scan::<KeptNotice>(cx, key::NOTICES)?
            .into_iter()
            .collect(),
        retired,
        cx.highest_service_time().unwrap_or(0),
    )?;
    for write in writes {
        crate::receive::keep_local(cx, write);
    }
    Ok(())
}

/// [`retire_in_receive`] outside a receive step, for drops the app makes after a read: the
/// writes that retire each window, `None` when the windows wouldn't fit, and the drop waits
/// as an admission would.
pub(crate) fn retire_outside_receive(
    asks: BTreeMap<String, ReplyAsks>,
    notices: Vec<(String, KeptNotice)>,
    retired: &[([u8; 32], u64, u64)],
    raised_ms: u64,
) -> crate::error::Result<Option<Vec<LocalWrite>>> {
    match retired_writes(
        asks,
        notices
            .into_iter()
            .map(|(rest, notice)| (format!("{}{rest}", key::NOTICES), notice))
            .collect(),
        retired,
        raised_ms,
    ) {
        Ok(writes) => Ok(Some(writes)),
        Err(crate::receive::Fail::AwaitAdmission) => Ok(None),
        Err(_) => Err(crate::error::PaykitError::corrupt()),
    }
}

/// Plan all losses of this input before staging any of their writes. A stop can
/// displace more than one sender when previously protected entries become countable.
fn retired_writes(
    mut asks: BTreeMap<String, ReplyAsks>,
    mut notices: BTreeMap<String, KeptNotice>,
    retired: &[([u8; 32], u64, u64)],
    raised_ms: u64,
) -> std::result::Result<Vec<LocalWrite>, crate::receive::Fail> {
    let mut staged = BTreeMap::new();
    for &(sender, from_ms, until_ms) in retired {
        let ask_key = key::reply_asks(&sender);
        let held = asks.entry(ask_key.clone()).or_default();
        let Some((notice_key, notice)) = held.lost_notice(&sender, from_ms, until_ms, raised_ms)
        else {
            continue;
        };
        let previous = notices.get(&notice_key);
        if previous.is_some_and(|n| n.lost >= notice.lost) {
            continue;
        }
        if held.owes_one() {
            held.retire(RetiredWindow {
                from_ms,
                until_ms,
                raised_ms,
            });
            let write = crate::receive::local(&ask_key, held)?;
            staged.insert(ask_key, write);
        } else {
            let loss = joined_loss(notice, previous);
            staged.insert(
                notice_key.clone(),
                crate::receive::local(&notice_key, &loss)?,
            );
            notices.insert(notice_key, loss);
        }
    }
    let pending = asks.iter().filter_map(|(key, ask)| {
        key.strip_prefix(key::REPLY_ASKS)
            .map(|sender| (sender.to_owned(), ask))
    });
    if !loss_windows_fit(pending, notices.values(), None) {
        return Err(crate::receive::Fail::AwaitAdmission);
    }
    Ok(staged.into_values().collect())
}

/// Combine the selected history with evidence from this installation before replacing it.
/// `still_owed` tells the requests this installation's outbox still owes.
pub(crate) fn restore(
    restoring: &crate::protocol::Restoring<'_, '_>,
    binder: &Binder<'_>,
    state: &[(Vec<u8>, Vec<u8>)],
    still_owed: &impl Fn(&QueuedRequest) -> bool,
) -> std::result::Result<Vec<LocalWrite>, String> {
    let previous = restoring
        .previous_local_scan(key::REPLY_ASKS.as_bytes())
        .map_err(|_| "the installation's recovery requests cannot be read")?;
    let mut requests = BTreeMap::<[u8; 32], ReplyAsks>::new();
    for (k, v) in previous
        .iter()
        .chain(state)
        .filter(|(k, _)| k.starts_with(key::REPLY_ASKS.as_bytes()))
    {
        let Some(state::StateKey::ReplyAsks { sender }) = state::StateKey::parse(k) else {
            return Err("invalid recovery request key".into());
        };
        let source = state::restored::<ReplyAsks>(k, v, binder)
            .map_err(|_| "invalid recovery request evidence")?;
        requests
            .entry(sender)
            .or_default()
            .import(source, still_owed)
            .map_err(|_| "conflicting recovery request evidence")?;
    }
    let retained = restoring
        .previous_local_scan(key::NOTICES.as_bytes())
        .map_err(|_| "the installation's loss notices cannot be read")?;
    let mut losses = BTreeMap::new();
    for (k, v) in retained.iter().chain(state) {
        if matches!(
            state::StateKey::parse(k),
            Some(state::StateKey::DroppedLost { .. })
        ) {
            let notice = state::restored::<KeptNotice>(k, v, binder)
                .map_err(|_| "invalid dropped-message loss notice")?;
            let key = std::str::from_utf8(k).map_err(|_| "invalid loss notice key")?;
            let joined = joined_loss(notice, losses.get(key));
            losses.insert(key, joined);
        }
    }
    // An existing notice settles just the part already visible to the host. Its
    // acknowledgment must not recreate it from an older pending check.
    for (sender, asks) in &mut requests {
        asks.retired.retain(|w| {
            let key = key::dropped_lost(sender, "pd", w.from_ms);
            !losses
                .get(key.as_str())
                .is_some_and(|n| n.lost >= Some((w.from_ms, w.until_ms)))
        });
    }
    if !loss_windows_fit(
        requests.iter().map(|(sender, a)| (b64(sender), a)),
        losses.values(),
        None,
    ) {
        return Err("too many retired message windows and loss notices".into());
    }
    let mut writes = Vec::new();
    for (key, notice) in losses {
        writes.push(state::local_put(key, &notice).map_err(|_| "invalid loss notice")?);
    }
    for (sender, held) in requests {
        held.check()
            .map_err(|_| "invalid merged recovery request evidence")?;
        if held.is_empty() {
            continue;
        }
        writes.push(
            state::local_put(&key::reply_asks(&sender), &held)
                .map_err(|_| "recovery request evidence cannot be written")?,
        );
    }
    Ok(writes)
}

impl Paykit {
    /// Keep the signed request, its mark and its row in the same local outbox commit. The caller
    /// made sure that the outbox owes none to that sender ([`Paykit::senders_owed_an_ask`]).
    pub(crate) async fn queue_reply_ask(
        &mut self,
        mut mark: DropMark,
        selection: crate::ResendSelection,
    ) -> Result<u64> {
        let k = key::reply_asks(&mark.sender);
        let mut held = self.local_get::<ReplyAsks>(&k).await?.unwrap_or_default();
        let signed = self.resend_request_message(mark.sender, selection)?;
        let id = signed.msg_id().to_owned();
        let request = QueuedRequest {
            msg_id: id.clone(),
            hash: signed.hash(),
        };
        // The last delivered one that covers the mark still speaks for it if this one is
        // given up.
        let covered = std::mem::take(&mut held.asks)
            .into_iter()
            .rfind(|ask| ask.covers_window(mark.earliest_ms, mark.latest_ms));
        held.asks.extend(covered);
        held.asks.push(Ask {
            request: request.clone(),
            from_ms: mark.earliest_ms,
            latest_ms: mark.latest_ms,
            accepted: None,
        });
        mark.queued = Some(request);
        let mut tx = Tx::default();
        tx.put(&key::dropped_replies(&mark.sender), &mark)?;
        tx.put(&k, &held)?;
        crate::send_holds::QueuedStop::put_resend_request(&mut tx, &signed)?;
        self.app
            .queue_signed_with(crate::protocol::BACKUP_NAME, signed, &tx.into_writes())
            .await?;
        if let Err(error) = self.send_message(&id, Initiator::Automatic).await {
            crate::pay::unless_stop(error)?;
        }
        self.settle_reply_asks(&mark.sender, held).await?;
        Ok(1)
    }

    /// A live mark remains owed when its expiry would create a loss beyond the bound.
    pub(crate) async fn record_expired_reply_loss(
        &self,
        tx: &mut Tx,
        sender: &[u8; 32],
        from: u64,
        until: u64,
    ) -> Result<bool> {
        let evidence = self
            .local_get::<ReplyAsks>(&key::reply_asks(sender))
            .await?
            .unwrap_or_default();
        let Some((key, loss)) =
            evidence.lost_notice(sender, from, until, self.service_time().unwrap_or(0))
        else {
            return Ok(true);
        };
        let previous = self.kept_notice(&key).await?;
        if previous.is_none() {
            let asks = self.local_scan::<ReplyAsks>(key::REPLY_ASKS).await?;
            let notices = self.local_scan::<KeptNotice>(key::NOTICES).await?;
            if !loss_windows_fit(
                asks.iter().map(|(sender, a)| (sender.clone(), a)),
                notices.iter().map(|(_, n)| n),
                Some((sender, from)),
            ) {
                return Ok(false);
            }
        }
        tx.put(&key, &joined_loss(loss, previous.as_ref()))?;
        Ok(true)
    }

    /// Bring every mark of dropped replies and the requests made for it up to date with the
    /// outbox ([`Paykit::settle_reply_asks`]).
    pub(crate) async fn reconcile_reply_asks(&mut self) -> Result<()> {
        for (peer, held) in self.local_scan::<ReplyAsks>(key::REPLY_ASKS).await? {
            let sender = pubky_dispatch_core::enc::unb64_array::<32>(&peer)
                .map_err(|_| PaykitError::corrupt())?;
            self.settle_reply_asks(&sender, held).await?;
        }
        Ok(())
    }

    /// Record, in `sender`'s mark and its row `held`, what became of each request the outbox
    /// owed. Once it ended, the 24 hours to the mark's next request count from now, whether it
    /// was delivered or given up as possibly delivered. Only a delivered one stays, as what
    /// keeps the host from being told of a loss, and only while the mark lives (Paykit spec 9).
    ///
    /// # Errors
    ///
    /// A store failure; a corrupt store when the mark names a request that `held` lacks, or the
    /// message delivered under its `msg_id` is another one.
    pub(crate) async fn settle_reply_asks(
        &mut self,
        sender: &[u8; 32],
        mut held: ReplyAsks,
    ) -> Result<()> {
        let k = key::reply_asks(sender);
        let mark_key = key::dropped_replies(sender);
        let mut mark = self.local_get::<DropMark>(&mark_key).await?;
        let named = mark.as_ref().and_then(|mark| mark.queued.as_ref());
        if named.is_some_and(|named| held.asks.iter().all(|ask| ask.request != *named)) {
            return Err(PaykitError::corrupt());
        }
        let previous_mark = mark.clone();
        let now = self.now();
        let mut changed = !held.retired.is_empty();
        let mut tx = Tx::default();
        for mut ask in std::mem::take(&mut held.asks) {
            if ask.accepted.is_none() {
                match self.app.delivery(&ask.request.msg_id).await? {
                    Some(Delivery::Queued { .. } | Delivery::Kept { .. }) => {
                        held.asks.push(ask);
                        continue;
                    }
                    Some(Delivery::Accepted { accepted_at_ms }) => {
                        self.delivered_request(sender, &ask.request).await?;
                        ask.accepted = Some(Accepted {
                            observed_at_ms: now,
                            accepted_at_ms,
                        });
                    }
                    // Given up, or no longer known to the outbox.
                    _ => {}
                }
                changed = true;
            }
            if let Some(mark) = mark.as_mut().filter(|mark| ask.is_for(mark)) {
                // The latest end counts, but none ahead of the clock, as one seen before the
                // clock was set back: it would hide each later one, and hold nothing back.
                let ended = ask.accepted.map_or(now, |at| at.observed_at_ms);
                let later = mark.asked_at_ms.is_none_or(|at| at < ended || at > now);
                if ended <= now && later {
                    mark.asked_at_ms = Some(ended);
                }
                mark.queued = None;
            }
            if ask.accepted.is_some() {
                held.asks.push(ask);
            }
        }
        for window in std::mem::take(&mut held.retired) {
            if let Some((key, notice)) =
                held.lost_notice(sender, window.from_ms, window.until_ms, window.raised_ms)
            {
                let previous = self.kept_notice(&key).await?;
                tx.put(&key, &joined_loss(notice, previous.as_ref()))?;
            }
        }
        if let Some(mark) = &mark {
            if Some(mark) != previous_mark.as_ref() {
                tx.put(&mark_key, mark)?;
            }
        } else {
            let before = held.asks.len();
            held.asks.retain(|ask| ask.accepted.is_none());
            changed |= held.asks.len() != before;
        }
        if held.is_empty() {
            tx.delete(&k);
        } else if changed {
            tx.put(&k, &held)?;
        }
        self.local_commit(tx).await
    }
}

#[cfg(test)]
mod tests {
    use super::{retired_writes, Accepted, Ask, KeptNotice, ReplyAsks};
    use crate::marks::QueuedRequest;
    use crate::receive::Fail;
    use crate::state::key;
    use std::collections::BTreeMap;

    #[test]
    fn test_retiring_two_senders_admits_the_whole_effect_or_neither_loss() {
        let peer = [9; 32];
        let mut shown: BTreeMap<_, _> = (1..crate::marks::MAX_LOST_OWED as u64)
            .map(|from| {
                (
                    key::dropped_lost(&peer, "pd", from),
                    KeptNotice::dropped_lost(peer, from, from, from),
                )
            })
            .collect();
        let retired = [([1; 32], 50, 54), ([2; 32], 50, 50)];
        assert!(matches!(
            retired_writes(BTreeMap::new(), shown.clone(), &retired, 60),
            Err(Fail::AwaitAdmission)
        ));
        shown.remove(&key::dropped_lost(&peer, "pd", 1));
        let Ok(writes) = retired_writes(BTreeMap::new(), shown, &retired, 60) else {
            panic!("both newly retired senders fit");
        };
        assert_eq!(writes.len(), 2);
    }

    #[test]
    fn test_reply_asks_restored_when_delivered_or_still_owed_by_the_installation() {
        let ask = |accepted| Ask {
            request: QueuedRequest {
                msg_id: "123e4567-e89b-42d3-a456-426614174000".into(),
                hash: [7; 32],
            },
            from_ms: 10,
            latest_ms: 12,
            accepted,
        };
        let row = |ask| ReplyAsks {
            asks: vec![ask],
            retired: Vec::new(),
        };
        let accepted = Some(Accepted {
            observed_at_ms: 17,
            accepted_at_ms: 14,
        });
        for (installed, backup, owed, restored) in [
            (None, None, false, vec![]),
            (None, None, true, vec![ask(None)]),
            (accepted, None, false, vec![ask(accepted)]),
            (accepted, None, true, vec![ask(accepted)]),
            (None, accepted, true, vec![ask(accepted)]),
            (accepted, accepted, false, vec![ask(accepted)]),
        ] {
            let mut held = ReplyAsks::default();
            held.import(row(ask(installed)), &|_: &_| owed).unwrap();
            held.import(row(ask(backup)), &|_: &_| owed).unwrap();
            assert_eq!(held.asks, restored);
        }
        // Another request under the same ID, or one made for other times, isn't the same.
        let mut hash = ask(accepted);
        hash.request.hash = [8; 32];
        let mut from = ask(accepted);
        from.from_ms = 11;
        let mut latest = ask(accepted);
        latest.latest_ms = 13;
        for other in [hash, from, latest] {
            let mut held = row(ask(accepted));
            assert!(held.import(row(other), &|_: &_| true).is_err());
        }
    }
}
