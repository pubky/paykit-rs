use crate::{Divergence, NativeWallet, PaymentRefusal, WalletError, WalletEventData};
use paykit_sdk::Paykit;
use pubky_dispatch_client::app::{AppError, AppEvent, EventId, HeldCursor, Woken};
use pubky_dispatch_core::{
    json::parse_json,
    records::{IdentityDoc, IDENTITY_PATH},
};
use std::sync::Arc;

/// One event in a receive report, with its durable duty identity when applicable.
#[derive(uniffi::Record)]
pub struct WalletEvent {
    /// Opaque duty ID to use when acknowledging a processed prefix.
    pub id: Option<Vec<u8>>,
    /// The protocols that still own this duty.
    pub owners: Vec<String>,
    /// The typed outcome of the receive operation.
    pub data: WalletEventData,
}
fn event(app: &Paykit, e: AppEvent) -> WalletEvent {
    let id = e.id();
    WalletEvent {
        id: id.map(|id| id.to_bytes().to_vec()),
        owners: id
            .and_then(|id| app.app().event_owners(id))
            .unwrap_or_default()
            .to_vec(),
        data: e.into(),
    }
}

/// What the cursor the service holds says beside the app's own position (Dispatch spec 8.3).
#[derive(uniffi::Enum)]
pub enum CursorStatus {
    /// At or behind the app's position: no device of the app passed an entry after it, so every
    /// entry after it is still at the service, but for those a `missed` item shows deleted and
    /// those sealed to a receive key the app doesn't hold.
    Clean,
    /// Ahead of the app's position: an instance of the app passed entries after it that the app's
    /// state doesn't hold, and the service may have deleted them since.
    Ahead {
        /// The `seq` the service reports.
        held: u64,
        /// The `seq` of the app's position it was compared with.
        position: u64,
    },
    /// Nothing to tell: a position a provider loss ended, an app whose devices share its cursor
    /// reported ahead, or, at a restore, a condition the client checks that didn't hold.
    Unknown,
    /// A native case that this binding does not recognize.
    Other,
}
impl From<HeldCursor> for CursorStatus {
    fn from(value: HeldCursor) -> Self {
        match value {
            HeldCursor::Clean => Self::Clean,
            HeldCursor::Ahead { held, position, .. } => Self::Ahead { held, position },
            HeldCursor::Unknown => Self::Unknown,
            _ => Self::Other,
        }
    }
}
/// The Paykit messages a restore held for Paykit to decide (Paykit spec 7.2).
#[derive(uniffi::Record)]
pub struct WalletHeldMessages {
    /// Messages released in this receive.
    pub released: u32,
    /// Held messages and carried lists withdrawn in this receive, each told as an unknown
    /// delivery, or as undelivered for one never tried or for a re-send of a message already
    /// accepted, except one a cancellation of its request gave up, a re-send request and a proof
    /// in place of a removed app's, which are told of nowhere.
    pub withdrawn: u32,
    /// Messages still held after this receive; null when the wallet couldn't list them.
    pub still_held: Option<u32>,
}

/// What a `Paykit::receive` did.
#[derive(uniffi::Record)]
pub struct WalletReceiveReport {
    /// The provider generation of the receive cursor.
    pub generation: u64,
    /// The verified sequence reached in that generation.
    pub sequence: u64,
    /// Whether processing stopped at an input that still needs attention.
    pub stopped: bool,
    /// Whether more feed or inventory work remains, or Private Payment Lists still to publish,
    /// also where the receive ended for a call that waited: receive again at once. With this or
    /// `stopped` set, a cancellation may still lie unread. While one may, an automatic payment
    /// answers `read_again`. With only lists left, automatic payments go on.
    pub more: bool,
    /// The authenticated status of the restored cursor, when being reconciled.
    pub held_cursor: Option<CursorStatus>,
    /// How many contacts have a message that waits until the wallet has looked them up. It does
    /// so by itself, apart from this call: once a message can be processed, `feed_wait` ends as
    /// `Ready`, and the next receive brings it. An app woken only for a moment calls `flush`,
    /// which waits for the look-ups under way, then receives again.
    pub senders_awaited: u32,
    /// Dispatch events in their reported order.
    pub events: Vec<WalletEvent>,
    /// The `msg_id`s of the messages received, each with its effect committed with the cursor
    /// move (Dispatch spec 8.2).
    pub applied: Vec<String>,
    /// The messages a restore held, as this receive left them (Paykit spec 7.2).
    pub held_messages: WalletHeldMessages,
    /// The `resend_request`s answered and asked.
    pub resends: u64,
    /// A recovery ask waits because its sender certificate lacks `paykit_contacts`.
    pub resend_refused: Option<Arc<PaymentRefusal>>,
    /// The wallet's required listing under a new certificate or after a missed feed is
    /// incomplete.
    pub records_unlisted: Option<String>,
    /// A certificate taken is another than the one the records were last listed under, and the
    /// app waits for its scope keys, which the signer stores when it is next online (Dispatch spec
    /// 3.5).
    pub scope_keys_awaited: bool,
    /// The data epochs whose scope keys entries stored by the client wait for, ascending, as the
    /// read's `AppEvent::AwaitingKeys` names them: such an entry's record holds a value sealed at
    /// that epoch, which the app can't open yet, or its write needs the current epoch's key.
    pub key_epochs_awaited: Vec<u64>,
    /// The account is gone at this dispatch: the client took it as erased (Dispatch spec 12.7), a
    /// provider loss (Dispatch spec 12.6).
    pub account_gone: bool,
    /// The records this receive paused: a view showed them divergent after a provider loss
    /// (Paykit spec 6).
    pub divergent: Vec<Divergence>,
    /// The app record couldn't be brought up to date at the latest receive that tried, and the
    /// receive went on: why, as text to show. The record is tried again at the next receive,
    /// or at once by `update_own_record`, which returns its outcome (Paykit spec 4).
    pub app_record_owed: Option<String>,
}
/// What a wait for the feed ended in (`FeedWait::wait`).
#[derive(Clone, Copy, uniffi::Enum)]
pub enum FeedWake {
    /// The last receive said `more`, the feed shows something past the position waited from, or
    /// a message whose sender was looked up can be processed now: the host calls `App::receive`
    /// with no wait.
    Ready,
    /// The wait passed with nothing to show: the host takes a fresh handle and waits again.
    Quiet,
    /// The app should read now: the Dispatch refused the wait or couldn't be reached, an answer
    /// didn't verify with the key the app pinned (a recovery in place answers a held read so,
    /// Dispatch wire 7.4.4), the account is frozen, or a failed call left state only a read loads
    /// again.
    ReadNow,
    /// Reads stop where the last one did, for something no wait on the feed shows, and the handle
    /// sent nothing: the last read stopped (`ReceiveReport::stopped`: a key another device made
    /// that this one lacks, a provider change or a move awaited), its owed listing waits for a
    /// scope key (`AppEvent::ListingWaitsForKey`), or the app is gone, departed or stopped on an
    /// alarm. An app its signer removed waits for nothing: `feed_wait` fails with `app_removed`.
    ReadLater,
    /// A native case that this binding does not recognize.
    Other,
}

#[uniffi::export]
impl NativeWallet {
    /// Wait on the feed and apply the native loop's retry pause before returning.
    /// The wait holds up no other wallet call. A host that stops waiting ends the wait and
    /// leaves the durable cursor unchanged. In a removed app it sends nothing and fails with
    /// `app_removed`, as `receive` does: the host ends its feed loop.
    /// [`NativeWallet::leave_dispatch`] ends it with [`WalletError::Closed`].
    pub async fn feed_wait(&self, seconds: u32) -> Result<FeedWake, WalletError> {
        let wait = self.with_wallet(move |app| {
            Box::pin(async move { Ok((app.app().feed_wait(seconds), app.reads_on())) })
        });
        let (wait, reads_on) = wait.await?;
        // A wait that would ask the Dispatch nothing says itself what the host does next: a call
        // made since the read may have paused or stopped the app.
        if reads_on && wait.seconds() > 0 {
            return Ok(FeedWake::Ready);
        }
        let pace = self.pace.clone();
        // A host that stops waiting (a cancelled Kotlin coroutine) ends the long poll and the
        // pause, so a restarted feed loop never holds two reads at once. A cancelled Swift task
        // keeps waiting for the answer.
        let mut leave = self.leave_by.subscribe();
        crate::runtime::run_while_waited(move || async move {
            let waited = async {
                let requested = wait.seconds();
                let started = std::time::Instant::now();
                let wake = wait.wait().await;
                let pause = pace
                    .lock()
                    .await
                    .after_wait(wake, requested, started.elapsed());
                if let Some(pause) = pause {
                    tokio::time::sleep(pause).await;
                }
                Ok(match wake {
                    Woken::Ready => FeedWake::Ready,
                    Woken::Quiet => FeedWake::Quiet,
                    Woken::ReadNow => FeedWake::ReadNow,
                    Woken::ReadLater => FeedWake::ReadLater,
                    _ => FeedWake::Other,
                })
            };
            tokio::select! {
                biased;
                // The user signs out: the wallet's leave ends the wait too, also one that is over
                // at the same moment.
                _ = leave.wait_for(Option::is_some) => Err(WalletError::Closed),
                woken = waited => woken,
            }
        })
        .await
    }
    /// Delay in milliseconds before retrying a failed receive in this wallet's feed loop.
    pub async fn failed_read_pause_ms(&self) -> u64 {
        self.pace.lock().await.after_failed_read().as_millis() as u64
    }
    /// Process one bounded receive. Persist the handled effects before acknowledging their prefix.
    /// While another call of this wallet waits, it ends after the message in hand, so that call
    /// waits for one message and not for all that came while the wallet was away. The report then
    /// says `more`, and the next `receive` goes on from there: nothing is lost, reordered or
    /// handled twice, and each one handles at least one message more. The call goes in the same
    /// way between two contacts whose Private Payment Lists the receive brings up to date.
    ///
    /// It waits for no contact's Homeserver: a message whose sender has to be looked up first
    /// comes with a later receive (`WalletReceiveReport::senders_awaited`).
    ///
    /// Once the wallet's Dispatch gave a call or a [`NativeWallet::feed_wait`] no answer, it
    /// first asks whether the Dispatch answers again, which holds up no other call. While it
    /// doesn't, this fails as a receive without an answer does. If the account was started again
    /// at another Dispatch, one of the next receives goes on there: call it again after a failed
    /// one, at the pauses of [`NativeWallet::failed_read_pause_ms`].
    pub async fn receive(&self) -> Result<WalletReceiveReport, WalletError> {
        if self.transport.unanswered.borrow().is_some() {
            self.dispatch_answers().await?;
        }
        self.read_feed(|app, calls| {
            Box::pin(async move {
                let s = app.receive_until_called(&calls).await?;
                Ok(receive_report(s, |e| event(app, e)))
            })
        })
        .await
    }
    /// Read the verified notice currently holding this installation, independently of
    /// whether the host has already acknowledged its delivery (Dispatch spec 12.6).
    pub async fn recovery_required(
        &self,
    ) -> Result<Option<crate::WalletRecoveryNotice>, WalletError> {
        self.read_wallet(|app| {
            Box::pin(async move { Ok(app.app().recovery_required().map(Into::into)) })
        })
        .await
    }

    /// Recover the outstanding duties after reopening or a failed receive: Paykit's, and for a
    /// wallet that runs `swap`, that protocol's too.
    pub async fn unacknowledged_events(&self) -> Result<Vec<WalletEvent>, WalletError> {
        self.tidy_wallet(move |app| {
            Box::pin(async move {
                // A wallet that runs `swap` lists that protocol's duties too: these bindings
                // acknowledge them with Paykit's (`acknowledge_events`).
                let mut events = app.unacknowledged_events().await?;
                let client = app.app();
                if !client.protocols().contains(swap_protocol::PROTOCOL) {
                    events.retain(|event| client.event_is_for(event, "paykit"));
                }
                Ok(events.into_iter().map(|e| event(app, e)).collect())
            })
        })
        .await
    }
    /// Acknowledge the duty `through` and every one before it, all of them handled already. Once a
    /// `receive` has succeeded, go up to the last duty among those listed before that `receive` and
    /// those in its report, also when that report has none, and no further: the listed ones come
    /// back at every start until they are acknowledged.
    /// A wallet that runs `swap` acknowledges that protocol's duties through the same event,
    /// in one commit: its receive reports and `unacknowledged_events` list them beside
    /// Paykit's, and an unacknowledged duty stays kept in the store and its backups.
    /// A `StoredEntryDropped` for admission that is still unacknowledged after that receive
    /// isn't counted yet: acknowledge the `DroppedMessagesLost` notices and receive again
    /// first, since once its duty is acknowledged the message is never counted.
    pub async fn acknowledge_events(&self, through: Vec<u8>) -> Result<(), WalletError> {
        let id = EventId::from_bytes(&through).map_err(|_| WalletError::invalid("event id"))?;
        self.tidy_wallet(move |app| {
            Box::pin(async move {
                // Paykit and `swap` are every protocol the app runs: one commit acknowledges
                // the duties for both.
                if app.app().protocols().contains(swap_protocol::PROTOCOL) {
                    app.app_mut().ack_events(id).await?;
                } else {
                    app.acknowledge_events(id).await?;
                }
                Ok(())
            })
        })
        .await
    }
}

/// The host's report of a receive's summary `s`, each event mapped by `event`.
fn receive_report(
    s: paykit_sdk::ReceiveSummary,
    event: impl FnMut(AppEvent) -> WalletEvent,
) -> WalletReceiveReport {
    let r = s.report;
    WalletReceiveReport {
        generation: r.cursor.generation,
        sequence: r.cursor.seq,
        stopped: r.stopped,
        more: r.more,
        held_cursor: r.held_cursor.map(Into::into),
        senders_awaited: u32::try_from(r.senders_awaited).unwrap_or(u32::MAX),
        events: r.events.into_iter().map(event).collect(),
        applied: s.applied,
        held_messages: WalletHeldMessages {
            released: s.held_messages.released,
            withdrawn: s.held_messages.withdrawn,
            still_held: s.held_messages.still_held,
        },
        resends: s.resends,
        resend_refused: s.resend_refused.map(|r| Arc::new(PaymentRefusal(r))),
        records_unlisted: s.records_unlisted,
        scope_keys_awaited: s.scope_keys_awaited,
        key_epochs_awaited: s.key_epochs_awaited,
        account_gone: s.account_gone,
        divergent: s.divergent.into_iter().map(Into::into).collect(),
        app_record_owed: s.app_record_owed,
    }
}

impl NativeWallet {
    /// Ask the wallet's Dispatch for the feed while the wallet is free for other calls: the
    /// error of the request when no answer came. What the answer says isn't used.
    ///
    /// It never keeps a receive from what that does without this answer. An app whose reads
    /// wait for something else, as a paused one's do, asks nothing, and an account that is at a
    /// later generation needs no answer of the Dispatch it left (Dispatch spec 12.5, 12.6).
    async fn dispatch_answers(&self) -> Result<(), WalletError> {
        let asked = self.with_wallet(|app| {
            Box::pin(async move {
                // A failed call left state to load again, without which there is no wait. While
                // that fails, the receive says why.
                let _ = app.app_mut().pending_duty_events().await;
                let app = app.app();
                let generation = app.own_identity().generation();
                Ok((app.feed_wait(0), generation, app.homeserver_reader()))
            })
        });
        let (wait, generation, files) = asked.await?;
        if wait.seconds() == 0 {
            return Ok(());
        }
        let (identity, transport) = (self.identity, self.transport.clone());
        let mut closing = self.closing.subscribe();
        crate::runtime::run_while_waited(move || async move {
            let answered = async {
                let woken = wait.wait().await;
                let unanswered = transport.unanswered.borrow().clone();
                let (Woken::ReadNow, Some(error)) = (woken, unanswered) else {
                    return Ok(());
                };
                let published = files.get(identity, IDENTITY_PATH.into(), None).await;
                let newest = published.ok().flatten().and_then(|file| {
                    let signed = parse_json(&file).ok()?;
                    IdentityDoc::verify(&signed, &identity).ok()
                });
                let left = newest.is_some_and(|doc| doc.generation() > generation);
                left.then_some(()).ok_or(AppError::Transport(error).into())
            };
            tokio::select! {
                biased;
                _ = closing.wait_for(|closing| *closing) => Err(WalletError::Closed),
                answered = answered => answered,
            }
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::receive_report;

    #[test]
    fn test_receive_report_carries_the_app_record_owed() {
        let mut summary = paykit_sdk::ReceiveSummary::default();
        let owed = "the app record's update was refused before it was signed".to_string();
        summary.app_record_owed = Some(owed.clone());
        let report = receive_report(summary, |_| unreachable!("no events"));
        assert_eq!(report.app_record_owed, Some(owed));
    }
}
