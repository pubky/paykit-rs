//! Outgoing writes and messages wait for a restore's first read (Dispatch spec 12.4).

use pubky_dispatch_client::app::{AppError, Delivery, OpBatch, OutboxReport, Refusal};
use pubky_dispatch_client::client::Submitted;

use crate::error::Result;
use crate::paykit::Paykit;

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

    /// Confirm that the user recognizes these post-backup registrations as this device's
    /// own (Dispatch spec 12.4). Pass the numbers from the current restore question.
    ///
    /// # Errors
    ///
    /// The first read's failure, a changed or empty question, or a store failure.
    pub async fn confirm_restored_registrations(
        &mut self,
        registrations: &[u64],
        confirmed: crate::UserConfirmed,
    ) -> Result<()> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.check_restore_question(registrations).await?;
        Ok(self.app.confirm_restored_registrations(confirmed).await?)
    }

    /// Report that the user cannot account for these post-backup registrations (Dispatch
    /// spec 12.4). The client raises its compromise alarm and requests revocation.
    ///
    /// # Errors
    ///
    /// The first read's failure, a changed or empty question, or the client's alarm.
    pub async fn refuse_restored_registrations(&mut self, registrations: &[u64]) -> Result<()> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.check_restore_question(registrations).await?;
        Ok(self.app.refuse_restored_registrations().await?)
    }

    async fn check_restore_question(&mut self, registrations: &[u64]) -> Result<()> {
        // Compare the answer with the durable registrations even after a lost commit reply.
        self.app.pending_duty_events().await?;
        if let Some(alarm) = self.app.alarm() {
            return Err(AppError::Alarm(alarm.clone()).into());
        }
        self.refresh_own()?;
        Box::pin(self.first_read_before_writing()).await?;
        self.refresh_own()?;
        if registrations.is_empty() || self.app.restore_question() != registrations {
            return Err(crate::Refusal::Usage("read the current restore question".into()).into());
        }
        Ok(())
    }

    /// Read before preparing a public operation's effects. The host receives the summary
    /// with its next receive; durable duty events remain the client's (Dispatch spec 12.4).
    /// A removed app is refused first ([`Paykit::refuse_removed`]).
    pub(crate) async fn first_read_before_writing(&mut self) -> Result<()> {
        self.refuse_removed()?;
        if self.first_read_pending() {
            // Allow one listing page per registered Paykit collection. A larger listing
            // keeps its continuation; an unavailable key, identity or feed still holds.
            let reads = crate::hold::RecordSide::All
                .collections()
                .len()
                .div_ceil(pubky_dispatch_client::app::LISTING_PAGES_PER_READ as usize);
            for _ in 0..reads {
                let summary = Box::pin(self.receive(None)).await?;
                let more = summary.report.more && !summary.report.stopped;
                // The receive took any summary kept before and holds it in this one.
                self.remember_read(summary);
                if !self.first_read_pending() || !more || !self.app.listing_owed().await? {
                    break;
                }
            }
        }
        self.require_first_read()?;
        // A host can read through the App, or reload between its commit and Paykit's.
        if self.certificate_refused().is_none() && Box::pin(self.take_restore_verdict()).await? {
            Box::pin(self.refresh_lists_when_due()).await?;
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

    pub(crate) async fn send_message(
        &mut self,
        msg_id: &str,
    ) -> std::result::Result<Option<Delivery>, AppError> {
        self.require_first_read()?;
        let _delivery = self.delivery_operation();
        self.service_time_for_delivery().await?;
        Box::pin(self.app.flush_message(msg_id)).await
    }

    /// Flush the outbox. Its error is Paykit's own: the list step before the flush can
    /// fail outside the client, such as the random generator a fresh withdrawal needs, and
    /// that failure is reported as itself, never as a corrupt store.
    pub(crate) async fn send_outbox(&mut self) -> Result<OutboxReport> {
        self.require_first_read()?;
        // The flush can expire a carried list: what it owes is recorded first, or nothing is
        // flushed (Paykit spec 7.2, `Paykit::carried_lists_owed`); then what a restore holds
        // past its deadline is given up, as at a receive.
        Box::pin(self.carried_lists_owed()).await?;
        Box::pin(self.give_up_expired_held()).await?;
        let _delivery = self.delivery_operation();
        self.service_time_for_delivery().await?;
        Ok(Box::pin(self.app.flush_outbox()).await?)
    }

    /// Before the client delivers, keep the highest verified service time as `sv` and make
    /// the delivery operation observe one when a held message waits for it (Paykit spec
    /// 8.1, [`crate::send_holds::DeliveryClock`]).
    async fn service_time_for_delivery(&mut self) -> std::result::Result<(), AppError> {
        let kept = async {
            Box::pin(self.note_service_time()).await?;
            Box::pin(self.observe_for_delivery()).await
        };
        kept.await.map_err(|error| match error {
            crate::error::PaykitError::Client(error) => error,
            // The client's own word for an app that isn't current any more.
            crate::error::PaykitError::Refused(crate::error::Refusal::AppRemoved) => {
                AppError::Refused(Refusal::Gone)
            }
            _ => AppError::Store(pubky_dispatch_client::store::StoreError::Corrupt),
        })
    }

    pub(crate) async fn submit(
        &mut self,
        batch: OpBatch,
    ) -> std::result::Result<Submitted, AppError> {
        self.require_first_read()?;
        let submitted = Box::pin(self.app.submit_batch(batch)).await;
        // A write of this app's may change a record, so a credit (Paykit spec 8.4).
        self.standing_changed();
        if submitted.is_ok() {
            self.observe_service_time();
        }
        submitted
    }

    pub(crate) async fn send_again(
        &mut self,
        msg_id: &str,
    ) -> std::result::Result<Delivery, AppError> {
        self.require_first_read()?;
        Box::pin(self.app.resend(msg_id)).await
    }

    pub(crate) async fn deny_at_dispatch(
        &mut self,
        pubky: &[u8; 32],
    ) -> std::result::Result<(), AppError> {
        self.require_first_read()?;
        Box::pin(self.app.deny(pubky)).await
    }

    pub(crate) async fn undeny_at_dispatch(
        &mut self,
        pubky: &[u8; 32],
    ) -> std::result::Result<(), AppError> {
        self.require_first_read()?;
        Box::pin(self.app.undeny(pubky)).await
    }
}
