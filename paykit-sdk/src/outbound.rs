//! Outgoing writes and messages wait for a restore's first read (Dispatch spec 12.4).

use pubky_dispatch_client::app::{
    App, AppError, Delivery, Initiator, KeptBatchesLeft, OpBatch, Refusal,
};
use pubky_dispatch_client::client::Submitted;
use pubky_dispatch_client::error::TransportError;

use crate::error::{PaykitError, Result};
use crate::paykit::Paykit;

/// Whether the first try of a call's own batch gave way to another call, which got no answer.
pub(crate) fn gave_way(error: &AppError) -> bool {
    *error.unkept() == AppError::from(TransportError::GaveWay)
}

impl Paykit {
    /// The complete queued inventory, under uninterrupted host namespace ownership and
    /// after prior operations have resolved. A partial owner set proves no source absent.
    pub(crate) async fn queued_message_ids(&self) -> Result<std::collections::BTreeSet<String>> {
        let protocols = self.app.protocols().names();
        if !protocols
            .iter()
            .any(|name| name == crate::protocol::BACKUP_NAME)
        {
            return Err(crate::error::Refusal::Usage(
                "Dispatch spec 11: delivery ownership is not established".into(),
            )
            .into());
        }
        let mut queued = std::collections::BTreeSet::new();
        for protocol in protocols {
            for message in self.app.queued_messages(&protocol).await? {
                queued.insert(message.msg_id);
            }
        }
        Ok(queued)
    }

    /// What this load's reads showed of the feed at the generation followed now.
    pub(crate) fn feed_reads(&self) -> crate::feed_reads::FeedReads {
        self.feed_reads.at(self.app.cursor().generation)
    }

    /// Whether the last read showed every message on the feed that can be judged now: no sender
    /// is still to be asked for the `identity.json` their message waits for, or being asked. The
    /// message may be the receipt or the stop that a restored wallet has to know of before it
    /// ends its reconciliation or decides what it held (Paykit spec 7.2, 7.3). A sender whose
    /// request failed holds nothing, so none who can't be reached holds the wallet up.
    pub(crate) fn senders_all_asked(&self) -> bool {
        !self.app.awaits_first_answers()
    }

    /// A restore in reconcile mode has no verdict until its identity-confirmed first page.
    /// A directory may settle the verdict while adopting an identity not yet confirmed
    /// on the Homeserver. A load repeats that unsettled read; the verdict alone is not enough.
    /// A provider loss followed since owes the first read of the new generation's feed again
    /// (Dispatch spec 12.6).
    pub(crate) fn first_read_pending(&self) -> bool {
        !self.feed_reads().first_read_done
            && self.app.reconcile_mode()
            && (self.app.restore_held_cursor().is_none()
                || self.app.identity_confirmed_at().is_none())
    }

    /// Allow this payee to start a conversation, including a pending connection request
    /// (Dispatch spec 7). A restored wallet completes its required first read first, and
    /// its next receive reports those effects (Dispatch spec 12.4).
    ///
    /// # Errors
    ///
    /// The first read's failure, or the Dispatch client's refusal without `reply.add`.
    pub async fn allow_connect(&mut self, payee: &[u8; 32]) -> Result<()> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.refresh_own()?;
        Box::pin(self.first_read_before_writing()).await?;
        self.refresh_own()?;
        Ok(self.app.allow_connect(payee).await?)
    }

    /// Make the first read when it is still owed, and apply a restore's verdict once a read
    /// settles it, as Paykit's own outgoing methods do before they write (Dispatch spec
    /// 12.4). One is owed once per load while the app is in reconcile mode: after a restore,
    /// or with feed continuity unverified (Dispatch spec 8.3, 12.4). When no first read is
    /// owed and no restore verdict waits to be applied, it sends nothing. Run this before a
    /// call through [`Paykit::app_mut`] that writes to the service, such as a push
    /// registration. The next [`Paykit::receive`] reports what the read found.
    ///
    /// # Errors
    ///
    /// [`crate::Refusal::AppRemoved`] in a removed app; the first read's failure, the Dispatch
    /// client's `NotNow` refusal while the read can't settle yet, or a store failure or alarm
    /// while applying the verdict.
    pub async fn read_first_after_restore(&mut self) -> Result<()> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        Box::pin(self.first_read_before_writing()).await
    }

    /// The Dispatch client, to change the identity's contacts with for Paykit, such as with
    /// [`App::remove_kept_peer`]: after the first read a restore owes
    /// ([`Paykit::read_first_after_restore`]), which may renew the certificate, and only under
    /// `paykit_manage_contacts`, the scope that allows it (Paykit spec 3.1).
    /// [`Paykit::keep_peer`], [`Paykit::peers_turn`], [`Paykit::block`] and [`Paykit::unblock`]
    /// ask for the scope themselves.
    ///
    /// # Errors
    ///
    /// As [`Paykit::read_first_after_restore`]; [`crate::Refusal::ScopeMissing`].
    pub async fn manage_contacts(&mut self) -> Result<&mut App> {
        self.read_first_after_restore().await?;
        self.require_manage_contacts()?;
        Ok(&mut self.app)
    }

    /// The records of `collection`, of whichever protocol the app runs, as of the last read of
    /// the feed this instance completed, with this app's later writes: `None` until such a read
    /// covered them all, those another own app uploaded after a provider loss included
    /// (Dispatch spec 8.3, 12.6). It sends nothing, but a `None` may make the next receive list
    /// the collection anew.
    ///
    /// # Errors
    ///
    /// A store failure.
    pub async fn collection_as_of_last_read(
        &mut self,
        collection: &pubky_dispatch_client::app::Collection,
    ) -> Result<Option<pubky_dispatch_client::app::CurrentCollection>> {
        let Some(report) = &self.last_read else {
            return Ok(None);
        };
        Ok(self.app.current_collection(collection, report).await?)
    }

    /// Read before preparing a public operation's effects. The host receives the summary
    /// with its next receive; durable duty events remain the client's (Dispatch spec 12.4).
    /// A removed app is refused first ([`Paykit::refuse_removed`]).
    pub(crate) async fn first_read_before_writing(&mut self) -> Result<()> {
        self.make_first_read().await?;
        self.require_first_read()?;
        // A host can read through the App, or reload between its commit and Paykit's.
        if Box::pin(self.take_restore_verdict()).await? {
            Box::pin(self.refresh_lists_when_due()).await?;
        }
        Ok(())
    }

    /// The reads of [`Paykit::first_read_before_writing`], which can end with the first read
    /// still pending.
    pub(crate) async fn make_first_read(&mut self) -> Result<()> {
        self.refuse_removed()?;
        if self.first_read_pending() {
            // Allow one listing page per registered Paykit collection. A larger listing
            // keeps its continuation; an unavailable key, identity or feed still holds.
            let reads = crate::hold::RecordSide::All
                .collections()
                .len()
                .div_ceil(pubky_dispatch_client::app::LISTING_PAGES_PER_READ as usize);
            for _ in 0..reads {
                // A batch this read keeps isn't the call's own.
                let summary = Box::pin(self.receive(None))
                    .await
                    .map_err(PaykitError::of_an_earlier_step)?;
                let more = summary.report.more && !summary.report.stopped;
                // The receive took any summary kept before and holds it in this one.
                self.remember_read(summary);
                if !self.first_read_pending() || !more || !self.app.listing_owed().await? {
                    break;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn require_first_read(&self) -> std::result::Result<(), AppError> {
        if self.first_read_pending() {
            return Err(AppError::Refused(Refusal::NotNow(
                "Dispatch spec 12.4: outgoing work awaits the restore's first read".into(),
            )));
        }
        Ok(())
    }

    /// Have the queued message `msg_id` sent right after the call. One the user's own action
    /// sends goes at once; any other takes its turn with the work for other contacts.
    pub(crate) async fn send_message(
        &mut self,
        msg_id: &str,
        by: Initiator,
    ) -> std::result::Result<Option<Delivery>, AppError> {
        self.require_first_read()?;
        if by == Initiator::User {
            self.app.flush_message_at_once(msg_id).await?;
        } else {
            self.app.flush_message_apart(msg_id).await?;
        }
        self.leave_to_the_sends().await.map_err(as_client)?;
        self.app.delivery(msg_id).await
    }

    /// Flush the outbox. Its error is Paykit's own: the list step before the flush can
    /// fail outside the client, such as the random generator a fresh withdrawal needs, and
    /// that failure is reported as itself, never as a corrupt store.
    pub(crate) async fn send_outbox(&mut self) -> Result<()> {
        self.require_first_read()?;
        // The flush can expire a carried list: what it owes is recorded first, or nothing is
        // flushed (Paykit spec 7.2, `Paykit::carried_lists_owed`); then what a restore holds
        // past its deadline is given up, as at a receive.
        Box::pin(self.carried_lists_owed()).await?;
        Box::pin(self.give_up_expired_held()).await?;
        Box::pin(self.app.flush_outbox_apart()).await?;
        self.leave_to_the_sends().await
    }

    /// Send the batches kept from earlier calls to the own Dispatch, and try no message, so
    /// the caller waits for no counterparty. The steps before a flush run as there
    /// ([`Paykit::send_outbox`]): what the carried lists owe is recorded, and what a restore
    /// holds past its deadline is given up. A batch that can't be sent now stays kept.
    /// Returns what is left.
    pub(crate) async fn send_kept_batches(&mut self) -> Result<KeptBatchesLeft> {
        self.require_first_read()?;
        Box::pin(self.carried_lists_owed()).await?;
        Box::pin(self.give_up_expired_held()).await?;
        Box::pin(self.note_service_time()).await?;
        let known = self.service_time();
        let left = Box::pin(self.app.send_kept_batches()).await?;
        // An answer to one of them brings the time their messages go on, as the answer to a
        // call's own write does ([`Paykit::submit`]).
        if self.service_time() > known {
            self.observe_service_time();
        }
        self.note_kept_left(left);
        Ok(left)
    }

    /// Whether there is something for [`Paykit::send_kept`] to send now: call it, and again while
    /// this is `true`, so that what was saved goes without a [`Paykit::flush`]. Ask after each
    /// call, receives included. It is `true` once
    ///
    /// - a call saved its write behind earlier ones without a try of any, or its try gave way
    ///   ([`Paykit::requests_give_way_to`], [`Paykit::calls_give_way_to`]);
    /// - a receive, a [`Paykit::resume_payments`], or a later write the Dispatch accepted or refused,
    ///   sent the writes saved before it: the messages that waited for them go only with
    ///   [`Paykit::send_kept`];
    /// - a [`Paykit::send_kept`] didn't get to all of them.
    ///
    /// A first try or a receive that got no answer doesn't make it `true`, so a host that asks
    /// never sends again and again to a Dispatch that is silent.
    ///
    /// An app opened again learns of a write that an earlier run saved only from a receive that
    /// couldn't send it. So its host calls [`Paykit::flush`] after the first receive that succeeds,
    /// as for every message left in the outbox.
    pub fn kept_to_send(&self) -> bool {
        self.kept_to_send
    }

    /// Send what earlier calls saved and couldn't send, such as requests made while the user's
    /// Dispatch didn't answer, in the order they were saved, a few in one call. Then try the
    /// messages that were waiting for it, without waiting for any contact. A write that can't
    /// be sent now stays saved with those behind it: that is no error, and the next receive
    /// tries them again. Once it sent them, [`Paykit::kept_to_send`] asks for this call again. The
    /// call can be dropped at any point, and what it left goes with the next one.
    ///
    /// # Errors
    ///
    /// A store failure, an alarm, a removed app, and the first read of a restore still owed.
    pub async fn send_kept(&mut self) -> Result<()> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        let sent: Result<KeptBatchesLeft> = Box::pin(async {
            // A removed app's saved writes stay where they are.
            self.refresh_own()?;
            let left = self.send_kept_batches().await?;
            // A flush tries a batch that couldn't be sent again, so none is made after one.
            if left != KeptBatchesLeft::Unsent {
                self.send_outbox().await?;
            }
            Ok(left)
        })
        .await;
        // Set last, so a call dropped before its messages were tried is made again. One that
        // failed isn't.
        self.kept_to_send = matches!(sent, Ok(KeptBatchesLeft::More));
        self.kept_waits = !matches!(sent, Ok(KeptBatchesLeft::Nothing));
        sent.map(drop)
    }

    pub(crate) async fn submit(
        &mut self,
        mut batch: OpBatch,
    ) -> std::result::Result<Submitted, AppError> {
        self.require_first_read()?;
        self.begin_write()?;
        if let Some(calls) = self.may_end_report() {
            // Only a batch that may wait gives way. With none kept ahead of it that changes
            // nothing else: it would be kept behind one instead of sent after it.
            let left = Box::pin(self.app.send_kept_batches()).await?;
            // Now, as the batch itself may fail.
            self.note_kept_left(left);
            if left == KeptBatchesLeft::Nothing {
                batch = batch.may_wait().gives_way_to(&calls);
            }
        }
        let submitted = Box::pin(self.app.submit_batch(batch)).await;
        self.note_submitted(&submitted);
        submitted
    }

    /// Submit `batches`, which only change entries of the allow list, at the same time
    /// ([`pubky_dispatch_client::app::App::submit_at_once`]). Returns the answer to each, with its
    /// service time. One that is empty has nothing to write, and none.
    pub(crate) async fn submit_at_once(
        &mut self,
        batches: Vec<OpBatch>,
    ) -> Vec<std::result::Result<Option<u64>, AppError>> {
        let empty: Vec<_> = batches.iter().map(OpBatch::is_empty).collect();
        let mut batches: Vec<_> = batches.into_iter().filter(|one| !one.is_empty()).collect();
        let (submitted, all) = if let [only] = batches.as_mut_slice() {
            // One alone goes as any other does, and takes a cursor move that waits with it.
            let only = std::mem::take(only);
            (vec![Box::pin(self.submit(only)).await], None)
        } else {
            let may_write = self.require_first_read().and_then(|()| self.begin_write());
            let submitted = match may_write {
                Ok(()) => Box::pin(self.app.submit_at_once(batches)).await,
                Err(error) => Err(error),
            };
            // An error that isn't one batch's own is that of each.
            match submitted {
                Ok(submitted) => {
                    // The answers first: they say nothing of a batch kept at the same time.
                    let (answered, left): (Vec<_>, Vec<_>) = submitted
                        .iter()
                        .partition(|one| !matches!(one, Err(AppError::Kept { .. })));
                    let noted = answered.into_iter().chain(left);
                    noted.for_each(|one| self.note_submitted(one));
                    (submitted, None)
                }
                Err(error) => (Vec::new(), Some(error)),
            }
        };
        let mut submitted = submitted.into_iter();
        let answers = empty.into_iter().map(|empty| match (&all, empty) {
            (Some(error), _) => Err(error.clone()),
            (None, true) => Ok(None),
            (None, false) => submitted.next().map_or_else(
                || Err(AppError::InvalidData("each batch has an answer".into())),
                |one| one.map(|submitted| Some(submitted.server_time_ms)),
            ),
        });
        answers.collect()
    }

    /// Note what the answer to a batch says of the service's time and of what is still to send.
    pub(crate) fn note_submitted(&mut self, submitted: &std::result::Result<Submitted, AppError>) {
        match submitted {
            Ok(_) => {
                self.observe_service_time();
                // The client sends the batches kept before first.
                self.kept_went();
            }
            Err(AppError::Kept { error, .. }) => {
                self.kept_waits = true;
                self.kept_to_send |=
                    matches!(**error, AppError::Refused(Refusal::KeptBatchesAhead(_)))
                        || gave_way(error);
            }
            // Refused for good: with a batch left ahead of it, it would be kept or never sent.
            Err(AppError::Dispatch(_)) => self.kept_went(),
            Err(_) => {}
        }
    }

    /// Note what a send of the batches kept from earlier calls left. Where one couldn't be sent, the
    /// Dispatch may be silent, and nobody is told to send again.
    fn note_kept_left(&mut self, left: KeptBatchesLeft) {
        if left != KeptBatchesLeft::Unsent {
            self.kept_went();
        }
    }

    /// Have the messages of the batches kept from earlier calls sent, now that the Dispatch has
    /// answered these: the client only queued them (Dispatch spec 11).
    pub(crate) fn kept_went(&mut self) {
        self.kept_to_send |= std::mem::take(&mut self.kept_waits);
    }

    /// Send the message `msg_id` again (Dispatch spec 11).
    pub(crate) async fn send_again(&mut self, msg_id: &str) -> std::result::Result<(), AppError> {
        self.require_first_read()?;
        self.app.queue_again(msg_id).await?;
        self.send_message(msg_id, Initiator::Automatic).await?;
        Ok(())
    }

    /// Write `pubky` to the identity's deny list. Every block of Paykit goes here, so the scope
    /// is asked here, of the certificate the app runs under now: a restore's first read may
    /// have renewed it since the user asked, and so may any read since a block that is written
    /// again (Paykit spec 3.1).
    pub(crate) async fn deny_at_dispatch(&mut self, pubky: &[u8; 32]) -> Result<()> {
        self.require_manage_contacts()?;
        self.require_first_read()?;
        Ok(Box::pin(self.app.deny(pubky)).await?)
    }

    pub(crate) async fn undeny_at_dispatch(
        &mut self,
        pubky: &[u8; 32],
    ) -> std::result::Result<(), AppError> {
        self.require_first_read()?;
        Box::pin(self.app.undeny(pubky)).await
    }
}

/// A failure of the sends as the client's own.
pub(crate) fn as_client(error: PaykitError) -> AppError {
    match error {
        PaykitError::Client(error) => error,
        // The client's own word for an app that isn't current any more.
        PaykitError::Refused(crate::error::Refusal::AppRemoved) => AppError::Refused(Refusal::Gone),
        _ => AppError::Store(pubky_dispatch_client::store::StoreError::Corrupt),
    }
}

#[cfg(test)]
mod tests {
    use pubky_dispatch_client::app::WaitingCalls;
    use pubky_dispatch_client::testing::Fault;
    use pubky_dispatch_core::admission::PeerReason;
    use pubky_dispatch_core::http::ErrorCode;
    use pubky_dispatch_core::ops::OpKind;

    use super::*;
    use crate::testkit::Dispatches;

    /// The report of a payment sends the batches kept before it first. Where it then fails itself,
    /// they went all the same, and what waited for them is to be sent.
    #[tokio::test]
    async fn test_outbound_report_that_fails_tells_of_the_batches_it_sent() {
        // How many batches go before the Dispatch is silent.
        for (kept, answered, to_send) in [(true, 1, true), (true, 0, false), (false, 0, false)] {
            let case = format!("kept: {kept}, answered: {answered}");
            let w = Dispatches::new();
            let scopes = crate::AppScopes::new().pay().manage_contacts();
            let mut wallet = Box::pin(w.join(&w.alice, "wallet", scopes.build().unwrap())).await;
            let silent_after = |after| {
                let path = "/ops".into();
                w.alice
                    .dispatch()
                    .fail_next(Fault::Unreachable { path, after });
            };
            let batch = |byte| OpBatch::new().op(OpKind::DenyPut { pubky: [byte; 32] });
            if kept {
                silent_after(0);
                let error = wallet.submit(batch(8)).await.unwrap_err();
                assert!(error.kept_batch().is_some(), "{case}: {error:?}");
            }
            assert!(!wallet.kept_to_send(), "{case}");

            wallet.calls_give_way_to(&WaitingCalls::default());
            let _reads = wallet.begin_reads();
            wallet.begin_write().unwrap();
            wallet.begin_report();
            silent_after(answered);
            silent_after(0);
            wallet.submit(batch(9)).await.unwrap_err();
            assert_eq!(wallet.kept_to_send(), to_send, "{case}");
        }
    }

    /// The refusal of one batch says nothing of another that was sent at the same time and got no
    /// answer, in whichever order they were given.
    #[tokio::test]
    async fn test_outbound_refusal_says_nothing_of_a_batch_kept_beside_it() {
        for refused_first in [true, false] {
            let w = Dispatches::new();
            let scopes = crate::AppScopes::new().pay().manage_contacts();
            let mut wallet = Box::pin(w.join(&w.alice, "wallet", scopes.build().unwrap())).await;
            let path = || String::from("/ops");
            let mut faults = [
                Fault::Error {
                    path: path(),
                    code: ErrorCode::QuotaExceeded,
                    current: serde_json::json!({ "limit": "allow" }),
                },
                Fault::Unreachable {
                    path: path(),
                    after: 0,
                },
            ];
            if !refused_first {
                faults.reverse();
            }
            for fault in faults {
                w.alice.dispatch().fail_next(fault);
            }
            let batch = |byte| {
                let (pubky, reason) = ([byte; 32], PeerReason::Kept);
                OpBatch::new().op(OpKind::AllowDelete { pubky, reason })
            };
            let answers = wallet.submit_at_once(vec![batch(8), batch(9)]).await;
            let kept = answers.iter().map(|one| {
                let error = one.as_ref().unwrap_err();
                error.kept_batch().is_some()
            });
            let kept: Vec<_> = kept.collect();
            assert_eq!(kept, [!refused_first, refused_first]);
            assert!(!wallet.kept_to_send(), "refused first: {refused_first}");
        }
    }
}
